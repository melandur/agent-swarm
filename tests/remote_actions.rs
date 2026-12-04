//! TUI actions carried out on another machine
//! (`agent_swarm::tui::remote_actions`, `docs/multi-machine.md` section
//! 8.2), end to end over the fake `ssh` (no network): the function runs in
//! this test process with an `Ssh` built for the fake and private
//! directories; a second private installation plays the other machine,
//! reached through the wrapper script. After every action the test looks
//! at that installation itself (its own `list --json`). In
//! `here_and_there_end_up_alike` a third installation carries out the
//! same actions through the TUI's own local path (`perform_with`, in this
//! process, on explicit private directories and a private tmux socket),
//! and the results and sessions of the two must be alike. Every ssh call
//! is checked to carry the guard (no call logs in).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::time::{Duration, Instant};

use agent_swarm::core::api::GroupSelection;
use agent_swarm::core::config::{ConnectMode, HostConfig};
use agent_swarm::core::ssh::{Remote, Ssh};
use agent_swarm::tui::app::{Action, ActionFailed, ActionOk, AddRequest, ForkRequest};
use agent_swarm::tui::remote_actions::perform;
use common::{Env, secs};
use serde_json::Value;
use ssh_fixture::{FakeSsh, ShortDir, processes_with, write_script};

/// The viewer side: the fake ssh, a short runtime dir and an open
/// "connection" to `nugget`, which is `remote`.
struct Rig {
    remote: Env,
    fake: FakeSsh,
    /// (owns the runtime dir until the end)
    _rt: ShortDir,
    ssh: Ssh,
    host: Remote,
}

impl Rig {
    fn new() -> Rig {
        Rig::with(Env::new(), 10_000)
    }

    fn with(remote: Env, command_timeout_ms: u64) -> Rig {
        let fake = FakeSsh::new(&remote);
        let rt = ShortDir::new();
        let ssh = Ssh::new(&fake.ssh_config(command_timeout_ms), rt.path());
        let host = Remote::new(
            "nugget",
            &HostConfig {
                ssh: None,
                bin: "~/bin/agent-swarm".into(),
                groups: None,
                connect: ConnectMode::Manual,
                interval_ms: 2_000,
            },
        );
        ssh.connect(&host, false).unwrap();
        Rig {
            remote,
            fake,
            _rt: rt,
            ssh,
            host,
        }
    }

    fn act_in(&self, shown: &GroupSelection, a: Action) -> (Result<ActionOk, String>, Vec<String>) {
        let (r, said) = self.try_via(&self.host, shown, a);
        (r.map_err(|e| e.message), said)
    }

    /// [`Rig::act_via`] with the failure as it is (its text and whether
    /// it may have been carried out).
    fn try_via(
        &self,
        host: &Remote,
        shown: &GroupSelection,
        a: Action,
    ) -> (Result<ActionOk, ActionFailed>, Vec<String>) {
        let mut said = Vec::new();
        let r = perform(&self.ssh, host, shown, a, &mut |m| said.push(m));
        (r, said)
    }

    /// `host` with another program as the agent-swarm there: a script
    /// `~/bin/<name>` of that machine whose body (after `--probe`) is
    /// `body`; `$AS` in it is the real one.
    fn wrapped(&self, name: &str, body: &str) -> Remote {
        let home = self.remote.root.path().join("home");
        write_script(
            &home.join("bin").join(name),
            &format!(
                "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\nAS=\"$HOME/bin/agent-swarm\"\n{body}\n"
            ),
        );
        Remote::new(
            "nugget",
            &HostConfig {
                ssh: None,
                bin: format!("~/bin/{name}"),
                groups: None,
                connect: ConnectMode::Manual,
                interval_ms: 2_000,
            },
        )
    }

    /// [`Rig::act_in`] through `host` (see [`Rig::wrapped`]).
    fn act_via(
        &self,
        host: &Remote,
        shown: &GroupSelection,
        a: Action,
    ) -> (Result<ActionOk, String>, Vec<String>) {
        let (r, said) = self.try_via(host, shown, a);
        (r.map_err(|e| e.message), said)
    }

    fn act(&self, a: Action) -> Result<ActionOk, String> {
        self.act_in(&GroupSelection::All, a).0
    }

    fn ok(&self, a: Action) -> ActionOk {
        let what = format!("{a:?}");
        self.act(a).unwrap_or_else(|e| panic!("{what} failed: {e}"))
    }

    /// Its message (and not a warning).
    fn msg(&self, a: Action) -> String {
        let ok = self.ok(a);
        assert!(!ok.warning, "{ok:?}");
        ok.message.unwrap()
    }

    /// Every call so far is a control command or a guarded call; the one
    /// connect of [`Rig::with`] aside, nothing logged in.
    fn assert_guarded(&self) {
        let mut opens = 0;
        for c in self.calls() {
            if c.contains(" -O check -- ") || c.contains(" -O exit -- ") {
                continue;
            }
            if c.contains("-o ControlMaster=no -o ProxyCommand=false -o BatchMode=yes ") {
                continue;
            }
            if c.contains("-o ControlMaster=yes ") {
                opens += 1;
                continue;
            }
            panic!("a call without the guard: {c}");
        }
        assert_eq!(opens, 1);
    }

    /// The fake's log of calls, one each (it writes one line per call, so
    /// a line that does not start with an option continues a text with a
    /// newline in the call before).
    fn calls(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for l in self.fake.calls() {
            match out.last_mut() {
                Some(prev) if !l.starts_with("-o ") => {
                    prev.push('\n');
                    prev.push_str(&l);
                }
                _ => out.push(l),
            }
        }
        out
    }

    /// Calls that ran an agent-swarm command there.
    fn commands(&self) -> usize {
        self.calls()
            .iter()
            .filter(|c| c.contains("ProxyCommand=false") && !c.contains(" -O "))
            .count()
    }

    fn assert_no_children(&self) {
        let pattern = format!("{}/", self.fake.dir.path().display());
        let left = processes_with(&pattern);
        assert!(left.is_empty(), "left running: {left:?}");
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = self.ssh.disconnect(&self.host);
    }
}

/// `env`'s own view of its sessions (`list --all --json`, a status pass).
fn list(env: &Env) -> Vec<Value> {
    env.json(&["list", "--all"]).as_array().unwrap().clone()
}

fn find(env: &Env, title: &str) -> Option<Value> {
    list(env).into_iter().find(|s| s["title"] == title)
}

fn get(env: &Env, title: &str) -> Value {
    find(env, title).unwrap_or_else(|| panic!("no {title:?} in {:#?}", list(env)))
}

fn id_of(env: &Env, title: &str) -> String {
    get(env, title)["id"].as_str().unwrap().to_string()
}

fn add_shell(env: &Env, title: &str, group: Option<&str>) -> String {
    let w = env.work.to_string_lossy().into_owned();
    let title = format!("--title={title}");
    let group = group.map(|g| format!("--group={g}"));
    let mut a = vec!["add", title.as_str(), "--no-parent"];
    if let Some(g) = &group {
        a.push(g);
    }
    a.extend(["--", w.as_str()]);
    let v = env.json(&a);
    v["id"].as_str().unwrap().to_string()
}

fn live(s: &Value) -> bool {
    ["starting", "running", "waiting", "idle"].contains(&s["status"].as_str().unwrap())
}

fn add_req(env: &Env, title: Option<&str>, start: bool) -> AddRequest {
    AddRequest {
        path: env.work.to_string_lossy().into_owned(),
        title: title.map(str::to_string),
        group: None,
        tool: "shell".into(),
        account: None,
        start,
        parent: None,
    }
}

/// Makes the other machine's tmux unusable from now on (a start fails
/// after the session was created), and back.
fn break_tmux(env: &Env, broken: bool) {
    let p = env.root.path().join("config/config.toml");
    let text = std::fs::read_to_string(&p).unwrap();
    let line = "binary = \"/nonexistent/tmux\"\n";
    let text = if broken {
        text.replacen("[tmux]\n", &format!("[tmux]\n{line}"), 1)
    } else {
        text.replacen(line, "", 1)
    };
    std::fs::write(&p, text).unwrap();
}

// ----- sessions ---------------------------------------------------------------------

#[test]
fn start_stop_restart_and_start_then_attach() {
    let rig = Rig::new();
    let r = &rig.remote;
    let id = add_shell(r, "sh1", Some("work"));

    let (res, said) = rig.act_in(&GroupSelection::All, Action::Start(id.clone()));
    assert_eq!(res.unwrap().message.as_deref(), Some("started sh1"));
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].starts_with("nugget: starting "), "{said:?}");
    let s = get(r, "sh1");
    assert!(live(&s), "{s:#}");
    assert_eq!(s["launch_gen"], 1);

    assert_eq!(rig.msg(Action::Restart(id.clone())), "restarted sh1");
    let s = get(r, "sh1");
    assert!(live(&s), "{s:#}");
    assert_eq!(s["launch_gen"], 2);

    assert_eq!(rig.msg(Action::Stop(id.clone())), "stopped sh1");
    let s = get(r, "sh1");
    assert_eq!(s["status"], "stopped");
    assert_eq!(s["desired_running"], false);

    // start, then attach: the id to attach to, no message
    assert_eq!(
        rig.ok(Action::StartThenAttach(id.clone())),
        ActionOk {
            attach: Some(id.clone()),
            ..ActionOk::default()
        }
    );
    assert!(live(&get(r, "sh1")));
    // already running: that machine's own message
    assert_eq!(
        rig.act(Action::Start(id.clone())).unwrap_err(),
        "nugget: session 'sh1' is already running"
    );
    rig.assert_guarded();
    rig.assert_no_children();
}

#[test]
fn delete_ack_rename_and_move() {
    let rig = Rig::new();
    let r = &rig.remote;
    let id = add_shell(r, "sh1", None);
    rig.ok(Action::Start(id.clone()));
    let tmux = get(r, "sh1")["tmux_session"].as_str().unwrap().to_string();

    assert_eq!(
        rig.msg(Action::Ack(id.clone())),
        "sh1 had nothing to acknowledge"
    );

    assert_eq!(
        rig.msg(Action::Move {
            id: id.clone(),
            group: Some("-g work".into())
        }),
        "moved sh1 to -g work"
    );
    assert_eq!(get(r, "sh1")["group"], "-g work");
    assert_eq!(
        rig.msg(Action::Move {
            id: id.clone(),
            group: None
        }),
        "sh1 is now ungrouped"
    );
    assert_eq!(get(r, "sh1")["group"], Value::Null);

    assert_eq!(
        rig.msg(Action::Rename {
            id: id.clone(),
            title: "renamed".into()
        }),
        "renamed to renamed"
    );

    // deleting a running session: forced, as locally
    assert_eq!(rig.msg(Action::Delete(id.clone())), "deleted renamed");
    assert!(list(r).is_empty());
    assert!(!r.tmux_has(&tmux));
    rig.assert_guarded();
}

#[test]
fn ack_of_a_finished_turn() {
    let rig = Rig::new();
    let r = &rig.remote;
    let w = r.work.to_string_lossy().into_owned();
    let v = r.json(&["add", &w, "--title", "agent", "-c", "claude"]);
    let id = v["id"].as_str().unwrap().to_string();
    rig.ok(Action::Start(id.clone()));
    r.wait_output("agent", "fake-claude ready", secs(15));
    r.run(&["session", "send", "agent", "hello"]);
    r.wait_status("agent", "waiting", secs(15));
    assert_eq!(rig.msg(Action::Ack(id.clone())), "acknowledged agent");
    let s = get(r, "agent");
    assert_eq!(s["status"], "idle");
    assert_eq!(s["status_detail"], "acknowledged");
}

#[test]
fn add_with_every_field_and_paths_of_that_machine() {
    let rig = Rig::with(
        Env::with_config("[accounts.work]\nclaude_config_dir = \"~/.claude-work\"\n"),
        10_000,
    );
    let r = &rig.remote;
    let parent = add_shell(r, "parent", None);
    // a path of that machine: `~` is its home, unknown here
    std::fs::create_dir_all(r.root.path().join("home/proj")).unwrap();
    let title = "-it's \"quoted\" 日本 $(x)";
    let req = AddRequest {
        path: "~/proj".into(),
        title: Some(title.into()),
        group: Some("--grp".into()),
        tool: "claude".into(),
        account: Some("work".into()),
        start: false,
        parent: Some(parent.clone()),
    };
    let ok = rig.ok(Action::Add(req));
    let s = get(r, title);
    assert_eq!(
        ok,
        ActionOk {
            message: Some(format!("created {title}")),
            select: Some(s["id"].as_str().unwrap().into()),
            ..ActionOk::default()
        }
    );
    assert_eq!(s["group"], "--grp");
    assert_eq!(s["tool"], "claude");
    assert_eq!(s["account"], "work");
    assert_eq!(s["parent_id"], parent.as_str());
    assert_eq!(s["status"], "stopped");
    let home = r.root.path().join("home/proj").canonicalize().unwrap();
    assert_eq!(s["path"], home.to_string_lossy().as_ref());

    // no parent given: none (never the session the command runs in)
    let ok = rig.ok(Action::Add(add_req(r, Some("free"), false)));
    assert_eq!(ok.message.as_deref(), Some("created free"));
    assert_eq!(get(r, "free")["parent_id"], Value::Null);

    // a path that does not exist there: that machine's message
    let e = rig
        .act(Action::Add(AddRequest {
            path: "/nonexistent/x".into(),
            ..add_req(r, None, false)
        }))
        .unwrap_err();
    assert!(e.starts_with("nugget: path /nonexistent/x: "), "{e}");
    rig.assert_guarded();
}

#[test]
fn add_and_start_and_a_start_that_fails() {
    let rig = Rig::new();
    let r = &rig.remote;
    let (res, said) = rig.act_in(
        &GroupSelection::All,
        Action::Add(add_req(r, Some("up"), true)),
    );
    let ok = res.unwrap();
    let s = get(r, "up");
    assert_eq!(
        ok,
        ActionOk {
            message: Some("created and started up".into()),
            select: Some(s["id"].as_str().unwrap().into()),
            ..ActionOk::default()
        }
    );
    assert!(!said.is_empty());
    assert!(live(&s), "{s:#}");

    // created, but the start fails there: a warning that selects it
    break_tmux(r, true);
    let ok = rig.ok(Action::Add(add_req(r, Some("down"), true)));
    break_tmux(r, false);
    assert!(ok.warning, "{ok:?}");
    let m = ok.message.unwrap();
    assert!(
        m.starts_with("created down, but starting it failed: "),
        "{m}"
    );
    let s = get(r, "down");
    assert_eq!(ok.select.as_deref(), s["id"].as_str());
    assert!(!live(&s), "{s:#}");
}

#[test]
fn fork_with_and_without_start() {
    let rig = Rig::new();
    let r = &rig.remote;
    let w = r.work.to_string_lossy().into_owned();
    let kid = r.json(&["add", &w, "--title", "kid", "-c", "claude", "-g", "g1"])["id"]
        .as_str()
        .unwrap()
        .to_string();
    let o = r.hook(
        "SessionStart",
        &kid,
        r#"{"session_id":"0a1b2c3d-1111-4222-8333-444455556666","source":"resume"}"#,
    );
    assert!(o.status.success());
    let fork = |title: Option<&str>, group: Option<Option<&str>>, start: bool| {
        Action::Fork(ForkRequest {
            source: kid.clone(),
            title: title.map(str::to_string),
            group: group.map(|g| g.map(str::to_string)),
            start,
        })
    };

    let ok = rig.ok(fork(None, None, false));
    let s = get(r, "kid-fork");
    assert_eq!(
        ok,
        ActionOk {
            message: Some("forked kid as kid-fork".into()),
            select: Some(s["id"].as_str().unwrap().into()),
            ..ActionOk::default()
        }
    );
    assert_eq!(s["group"], "g1");
    assert_eq!(s["status"], "stopped");

    // ungrouped, a title of its own, started
    let ok = rig.ok(fork(Some("-f 'x'"), Some(None), true));
    assert_eq!(
        ok.message.as_deref(),
        Some("forked kid as -f 'x' and started it")
    );
    assert!(!ok.warning);
    let s = get(r, "-f 'x'");
    assert_eq!(s["group"], Value::Null);
    assert!(live(&s), "{s:#}");

    // into another group, the start fails there
    break_tmux(r, true);
    let ok = rig.ok(fork(None, Some(Some("g2")), true));
    break_tmux(r, false);
    assert!(ok.warning, "{ok:?}");
    let m = ok.message.unwrap();
    assert!(
        m.starts_with("forked kid as kid-fork, but starting it failed: "),
        "{m}"
    );
    let forks: Vec<Value> = list(r).into_iter().filter(|s| s["group"] == "g2").collect();
    assert_eq!(forks.len(), 1);
    assert_eq!(ok.select.as_deref(), forks[0]["id"].as_str());
    rig.assert_guarded();
}

// ----- groups -------------------------------------------------------------------------

#[test]
fn delete_and_rename_groups() {
    let rig = Rig::new();
    let r = &rig.remote;
    add_shell(r, "a1", Some("-old"));
    add_shell(r, "b1", Some("keep"));
    add_shell(r, "loose", None);

    assert_eq!(
        rig.msg(Action::RenameGroup {
            from: Some("-old".into()),
            to: "new name".into()
        }),
        "renamed group -old to new name"
    );
    assert_eq!(get(r, "a1")["group"], "new name");

    // the ungrouped sessions into a new group
    assert_eq!(
        rig.msg(Action::RenameGroup {
            from: None,
            to: "--adopted".into()
        }),
        "moved the ungrouped sessions to group --adopted"
    );
    assert_eq!(get(r, "loose")["group"], "--adopted");
    // none left: that machine's message
    assert_eq!(
        rig.act(Action::RenameGroup {
            from: None,
            to: "again".into()
        })
        .unwrap_err(),
        "nugget: there are no ungrouped sessions"
    );

    assert_eq!(
        rig.msg(Action::DeleteGroup("new name".into())),
        "deleted group new name"
    );
    assert_eq!(get(r, "a1")["group"], Value::Null);
    assert_eq!(get(r, "b1")["group"], "keep");
    assert_eq!(
        rig.act(Action::DeleteGroup("nope".into())).unwrap_err(),
        "nugget: no group named 'nope'"
    );

    // fold state: never sent
    let before = rig.commands();
    let e = rig
        .act(Action::SetCollapsed {
            group: "keep".into(),
            collapsed: true,
        })
        .unwrap_err();
    assert!(e.contains("never sent to nugget"), "{e}");
    assert_eq!(rig.commands(), before);
    rig.assert_guarded();
}

// ----- recover ------------------------------------------------------------------------

#[test]
fn recover_restarts_only_within_the_shown_groups() {
    let rig = Rig::new();
    let r = &rig.remote;
    let ids: Vec<String> = [("a1", Some("a")), ("b1", Some("b")), ("loose", None)]
        .iter()
        .map(|(t, g)| add_shell(r, t, *g))
        .collect();
    for id in &ids {
        rig.ok(Action::Start(id.clone()));
    }
    // the tmux server there exits: all three were meant to be running
    r.tmux(&["kill-server"]);
    let deadline = Instant::now() + secs(10);
    while list(r).iter().any(live) {
        assert!(Instant::now() < deadline, "{:#?}", list(r));
        std::thread::sleep(Duration::from_millis(100));
    }

    // nothing shown: nothing restarted, nothing sent
    let before = rig.commands();
    let (res, said) = rig.act_in(&GroupSelection::Nothing, Action::Recover { group: None });
    assert_eq!(
        res.unwrap(),
        ActionOk {
            message: Some("nothing to recover on nugget: none of its groups is shown here".into()),
            ..ActionOk::default()
        }
    );
    assert!(said.is_empty());
    // a group asked for that is not shown: the same
    let shown = GroupSelection::Groups(vec!["a".into(), String::new()]);
    let (res, _) = rig.act_in(
        &shown,
        Action::Recover {
            group: Some("b".into()),
        },
    );
    assert!(res.unwrap().message.unwrap().contains("not shown here"));
    assert_eq!(rig.commands(), before);

    // `a` and the ungrouped ones
    let t = Instant::now();
    let (res, said) = rig.act_in(&shown, Action::Recover { group: None });
    let ok = res.unwrap();
    assert_eq!(
        ok,
        ActionOk {
            message: Some("recover on nugget: 2 up".into()),
            ..ActionOk::default()
        },
        "after {:?}",
        t.elapsed()
    );
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[1].contains("restarting 2 session(s)"), "{said:?}");
    assert_eq!(rig.commands(), before + 2, "a dry run, then the run");
    assert!(live(&get(r, "a1")));
    assert!(live(&get(r, "loose")));
    let b = get(r, "b1");
    assert!(!live(&b), "{b:#}");
    assert_eq!(b["desired_running"], true);

    // again: nothing left there (one dry run, no run)
    let (res, _) = rig.act_in(&shown, Action::Recover { group: None });
    assert_eq!(
        res.unwrap().message.as_deref(),
        Some("nothing to recover on nugget")
    );
    assert_eq!(rig.commands(), before + 3);

    // one group of all
    let ok = rig.act_in(
        &GroupSelection::All,
        Action::Recover {
            group: Some("b".into()),
        },
    );
    assert_eq!(
        ok.0.unwrap().message.as_deref(),
        Some("recover on nugget: 1 up")
    );
    assert!(live(&get(r, "b1")));
    rig.assert_guarded();
    rig.assert_no_children();
}

// ----- failures -------------------------------------------------------------------------

#[test]
fn a_session_that_does_not_exist_there() {
    let rig = Rig::new();
    let missing = "ffffffffffffffffffffffffffffffff".to_string();
    for a in [
        Action::Start(missing.clone()),
        Action::Stop(missing.clone()),
        Action::Restart(missing.clone()),
        Action::Delete(missing.clone()),
        Action::Ack(missing.clone()),
        Action::StartThenAttach(missing.clone()),
        Action::Rename {
            id: missing.clone(),
            title: "x".into(),
        },
        Action::Move {
            id: missing.clone(),
            group: None,
        },
        Action::Fork(ForkRequest {
            source: missing.clone(),
            title: None,
            group: None,
            start: true,
        }),
        Action::Add(AddRequest {
            parent: Some(missing.clone()),
            ..add_req(&rig.remote, None, true)
        }),
    ] {
        let what = format!("{a:?}");
        assert_eq!(
            rig.act(a).unwrap_err(),
            format!("nugget: no session matches '{missing}'"),
            "{what}"
        );
    }
    assert!(list(&rig.remote).is_empty());
    rig.assert_guarded();
}

#[test]
fn not_connected() {
    let rig = Rig::new();
    let id = add_shell(&rig.remote, "sh1", None);
    rig.ssh.disconnect(&rig.host).unwrap();
    let before = rig.calls().len();
    let e = rig.act(Action::Start(id)).unwrap_err();
    assert_eq!(e, "nugget is not connected");
    // no ssh even started: the socket file is gone
    assert_eq!(rig.calls().len(), before);
    assert_eq!(get(&rig.remote, "sh1")["status"], "stopped");
    rig.assert_guarded();
}

/// Review X12: a socket file left by a connection that was killed: the
/// connection is asked first, nothing is sent, and the error says only
/// that it is not connected (never that the command may have run).
#[test]
fn a_stale_socket_sends_nothing_and_claims_nothing() {
    let rig = Rig::new();
    let id = add_shell(&rig.remote, "sh1", None);
    let cp = rig.ssh.control_path(&rig.host).unwrap();
    std::fs::write(&cp, "stale").unwrap();
    let before = rig.commands();
    let plain = "nugget is not connected";
    assert_eq!(rig.act(Action::Start(id)).unwrap_err(), plain);
    assert_eq!(rig.act(Action::Recover { group: None }).unwrap_err(), plain);
    // no command was called there
    assert_eq!(rig.commands(), before);
    assert_eq!(get(&rig.remote, "sh1")["status"], "stopped");
    rig.assert_guarded();
}

/// A connection that ends by itself right after the check found it open:
/// the call meets no socket, so nothing is sent, and every action says so
/// in the TUI's words (the error's own text is the command line's, with
/// its hint to connect "or this command at a terminal"). A recover's dry
/// run is a call of its own and says the same.
#[test]
fn a_connection_gone_right_after_the_check_is_not_connected_for_every_action() {
    for recover in [false, true] {
        let rig = Rig::new();
        let id = add_shell(&rig.remote, "sh1", None);
        let before = rig.commands();
        let a = if recover {
            Action::Recover { group: None }
        } else {
            Action::Start(id)
        };
        rig.fake.set("check-then-gone", true);
        let (res, _) = rig.try_via(&rig.host, &GroupSelection::All, a);
        assert_eq!(
            res.unwrap_err(),
            ActionFailed::not_done("nugget is not connected"),
            "recover: {recover}"
        );
        // the check was the one that lost the connection, and no command
        // was called there
        assert!(!rig.fake.dir.path().join("check-then-gone").exists());
        assert_eq!(rig.commands(), before);
        assert_eq!(get(&rig.remote, "sh1")["status"], "stopped");
        rig.assert_guarded();
    }
}

/// Review X10: the command there did its work, then the call ended with
/// 255 (what ssh reports for a command there ended by a signal): it may
/// have been carried out.
#[test]
fn a_command_cut_off_after_its_work_says_it_may_have_been_done() {
    let rig = Rig::new();
    let r = &rig.remote;
    let cut = rig.wrapped("cut-agent-swarm", "\"$AS\" \"$@\" >/dev/null; exit 255");
    let id = add_shell(r, "sh1", None);
    let (res, _) = rig.act_via(&cut, &GroupSelection::All, Action::Delete(id));
    assert_eq!(
        res.unwrap_err(),
        "nugget: agent-swarm failed (exit 255) and said nothing; nugget may still have carried \
         out `rm`: look at its list before you repeat it"
    );
    assert!(find(r, "sh1").is_none(), "{:#?}", list(r));

    // the recover run (its dry run answers)
    let run_cut = rig.wrapped(
        "cut-run-agent-swarm",
        "case \" $* \" in *\" --yes \"*) \"$AS\" \"$@\" >/dev/null; exit 255;; esac\n\
         exec \"$AS\" \"$@\"",
    );
    let id = add_shell(r, "down", None);
    rig.ok(Action::Start(id));
    r.tmux(&["kill-server"]);
    common::wait_until("the session to be down", secs(10), || {
        !live(&get(r, "down"))
    });
    let (res, _) = rig.act_via(
        &run_cut,
        &GroupSelection::All,
        Action::Recover { group: None },
    );
    assert_eq!(
        res.unwrap_err(),
        "nugget: agent-swarm failed (exit 255) and said nothing; nugget may still have carried \
         out `recover`: look at its list before you repeat it"
    );
    assert!(live(&get(r, "down")));
    rig.assert_guarded();
}

#[test]
fn a_hanging_ssh_is_killed_at_the_time_limit() {
    let rig = Rig::with(Env::new(), 1_000);
    let id = add_shell(&rig.remote, "sh1", None);
    // (the call hangs, not the check before it: review X12)
    rig.fake.set("hang-run", true);
    let t = Instant::now();
    let e = rig.act(Action::Ack(id)).unwrap_err();
    let took = t.elapsed();
    rig.fake.set("hang-run", false);
    assert_eq!(
        e,
        "ssh run to nugget timed out after 1000 ms (killed); nugget may still have carried out \
         `session ack`: look at its list before you repeat it"
    );
    assert!(took < Duration::from_secs(5), "{took:?}");
    rig.assert_no_children();
}

/// Review X2: the time limit ends this side's ssh, but the command there
/// goes on and does its work; the error says it may have been done.
#[test]
fn a_time_limit_after_the_work_says_it_may_have_been_done() {
    let rig = Rig::with(Env::new(), 1_000);
    let r = &rig.remote;
    let done = r.root.path().join("home/slow-done");
    // answers only 4 s after the command (the answer comes too late)
    let slow = rig.wrapped(
        "slow-agent-swarm",
        "\"$AS\" \"$@\"; s=$?; sleep 4; touch \"$HOME/slow-done\"; exit $s",
    );
    let (res, _) = rig.act_via(
        &slow,
        &GroupSelection::All,
        Action::Add(add_req(r, Some("late"), false)),
    );
    let e = res.unwrap_err();
    assert_eq!(
        e,
        "ssh run to nugget timed out after 1000 ms (killed); nugget may still have carried out \
         `add`: look at its list before you repeat it"
    );
    // it was: the session is there
    common::wait_until("the slow command to finish", secs(30), || done.exists());
    assert!(find(r, "late").is_some(), "{:#?}", list(r));
    rig.assert_guarded();
    rig.assert_no_children();
}

/// Review X1: the command exits 0 but what it printed is not its answer:
/// it was carried out, a warning (never "nothing happened").
#[test]
fn an_unreadable_answer_of_a_command_that_succeeded_is_a_warning() {
    let rig = Rig::new();
    let r = &rig.remote;
    let garbled = rig.wrapped(
        "garbled-agent-swarm",
        "\"$AS\" \"$@\" >/dev/null; s=$?; echo 'not an answer'; exit $s",
    );
    let id = add_shell(r, "sh1", None);
    let (res, _) = rig.act_via(&garbled, &GroupSelection::All, Action::Delete(id.clone()));
    assert_eq!(
        res.unwrap(),
        ActionOk {
            message: Some(
                "nugget carried out `rm`, but its answer could not be read: no JSON in \
                 \"not an answer\""
                    .into()
            ),
            warning: true,
            ..ActionOk::default()
        }
    );
    assert!(find(r, "sh1").is_none(), "{:#?}", list(r));
    // a failure stays a failure
    let (res, _) = rig.act_via(&garbled, &GroupSelection::All, Action::Delete(id));
    let e = res.unwrap_err();
    assert!(e.starts_with("nugget: no session matches"), "{e}");

    // recover: the run's answer unreadable (the dry run's was fine)
    let run_garbled = rig.wrapped(
        "garbled-run-agent-swarm",
        "case \" $* \" in *\" --yes \"*) \"$AS\" \"$@\" >/dev/null; s=$?; echo '{'; exit $s;; esac\n\
         exec \"$AS\" \"$@\"",
    );
    let id = add_shell(r, "down", None);
    rig.ok(Action::Start(id));
    r.tmux(&["kill-server"]);
    common::wait_until("the session to be down", secs(10), || {
        !live(&get(r, "down"))
    });
    let (res, said) = rig.act_via(
        &run_garbled,
        &GroupSelection::All,
        Action::Recover { group: None },
    );
    let ok = res.unwrap();
    assert!(ok.warning, "{ok:?} {said:?}");
    assert_eq!(
        ok.message.as_deref(),
        Some("nugget carried out `recover`, but its answer could not be read: no JSON in \"{\"")
    );
    assert!(live(&get(r, "down")));
    // an unreadable dry run changed nothing: an error, and no run
    let dry_garbled = rig.wrapped(
        "garbled-dry-agent-swarm",
        "\"$AS\" \"$@\" >/dev/null; s=$?; echo 'nope'; exit $s",
    );
    r.tmux(&["kill-server"]);
    common::wait_until("the session to be down", secs(10), || {
        !live(&get(r, "down"))
    });
    let before = rig.commands();
    let (res, _) = rig.act_via(
        &dry_garbled,
        &GroupSelection::All,
        Action::Recover { group: None },
    );
    let e = res.unwrap_err();
    assert!(
        e.starts_with("unreadable answer from nugget to `recover`: "),
        "{e}"
    );
    assert_eq!(rig.commands(), before + 1);
    assert!(!live(&get(r, "down")));
    rig.assert_guarded();
}

/// Review X5: however many sessions the dry run says there are, one
/// recover on another machine restarts at most
/// `MAX_REMOTE_RECOVER` of them (and its time limit follows that).
#[test]
fn recover_on_another_machine_is_capped() {
    let rig = Rig::new();
    let r = &rig.remote;
    let args = r.root.path().join("home/recover-args");
    // a machine that says 1000 sessions are waiting; the run obeys --limit
    let many = rig.wrapped(
        "many-agent-swarm",
        r#"item() { printf '{"id": "i%s", "title": "t%s", "outcome": "%s", "detail": "", "previous_end": null}' "$1" "$1" "$2"; }
case " $* " in
  *" --dry-run "*) dry=true ;;
  *) dry=false; printf '%s
' "$@" > "$HOME/recover-args" ;;
esac
limit=$(printf '%s
' "$@" | sed -n 's/^--limit=//p')
printf '{"dry_run": %s, "items": [' "$dry"
i=0
while [ "$i" -lt 1000 ]; do
  [ "$i" -gt 0 ] && printf ','
  if [ "$dry" = true ]; then item "$i" would_restart
  elif [ "$i" -lt "$limit" ]; then item "$i" up
  else item "$i" not_attempted; fi
  i=$((i+1))
done
printf ']}
'"#,
    );
    let (res, said) = rig.act_via(&many, &GroupSelection::All, Action::Recover { group: None });
    let ok = res.unwrap();
    let sent = std::fs::read_to_string(&args).unwrap();
    assert!(sent.lines().any(|l| l == "--limit=50"), "{sent}");
    assert_eq!(
        ok.message.as_deref(),
        Some("recover on nugget: 50 up, 950 more to restart: recover again")
    );
    assert!(!ok.warning);
    assert!(
        said[1].contains("restarting 50 of 1000 session(s)"),
        "{said:?}"
    );
    rig.assert_guarded();
}

#[test]
fn a_greeting_of_the_login_shell_is_skipped() {
    let rig = Rig::new();
    rig.fake.set("noise", true);
    let id = add_shell(&rig.remote, "sh1", None);
    assert_eq!(
        rig.msg(Action::Ack(id.clone())),
        "sh1 had nothing to acknowledge"
    );
    assert_eq!(
        rig.msg(Action::Rename {
            id,
            title: "two".into()
        }),
        "renamed to two"
    );
}

#[test]
fn hostile_titles() {
    let rig = Rig::new();
    let r = &rig.remote;
    let id = add_shell(r, "sh1", None);
    // a newline: refused there, as here
    let bad = "-it's \"q\"\nx";
    assert_eq!(
        rig.act(Action::Rename {
            id: id.clone(),
            title: bad.into()
        })
        .unwrap_err(),
        "nugget: title must not contain control characters"
    );
    let here = Env::new();
    let hid = add_shell(&here, "sh1", None);
    let e = here.run_fail(&["rename", "--", &hid, bad]);
    assert!(
        e.contains("title must not contain control characters"),
        "{e}"
    );
    // quotes, a leading `-`, shell syntax and non-ASCII: exactly that title
    for t in ["-it's \"q\" `x` $(y) ; \\ 日本 🎉", "--force", "-", "~"] {
        assert_eq!(
            rig.msg(Action::Rename {
                id: id.clone(),
                title: t.into()
            }),
            format!("renamed to {t}")
        );
        assert_eq!(get(r, t)["id"], id.as_str());
    }
    // and through `add` and `launch`
    let t = "-n 'x' \"y\"";
    rig.ok(Action::Add(add_req(r, Some(t), true)));
    assert!(live(&get(r, t)));
    rig.assert_guarded();
}

// ----- the same action here and there ----------------------------------------------------

/// The "here" side of [`here_and_there_end_up_alike`]: the TUI's own local
/// path (`runtime::perform_with`) in this process, on a private
/// installation. Its context is built from that installation's explicit
/// directories and private tmux socket ([`Env::ctx`]), and its `exe` (the
/// program hook commands and panes name) is the binary under test, never
/// `$AGENT_SWARM_BIN` of the environment this test runs in.
struct Here {
    env: Env,
    ctx: agent_swarm::core::Context,
}

impl Here {
    fn new(env: Env) -> Here {
        let mut ctx = env.ctx();
        ctx.exe = std::path::PathBuf::from(common::BIN);
        Here { env, ctx }
    }
}

/// An action's result with what differs by nature taken out: the
/// machine's name, and ids (as the titles they are on that side).
fn normalized(env: &Env, r: Result<ActionOk, String>) -> Result<Value, String> {
    let title = |id: &Option<String>| -> Value {
        match id {
            None => Value::Null,
            Some(id) => list(env)
                .into_iter()
                .find(|s| s["id"] == id.as_str())
                .map(|s| s["title"].clone())
                .unwrap_or_else(|| panic!("{id} is not a session there")),
        }
    };
    match r {
        Ok(ok) => Ok(serde_json::json!({
            "message": ok.message.map(|m| m.replace(" on nugget", "")),
            "warning": ok.warning,
            "select": title(&ok.select),
            "attach": title(&ok.attach),
        })),
        Err(e) => Err(e.strip_prefix("nugget: ").unwrap_or(&e).to_string()),
    }
}

/// Every session of `env` with what differs by nature taken out: ids
/// become titles (parent), paths are relative to its work directory,
/// running is "live" whichever live status it is in.
fn full_shape(env: &Env) -> Vec<Value> {
    let all = list(env);
    let title_of = |id: &Value| -> Value {
        all.iter()
            .find(|s| &s["id"] == id)
            .map(|s| s["title"].clone())
            .unwrap_or(id.clone())
    };
    let work = env.work.to_string_lossy().into_owned();
    let mut v: Vec<Value> = all
        .iter()
        .map(|s| {
            let path = s["path"].as_str().unwrap();
            serde_json::json!({
                "title": s["title"],
                "group": s["group"],
                "tool": s["tool"],
                "account": s["account"],
                "path": path.strip_prefix(work.as_str()).unwrap_or(path),
                "parent": title_of(&s["parent_id"]),
                "status": if live(s) { Value::from("live") } else { s["status"].clone() },
                "status_detail": if live(s) { Value::Null } else { s["status_detail"].clone() },
                "launch_gen": s["launch_gen"],
                "desired_running": s["desired_running"],
                "tool_session_id": s["tool_session_id"],
                "tool_resumable": s["tool_resumable"],
                "fork_from": s["fork_from"],
                "archived": !s["archived_at"].is_null(),
            })
        })
        .collect();
    v.sort_by_key(|s| s["title"].as_str().unwrap().to_string());
    v
}

/// The id of `title` from `env`'s store (no status pass, unlike
/// [`id_of`]: what was written into the store stays as it is).
fn stored_id(env: &Env, title: &str) -> String {
    env.db()
        .list_sessions(true)
        .unwrap()
        .into_iter()
        .find(|s| s.title == title)
        .unwrap_or_else(|| panic!("no {title:?} there"))
        .id
}

/// One action of [`here_and_there_end_up_alike`], made for one side from
/// that side's id of a title and its work directory.
type MakeAction = dyn Fn(&dyn Fn(&str) -> String, &str) -> Action;

fn groups(env: &Env) -> Vec<(Value, Value)> {
    env.json(&["group", "list"])
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["name"].clone(), g["session_count"].clone()))
        .collect()
}

/// Review X9: each action the remote form supports, carried out here
/// through the TUI's local path (`perform_with`) and there through
/// `perform`, gives the same result (message without the machine's name,
/// warning, what is selected and attached) and leaves the same sessions
/// (title, group, tool, account, path, parent, status, launch generation,
/// conversation, fork source). Not compared: a fork or a Claude session
/// started here (its hook commands would run in this process's
/// environment), and progress lines (worded per machine on purpose).
#[test]
fn here_and_there_end_up_alike() {
    let cfg = "[accounts.work]\nclaude_config_dir = \"~/.claude-work\"\n";
    let rig = Rig::with(Env::with_config(cfg), 10_000);
    let there = &rig.remote;
    let here = Here::new(Env::with_config(cfg));
    for env in [there, &here.env] {
        std::fs::create_dir_all(env.work.join("proj")).unwrap();
    }
    // `make` gets that side's id of a title and its work directory
    let step = |make: &MakeAction| -> Result<Value, String> {
        let hw = here.env.work.to_string_lossy().into_owned();
        let tw = there.work.to_string_lossy().into_owned();
        let h = make(&|t| stored_id(&here.env, t), &hw);
        let t = make(&|t| stored_id(there, t), &tw);
        let what = format!("{t:?}");
        let hr = agent_swarm::tui::runtime::perform_with(&here.ctx, h, &mut |_| {})
            .map_err(|e| e.to_string());
        let tr = rig.act(t);
        let (hr, tr) = (normalized(&here.env, hr), normalized(there, tr));
        assert_eq!(hr, tr, "{what}: here (left) and there (right)");
        assert_eq!(
            full_shape(&here.env),
            full_shape(there),
            "after {what}: here (left) and there (right)"
        );
        tr
    };
    let msg = |r: Result<Value, String>| r.unwrap()["message"].as_str().unwrap().to_string();
    let add = |title: &str, group: Option<&str>, tool: &str, start: bool| {
        let (title, group, tool) = (
            title.to_string(),
            group.map(str::to_string),
            tool.to_string(),
        );
        move |_: &dyn Fn(&str) -> String, w: &str| {
            Action::Add(AddRequest {
                path: w.to_string(),
                title: Some(title.clone()),
                group: group.clone(),
                tool: tool.clone(),
                account: None,
                start,
                parent: None,
            })
        }
    };

    assert_eq!(
        msg(step(&add("a", Some("g1"), "shell", false))),
        "created a"
    );
    assert_eq!(
        msg(step(&add("b", Some("g1"), "shell", true))),
        "created and started b"
    );
    // every field: account, parent, a path below the work directory
    assert_eq!(
        msg(step(&|id, w| {
            Action::Add(AddRequest {
                path: format!("{w}/proj"),
                title: Some("c".into()),
                group: None,
                tool: "claude".into(),
                account: Some("work".into()),
                start: false,
                parent: Some(id("a")),
            })
        })),
        "created c"
    );
    assert_eq!(
        msg(step(&add("k", Some("g1"), "claude", false))),
        "created k"
    );
    // k has a conversation to fork (the same hook on both sides, through
    // the command line of each)
    for env in [there, &here.env] {
        let o = env.hook(
            "SessionStart",
            &id_of(env, "k"),
            r#"{"session_id":"0a1b2c3d-1111-4222-8333-444455556666","source":"resume"}"#,
        );
        assert!(o.status.success(), "{o:?}");
    }
    assert_eq!(full_shape(&here.env), full_shape(there));

    assert_eq!(msg(step(&|id, _| Action::Start(id("a")))), "started a");
    assert_eq!(
        step(&|id, _| Action::Start(id("a"))).unwrap_err(),
        "session 'a' is already running"
    );
    assert_eq!(msg(step(&|id, _| Action::Restart(id("a")))), "restarted a");
    assert_eq!(msg(step(&|id, _| Action::Stop(id("b")))), "stopped b");
    let r = step(&|id, _| Action::StartThenAttach(id("b"))).unwrap();
    assert_eq!(r["attach"], "b");
    assert_eq!(
        msg(step(&|id, _| Action::Ack(id("a")))),
        "a had nothing to acknowledge"
    );
    // c has a finished turn to acknowledge: written into both stores as a
    // hook would (c never ran: no status pass would keep it)
    for env in [there, &here.env] {
        let db = env.db();
        let c = stored_id(env, "c");
        db.set_status(
            &c,
            agent_swarm::core::model::Status::Waiting,
            agent_swarm::core::model::StatusSource::Hook,
            Some("turn-complete"),
            1,
        )
        .unwrap();
    }
    assert_eq!(msg(step(&|id, _| Action::Ack(id("c")))), "acknowledged c");
    assert_eq!(
        msg(step(&|id, _| Action::Rename {
            id: id("b"),
            title: "-b 'two'".into(),
        })),
        "renamed to -b 'two'"
    );
    assert_eq!(
        msg(step(&|id, _| Action::Move {
            id: id("c"),
            group: Some("g2".into()),
        })),
        "moved c to g2"
    );
    assert_eq!(
        msg(step(&|id, _| Action::Move {
            id: id("c"),
            group: None,
        })),
        "c is now ungrouped"
    );
    msg(step(&|id, _| Action::Move {
        id: id("a"),
        group: Some("g2".into()),
    }));
    let fork = |title: Option<&str>, group: Option<Option<&str>>| {
        let (title, group) = (
            title.map(str::to_string),
            group.map(|g| g.map(str::to_string)),
        );
        move |id: &dyn Fn(&str) -> String, _: &str| {
            Action::Fork(ForkRequest {
                source: id("k"),
                title: title.clone(),
                group: group.clone(),
                start: false,
            })
        }
    };
    let r = step(&fork(None, None)).unwrap();
    assert_eq!(r["message"], "forked k as k-fork");
    assert_eq!(r["select"], "k-fork");
    assert_eq!(
        msg(step(&fork(Some("-f 'x'"), Some(None)))),
        "forked k as -f 'x'"
    );
    assert_eq!(
        msg(step(&fork(None, Some(Some("g4"))))),
        "forked k as k-fork"
    );
    assert_eq!(
        msg(step(&|_, _| Action::RenameGroup {
            from: Some("g1".into()),
            to: "g3".into(),
        })),
        "renamed group g1 to g3"
    );
    assert_eq!(
        msg(step(&|_, _| Action::RenameGroup {
            from: None,
            to: "adopted".into(),
        })),
        "moved the ungrouped sessions to group adopted"
    );
    assert_eq!(
        msg(step(&|_, _| Action::DeleteGroup("g2".into()))),
        "deleted group g2"
    );
    assert_eq!(msg(step(&|id, _| Action::Delete(id("c")))), "deleted c");

    // both tmux servers exit: a and b were meant to be running
    for env in [there, &here.env] {
        env.tmux(&["kill-server"]);
        common::wait_until("every session to be down", secs(10), || {
            !list(env).iter().any(live)
        });
    }
    assert_eq!(
        msg(step(&|_, _| Action::Recover { group: None })),
        "recover: 2 up"
    );
    assert_eq!(
        msg(step(&|_, _| Action::Recover { group: None })),
        "nothing to recover"
    );
    assert_eq!(groups(&here.env), groups(there));
    rig.assert_guarded();
}

// ----- the command line pieces this needs ------------------------------------------------

/// `rm` and `session ack` name the session; `launch` and `session fork`
/// print what they created also when its start failed, and exit 1.
#[test]
fn json_answers_name_the_session_and_report_a_failed_start() {
    let env = Env::new();
    let w = env.work.to_string_lossy().into_owned();
    let id = add_shell(&env, "one", None);
    let ack = env.json(&["session", "ack", &id]);
    assert_eq!(
        ack,
        serde_json::json!({ "acknowledged": false, "session": id, "title": "one" })
    );
    let rm = env.json(&["rm", &id]);
    assert_eq!(rm, serde_json::json!({ "removed": id, "title": "one" }));

    // launch: the start fails after the add
    break_tmux(&env, true);
    let o = env.output(&["--json", "launch", &w, "--title", "two", "--no-parent"]);
    assert_eq!(o.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["session"]["title"], "two");
    assert_eq!(v["message_sent"], false);
    let e = v["start_error"].as_str().unwrap();
    assert!(!e.is_empty());
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert_eq!(stderr.trim_end(), format!("agent-swarm: {e}"));
    // without --json: as before (the error only, exit 1)
    let o = env.output(&["launch", &w, "--title", "three", "--no-parent"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        o.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&o.stdout)
    );
    assert!(String::from_utf8_lossy(&o.stderr).starts_with("agent-swarm: "));

    // fork: the same
    let kid = env.json(&["add", &w, "--title", "kid", "-c", "claude"])["id"]
        .as_str()
        .unwrap()
        .to_string();
    let o = env.hook(
        "SessionStart",
        &kid,
        r#"{"session_id":"0a1b2c3d-1111-4222-8333-444455556666","source":"resume"}"#,
    );
    assert!(o.status.success());
    let o = env.output(&["--json", "session", "fork", &kid]);
    assert_eq!(o.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["title"], "kid-fork");
    assert_eq!(
        v["source"],
        serde_json::json!({ "id": kid, "title": "kid" })
    );
    assert!(v["start_error"].as_str().is_some_and(|e| !e.is_empty()));
    let stderr = String::from_utf8_lossy(&o.stderr);
    assert!(
        stderr.starts_with("agent-swarm: forked /kid as /kid-fork ("),
        "{stderr}"
    );
    assert!(stderr.contains(", but starting it failed: "), "{stderr}");
    let o = env.output(&["session", "fork", &kid]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    break_tmux(&env, false);

    // created, not started
    let l = list(&env);
    for t in ["two", "three", "kid-fork", "kid-fork-2"] {
        let s = l.iter().find(|s| s["title"] == t).unwrap();
        assert!(!live(s), "{s:#}");
    }
    // the successful forms carry the fields too
    let v = env.json(&["launch", &w, "--title", "four", "--no-parent"]);
    assert_eq!(v["start_error"], Value::Null);
    let v = env.json(&["session", "fork", &kid, "--no-start"]);
    assert_eq!(v["start_error"], Value::Null);
    assert_eq!(v["source"]["title"], "kid");
}

/// Whether a failure may have been carried out is part of its type, not
/// only of its text: a stale socket sent nothing; a command cut off after
/// its work may have done it.
#[test]
fn a_failure_says_in_its_type_whether_it_may_have_been_done() {
    let rig = Rig::new();
    let r = &rig.remote;
    let cut = rig.wrapped("cut-agent-swarm", "\"$AS\" \"$@\" >/dev/null; exit 255");
    let id = add_shell(r, "sh1", None);
    let (res, _) = rig.try_via(&cut, &GroupSelection::All, Action::Delete(id.clone()));
    let e = res.unwrap_err();
    assert!(e.maybe_done, "{e}");
    assert!(find(r, "sh1").is_none(), "{:#?}", list(r));
    // refused there: nothing done
    let (res, _) = rig.try_via(&rig.host, &GroupSelection::All, Action::Delete(id.clone()));
    let e = res.unwrap_err();
    assert!(e.message.starts_with("nugget: no session matches"), "{e}");
    assert!(!e.maybe_done, "{e}");
    // a stale socket: nothing sent
    let cp = rig.ssh.control_path(&rig.host).unwrap();
    std::fs::write(&cp, "stale").unwrap();
    let (res, _) = rig.try_via(&rig.host, &GroupSelection::All, Action::Delete(id));
    let e = res.unwrap_err();
    assert_eq!(e.message, "nugget is not connected");
    assert!(!e.maybe_done, "{e}");
    rig.assert_guarded();
}

/// A call that was started and then lost its connection may have reached
/// the other machine: it stays "may have been carried out", although the
/// error is the same `NotConnected` as for a call never sent (which the
/// executor tells apart by whether ssh was started at all).
#[test]
fn a_call_that_lost_its_connection_may_have_been_done() {
    let rig = Rig::new();
    let r = &rig.remote;
    let cp = rig.ssh.control_path(&rig.host).unwrap();
    // the connection goes while the command runs there
    let lost = rig.wrapped(
        "lost-agent-swarm",
        &format!(
            "\"$AS\" \"$@\" >/dev/null; rm -f {}; echo 'Connection closed by UNKNOWN port 65535' \
             >&2; exit 255",
            ssh_fixture::q(&cp.to_string_lossy())
        ),
    );
    let id = add_shell(r, "sh1", None);
    let (res, _) = rig.try_via(&lost, &GroupSelection::All, Action::Delete(id));
    let e = res.unwrap_err();
    assert!(e.maybe_done, "{e}");
    assert_eq!(
        e.message,
        "nugget is not connected; nugget may still have carried out `rm`: look at its list before \
         you repeat it"
    );
    assert!(find(r, "sh1").is_none(), "{:#?}", list(r));
    assert!(!cp.exists());
    rig.assert_guarded();
}

/// A greeting of the login shell before a refused `launch` (a path that
/// is not there) is no answer: nothing was created, and the failure says
/// only that machine's error.
#[test]
fn a_refused_launch_after_a_greeting_created_nothing() {
    let rig = Rig::new();
    rig.fake.set("noise", true);
    let r = &rig.remote;
    let mut req = add_req(r, Some("nope"), true);
    req.path = r.work.join("not-there").to_string_lossy().into_owned();
    let (res, _) = rig.try_via(&rig.host, &GroupSelection::All, Action::Add(req));
    let e = res.unwrap_err();
    assert!(!e.maybe_done, "{e}");
    assert!(
        e.message.starts_with("nugget: path ")
            && e.message
                .ends_with("No such file or directory (os error 2)"),
        "{e}"
    );
    assert!(list(r).is_empty(), "{:#?}", list(r));
    rig.assert_guarded();
}
