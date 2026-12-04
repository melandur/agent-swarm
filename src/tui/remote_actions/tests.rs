use std::time::Duration;

use clap::Parser;

use super::*;
use crate::cli::args::{Cli, Cmd, GroupCmd, SessionCmd};
use crate::core::ssh::remote_command;

const BASE: Duration = Duration::from_secs(10);
const ID: &str = "0123456789abcdef0123456789abcdef";

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn call(a: &Action) -> Call {
    match plan(a, &GroupSelection::All, "nugget", BASE) {
        Plan::Run(c) => c,
        other => panic!("{a:?} is not one command: {other:?}"),
    }
}

fn args(a: &Action) -> Vec<String> {
    call(a).args
}

fn add(start: bool) -> AddRequest {
    AddRequest {
        path: "~/code/api".into(),
        title: None,
        group: None,
        tool: "claude".into(),
        account: None,
        start,
        parent: None,
    }
}

fn fork(start: bool) -> ForkRequest {
    ForkRequest {
        source: ID.into(),
        title: None,
        group: None,
        start,
    }
}

fn remote() -> Remote {
    Remote {
        name: "nugget".into(),
        dest: "nugget".into(),
        bin: "~/bin/agent-swarm".into(),
    }
}

fn out(code: i32, stdout: &str, stderr: &str) -> Output {
    Output {
        stdout: stdout.into(),
        stderr: stderr.into(),
        code: Some(code),
    }
}

/// What `Cli` makes of the arguments of a call (as the other machine's
/// agent-swarm parses them).
fn parsed(a: &[String]) -> Cli {
    let mut argv = vec!["agent-swarm".to_string()];
    argv.extend(a.iter().cloned());
    Cli::try_parse_from(&argv).unwrap_or_else(|e| panic!("{a:?} does not parse: {e}"))
}

// ----- the command line of every action ----------------------------------------

#[test]
fn session_commands_put_the_id_after_double_dash() {
    for (a, words) in [
        (Action::Start(ID.into()), ["session", "start"]),
        (Action::StartThenAttach(ID.into()), ["session", "start"]),
        (Action::Stop(ID.into()), ["session", "stop"]),
        (Action::Restart(ID.into()), ["session", "restart"]),
        (Action::Ack(ID.into()), ["session", "ack"]),
    ] {
        assert_eq!(
            args(&a),
            s(&["--json", words[0], words[1], "--", ID]),
            "{a:?}"
        );
    }
    assert_eq!(
        args(&Action::Delete(ID.into())),
        s(&["--json", "rm", "--force", "--", ID])
    );
    assert_eq!(
        args(&Action::Rename {
            id: ID.into(),
            title: "new".into()
        }),
        s(&["--json", "rename", "--", ID, "new"])
    );
}

#[test]
fn move_names_the_group_or_none_for_ungrouped() {
    assert_eq!(
        args(&Action::Move {
            id: ID.into(),
            group: Some("work".into())
        }),
        s(&["--json", "group", "move", "--", ID, "work"])
    );
    assert_eq!(
        args(&Action::Move {
            id: ID.into(),
            group: None
        }),
        s(&["--json", "group", "move", "--", ID])
    );
    // a blank name is no group (as locally); never sent as "ungroup"
    for g in ["", "  "] {
        assert_eq!(
            plan(
                &Action::Move {
                    id: ID.into(),
                    group: Some(g.into())
                },
                &GroupSelection::All,
                "nugget",
                BASE
            ),
            Plan::Refused("nugget: group name must not be empty".into())
        );
    }
}

#[test]
fn add_has_every_field_as_an_equals_option() {
    assert_eq!(
        args(&Action::Add(add(false))),
        s(&[
            "--json",
            "add",
            "--tool=claude",
            "--no-parent",
            "--",
            "~/code/api"
        ])
    );
    let full = AddRequest {
        path: "/srv/x".into(),
        title: Some("t".into()),
        group: Some("g".into()),
        tool: "shell".into(),
        account: Some("work".into()),
        start: false,
        parent: Some(ID.into()),
    };
    assert_eq!(
        args(&Action::Add(full.clone())),
        s(&[
            "--json",
            "add",
            "--title=t",
            "--group=g",
            "--tool=shell",
            "--account=work",
            &format!("--parent={ID}"),
            "--",
            "/srv/x"
        ])
    );
    // started: `launch` (add and start in one command)
    let started = AddRequest {
        start: true,
        ..full
    };
    assert_eq!(
        args(&Action::Add(started)),
        s(&[
            "--json",
            "launch",
            "--title=t",
            "--group=g",
            "--tool=shell",
            "--account=work",
            &format!("--parent={ID}"),
            "--",
            "/srv/x"
        ])
    );
}

#[test]
fn fork_has_title_group_and_start() {
    assert_eq!(
        args(&Action::Fork(fork(true))),
        s(&["--json", "session", "fork", "--", ID])
    );
    assert_eq!(
        args(&Action::Fork(fork(false))),
        s(&["--json", "session", "fork", "--no-start", "--", ID])
    );
    assert_eq!(
        args(&Action::Fork(ForkRequest {
            title: Some("f".into()),
            group: Some(Some("g".into())),
            ..fork(true)
        })),
        s(&[
            "--json",
            "session",
            "fork",
            "--title=f",
            "--group=g",
            "--",
            ID
        ])
    );
    // ungrouped: the empty group
    assert_eq!(
        args(&Action::Fork(ForkRequest {
            group: Some(None),
            ..fork(false)
        })),
        s(&[
            "--json",
            "session",
            "fork",
            "--group=",
            "--no-start",
            "--",
            ID
        ])
    );
    assert_eq!(
        plan(
            &Action::Fork(ForkRequest {
                group: Some(Some(" ".into())),
                ..fork(false)
            }),
            &GroupSelection::All,
            "nugget",
            BASE
        ),
        Plan::Refused("nugget: group name must not be empty".into())
    );
}

#[test]
fn group_commands() {
    assert_eq!(
        args(&Action::DeleteGroup("old".into())),
        s(&["--json", "group", "rm", "--", "old"])
    );
    assert_eq!(
        args(&Action::RenameGroup {
            from: Some("a".into()),
            to: "b".into()
        }),
        s(&["--json", "group", "rename", "--", "a", "b"])
    );
    // the ungrouped sessions: the empty name there
    assert_eq!(
        args(&Action::RenameGroup {
            from: None,
            to: "b".into()
        }),
        s(&["--json", "group", "rename", "--", "", "b"])
    );
    // a blank `from` is a group that cannot exist, not "the ungrouped"
    assert_eq!(
        plan(
            &Action::RenameGroup {
                from: Some(" ".into()),
                to: "b".into()
            },
            &GroupSelection::All,
            "nugget",
            BASE
        ),
        Plan::Refused("nugget: no group named ''".into())
    );
}

#[test]
fn fold_state_is_never_sent() {
    let p = plan(
        &Action::SetCollapsed {
            group: "g".into(),
            collapsed: true,
        },
        &GroupSelection::All,
        "nugget",
        BASE,
    );
    let Plan::Refused(e) = p else { panic!("{p:?}") };
    assert!(e.contains("never sent to nugget"), "{e}");
}

// ----- hostile text ---------------------------------------------------------------

const HOSTILE: &[&str] = &[
    "-rf",
    "--force",
    "--title=x",
    "a b  c",
    "it's \"quoted\"",
    "line\nbreak",
    "tab\there",
    "back\\slash\\",
    // (relative: run only inside a private directory, see
    // `hostile_text_survives_the_remote_shell`)
    "$(touch pwned) `touch pwned2` ;|&><*? ; touch pwned3",
    "'; touch pwned4; '",
    "\"; touch pwned5; \"",
    "Grüße 日本語 🎉",
    "-",
    "--",
    "~",
];

/// Every hostile text, in every text field of every action, parses there
/// as exactly that value of that field (never an option, never split).
#[test]
fn hostile_text_arrives_as_the_value_it_is() {
    for &t in HOSTILE {
        let a = parsed(&args(&Action::Rename {
            id: t.into(),
            title: t.into(),
        }));
        match a.command {
            Some(Cmd::Rename { target, title }) => {
                assert_eq!((target.as_str(), title.as_str()), (t, t));
            }
            other => panic!("{t:?}: {other:?}"),
        }
        let a = parsed(&args(&Action::Move {
            id: t.into(),
            group: Some(t.into()),
        }));
        match a.command {
            Some(Cmd::Group(GroupCmd::Move { target, group })) => {
                assert_eq!((target.as_str(), group.as_deref()), (t, Some(t)));
            }
            other => panic!("{t:?}: {other:?}"),
        }
        for act in [
            Action::Start(t.into()),
            Action::Stop(t.into()),
            Action::Restart(t.into()),
            Action::Ack(t.into()),
        ] {
            let target = match parsed(&args(&act)).command {
                Some(Cmd::Session(
                    SessionCmd::Start { target }
                    | SessionCmd::Stop { target }
                    | SessionCmd::Restart { target }
                    | SessionCmd::Ack { target },
                )) => target,
                other => panic!("{t:?}: {other:?}"),
            };
            assert_eq!(target, t);
        }
        match parsed(&args(&Action::Delete(t.into()))).command {
            Some(Cmd::Rm { target, force }) => assert!(target == t && force),
            other => panic!("{t:?}: {other:?}"),
        }
        for start in [false, true] {
            let r = AddRequest {
                path: t.into(),
                title: Some(t.into()),
                group: Some(t.into()),
                tool: t.into(),
                account: Some(t.into()),
                start,
                parent: Some(t.into()),
            };
            let add = match parsed(&args(&Action::Add(r))).command {
                Some(Cmd::Add(a)) if !start => a,
                Some(Cmd::Launch(l)) if start => {
                    assert_eq!(l.message, None);
                    l.add
                }
                other => panic!("{t:?}: {other:?}"),
            };
            assert_eq!(add.path.to_str(), Some(t));
            assert_eq!(add.title.as_deref(), Some(t));
            assert_eq!(add.group.as_deref(), Some(t));
            assert_eq!(add.tool.as_deref(), Some(t));
            assert_eq!(add.account.as_deref(), Some(t));
            assert_eq!(add.parent.as_deref(), Some(t));
            assert!(!add.no_parent);
        }
        let f = ForkRequest {
            source: t.into(),
            title: Some(t.into()),
            group: Some(Some(t.into())),
            start: false,
        };
        match parsed(&args(&Action::Fork(f))).command {
            Some(Cmd::Session(SessionCmd::Fork {
                target,
                title,
                group,
                no_start,
            })) => {
                assert_eq!(target, t);
                assert_eq!(title.as_deref(), Some(t));
                assert_eq!(group.as_deref(), Some(t));
                assert!(no_start);
            }
            other => panic!("{t:?}: {other:?}"),
        }
        match parsed(&args(&Action::DeleteGroup(t.into()))).command {
            Some(Cmd::Group(GroupCmd::Rm { name })) => assert_eq!(name, t),
            other => panic!("{t:?}: {other:?}"),
        }
        match parsed(&args(&Action::RenameGroup {
            from: Some(t.into()),
            to: t.into(),
        }))
        .command
        {
            Some(Cmd::Group(GroupCmd::Rename { name, new_name })) => {
                assert_eq!((name.as_str(), new_name.as_str()), (t, t));
            }
            other => panic!("{t:?}: {other:?}"),
        }
        let groups = vec![t.to_string(), String::new()];
        for a in [
            recover_dry_run_args(&groups),
            recover_args(&groups, 3, &RecoverOptions::default()),
        ] {
            match parsed(&a).command {
                Some(Cmd::Recover(r)) => assert_eq!(r.group, groups),
                other => panic!("{t:?}: {other:?}"),
            }
        }
    }
}

/// The words of the remote command line, as a POSIX shell there splits
/// them (`ssh` hands the line to the login shell). The shell runs in
/// `dir`, a private empty directory: if the quoting ever broke, what the
/// hostile texts run (all relative) lands there, and nowhere else.
fn shell_words(dir: &std::path::Path, line: &str) -> Vec<String> {
    let out = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("printf '%s\\0' {line}"))
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let left: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert!(
        left.is_empty(),
        "the shell ran injected commands: {left:?} from {line}"
    );
    assert!(out.status.success(), "{line}");
    String::from_utf8(out.stdout)
        .unwrap()
        .split_terminator('\0')
        .map(str::to_string)
        .collect()
}

#[test]
fn hostile_text_survives_the_remote_shell() {
    let dir = tempfile::tempdir().unwrap();
    for &t in HOSTILE {
        let a = args(&Action::Add(AddRequest {
            path: t.into(),
            title: Some(t.into()),
            group: Some(t.into()),
            tool: t.into(),
            account: Some(t.into()),
            start: true,
            parent: Some(t.into()),
        }));
        // (the program word is the host's `bin`; only the arguments matter)
        let line = remote_command("agent-swarm", &a);
        let words = shell_words(dir.path(), &line);
        assert_eq!(words[0], "agent-swarm");
        assert_eq!(words[1..], a[..], "{line}");
    }
}

// ----- time limits ---------------------------------------------------------------

#[test]
fn each_kind_of_action_has_its_own_time_limit() {
    let t = |a: Action| call(&a).timeout;
    let quick = BASE;
    let pass = BASE + PASS_ALLOWANCE;
    let start = BASE + PASS_ALLOWANCE + START_ALLOWANCE;
    assert_eq!(t(Action::Ack(ID.into())), quick);
    assert_eq!(
        t(Action::Rename {
            id: ID.into(),
            title: "x".into()
        }),
        quick
    );
    assert_eq!(
        t(Action::Move {
            id: ID.into(),
            group: None
        }),
        quick
    );
    assert_eq!(t(Action::DeleteGroup("g".into())), quick);
    assert_eq!(
        t(Action::RenameGroup {
            from: None,
            to: "g".into()
        }),
        quick
    );
    assert_eq!(t(Action::Add(add(false))), quick);
    assert_eq!(t(Action::Fork(fork(false))), quick);
    assert_eq!(t(Action::Stop(ID.into())), pass);
    assert_eq!(t(Action::Delete(ID.into())), pass);
    assert_eq!(t(Action::Start(ID.into())), start);
    assert_eq!(t(Action::StartThenAttach(ID.into())), start);
    assert_eq!(t(Action::Add(add(true))), start);
    assert_eq!(t(Action::Fork(fork(true))), start);
    assert_eq!(t(Action::Restart(ID.into())), start + PASS_ALLOWANCE);
    // they follow [ssh] command_timeout_ms
    let Plan::Run(c) = plan(
        &Action::Start(ID.into()),
        &GroupSelection::All,
        "h",
        Duration::from_millis(500),
    ) else {
        panic!()
    };
    assert_eq!(
        c.timeout,
        Duration::from_millis(500) + PASS_ALLOWANCE + START_ALLOWANCE
    );
}

#[test]
fn long_actions_say_something_first() {
    for a in [
        Action::Start(ID.into()),
        Action::StartThenAttach(ID.into()),
        Action::Restart(ID.into()),
        Action::Add(add(true)),
        Action::Fork(fork(true)),
    ] {
        let p = call(&a).progress.unwrap_or_default();
        assert!(p.starts_with("nugget: "), "{a:?}: {p:?}");
    }
    for a in [
        Action::Stop(ID.into()),
        Action::Ack(ID.into()),
        Action::Add(add(false)),
        Action::Fork(fork(false)),
    ] {
        assert_eq!(call(&a).progress, None, "{a:?}");
    }
}

#[test]
fn recover_limit_grows_with_each_session() {
    let o = RecoverOptions::default();
    let per = o.spacing + START_ALLOWANCE + o.verify + PASS_ALLOWANCE;
    assert_eq!(recover_limit(BASE, 0, &o), BASE + PASS_ALLOWANCE);
    assert_eq!(recover_limit(BASE, 1, &o), BASE + PASS_ALLOWANCE + per);
    assert_eq!(recover_limit(BASE, 5, &o), BASE + PASS_ALLOWANCE + per * 5);
    // (2 s pause + 20 s start + 10 s check + 10 s pass)
    assert_eq!(per, Duration::from_secs(42));
    // no overflow panic for absurd counts
    let _ = recover_limit(BASE, usize::MAX, &o);
}

// ----- recover and the shown groups ------------------------------------------------

fn rec(group: Option<&str>, shown: &GroupSelection) -> Plan {
    plan(
        &Action::Recover {
            group: group.map(str::to_string),
        },
        shown,
        "nugget",
        BASE,
    )
}

fn sel(g: &[&str]) -> GroupSelection {
    GroupSelection::Groups(s(g))
}

#[test]
fn recover_stays_within_the_shown_groups() {
    // nothing shown: nothing sent
    for g in [None, Some("work"), Some("")] {
        let p = rec(g, &GroupSelection::Nothing);
        let Plan::Done(ok) = p else { panic!("{p:?}") };
        assert!(!ok.warning);
        assert!(
            ok.message
                .as_deref()
                .unwrap()
                .starts_with("nothing to recover on nugget"),
            "{ok:?}"
        );
    }
    assert!(matches!(rec(None, &sel(&[])), Plan::Done(_)));
    // everything shown: no -g (every group)
    assert_eq!(rec(None, &GroupSelection::All), Plan::Recover(vec![]));
    // a list: each of them, once, trimmed ("" is the ungrouped sessions)
    assert_eq!(
        rec(None, &sel(&["a", "", " a ", "-x"])),
        Plan::Recover(s(&["a", "", "-x"]))
    );
    // one group asked for: only when it is shown
    assert_eq!(rec(Some("a"), &sel(&["a", "b"])), Plan::Recover(s(&["a"])));
    assert_eq!(
        rec(Some("a"), &GroupSelection::All),
        Plan::Recover(s(&["a"]))
    );
    assert!(matches!(rec(Some("c"), &sel(&["a", "b"])), Plan::Done(_)));
    assert_eq!(rec(Some(""), &sel(&["", "b"])), Plan::Recover(s(&[""])));
    assert!(matches!(rec(Some(""), &sel(&["b"])), Plan::Done(_)));
}

#[test]
fn recover_command_lines() {
    let o = RecoverOptions::default();
    assert_eq!(
        recover_dry_run_args(&[]),
        s(&["--json", "recover", "--dry-run"])
    );
    assert_eq!(
        recover_dry_run_args(&s(&["a", ""])),
        s(&["--json", "recover", "--dry-run", "--group=a", "--group="])
    );
    assert_eq!(
        recover_args(&s(&["a"]), 2, &o),
        s(&[
            "--json",
            "recover",
            "--yes",
            "--limit=2",
            "--spacing=2000ms",
            "--verify=10000ms",
            "--group=a"
        ])
    );
    let Some(Cmd::Recover(r)) = parsed(&recover_args(&[], 4, &o)).command else {
        panic!()
    };
    assert!(r.yes && !r.dry_run);
    assert_eq!(r.limit, Some(4));
    assert_eq!((r.spacing, r.verify), (o.spacing, o.verify));
    assert!(r.group.is_empty());
}

// ----- answers ----------------------------------------------------------------------

const SESSION: &str = r#"{
  "id": "0123456789abcdef0123456789abcdef",
  "title": "api",
  "group": "work",
  "status": "starting"
}
"#;

#[test]
fn json_is_found_after_a_greeting() {
    let noisy = format!("Welcome!\n{{ not json\n[also not]x\n{SESSION}");
    let v = json_answer(&noisy).unwrap();
    assert_eq!(v["title"], "api");
    assert_eq!(json_answer("[1, 2]\n").unwrap(), serde_json::json!([1, 2]));
    assert_eq!(json_answer(""), None);
    assert_eq!(json_answer("hello\n"), None);
    // cut short: nothing
    assert_eq!(json_answer("{\n  \"id\": \"x\",\n"), None);
    // text after the value: not an answer
    assert_eq!(json_answer("{}\ntrailing\n"), None);
    // CRLF
    assert!(json_answer("hi\r\n{\r\n\"a\": 1\r\n}\r\n").is_some());
    // a greeting whose lines start with `{` or `[`, also one that parses
    assert_eq!(
        json_answer(&format!("{{\n[\n{{}}\n[1]\n{SESSION}")).unwrap()["title"],
        "api"
    );
}

/// Review X6: lines that each start a value which runs on to the end of
/// the output, but never closes. Every attempt from one of them reads to
/// the end.
fn runaway(lines: usize, filler: usize) -> String {
    let mut s = String::new();
    for _ in 0..lines {
        s.push_str("[\n");
        for _ in 0..filler {
            s.push_str("  1,\n");
        }
    }
    s
}

#[test]
fn a_runaway_answer_is_not_parsed_over_and_over() {
    // ~4 MiB in 127 runaway values: refused at once (larger than any
    // action's answer), never 127 parses of up to 4 MiB each
    let big = runaway(127, 8_000);
    assert!(big.len() > 4 << 20, "{}", big.len());
    let t = std::time::Instant::now();
    assert_eq!(json_answer(&big), None);
    assert!(
        t.elapsed() < Duration::from_millis(300),
        "{:?}",
        t.elapsed()
    );
    // under the size limit: only a few attempts, from the end
    let small = runaway(127, 1_500);
    assert!(small.len() < 1 << 20, "{}", small.len());
    let t = std::time::Instant::now();
    assert_eq!(json_answer(&small), None);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    // (the bound itself, without a clock: the last four starts, last first)
    let starts = answer_starts(&small);
    let all: Vec<usize> = small
        .match_indices("[\n")
        .map(|(i, _)| i)
        .filter(|&i| i == 0 || small.as_bytes()[i - 1] == b'\n')
        .collect();
    assert_eq!(all.len(), 127);
    assert_eq!(
        starts,
        all.iter().rev().take(4).copied().collect::<Vec<_>>()
    );
    assert_eq!(answer_starts(""), Vec::<usize>::new());
    assert_eq!(answer_starts("{}"), vec![0]);
    assert_eq!(answer_starts("a\n{\n x\n[1]\n"), vec![7, 2]);
    assert_eq!(answer_starts("\n\n{"), vec![2]);
}

#[test]
fn an_answer_larger_than_any_command_gives_is_unreadable() {
    // a session whose title is 2 MiB: larger than an action's answer can
    // be; exit 0, so it was carried out (review X1)
    let big = SESSION.replace("\"api\"", &format!("\"{}\"", "t".repeat(2 << 20)));
    let r = read_answer(&remote(), &Action::Start(ID.into()), &out(0, &big, "")).unwrap();
    assert!(r.warning, "{r:?}");
    let m = r.message.unwrap();
    assert!(
        m.starts_with("nugget carried out `session start`, but its answer could not be read: ")
            && m.contains("larger than"),
        "{m}"
    );
    // a recover report may be larger (one item per session), up to 4 MiB
    let item = r#"{"id": "a", "title": "t", "outcome": "up", "detail": "", "previous_end": null}"#;
    let report = |n: usize| {
        format!(
            "{{\"dry_run\": false, \"items\": [{}]}}",
            vec![item; n].join(",")
        )
    };
    let fits = report(30_000);
    assert!(fits.len() > 1 << 20 && fits.len() < 4 << 20);
    assert_eq!(
        read_recover(&remote(), &out(0, &fits, ""))
            .unwrap()
            .items
            .len(),
        30_000
    );
    let over = report(60_000);
    assert!(over.len() > 4 << 20);
    let e = read_recover(&remote(), &out(0, &over, ""))
        .unwrap_err()
        .message;
    assert!(
        e.starts_with("unreadable answer from nugget to `recover`: "),
        "{e}"
    );
    assert!(e.contains("larger than"), "{e}");
}

fn ok(a: Action, stdout: &str) -> ActionOk {
    read_answer(&remote(), &a, &out(0, stdout, "")).unwrap()
}

fn msg(a: Action, stdout: &str) -> String {
    ok(a, stdout).message.unwrap()
}

#[test]
fn answers_become_the_local_messages() {
    let greet = |s: &str| format!("Last login: yesterday\n{s}");
    assert_eq!(
        msg(Action::Start(ID.into()), &greet(SESSION)),
        "started api"
    );
    assert_eq!(msg(Action::Stop(ID.into()), SESSION), "stopped api");
    assert_eq!(msg(Action::Restart(ID.into()), SESSION), "restarted api");
    assert_eq!(
        ok(Action::StartThenAttach(ID.into()), SESSION),
        ActionOk {
            attach: Some(ID.into()),
            ..ActionOk::default()
        }
    );
    assert_eq!(
        msg(
            Action::Delete(ID.into()),
            &format!(r#"{{"removed": "{ID}", "title": "api"}}"#)
        ),
        "deleted api"
    );
    assert_eq!(
        msg(
            Action::Ack(ID.into()),
            r#"{"acknowledged": true, "title": "api"}"#
        ),
        "acknowledged api"
    );
    assert_eq!(
        msg(
            Action::Ack(ID.into()),
            r#"{"acknowledged": false, "title": "api"}"#
        ),
        "api had nothing to acknowledge"
    );
    assert_eq!(
        msg(
            Action::Rename {
                id: ID.into(),
                title: "api".into()
            },
            SESSION
        ),
        "renamed to api"
    );
    assert_eq!(
        msg(
            Action::Move {
                id: ID.into(),
                group: Some("work".into())
            },
            SESSION
        ),
        "moved api to work"
    );
    assert_eq!(
        msg(
            Action::Move {
                id: ID.into(),
                group: None
            },
            &SESSION.replace("\"work\"", "null")
        ),
        "api is now ungrouped"
    );
    assert_eq!(
        ok(Action::Add(add(false)), SESSION),
        ActionOk {
            message: Some("created api".into()),
            select: Some(ID.into()),
            ..ActionOk::default()
        }
    );
    let launched = format!(
        r#"{{"session": {SESSION}, "message_sent": false, "note": null, "start_error": null}}"#
    );
    assert_eq!(
        ok(Action::Add(add(true)), &launched),
        ActionOk {
            message: Some("created and started api".into()),
            select: Some(ID.into()),
            ..ActionOk::default()
        }
    );
    let forked = SESSION.replace(
        "\"status\"",
        "\"source\": {\"id\": \"s\", \"title\": \"orig\"}, \"start_error\": null, \"status\"",
    );
    assert_eq!(
        ok(Action::Fork(fork(false)), &forked),
        ActionOk {
            message: Some("forked orig as api".into()),
            select: Some(ID.into()),
            ..ActionOk::default()
        }
    );
    assert_eq!(
        msg(Action::Fork(fork(true)), &forked),
        "forked orig as api and started it"
    );
    assert_eq!(
        msg(Action::DeleteGroup("old".into()), r#"{"removed": "old"}"#),
        "deleted group old"
    );
    assert_eq!(
        msg(
            Action::RenameGroup {
                from: Some("a".into()),
                to: " b ".into()
            },
            r#"{"group": "b", "from": "a"}"#
        ),
        "renamed group a to b"
    );
    assert_eq!(
        msg(
            Action::RenameGroup {
                from: None,
                to: "b".into()
            },
            r#"{"group": "b", "from": null}"#
        ),
        "moved the ungrouped sessions to group b"
    );
}

#[test]
fn a_failed_start_after_creating_is_a_warning() {
    let launched = format!(
        r#"{{"session": {SESSION}, "message_sent": false, "note": null, "start_error": "tmux: no server"}}"#
    );
    let r = read_answer(
        &remote(),
        &Action::Add(add(true)),
        &out(1, &launched, "agent-swarm: tmux: no server\n"),
    )
    .unwrap();
    assert_eq!(
        r,
        ActionOk {
            message: Some("created api, but starting it failed: tmux: no server".into()),
            warning: true,
            select: Some(ID.into()),
            attach: None,
        }
    );
    let forked = SESSION.replace(
        "\"status\"",
        "\"source\": {\"id\": \"s\", \"title\": \"orig\"}, \"start_error\": \"boom\", \"status\"",
    );
    let r = read_answer(
        &remote(),
        &Action::Fork(fork(true)),
        &out(
            1,
            &forked,
            "agent-swarm: forked … but starting it failed: boom\n",
        ),
    )
    .unwrap();
    assert_eq!(
        r.message.as_deref(),
        Some("forked orig as api, but starting it failed: boom")
    );
    assert!(r.warning);
    assert_eq!(r.select.as_deref(), Some(ID));
    // exit 1 without start_error: that machine's error
    let launched_ok = format!(r#"{{"session": {SESSION}, "start_error": null}}"#);
    let e = read_answer(
        &remote(),
        &Action::Add(add(true)),
        &out(1, &launched_ok, "agent-swarm: something else\n"),
    )
    .unwrap_err()
    .message;
    assert_eq!(e, "nugget: something else");
    // other actions never read JSON from a failed command
    let e = read_answer(
        &remote(),
        &Action::Start(ID.into()),
        &out(1, SESSION, "agent-swarm: no\n"),
    )
    .unwrap_err()
    .message;
    assert_eq!(e, "nugget: no");
}

#[test]
fn missing_fields() {
    // a title missing: the id stands in
    assert_eq!(
        msg(Action::Start(ID.into()), &format!(r#"{{"id": "{ID}"}}"#)),
        format!("started {ID}")
    );
    assert_eq!(
        msg(Action::Ack(ID.into()), r#"{"acknowledged": true}"#),
        format!("acknowledged {ID}")
    );
    assert_eq!(
        msg(Action::Delete(ID.into()), r#"{"removed": "x"}"#),
        "deleted x"
    );
    // what the result needs is missing, but the command exited 0: it was
    // carried out there (review X1), a warning without a session to
    // select or attach to; never "nothing happened"
    let bad = |a: Action, stdout: &str| {
        let what = format!("{a:?}");
        let r = read_answer(&remote(), &a, &out(0, stdout, ""))
            .unwrap_or_else(|e| panic!("{what}: an error: {e}"));
        assert!(r.warning, "{what}: {r:?}");
        assert_eq!(
            (r.select.as_deref(), r.attach.as_deref()),
            (None, None),
            "{what}"
        );
        r.message.unwrap()
    };
    for (a, stdout) in [
        (Action::Start(ID.into()), r#"{"title": "x"}"#),
        (Action::StartThenAttach(ID.into()), r#"{"title": "x"}"#),
        (Action::Ack(ID.into()), r#"{"title": "x"}"#),
        (Action::Ack(ID.into()), r#"{"acknowledged": "yes"}"#),
        (Action::Delete(ID.into()), r#"{}"#),
        (
            Action::Move {
                id: ID.into(),
                group: None,
            },
            &format!(r#"{{"id": "{ID}", "title": "x"}}"#),
        ),
        (Action::Add(add(true)), SESSION),
        (Action::DeleteGroup("g".into()), r#"{}"#),
        (
            Action::RenameGroup {
                from: None,
                to: "g".into(),
            },
            r#"{"from": null}"#,
        ),
        (Action::Recover { group: None }, r#"{"items": [{"id": 1}]}"#),
        (Action::Start(ID.into()), "Welcome\n"),
        (Action::Start(ID.into()), ""),
    ] {
        let e = bad(a.clone(), stdout);
        assert!(
            e.starts_with("nugget carried out `")
                && e.contains("`, but its answer could not be read: "),
            "{a:?}: {e}"
        );
    }
    assert_eq!(
        bad(Action::Start(ID.into()), ""),
        "nugget carried out `session start`, but its answer could not be read: no output"
    );
    assert_eq!(
        bad(Action::Stop(ID.into()), "Welcome\n"),
        "nugget carried out `session stop`, but its answer could not be read: no JSON in \"Welcome\""
    );
    assert_eq!(
        bad(Action::Delete(ID.into()), "{}"),
        "nugget carried out `rm`, but its answer could not be read: no `removed` in the answer"
    );
    // a non-zero exit with an unreadable answer stays a failure; after
    // exit 1 the session may have been created (review X11)
    for a in [Action::Add(add(true)), Action::Fork(fork(true))] {
        let e = read_answer(&remote(), &a, &out(1, "{}", ""))
            .unwrap_err()
            .message;
        assert_eq!(
            e,
            "nugget: agent-swarm failed (exit 1) and said nothing; nugget may have created the \
             session before the start failed: look at its list before you repeat it",
            "{a:?}"
        );
    }
    let e = read_answer(&remote(), &Action::Start(ID.into()), &out(1, "", ""))
        .unwrap_err()
        .message;
    assert_eq!(e, "nugget: agent-swarm failed (exit 1) and said nothing");
}

#[test]
fn failures_are_that_machines_message() {
    let r = remote();
    let f = |code: i32, stderr: &str| failure(&r, &out(code, "", stderr));
    assert_eq!(
        f(1, "agent-swarm: no session matches 'x'\n"),
        "nugget: no session matches 'x'"
    );
    // warnings before the error are not the error
    assert_eq!(
        f(
            1,
            "agent-swarm: warning: tmux unavailable\nagent-swarm: session 'a' is already running\n"
        ),
        "nugget: session 'a' is already running"
    );
    // an error over several lines (an ambiguous name) stays one line
    assert_eq!(
        f(
            1,
            "agent-swarm: 'a' is ambiguous; candidates:\n  1234  g/a\n  5678  h/a\n"
        ),
        "nugget: 'a' is ambiguous; candidates: 1234  g/a 5678  h/a"
    );
    // clap's usage error (an older agent-swarm there)
    assert_eq!(
        f(
            2,
            "error: unexpected argument '--no-parent' found\n\nUsage: agent-swarm add\n"
        ),
        "nugget: unexpected argument '--no-parent' found"
    );
    // something else: its last line
    assert_eq!(f(3, "bash: oops\nsegfault\n"), "nugget: segfault");
    assert_eq!(
        f(4, ""),
        "nugget: agent-swarm failed (exit 4) and said nothing"
    );
    assert_eq!(
        failure(
            &r,
            &Output {
                stdout: String::new(),
                stderr: String::new(),
                code: None
            }
        ),
        "nugget: agent-swarm failed (no exit status) and said nothing"
    );
    // no agent-swarm there
    assert!(f(127, "sh: agent-swarm: not found").contains("no agent-swarm at '~/bin/agent-swarm'"));
}

#[test]
fn failure_text_is_cleaned_and_bounded() {
    let r = remote();
    let hostile = format!(
        "agent-swarm: bad \u{1b}]0;owned\u{7} \u{1b}[31mred\r{}\n",
        "x".repeat(5_000)
    );
    let e = failure(&r, &out(1, "", &hostile));
    assert!(!e.chars().any(char::is_control), "{e:?}");
    assert!(e.contains("\\u{1b}]0;owned"), "{e}");
    assert!(e.ends_with('…'));
    assert!(e.chars().count() <= "nugget: ".len() + MAX_MESSAGE_CHARS + 1);
    // titles in messages too
    let s = SESSION.replace("\"api\"", "\"a\\u001b[2Jb\\nc\"");
    let m = msg(Action::Start(ID.into()), &s);
    assert_eq!(m, "started a\\u{1b}[2Jb\\nc");
    let long = SESSION.replace("\"api\"", &format!("\"{}\"", "t".repeat(1_000)));
    assert!(msg(Action::Start(ID.into()), &long).chars().count() <= "started ".len() + 201);
}

#[test]
fn clean_bounds() {
    assert_eq!(clean("", 5), "");
    assert_eq!(clean("abc", 3), "abc");
    assert_eq!(clean("abcd", 3), "abc…");
    assert_eq!(clean("a\nb", 10), "a\\nb");
    // an escape is never cut in half... it is cut where the limit is
    assert_eq!(clean("\u{1b}", 3), "\\u{…");
    assert_eq!(clean("日本語", 2), "日本…");
    assert_eq!(clean("x", 0), "…");
}

#[test]
fn recover_reports() {
    let r = remote();
    let report = |items: &str| format!("Hi!\n{{\"dry_run\": false, \"items\": [{items}]}}");
    let item = |o: &str| {
        format!(
            r#"{{"id": "a", "title": "t", "outcome": "{o}", "detail": "", "previous_end": null}}"#
        )
    };
    let rep = read_recover(&r, &out(0, &report(""), "")).unwrap();
    assert!(rep.items.is_empty());
    assert_eq!(
        recover_ok("nugget", &rep).message.as_deref(),
        Some("nothing to recover on nugget")
    );
    let rep = read_recover(&r, &out(0, &report(&item("up")), "")).unwrap();
    assert_eq!(
        recover_ok("nugget", &rep),
        ActionOk {
            message: Some("recover on nugget: 1 up".into()),
            ..ActionOk::default()
        }
    );
    // exit 1 with a report: something failed; a warning, not an error
    let both = format!("{},{}", item("up"), item("failed"));
    let rep = read_recover(&r, &out(1, &report(&both), "")).unwrap();
    let ok = recover_ok("nugget", &rep);
    assert!(ok.warning);
    assert_eq!(
        ok.message.as_deref(),
        Some("recover on nugget: 1 up, 1 failed")
    );
    // exit 1 without one: its message
    assert_eq!(
        read_recover(&r, &out(1, "", "agent-swarm: tmux is not usable: x\n"))
            .unwrap_err()
            .message,
        "nugget: tmux is not usable: x"
    );
    assert!(
        read_recover(&r, &out(0, "nope", ""))
            .unwrap_err()
            .message
            .starts_with("unreadable answer from nugget to `recover`")
    );
    // an outcome word this version does not know (review X3): read, counted
    // on its own, neither success nor failure
    let mixed = format!("{},{},{}", item("up"), item("exploded"), item("teleported"));
    let rep = read_recover(&r, &out(0, &report(&mixed), "")).unwrap();
    assert_eq!(rep.items.len(), 3);
    let ok = recover_ok("nugget", &rep);
    assert!(!ok.warning, "{ok:?}");
    assert_eq!(
        ok.message.as_deref(),
        Some("recover on nugget: 1 up, 2 with an outcome this version does not know")
    );
    // the dry run's words
    let rep = read_recover(&r, &out(0, &report(&item("would_restart")), "")).unwrap();
    assert_eq!(rep.count(Outcome::WouldRestart), 1);
}

#[test]
fn sessions_not_attempted_are_worded_for_the_user() {
    let r = remote();
    let report = |items: &str| format!("{{\"dry_run\": false, \"items\": [{items}]}}");
    let item = |o: &str| {
        format!(
            r#"{{"id": "a", "title": "t", "outcome": "{o}", "detail": "", "previous_end": null}}"#
        )
    };
    // not attempted on this path (review X4): a session that went down
    // between the dry run and the run, or one over the cap; never "over
    // --limit", which the user never set
    let rep = read_recover(
        &r,
        &out(
            0,
            &report(&format!("{},{}", item("up"), item("not_attempted"))),
            "",
        ),
    )
    .unwrap();
    assert_eq!(
        recover_ok("nugget", &rep).message.as_deref(),
        Some("recover on nugget: 1 up, 1 more to restart: recover again")
    );
    // also when the dry run found none to restart (`--limit=0`)
    let rep = read_recover(&r, &out(0, &report(&item("not_attempted")), "")).unwrap();
    let ok = recover_ok("nugget", &rep);
    assert_eq!(
        ok.message.as_deref(),
        Some("recover on nugget: 0 up, 1 more to restart: recover again")
    );
    assert!(!ok.warning);
}

/// Review X2: which errors of a call that was sent say "it may have been
/// carried out there".
#[test]
fn errors_of_a_sent_call_say_whether_it_may_have_run() {
    let h = || "nugget".to_string();
    let may = [
        SshError::Timeout {
            host: h(),
            op: "run",
            ms: 1_000,
        },
        SshError::NotConnected(h()),
        SshError::failed("nugget", Some(255), "mux: read header failed"),
        SshError::protocol("nugget", "more than 32 MiB of output on stdout"),
        SshError::AuthFailed {
            host: h(),
            dest: h(),
        },
        SshError::HostKey {
            host: h(),
            dest: h(),
        },
        SshError::unreachable("nugget", "Connection refused"),
        SshError::RemoteTooOld { host: h() },
        SshError::OtherProto {
            host: h(),
            proto: 9,
            ours: 1,
        },
        SshError::Cancelled { host: h() },
        SshError::OtherLogin {
            host: h(),
            ms: 60_000,
        },
        SshError::NotRunning {
            host: h(),
            session: "getaway".into(),
        },
    ];
    for e in &may {
        assert!(!never_ran(e), "{e}");
        // the error's own text, but a connection that went during the call
        // in the TUI's words (the error's text has the command line's hint
        // to connect at a terminal)
        let said = match e {
            SshError::NotConnected(_) => "nugget is not connected".to_string(),
            e => e.to_string(),
        };
        assert_eq!(
            sent_error("nugget", "rm", e).message,
            format!(
                "{said}; nugget may still have carried out `rm`: look at its list before you repeat it"
            )
        );
    }
    assert!(
        !sent_error("nugget", "rm", &SshError::NotConnected(h()))
            .message
            .contains("at a terminal")
    );
    let never = [
        SshError::NotFound("ssh".into()),
        // (review X12: `Spawn` is only "the ssh program could not be
        // started"; a failure after the start is `Failed`)
        SshError::Spawn(std::io::Error::other("Permission denied")),
        SshError::Runtime("socket path too long".into()),
        SshError::SessionRefused { host: h() },
        SshError::RemoteMissing {
            host: h(),
            bin: "~/bin/agent-swarm".into(),
        },
    ];
    for e in &never {
        assert!(never_ran(e), "{e}");
        assert_eq!(sent_error("nugget", "rm", e).message, e.to_string());
    }
}

/// Review X5: the run never restarts more than the cap, and its time
/// limit follows the cap, whatever count the dry run's answer gave.
#[test]
fn recover_run_is_capped() {
    let o = RecoverOptions::default();
    for (waiting, n) in [(0, 0), (1, 1), (50, 50), (51, 50), (usize::MAX, 50)] {
        let c = recover_run_call(&[], waiting, &o, BASE);
        assert!(c.args.contains(&format!("--limit={n}")), "{:?}", c.args);
        assert_eq!(c.timeout, recover_limit(BASE, n, &o));
    }
    // the longest: base + 10 s + 50 × 42 s
    assert_eq!(
        recover_run_call(&[], usize::MAX, &o, BASE).timeout,
        BASE + Duration::from_secs(2_110)
    );
}

fn no_code() -> Output {
    Output {
        stdout: String::new(),
        stderr: String::new(),
        code: None,
    }
}

/// Review X10: a failure whose exit status does not prove a refusal (255,
/// none, a panic, a closed pipe, a signal) may have been cut off after the
/// command did its work there; 1, 2, 126 and 127 are refusals.
#[test]
fn x10_a_failure_that_may_have_been_cut_off_says_so() {
    let r = remote();
    let restart = Action::Restart(ID.into());
    assert_eq!(
        read_answer(&r, &restart, &out(255, "", ""))
            .unwrap_err()
            .message,
        "nugget: agent-swarm failed (exit 255) and said nothing; nugget may still have carried \
         out `session restart`: look at its list before you repeat it"
    );
    assert_eq!(
        read_answer(&r, &restart, &no_code()).unwrap_err().message,
        "nugget: agent-swarm failed (no exit status) and said nothing; nugget may still have \
         carried out `session restart`: look at its list before you repeat it"
    );
    for code in [101, 141, 128, 137, 143, 255, 3] {
        let e = read_answer(&r, &restart, &out(code, SESSION, "agent-swarm: x\n"))
            .unwrap_err()
            .message;
        assert_eq!(
            e,
            "nugget: x; nugget may still have carried out `session restart`: look at its list \
             before you repeat it",
            "exit {code}"
        );
    }
    // also for the actions that answer when they exit 1
    let e = read_answer(&r, &Action::Add(add(true)), &out(255, "", ""))
        .unwrap_err()
        .message;
    assert!(e.contains("may still have carried out `launch`"), "{e}");
    let e = read_answer(&r, &Action::Fork(fork(true)), &no_code())
        .unwrap_err()
        .message;
    assert!(
        e.contains("may still have carried out `session fork`"),
        "{e}"
    );
    // refusals: nothing was done
    for code in [1, 2, 126, 127] {
        let e = read_answer(&r, &restart, &out(code, "", "agent-swarm: no\n"))
            .unwrap_err()
            .message;
        assert!(!e.contains("may"), "exit {code}: {e}");
    }
}

/// Review X11: `launch` and a started fork exit 1 when the start failed
/// after the session was made; an answer that cannot be read then does
/// not hide that it may have been made.
#[test]
fn x11_exit_1_with_an_unreadable_answer_may_have_created_the_session() {
    let r = remote();
    let launch = Action::Add(add(true));
    let made = "nugget: tmux: no server; nugget may have created the session before the start \
                failed: look at its list before you repeat it";
    let big = format!("{{\"session\": \"{}\"}}", "x".repeat(MAX_ANSWER_BYTES));
    for stdout in [
        "{\"session\": {\"title\": \"x\"",
        "{\"session\": {\"title\": \"x\"}, \"start_error\": \"tmux: no server\"}",
        "{\"start_error\": \"tmux: no server\"}",
        "Welcome\n{\"session\": {",
        big.as_str(),
    ] {
        let e = read_answer(
            &r,
            &launch,
            &out(1, stdout, "agent-swarm: tmux: no server\n"),
        )
        .unwrap_err()
        .message;
        assert_eq!(e, made, "{:.80}", stdout);
    }
    // nothing on stdout, or text that starts no answer (a greeting of the
    // shell there): a refusal
    for stdout in ["", "not an answer"] {
        assert_eq!(
            read_answer(
                &r,
                &launch,
                &out(1, stdout, "agent-swarm: no such directory\n")
            )
            .unwrap_err(),
            ActionFailed::not_done("nugget: no such directory"),
            "{stdout:?}"
        );
    }
    // a fork whose answer parses but names no session
    let started = Action::Fork(fork(true));
    assert_eq!(
        read_answer(
            &r,
            &started,
            &out(
                1,
                "{\"title\": \"x\", \"start_error\": \"boom\"}",
                "agent-swarm: boom\n"
            )
        )
        .unwrap_err()
        .message,
        "nugget: boom; nugget may have created the session before the start failed: look at its \
         list before you repeat it"
    );
    // one that does not parse: like `launch`, the fork may have been made
    assert_eq!(
        read_answer(
            &r,
            &started,
            &out(
                1,
                "{",
                "agent-swarm: forked a as b, but starting it failed: boom\n"
            )
        )
        .unwrap_err()
        .message,
        "nugget: forked a as b, but starting it failed: boom; nugget may have created the \
         session before the start failed: look at its list before you repeat it"
    );
}

/// A refused `launch` there prints nothing on stdout (its error goes to
/// stderr); a greeting of that machine's shell before it is no answer, so
/// nothing was created. Only the start of an answer that cannot be read
/// says the session may have been made, also after a greeting.
#[test]
fn a_refused_launch_after_a_greeting_created_nothing() {
    let r = remote();
    let launch = Action::Add(add(true));
    assert_eq!(
        read_answer(
            &r,
            &launch,
            &out(
                1,
                "Welcome to nugget\n",
                "agent-swarm: no such directory: /x\n"
            )
        )
        .unwrap_err(),
        ActionFailed::not_done("nugget: no such directory: /x")
    );
    let broken = "{\n  \"session\": {\"title\": \"x\"";
    for stdout in [broken.to_string(), format!("Welcome to nugget\n{broken}")] {
        let e = read_answer(
            &r,
            &launch,
            &out(1, &stdout, "agent-swarm: tmux: no server\n"),
        )
        .unwrap_err();
        assert_eq!(
            e,
            ActionFailed::maybe_done(
                "nugget: tmux: no server; nugget may have created the session before the start \
                 failed: look at its list before you repeat it"
            ),
            "{stdout:?}"
        );
    }
}

/// A started fork is read like `launch`: exit 1 with the start of an
/// answer that cannot be read may have made the fork; a greeting alone
/// before a refusal did not.
#[test]
fn a_started_fork_with_a_broken_answer_may_have_created_the_session() {
    let r = remote();
    let started = Action::Fork(fork(true));
    let e = read_answer(
        &r,
        &started,
        &out(
            1,
            "{\n  \"id\": \"x\"",
            "agent-swarm: forked a as b, but starting it failed: boom\n",
        ),
    )
    .unwrap_err();
    assert_eq!(
        e,
        ActionFailed::maybe_done(
            "nugget: forked a as b, but starting it failed: boom; nugget may have created the \
             session before the start failed: look at its list before you repeat it"
        )
    );
    assert_eq!(
        read_answer(
            &r,
            &started,
            &out(
                1,
                "Welcome to nugget\n",
                "agent-swarm: no session matches 'a'\n"
            )
        )
        .unwrap_err(),
        ActionFailed::not_done("nugget: no session matches 'a'")
    );
}

/// Review X11 and X10 for the recover run: it can fail after it restarted
/// sessions, with no report.
#[test]
fn x11_a_recover_run_that_failed_without_a_report_may_have_restarted() {
    let r = remote();
    let again = "look at its list before you recover again";
    assert_eq!(
        recover_run_result(&r, &out(1, "", "agent-swarm: store: locked\n"))
            .unwrap_err()
            .message,
        format!(
            "nugget: store: locked; nugget may have restarted sessions before it failed: {again}"
        )
    );
    assert_eq!(
        recover_run_result(&r, &out(1, "{", ""))
            .unwrap_err()
            .message,
        format!(
            "nugget: agent-swarm failed (exit 1) and said nothing; nugget may have restarted \
             sessions before it failed: {again}"
        )
    );
    let e = recover_run_result(&r, &out(1, "{\"items\": 3}", ""))
        .unwrap_err()
        .message;
    assert!(
        e.starts_with("unreadable answer from nugget to `recover`: ")
            && e.ends_with(&format!(
                "; nugget may have restarted sessions before it failed: {again}"
            )),
        "{e}"
    );
    for o in [out(255, "", ""), no_code(), out(101, "", "")] {
        let e = recover_run_result(&r, &o).unwrap_err().message;
        assert!(
            e.ends_with(
                "; nugget may still have carried out `recover`: look at its list before you \
                 repeat it"
            ),
            "{o:?}: {e}"
        );
    }
    for code in [2, 126, 127] {
        let e = recover_run_result(&r, &out(code, "", "error: no\n"))
            .unwrap_err()
            .message;
        assert!(!e.contains("may"), "exit {code}: {e}");
    }
    // with its report: as before
    let report = r#"{"dry_run": false, "items": [{"id": "a", "title": "t", "outcome": "failed", "detail": "", "previous_end": null}]}"#;
    let ok = recover_run_result(&r, &out(1, report, "")).unwrap();
    assert!(ok.warning);
    assert!(recover_run_result(&r, &out(0, "{", "")).unwrap().warning);
}

/// Review X13: dry-run outcomes this version does not know count as
/// waiting (the limit is only an upper bound).
#[test]
fn x13_unknown_dry_run_outcomes_count_as_waiting() {
    let r = remote();
    let item = |o: &str| {
        format!(
            r#"{{"id": "a", "title": "t", "outcome": "{o}", "detail": "", "previous_end": null}}"#
        )
    };
    let dry = |items: &[&str]| {
        let items: Vec<String> = items.iter().map(|o| item(o)).collect();
        let text = format!("{{\"dry_run\": true, \"items\": [{}]}}", items.join(","));
        read_recover(&r, &out(0, &text, "")).unwrap()
    };
    assert_eq!(waiting(&dry(&["would_restart_soon"])), 1);
    assert_eq!(
        waiting(&dry(&[
            "would_restart",
            "skipped",
            "not_attempted",
            "new_word"
        ])),
        2
    );
    assert_eq!(waiting(&dry(&[])), 0);
}

// ----- whether a failure may have been carried out ---------------------------------

/// A client that reaches nothing: no ssh program, no connection (the
/// check before a call finds no socket and starts nothing).
fn nowhere() -> Ssh {
    let cfg = crate::core::config::SshConfig {
        binary: "/nonexistent/ssh".into(),
        ..crate::core::config::SshConfig::default()
    };
    Ssh::new(&cfg, std::path::Path::new("/nonexistent"))
}

/// The failures that say "may" are exactly the ones marked so: a call
/// that does not prove the command never ran, a status that is not a
/// refusal, a session that may have been created, a recover that may
/// have restarted sessions.
#[test]
fn a_failure_that_says_may_is_marked_maybe_done() {
    let r = remote();
    // sent, then failed in a way that does not prove it never ran
    let cut = SshError::Timeout {
        host: "nugget".into(),
        op: "run",
        ms: 1_000,
    };
    assert!(sent_error("nugget", "rm", &cut).maybe_done);
    assert!(!sent_error("nugget", "rm", &SshError::NotFound("ssh".into())).maybe_done);
    // an exit status that is not a refusal
    for code in [Some(255), Some(101), Some(141), Some(137), Some(3), None] {
        let o = Output {
            code,
            ..out(0, "", "agent-swarm: x\n")
        };
        let e = read_answer(&r, &Action::Restart(ID.into()), &o).unwrap_err();
        assert!(e.maybe_done, "{code:?}: {e}");
        let e = recover_run_result(&r, &o).unwrap_err();
        assert!(e.maybe_done, "{code:?}: {e}");
    }
    // a session that may have been created (`launch`, a started fork)
    for (a, stdout) in [
        (Action::Add(add(true)), "{\"session\": {"),
        (Action::Fork(fork(true)), "{\"title\": \"x\"}"),
        (Action::Fork(fork(true)), "Welcome\n{\"id\": "),
    ] {
        let e = read_answer(&r, &a, &out(1, stdout, "agent-swarm: boom\n")).unwrap_err();
        assert!(e.message.contains("may have created the session"), "{e}");
        assert!(e.maybe_done, "{a:?}");
    }
    // a recover run that may have restarted sessions
    let e = recover_run_result(&r, &out(1, "", "agent-swarm: store: locked\n")).unwrap_err();
    assert!(e.message.contains("may have restarted sessions"), "{e}");
    assert!(e.maybe_done);
}

/// Refusals there, a plan refused here, no connection before the call and
/// a dry run that failed: nothing was done.
#[test]
fn a_failure_before_anything_was_done_is_marked_not_done() {
    let r = remote();
    for code in [1, 2, 126, 127] {
        let o = out(code, "", "agent-swarm: no\n");
        for a in [
            Action::Restart(ID.into()),
            Action::Add(add(true)),
            Action::Fork(fork(true)),
            Action::Delete(ID.into()),
        ] {
            let e = read_answer(&r, &a, &o).unwrap_err();
            assert!(!e.maybe_done, "exit {code} {a:?}: {e}");
        }
        if code != 1 {
            assert!(
                !recover_run_result(&r, &o).unwrap_err().maybe_done,
                "{code}"
            );
        }
        assert!(!read_recover(&r, &o).unwrap_err().maybe_done, "{code}");
    }
    // an answer of a command that failed, unreadable: not a refusal only
    // after exit 1 of what may have created a session
    let e = read_answer(&r, &Action::Start(ID.into()), &out(1, "{", "")).unwrap_err();
    assert!(!e.maybe_done, "{e}");
    let ssh = nowhere();
    let mut said = Vec::new();
    // refused by the plan: nothing sent
    let e = perform(
        &ssh,
        &r,
        &GroupSelection::All,
        Action::Move {
            id: ID.into(),
            group: Some("  ".into()),
        },
        &mut |m| said.push(m),
    )
    .unwrap_err();
    assert_eq!(
        e,
        ActionFailed::not_done("nugget: group name must not be empty")
    );
    // not connected: nothing sent (the check finds no connection)
    for a in [Action::Stop(ID.into()), Action::Recover { group: None }] {
        let e = perform(&ssh, &r, &GroupSelection::All, a, &mut |m| said.push(m)).unwrap_err();
        assert_eq!(e.message, "nugget is not connected");
        assert!(!e.maybe_done, "{e}");
    }
    assert!(said.is_empty(), "{said:?}");
}

/// The send step alone: when the connection's socket is gone by the time
/// the call is made (after `connected` found it open), ssh is never
/// started, so nothing was sent: not "may have been carried out".
#[test]
fn a_call_whose_socket_is_gone_was_never_sent() {
    let ssh = nowhere();
    let r = remote();
    let call = Call {
        args: s(&["--json", "rm", "--force", "--", ID]),
        timeout: Duration::from_secs(1),
        progress: None,
    };
    let e = send(&ssh, &r, "rm", &call).unwrap_err();
    // in the TUI's words, not the command line's (its hint to connect at
    // a terminal has no place on the status line)
    assert_eq!(e, ActionFailed::not_done("nugget is not connected"));
    let e = send(&ssh, &r, "recover", &call).unwrap_err();
    assert!(!e.maybe_done, "{e}");
}

/// One "may" sentence, never two, for every status and for `launch` and a
/// started fork alike: an exit 1 that may have created the session says
/// that, a status that is not a refusal says "may still have carried
/// out", and neither gets the other after it. (This checks the end
/// result; the guard in `read_answer` against a second sentence cannot be
/// reached today, see there.)
#[test]
fn a_failure_says_that_it_may_have_been_done_once() {
    let r = remote();
    for a in [Action::Add(add(true)), Action::Fork(fork(true))] {
        for stdout in ["{\"session\": {", "Welcome\n{\"id\": "] {
            for code in [Some(1), Some(255), Some(101), None] {
                let o = Output {
                    code,
                    ..out(0, stdout, "agent-swarm: tmux: no server\n")
                };
                let e = read_answer(&r, &a, &o).unwrap_err();
                assert_eq!(e.message.matches(" may ").count(), 1, "{code:?} {a:?}: {e}");
                assert!(e.maybe_done, "{code:?} {a:?}: {e}");
                assert_eq!(
                    e.message.contains("may have created the session"),
                    code == Some(1),
                    "{code:?} {a:?}: {e}"
                );
            }
        }
    }
}

// ----- answers at their edges ---------------------------------------------------

/// What a test expects of [`read_answer`]: the message of an `Ok` and
/// whether it is a warning, or the start of an error's text and whether
/// it says the command may have been carried out.
#[derive(Debug)]
enum Want {
    Ok(&'static str, bool),
    Err(&'static str, bool),
}

fn check(action: &Action, o: &Output, want: &Want, case: &str) {
    let got = read_answer(&remote(), action, o);
    match (want, &got) {
        (Want::Ok(m, warning), Ok(ok)) => {
            let text = ok.message.as_deref().unwrap_or("");
            assert!(text.starts_with(m), "{case}: {got:?}");
            assert_eq!(ok.warning, *warning, "{case}: {got:?}");
        }
        (Want::Err(m, maybe), Err(e)) => {
            assert!(e.message.starts_with(m), "{case}: {got:?}");
            assert_eq!(e.maybe_done, *maybe, "{case}: {got:?}");
            // "may" is said once at most
            assert!(e.message.matches(" may ").count() <= 1, "{case}: {got:?}");
        }
        _ => panic!("{case}: want {want:?}, got {got:?}"),
    }
}

fn with_code(code: Option<i32>, stdout: &str, stderr: &str) -> Output {
    Output {
        stdout: stdout.into(),
        stderr: stderr.into(),
        code,
    }
}

/// A command that does not answer on failure (stop), read at every exit
/// status, with and without output, and every kind of output: empty, cut
/// off, after a greeting, two answers, over the size limit.
#[test]
fn a_stops_answer_is_read_at_every_edge() {
    let stop = Action::Stop(ID.into());
    let answer = r#"{"id":"s1","title":"one"}"#;
    let big = format!("{}\n{answer}", " ".repeat(MAX_ANSWER_BYTES));
    let outputs: [(&str, String); 6] = [
        ("empty", String::new()),
        ("answer", format!("{answer}\n")),
        ("cut off", r#"{"id":"s1","ti"#.to_string()),
        ("greeting", format!("Welcome!\n[motd]\n{answer}\n")),
        (
            "two answers",
            format!("{answer}\n{}\n", r#"{"id":"s2","title":"two"}"#),
        ),
        ("too large", big),
    ];
    for (what, stdout) in &outputs {
        let want = match *what {
            "answer" | "greeting" => Want::Ok("stopped one", false),
            // (the last value on stdout is the answer)
            "two answers" => Want::Ok("stopped two", false),
            _ => Want::Ok(
                "nugget carried out `session stop`, but its answer could not be read",
                true,
            ),
        };
        check(
            &stop,
            &with_code(Some(0), stdout, ""),
            &want,
            &format!("exit 0, {what}"),
        );
        // a failure there: its own line, never the answer printed before it
        for (stderr, said) in [
            ("agent-swarm: no session 's1'\n", "nugget: no session 's1'"),
            ("", "nugget: agent-swarm failed (exit 1) and said nothing"),
        ] {
            let case = format!("exit 1, {what}, stderr {stderr:?}");
            check(
                &stop,
                &with_code(Some(1), stdout, stderr),
                &Want::Err(said, false),
                &case,
            );
        }
        let case = format!("exit 127, {what}");
        check(
            &stop,
            &with_code(Some(127), stdout, "sh: agent-swarm: not found"),
            &Want::Err("no agent-swarm at '~/bin/agent-swarm' on nugget", false),
            &case,
        );
        // cut off there, or ended by a signal: may have run
        for (code, said) in [
            (
                Some(255),
                "nugget: agent-swarm failed (exit 255) and said nothing; nugget may still",
            ),
            (
                None,
                "nugget: agent-swarm failed (no exit status) and said nothing; nugget may still",
            ),
            (
                Some(137),
                "nugget: agent-swarm failed (exit 137) and said nothing; nugget may still",
            ),
        ] {
            let case = format!("{code:?}, {what}");
            check(
                &stop,
                &with_code(code, stdout, ""),
                &Want::Err(said, true),
                &case,
            );
        }
        check(
            &stop,
            &with_code(Some(255), stdout, "agent-swarm: panicked\n"),
            &Want::Err(
                "nugget: panicked; nugget may still have carried out `session stop`",
                true,
            ),
            &format!("exit 255 with a line, {what}"),
        );
    }
}

/// `launch` answers also when its start failed (exit 1): read at the same
/// edges, it says what was made, or that a session may have been made.
#[test]
fn a_launchs_answer_is_read_at_every_edge() {
    let launch = Action::Add(add(true));
    let made = r#"{"session":{"id":"s1","title":"one"}}"#;
    let failed = r#"{"session":{"id":"s1","title":"one"},"start_error":"tmux said no"}"#;
    let cases: [(Option<i32>, String, &str, Want); 11] = [
        (
            Some(0),
            format!("{made}\n"),
            "",
            Want::Ok("created and started one", false),
        ),
        (
            Some(0),
            format!("hi\n{made}\n"),
            "",
            Want::Ok("created and started one", false),
        ),
        (
            Some(0),
            String::new(),
            "",
            Want::Ok("nugget carried out `launch`", true),
        ),
        (
            Some(0),
            "{\"sess".into(),
            "",
            Want::Ok("nugget carried out `launch`", true),
        ),
        (
            Some(1),
            format!("{failed}\n"),
            "agent-swarm: tmux said no",
            Want::Ok("created one, but starting it failed: tmux said no", true),
        ),
        // the start failed after an answer that cannot be read
        (
            Some(1),
            "{\"sess".into(),
            "agent-swarm: boom",
            Want::Err("nugget: boom; nugget may have created", true),
        ),
        // an answer that names no session: one may have been made
        (
            Some(1),
            "{}\n".into(),
            "agent-swarm: boom",
            Want::Err("nugget: boom; nugget may have created", true),
        ),
        // refused before anything was made: nothing on stdout, or a greeting
        (
            Some(1),
            String::new(),
            "agent-swarm: no such tool",
            Want::Err("nugget: no such tool", false),
        ),
        (
            Some(1),
            "Welcome!\n".into(),
            "agent-swarm: no such tool",
            Want::Err("nugget: no such tool", false),
        ),
        (
            Some(2),
            String::new(),
            "error: unexpected argument",
            Want::Err("nugget: unexpected argument", false),
        ),
        (
            None,
            format!("{made}\n"),
            "",
            Want::Err("nugget: agent-swarm failed (no exit status)", true),
        ),
    ];
    for (code, stdout, stderr, want) in &cases {
        let case = format!("{code:?} {stdout:?} {stderr:?}");
        check(&launch, &with_code(*code, stdout, stderr), want, &case);
    }
}

/// The empty group in each action that names one: refused here where the
/// command there would read it as "ungrouped" or "every group", sent as
/// the one empty word where the other side refuses it itself.
#[test]
fn an_empty_group_is_refused_or_sent_as_one_empty_word() {
    let refused = |a: &Action| match plan(a, &GroupSelection::All, "nugget", BASE) {
        Plan::Refused(e) => e,
        p => panic!("{a:?}: {p:?}"),
    };
    for g in ["", " ", "\t"] {
        let e = refused(&Action::Move {
            id: ID.into(),
            group: Some(g.into()),
        });
        assert_eq!(e, "nugget: group name must not be empty");
        let e = refused(&Action::Fork(ForkRequest {
            group: Some(Some(g.into())),
            ..fork(false)
        }));
        assert_eq!(e, "nugget: group name must not be empty");
        let e = refused(&Action::RenameGroup {
            from: Some(g.into()),
            to: "b".into(),
        });
        assert_eq!(e, "nugget: no group named ''");
    }
    // (the other side answers "no group named ''" itself)
    let a = args(&Action::DeleteGroup(String::new()));
    assert_eq!(a, s(&["--json", "group", "rm", "--", ""]));
    assert!(matches!(
        parsed(&a).command,
        Some(Cmd::Group(GroupCmd::Rm { ref name })) if name.is_empty()
    ));
    let a = args(&Action::RenameGroup {
        from: Some("a".into()),
        to: String::new(),
    });
    assert_eq!(a, s(&["--json", "group", "rename", "--", "a", ""]));
    // a fork into "no group" is `--group=` (empty), parsed as that
    let a = args(&Action::Fork(ForkRequest {
        group: Some(None),
        ..fork(false)
    }));
    assert!(a.contains(&"--group=".to_string()), "{a:?}");
}
