//! Group selection, the filter by chosen groups, the answer parser and the
//! JSON round trip.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use proptest::prelude::*;

use super::*;
use crate::core::Cause;
use crate::core::db::tests::sample;
use crate::core::model::{Status, StatusSource, Tool};
use crate::core::tmux::PaneInfo;

fn sess(id: &str, group: Option<&str>, archived: bool) -> Session {
    let mut s = sample(id, id);
    s.group = group.map(str::to_string);
    s.archived_at = archived.then_some(5);
    s
}

fn group(name: &str, order: i64) -> Group {
    Group {
        name: name.into(),
        sort_order: order,
        collapsed: false,
        created_at: 1,
        session_count: 0,
    }
}

fn pane(name: &str) -> PaneInfo {
    PaneInfo {
        session_name: name.into(),
        pane_id: "%1".into(),
        pid: Some(42),
        ..PaneInfo::default()
    }
}

fn death(id: &str) -> DeathRecord {
    DeathRecord {
        id: 1,
        session_id: id.into(),
        launch_gen: 1,
        cause: Cause::ServerGone,
        exit_status: None,
        exit_signal: None,
        started_at: None,
        died_at: Some(3),
        detected_at: 4,
        uptime_ms: None,
        fast: false,
        summary: "server exit".into(),
        tail: None,
        unit: None,
        server_unit: None,
    }
}

fn host() -> Remote {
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

// ----- selection ---------------------------------------------------------------------

#[test]
fn selections_from_flags_and_config() {
    let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    assert_eq!(
        GroupSelection::from_flags(&[], false),
        GroupSelection::Nothing
    );
    assert_eq!(GroupSelection::from_flags(&[], true), GroupSelection::All);
    assert_eq!(
        GroupSelection::from_flags(&v(&["a"]), true),
        GroupSelection::All
    );
    assert_eq!(
        GroupSelection::from_flags(&v(&[" a ", ""]), false),
        GroupSelection::Groups(v(&["a", ""]))
    );
    assert_eq!(GroupSelection::from_config(None), GroupSelection::Nothing);
    assert_eq!(
        GroupSelection::from_config(Some(&HostGroups::All)),
        GroupSelection::All
    );
    assert_eq!(
        GroupSelection::from_config(Some(&HostGroups::List(v(&["x"])))),
        GroupSelection::Groups(v(&["x"]))
    );
    // an empty list is a choice too: nothing
    let none = GroupSelection::from_config(Some(&HostGroups::List(vec![])));
    assert!(!none.contains(None) && !none.contains(Some("x")));

    let g = GroupSelection::Groups(v(&["a", ""]));
    assert!(g.contains(None) && g.contains(Some("a")) && !g.contains(Some("b")));
    assert!(!GroupSelection::Nothing.contains(None));
    assert!(GroupSelection::All.contains(None) && GroupSelection::All.contains(Some("z")));

    assert!(GroupSelection::Nothing.to_args().is_empty());
    assert_eq!(GroupSelection::All.to_args(), v(&["--all-groups"]));
    assert_eq!(g.to_args(), v(&["--group", "a", "--group", ""]));
}

/// What shows no session at all: nothing chosen yet and an empty list
/// (every group unticked); a list with a name, `""` too, and every group do.
#[test]
fn a_selection_shows_nothing_only_without_a_name() {
    assert!(GroupSelection::Nothing.shows_nothing());
    assert!(GroupSelection::Groups(vec![]).shows_nothing());
    assert!(GroupSelection::from_config(Some(&HostGroups::List(vec![]))).shows_nothing());
    assert!(!GroupSelection::All.shows_nothing());
    assert!(!GroupSelection::Groups(vec!["".into()]).shows_nothing());
    assert!(!GroupSelection::Groups(vec!["a".into()]).shows_nothing());
    // the two that show nothing ask the other machine for the same thing
    assert_eq!(
        GroupSelection::Groups(vec![]).to_args(),
        GroupSelection::Nothing.to_args()
    );
}

/// R10: names written by hand are used the way the answering machine
/// reads them (trimmed, each once).
#[test]
fn hand_written_group_names_are_trimmed() {
    assert!(
        GroupSelection::from_config(Some(&HostGroups::List(vec![" herald ".into()])))
            .contains(Some("herald"))
    );
    let sel = GroupSelection::from_config(Some(&HostGroups::List(vec![
        " herald ".into(),
        "herald".into(),
        " ".into(),
    ])));
    assert!(sel.contains(Some("herald")));
    assert!(sel.contains(None), "\" \" is the ungrouped sessions");
    assert_eq!(
        sel.to_args(),
        ["--group", "herald", "--group", ""].map(String::from)
    );
}

#[test]
fn all_groups_counts_every_group_in_order() {
    let groups = vec![group("b", 0), group("a", 1), group("empty", 2)];
    let sessions = vec![
        sess("1", Some("a"), false),
        sess("2", Some("a"), true),
        sess("3", Some("b"), false),
        sess("4", None, false),
        sess("5", Some("orphan"), false),
    ];
    let all = all_groups(&groups, &sessions);
    let flat: Vec<(&str, usize, usize)> = all
        .iter()
        .map(|g| (g.name.as_str(), g.sessions, g.archived))
        .collect();
    assert_eq!(
        flat,
        [
            ("b", 1, 0),
            ("a", 1, 1),
            ("empty", 0, 0),
            ("orphan", 1, 0),
            ("", 1, 0)
        ]
    );
    // no ungrouped sessions: no "" entry; nothing at all: empty
    assert!(
        all_groups(&groups, &sessions[..3])
            .iter()
            .all(|g| !g.name.is_empty())
    );
    assert!(all_groups(&[], &[]).is_empty());
}

fn parts() -> PassParts {
    let sessions = vec![
        sess("1", Some("herald"), false),
        sess("2", Some("herald"), true),
        sess("3", Some("other"), false),
        sess("4", None, false),
    ];
    let mut panes = TmuxSnapshot {
        server_running: true,
        taken_at_ms: 9,
        ..TmuxSnapshot::default()
    };
    for s in &sessions {
        panes
            .sessions
            .insert(s.tmux_session.clone(), pane(&s.tmux_session));
    }
    panes.sessions.insert("stray".into(), pane("stray"));
    PassParts {
        sessions,
        groups: vec![group("herald", 0), group("other", 1)],
        panes: Some(panes),
        deaths: ["1", "3", "4"]
            .iter()
            .map(|id| (id.to_string(), death(id)))
            .collect(),
    }
}

#[test]
fn select_keeps_only_the_chosen_groups() {
    let ids = |p: &PassParts| p.sessions.iter().map(|s| s.id.clone()).collect::<Vec<_>>();
    let sel = GroupSelection::Groups(vec!["herald".into(), String::new()]);
    let p = select(parts(), &sel);
    assert_eq!(ids(&p), ["1", "2", "4"], "archived ones too");
    assert_eq!(
        p.groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        ["herald"]
    );
    let mut panes: Vec<&str> = p
        .panes
        .as_ref()
        .unwrap()
        .sessions
        .keys()
        .map(String::as_str)
        .collect();
    panes.sort_unstable();
    assert_eq!(panes, ["as-1", "as-2", "as-4"]);
    assert_eq!(p.panes.as_ref().unwrap().taken_at_ms, 9);
    let mut deaths: Vec<&str> = p.deaths.keys().map(String::as_str).collect();
    deaths.sort_unstable();
    assert_eq!(deaths, ["1", "4"]);

    let none = select(parts(), &GroupSelection::Nothing);
    assert!(none.sessions.is_empty() && none.groups.is_empty() && none.deaths.is_empty());
    assert!(none.panes.unwrap().sessions.is_empty());

    let all = select(parts(), &GroupSelection::All);
    assert_eq!(ids(&all), ["1", "2", "3", "4"]);
    assert_eq!(
        all.panes.unwrap().sessions.len(),
        4,
        "a stray pane is not ours"
    );

    // a chosen group that does not exist, and a failed tmux
    let mut p = parts();
    p.panes = None;
    let gone = select(p, &GroupSelection::Groups(vec!["gone".into()]));
    assert!(gone.sessions.is_empty() && gone.groups.is_empty() && gone.panes.is_none());
}

// ----- the answer --------------------------------------------------------------------

#[test]
fn the_last_marker_line_wins_and_noise_is_ignored() {
    let mut s = Snapshot::default();
    s.host.hostname = "nugget".into();
    s.sessions.push(sess("1", Some("a\nb"), false));
    let line = s.to_line();
    assert!(line.starts_with(MARKER) && !line.contains('\n'), "one line");
    let noisy = format!(
        "Welcome!\n{MARKER}{{\"proto\":1,\"version\":\"old\"}}\nmotd\n{line}\r\ntrailing noise\n"
    );
    let got = parse_answer(&host(), &out(0, &noisy, "")).unwrap();
    assert_eq!(got, s);
    // the marker is taken even when the command failed (the error is in it)
    let failed = Snapshot::failed("config error".into());
    let got = parse_answer(&host(), &out(1, &failed.to_line(), "")).unwrap();
    assert_eq!(got.error.as_deref(), Some("config error"));
}

#[test]
fn answers_without_a_marker_say_what_went_wrong() {
    let h = host();
    let e = parse_answer(&h, &out(127, "", "bash: agent-swarm: command not found")).unwrap_err();
    assert!(
        matches!(&e, SshError::RemoteMissing { bin, .. } if bin == "~/bin/agent-swarm"),
        "{e:?}"
    );
    let clap = "error: unrecognized subcommand 'api'\n\nUsage: agent-swarm [OPTIONS] [COMMAND]";
    assert!(matches!(
        parse_answer(&h, &out(2, "", clap)),
        Err(SshError::RemoteTooOld { .. })
    ));
    assert!(matches!(
        parse_answer(&h, &out(255, "", "Connection closed by UNKNOWN port 65535")),
        Err(SshError::NotConnected(_))
    ));
    assert!(matches!(
        parse_answer(&h, &out(255, "", "x: Permission denied (publickey).")),
        Err(SshError::AuthFailed { .. })
    ));
    assert!(matches!(
        parse_answer(&h, &out(3, "", "boom")),
        Err(SshError::Failed { code: Some(3), stderr, .. }) if stderr == "boom"
    ));
    // exit 0 and no marker: the first 200 characters of what came
    let long = "é".repeat(300);
    match parse_answer(&h, &out(0, &format!("  {long}\n"), "")) {
        Err(SshError::Protocol { detail, .. }) => {
            assert!(detail.contains(&"é".repeat(200)), "{detail}");
            assert!(!detail.contains(&"é".repeat(201)), "{detail}");
            assert!(detail.ends_with('…'), "{detail}");
        }
        other => panic!("{other:?}"),
    }
    match parse_answer(&h, &out(0, "", "")) {
        Err(SshError::Protocol { detail, .. }) => assert_eq!(detail, "no output"),
        other => panic!("{other:?}"),
    }
    // a marker that is not at the start of its line does not count
    assert!(matches!(
        parse_answer(&h, &out(0, &format!("x{MARKER}{{\"proto\":1}}"), "")),
        Err(SshError::Protocol { .. })
    ));
}

/// Answers that are empty, cut off, doubled or from a newer agent-swarm:
/// only the last marker line counts, and one that does not read is an
/// error (never the earlier line, which may be stale).
#[test]
fn odd_answers_are_errors_and_only_the_last_marker_counts() {
    let h = host();
    let good = Snapshot::default().to_line();
    // only the marker, or the marker and white space
    for stdout in [
        MARKER.to_string(),
        format!("{MARKER}  \n"),
        MARKER.trim_end().to_string(),
    ] {
        let r = parse_answer(&h, &out(0, &stdout, ""));
        assert!(
            matches!(r, Err(SshError::Protocol { .. })),
            "{stdout:?}: {r:?}"
        );
    }
    // cut off anywhere after the marker: an error, never a partial snapshot
    let json = &good[MARKER.len()..];
    for n in 0..json.len() {
        let stdout = format!("{MARKER}{}", &json[..n]);
        let r = parse_answer(&h, &out(0, &stdout, ""));
        assert!(matches!(r, Err(SshError::Protocol { .. })), "{n}: {r:?}");
    }
    // a whole line, then a cut one: the cut one is the answer
    let cut = format!("{good}\n{}\n", &good[..good.len() / 2]);
    assert!(matches!(
        parse_answer(&h, &out(0, &cut, "")),
        Err(SshError::Protocol { .. })
    ));
    // a whole line, then one of a newer format: that one is the answer
    let newer = format!(
        "{good}\n{MARKER}{{\"proto\":{},\"sessions\":[]}}\n",
        PROTO + 1
    );
    assert!(matches!(
        parse_answer(&h, &out(0, &newer, "")),
        Err(SshError::OtherProto { proto, ours: PROTO, .. }) if proto == u64::from(PROTO) + 1
    ));
    // a newer format first, then a good line: the good one
    let mut s = Snapshot::default();
    s.host.hostname = "second".into();
    let two = format!("{}\n{}\n", newer.trim_end(), s.to_line());
    assert_eq!(parse_answer(&h, &out(0, &two, "")).unwrap(), s);
    // a proto that does not fit a number
    for p in ["-1", "1.5", "18446744073709551616", "null"] {
        let r = decode("nugget", &format!("{{\"proto\":{p}}}"));
        assert!(matches!(r, Err(SshError::Protocol { .. })), "{p}: {r:?}");
    }
    // a large answer is read whole (the ssh layer limits the size)
    let mut big = Snapshot::default();
    big.all_groups.push(GroupCount {
        name: "g".repeat(4 << 20),
        sessions: 1,
        archived: 0,
    });
    let got = parse_answer(&h, &out(0, &format!("noise\n{}\n", big.to_line()), "")).unwrap();
    assert_eq!(got.all_groups[0].name.len(), 4 << 20);
}

/// The tools a viewer offers: claude and shell first, then the configured
/// ones, each once.
#[test]
fn config_info_lists_each_tool_once() {
    let mut cfg = Config::default();
    for name in ["aider", "shell", "claude", "codex"] {
        cfg.tools.insert(name.into(), Default::default());
    }
    cfg.accounts.insert("work".into(), Default::default());
    let info = config_info(&cfg);
    assert_eq!(info.tools, ["claude", "shell", "aider", "codex"]);
    assert_eq!(info.accounts, ["work"]);
    assert_eq!(info.default_tool, cfg.default_tool);
}

#[test]
fn proto_is_checked_first_and_reading_is_lenient() {
    // another format: nothing is read from it
    match decode("nugget", "{\"proto\":2,\"sessions\":\"not even a list\"}") {
        Err(
            e @ SshError::OtherProto {
                proto: 2, ours: 1, ..
            },
        ) => {
            assert!(e.to_string().contains("update one of them"), "{e}");
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        decode("nugget", "{\"version\":\"1\"}"),
        Err(SshError::Protocol { .. })
    ));
    assert!(matches!(
        decode("nugget", "{\"proto\":\"1\"}"),
        Err(SshError::Protocol { .. })
    ));
    assert!(matches!(
        decode("nugget", "{"),
        Err(SshError::Protocol { .. })
    ));
    assert!(matches!(
        decode("nugget", "{\"proto\":1,\"sessions\":[{\"id\":1}]}"),
        Err(SshError::Protocol { .. })
    ));
    // unknown fields are ignored, missing ones default
    let s = decode("nugget", "{\"proto\":1,\"future\":{\"x\":1}}").unwrap();
    assert_eq!(s.proto, 1);
    assert!(s.sessions.is_empty() && s.panes.is_none() && s.error.is_none());
    let minimal_session = r#"{"proto":1,"sessions":[{"id":"x","title":"t","path":"/p","group":null,
        "tool":"aider","account":null,"status":"waiting","status_source":"hook",
        "status_detail":null,"tmux_session":"as-x","new_field":true}],
        "panes":{"sessions":{"as-x":{"session_name":"as-x","pid":7}}},
        "deaths":{"x":{"session_id":"x","cause":"host_rebooted"}},
        "recover":{"count":2}}"#;
    let s = decode("nugget", minimal_session).unwrap();
    let x = &s.sessions[0];
    assert_eq!(x.tool, Tool::Custom("aider".into()));
    assert_eq!(x.status, Status::Waiting);
    assert_eq!(x.status_source, StatusSource::Hook);
    assert!(!x.desired_running && x.launch_gen == 0 && x.started_at.is_none());
    let p = &s.panes.as_ref().unwrap().sessions["as-x"];
    assert_eq!((p.pid, p.dead, p.width), (Some(7), false, 0));
    assert_eq!(s.deaths["x"].cause, Cause::HostRebooted);
    assert_eq!(s.recover.count, 2);
    assert!(!s.recover.after_server_exit);
    // a status word this agent-swarm does not know is not guessed
    assert!(matches!(
        decode(
            "nugget",
            &minimal_session.replace("\"waiting\"", "\"dreaming\"")
        ),
        Err(SshError::Protocol { .. })
    ));
}

// ----- the JSON round trip ----------------------------------------------------------

fn text() -> impl Strategy<Value = String> {
    "(?s).{0,10}"
}

fn arb_session() -> impl Strategy<Value = Session> {
    (
        (text(), text(), text(), proptest::option::of(text())),
        (
            prop_oneof![
                Just(Tool::Claude),
                Just(Tool::Shell),
                "[a-z]{1,6}"
                    .prop_filter("custom", |n| n != "claude" && n != "shell")
                    .prop_map(Tool::Custom)
            ],
            proptest::sample::select(Status::ALL.to_vec()),
            proptest::sample::select(vec![
                StatusSource::Hook,
                StatusSource::Tmux,
                StatusSource::User,
                StatusSource::System,
            ]),
        ),
        (
            any::<i64>(),
            any::<bool>(),
            proptest::option::of(any::<i64>()),
            proptest::option::of(text()),
            any::<bool>(),
        ),
    )
        .prop_map(
            |((id, title, path, group), (tool, status, source), (n, flag, opt, detail, b))| {
                let mut s = sample(&id, &title);
                s.path = path;
                s.group = group;
                s.tool = tool;
                s.status = status;
                s.status_source = source;
                s.status_detail = detail.clone();
                s.status_rev = n;
                s.launch_gen = n;
                s.tool_resumable = flag;
                s.desired_running = b;
                s.archived_at = opt;
                s.launch_pane_pid = opt;
                s.fork_from = detail;
                s
            },
        )
}

fn arb_pane() -> impl Strategy<Value = PaneInfo> {
    (
        text(),
        proptest::option::of(any::<u32>()),
        any::<bool>(),
        proptest::option::of(any::<i32>()),
        any::<i64>(),
        any::<u16>(),
    )
        .prop_map(|(name, pid, dead, status, activity, width)| PaneInfo {
            session_name: name.clone(),
            pane_id: format!("%{name}"),
            pid,
            dead,
            dead_status: status,
            dead_signal: status,
            dead_time: Some(activity),
            current_command: name.clone(),
            current_path: name,
            activity,
            attached: u32::from(dead),
            width,
            height: width,
            pane_count: 1,
            ..PaneInfo::default()
        })
}

fn arb_death() -> impl Strategy<Value = DeathRecord> {
    (
        text(),
        proptest::sample::select(Cause::ALL.to_vec()),
        proptest::option::of(any::<i32>()),
        any::<i64>(),
        any::<bool>(),
        text(),
    )
        .prop_map(|(id, cause, status, at, fast, summary)| DeathRecord {
            id: at,
            session_id: id,
            launch_gen: at,
            cause,
            exit_status: status,
            exit_signal: status,
            started_at: Some(at),
            died_at: None,
            detected_at: at,
            uptime_ms: Some(at),
            fast,
            summary,
            tail: None,
            unit: None,
            server_unit: Some("x.scope".into()),
        })
}

fn arb_snapshot() -> impl Strategy<Value = Snapshot> {
    (
        (
            text(),
            text(),
            any::<i64>(),
            proptest::option::of(text()),
            proptest::collection::vec(text(), 0..3),
        ),
        proptest::collection::vec((text(), any::<usize>(), any::<usize>()), 0..3),
        proptest::collection::vec((text(), any::<i64>(), any::<bool>()), 0..3),
        proptest::collection::vec(arb_session(), 0..4),
        proptest::option::of((
            proptest::collection::vec(arb_pane(), 0..3),
            proptest::option::of(any::<i64>()),
        )),
        proptest::collection::vec(arb_death(), 0..3),
        (
            any::<usize>(),
            any::<bool>(),
            0.0f64..1e9,
            proptest::option::of(text()),
            proptest::option::of(text()),
        ),
    )
        .prop_map(
            |(
                (version, hostname, now, account, accounts),
                counts,
                groups,
                sessions,
                panes,
                deaths,
                (count, after, pass_ms, tmux_error, error),
            )| Snapshot {
                proto: PROTO,
                version,
                host: HostInfo {
                    hostname,
                    now_ms: now,
                },
                config: ConfigInfo {
                    default_tool: "claude".into(),
                    default_account: account,
                    tools: vec!["claude".into(), "shell".into()],
                    accounts,
                },
                all_groups: counts
                    .into_iter()
                    .map(|(name, sessions, archived)| GroupCount {
                        name,
                        sessions,
                        archived,
                    })
                    .collect(),
                groups: groups
                    .into_iter()
                    .map(|(name, n, c)| Group {
                        name,
                        sort_order: n,
                        collapsed: c,
                        created_at: n,
                        session_count: n,
                    })
                    .collect(),
                sessions,
                panes: panes.map(|(list, start)| TmuxSnapshot {
                    server_running: true,
                    taken_at_ms: start.unwrap_or(0),
                    sessions: list
                        .into_iter()
                        .map(|p| (p.session_name.clone(), p))
                        .collect(),
                    server_start: start,
                    server_pid: Some(1),
                }),
                tmux_error,
                deaths: deaths
                    .into_iter()
                    .map(|d| (d.session_id.clone(), d))
                    .collect(),
                recover: RecoverSummary {
                    count,
                    after_server_exit: after,
                },
                pass_ms,
                error,
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 256, ..ProptestConfig::default() })]

    /// Any snapshot survives the trip: one marker line, parsed back equal,
    /// also behind noise.
    #[test]
    fn snapshots_round_trip_through_the_answer_line(s in arb_snapshot(), noise in text()) {
        let line = s.to_line();
        prop_assert!(line.starts_with(MARKER));
        prop_assert!(!line.contains('\n'));
        let stdout = format!("{}\n{line}\n", noise.replace(MARKER, ""));
        let back = parse_answer(&host(), &Output { stdout, stderr: String::new(), code: Some(0) });
        prop_assert!(back.is_ok(), "{:?}", back);
        let mut back = back.unwrap();
        // serde_json reads a float back to within an ulp or so (it is a
        // display value); everything else exactly.
        prop_assert!((back.pass_ms - s.pass_ms).abs() <= s.pass_ms.abs() * 1e-12);
        back.pass_ms = s.pass_ms;
        prop_assert_eq!(back, s);
    }
}

/// `Status`, `StatusSource` and `Cause` are read strictly: an unknown word
/// fails the whole snapshot. So the words written for `PROTO = 1` are
/// pinned here; a new or renamed word needs a new `api::PROTO`.
#[test]
fn the_words_of_strictly_read_enums_are_pinned_for_this_proto() {
    const BUMP: &str = "the snapshot format changed: an older viewer rejects the whole \
                        snapshot on a word it does not know. Bump api::PROTO, then update \
                        the words pinned here";
    assert_eq!(PROTO, 1, "{BUMP}");
    let words = |v: Vec<serde_json::Value>| -> Vec<String> {
        v.into_iter()
            .map(|w| w.as_str().unwrap().to_string())
            .collect()
    };
    let status: Vec<serde_json::Value> = Status::ALL
        .iter()
        .map(|s| serde_json::to_value(s).unwrap())
        .collect();
    assert_eq!(
        words(status),
        ["starting", "running", "waiting", "idle", "stopped", "error"],
        "{BUMP}"
    );
    // every variant (a new one fails to compile here: add it, and bump)
    let sources = [
        StatusSource::Hook,
        StatusSource::Tmux,
        StatusSource::User,
        StatusSource::System,
    ];
    for s in sources {
        match s {
            StatusSource::Hook | StatusSource::Tmux | StatusSource::User | StatusSource::System => {
            }
        }
    }
    let source: Vec<serde_json::Value> = sources
        .iter()
        .map(|s| serde_json::to_value(s).unwrap())
        .collect();
    assert_eq!(words(source), ["hook", "tmux", "user", "system"], "{BUMP}");
    let cause: Vec<serde_json::Value> = Cause::ALL
        .iter()
        .map(|c| serde_json::to_value(c).unwrap())
        .collect();
    assert_eq!(
        words(cause),
        [
            "clean_exit",
            "exit_code",
            "signal",
            "session_gone",
            "server_gone",
            "host_rebooted",
            "launch_failed"
        ],
        "{BUMP}"
    );
    // and they are read back (strictly: anything else fails)
    for w in ["starting", "running", "waiting", "idle", "stopped", "error"] {
        serde_json::from_value::<Status>(serde_json::json!(w)).unwrap();
    }
    assert!(serde_json::from_value::<Status>(serde_json::json!("paused")).is_err());
    assert!(serde_json::from_value::<StatusSource>(serde_json::json!("remote")).is_err());
    assert!(serde_json::from_value::<Cause>(serde_json::json!("oom")).is_err());
}
