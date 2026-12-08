#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::Duration;

use super::*;
use crate::core::api::GroupCount;

fn list(v: &[&str]) -> HostGroups {
    HostGroups::List(v.iter().map(|s| s.to_string()).collect())
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn changing_the_selection() {
    let ch = |cur: Option<HostGroups>, set: Option<HostGroups>, add: &[&str], rm: &[&str]| {
        change_selection(cur.as_ref(), set, &strings(add), &strings(rm))
    };
    // --group replaces; --add / --remove change what is there
    assert_eq!(
        ch(Some(list(&["a"])), Some(list(&["b", " c ", "b"])), &[], &[]),
        Ok(list(&["b", "c"]))
    );
    assert_eq!(
        ch(Some(list(&["a"])), None, &["b", "a", ""], &[]),
        Ok(list(&["a", "b", ""]))
    );
    assert_eq!(
        ch(Some(list(&["a", "b"])), None, &[], &[" a", "zz"]),
        Ok(list(&["b"]))
    );
    assert_eq!(
        ch(Some(list(&["a"])), Some(list(&["x"])), &["y"], &["x"]),
        Ok(list(&["y"]))
    );
    // removing the last one leaves an empty choice (nothing shown)
    assert_eq!(ch(Some(list(&["a"])), None, &[], &["a"]), Ok(list(&[])));
    // not chosen yet
    assert_eq!(ch(None, None, &["a"], &[]), Ok(list(&["a"])));
    assert_eq!(ch(None, None, &["a"], &["a"]), Ok(list(&[])));
    assert!(
        ch(None, None, &[], &["a"])
            .unwrap_err()
            .contains("no groups are chosen")
    );
    assert_eq!(
        ch(None, Some(HostGroups::All), &[], &[]),
        Ok(HostGroups::All)
    );
    // "all"
    assert_eq!(
        ch(Some(HostGroups::All), None, &["a"], &[]),
        Ok(HostGroups::All)
    );
    assert!(
        ch(Some(HostGroups::All), None, &[], &["a"])
            .unwrap_err()
            .contains("--group")
    );
    assert_eq!(
        ch(Some(HostGroups::All), Some(list(&["a"])), &[], &[]),
        Ok(list(&["a"]))
    );
}

fn snap(groups: &[(&str, usize, usize)]) -> Snapshot {
    Snapshot {
        all_groups: groups
            .iter()
            .map(|(n, s, a)| GroupCount {
                name: n.to_string(),
                sessions: *s,
                archived: *a,
            })
            .collect(),
        ..Snapshot::default()
    }
}

#[test]
fn group_rows_mark_the_shown_and_name_the_missing() {
    let s = snap(&[("herald", 2, 0), ("other", 1, 3), ("", 1, 0)]);
    let shown = |rows: &[GroupRow]| -> Vec<String> {
        rows.iter()
            .filter(|r| r.shown)
            .map(|r| r.name.clone())
            .collect()
    };
    let (rows, missing) = group_rows(&s, None);
    assert_eq!(rows.len(), 3);
    assert!(shown(&rows).is_empty() && missing.is_empty());
    let (rows, missing) = group_rows(&s, Some(&HostGroups::All));
    assert_eq!(shown(&rows), ["herald", "other", ""]);
    assert!(missing.is_empty());
    let (rows, missing) = group_rows(&s, Some(&list(&["", "gone", "herald"])));
    assert_eq!(shown(&rows), ["herald", ""]);
    assert_eq!(missing, ["gone"]);
    assert_eq!(
        rows[1],
        GroupRow {
            name: "other".into(),
            sessions: 1,
            archived: 3,
            shown: false
        }
    );
    // a machine without groups
    let (rows, missing) = group_rows(&snap(&[]), Some(&list(&["a"])));
    assert!(rows.is_empty());
    assert_eq!(missing, ["a"]);
}

/// R10: a hand-written `groups = [" herald "]` is the group `herald`, as
/// the answering machine reads it: shown, and not missing.
#[test]
fn hand_written_group_names_are_trimmed() {
    let s = snap(&[("herald", 2, 0), ("other", 1, 0)]);
    let (rows, missing) = group_rows(&s, Some(&list(&[" herald ", "herald", " gone"])));
    let shown: Vec<&str> = rows
        .iter()
        .filter(|r| r.shown)
        .map(|r| r.name.as_str())
        .collect();
    assert_eq!(shown, ["herald"]);
    assert_eq!(missing, ["gone"]);
}

#[test]
fn labels() {
    assert_eq!(selection_label(None), "not chosen yet");
    assert_eq!(selection_label(Some(&HostGroups::All)), "all");
    assert_eq!(selection_label(Some(&list(&[]))), "none");
    assert_eq!(
        selection_label(Some(&list(&["herald", ""]))),
        "herald, (ungrouped)"
    );
    // a remote's text never moves the cursor here
    assert!(!group_label("a\u{1b}[2Jb").contains('\u{1b}'));
    assert_eq!(
        group_line(&GroupRow {
            name: "h".into(),
            sessions: 1,
            archived: 2,
            shown: true
        }),
        "* h  1 session (+2 archived)"
    );
    assert_eq!(
        group_line(&GroupRow {
            name: String::new(),
            sessions: 0,
            archived: 0,
            shown: false
        }),
        "  (ungrouped)  0 sessions"
    );
}

#[test]
fn the_hold_period_keeps_a_connection_from_idling_out() {
    assert_eq!(hold_period(60), Duration::from_secs(5));
    assert_eq!(hold_period(15), Duration::from_secs(5));
    assert_eq!(hold_period(3), Duration::from_secs(1));
    assert_eq!(hold_period(2), Duration::from_millis(666));
    assert_eq!(hold_period(0), Duration::from_millis(200));
    assert_eq!(hold_period(u64::MAX), Duration::from_secs(5));
    for s in 1..=3600 {
        let p = hold_period(s);
        assert!(
            p * 3 <= Duration::from_secs(s).max(Duration::from_millis(600)),
            "{s}: {p:?}"
        );
    }
}

#[test]
fn the_missing_binary_hint_names_what_was_found() {
    let h = missing_hint("nugget", "");
    assert!(
        h.contains("no agent-swarm on its PATH or in ~/.local/bin"),
        "{h}"
    );
    assert!(h.contains("[hosts.nugget]"), "{h}");
    let h = missing_hint(
        "nugget",
        "@agent-swarm-found@ ~/.local/bin/agent-swarm\n@agent-swarm-found@ ~/.local/bin/agent-swarm\n\
         @agent-swarm-found@ /usr/local/bin/agent-swarm\n",
    );
    assert_eq!(
        h,
        "agent-swarm is at ~/.local/bin/agent-swarm, /usr/local/bin/agent-swarm there: set \
         `bin = \"~/.local/bin/agent-swarm\"` in [hosts.nugget]"
    );
    // the remote's text is cleaned
    assert!(
        !missing_hint("n", "@agent-swarm-found@ /x\u{1b}]0;t\u{7}/agent-swarm").contains('\u{1b}')
    );
    // what a login shell prints is not a find, before or among the finds
    let h = missing_hint("nugget", "Welcome to nugget!\n\nLast login: today\n");
    assert!(
        h.starts_with("no agent-swarm on its PATH or in ~/.local/bin"),
        "{h}"
    );
    let h = missing_hint(
        "nugget",
        "Welcome!\n@agent-swarm-found@ /opt/bin/agent-swarm\nbye agent-swarm\n",
    );
    assert_eq!(
        h,
        "agent-swarm is at /opt/bin/agent-swarm there: set `bin = \"/opt/bin/agent-swarm\"` in \
         [hosts.nugget]"
    );
}

#[test]
fn the_find_script_reads_the_same_in_fish_and_runs_in_sh() {
    assert!(!FIND_SCRIPT.contains('\'') && !FIND_SCRIPT.contains('\\'));
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join(".cargo/bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(bin.join("agent-swarm"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(
        bin.join("agent-swarm"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let o = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "sh -c {}",
            crate::core::ssh::remote_quote(FIND_SCRIPT)
        ))
        .env("HOME", home.path())
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.lines()
            .any(|l| l == "@agent-swarm-found@ ~/.cargo/bin/agent-swarm"),
        "{out}"
    );
    assert!(!out.contains(".local/bin"), "{out}");

    // a path the shell finds is printed as it is: an `echo` there could
    // read a backslash in it as an escape (`\c` ends dash's echo)
    let odd = home.path().join("odd\\cdir");
    std::fs::create_dir_all(&odd).unwrap();
    std::fs::write(odd.join("agent-swarm"), "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(
        odd.join("agent-swarm"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let o = std::process::Command::new("/bin/sh")
        .arg("-c")
        .arg(format!(
            "sh -c {}",
            crate::core::ssh::remote_quote(FIND_SCRIPT)
        ))
        .env("HOME", home.path())
        .env("PATH", format!("{}:/usr/bin:/bin", odd.display()))
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&o.stdout);
    let want = format!("@agent-swarm-found@ {}/agent-swarm", odd.display());
    assert!(out.lines().any(|l| l == want), "{out}");
}

#[test]
fn clock_offsets_never_overflow() {
    assert_eq!(clock_offset_ms(1_500, 1_000, 2_000), 0);
    assert_eq!(clock_offset_ms(4_000, 1_000, 2_000), 2_500);
    assert_eq!(clock_offset_ms(0, 1_000, 2_000), -1_500);
    // whatever the other machine says
    assert_eq!(clock_offset_ms(i64::MIN, 1_000, 2_000), i64::MIN);
    assert_eq!(clock_offset_ms(i64::MAX, -1_000, -1_000), i64::MAX);
    assert_eq!(clock_offset_ms(i64::MIN, i64::MAX, i64::MAX), i64::MIN);
    assert_eq!(clock_offset_ms(0, i64::MIN, i64::MAX), 1);
}

#[test]
fn the_check_text() {
    let host = Remote {
        name: "nugget".into(),
        dest: "me@nugget".into(),
        bin: "agent-swarm".into(),
    };
    let mut r = CheckReport::new(&host, None);
    r.problem(&SshError::NotConnected("nugget".into()));
    let t = check_text(&r);
    assert!(t.starts_with("nugget (ssh me@nugget): FAILED\n"), "{t}");
    assert!(t.contains("problem: not connected to nugget"), "{t}");
    let mut r = CheckReport::new(&host, Some(&HostGroups::All));
    r.ok = true;
    r.reachable = true;
    r.rtt_ms = Some(14.2);
    r.version = Some("0.1.0".into());
    r.proto = Some(1);
    r.hostname = Some("nugget".into());
    r.groups = vec![GroupRow {
        name: "herald".into(),
        sessions: 2,
        archived: 0,
        shown: true,
    }];
    r.notes.push("its clock is 5 s ahead of this one".into());
    assert_eq!(
        check_text(&r),
        "nugget (ssh me@nugget): ok\n  round trip    14 ms\n  agent-swarm   0.1.0 (snapshot \
         format 1) on nugget\n  groups        1 of 1 shown here\n    * herald  2 sessions\n  \
         note: its clock is 5 s ahead of this one\n"
    );
    assert_eq!(r.selection, serde_json::json!("all"));
}

#[test]
fn unknown_host_names_the_configured_ones() {
    let mut cfg = Config::default();
    assert!(unknown_host(&cfg, "x").contains("no machines are configured"));
    cfg.hosts.insert("b".into(), HostConfig::default());
    cfg.hosts.insert("a".into(), HostConfig::default());
    assert_eq!(
        unknown_host(&cfg, "x"),
        "no host named 'x' (configured: a, b)"
    );
    assert!(remotes(&cfg, &strings(&["x"]), false).is_err());
    let all: Vec<String> = remotes(&cfg, &[], true)
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(all, ["a", "b"]);
    // duplicates once, in the order given
    let some: Vec<String> = remotes(&cfg, &strings(&["b", "a", "b"]), false)
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(some, ["b", "a"]);
    assert!(remotes(&Config::default(), &[], true).is_err());
}

/// "(ungrouped)" is never missing: a machine whose sessions all have a
/// group right now still has the sessions without one, there are just
/// none of them. A group that is really gone is still named.
#[test]
fn the_ungrouped_sessions_are_never_missing_even_when_there_are_none() {
    let s = snap(&[("herald", 2, 0)]);
    let (rows, missing) = group_rows(&s, Some(&list(&["", "herald"])));
    assert!(missing.is_empty(), "{missing:?}");
    assert_eq!(rows.len(), 1);
    assert!(rows[0].shown);
    // also with spaces around it (read as "") and on a machine without groups
    let (_, missing) = group_rows(&snap(&[]), Some(&list(&["  ", "gone", ""])));
    assert_eq!(missing, ["gone"]);
    let (_, missing) = group_rows(&s, Some(&list(&["", "gone", "herald"])));
    assert_eq!(missing, ["gone"]);
}
