//! Actions on another machine's sessions from the TUI
//! (`docs/multi-machine.md` section 8.2) end to end: the real binary in a
//! pane of a PRIVATE tmux server, the fake `ssh` and a second private
//! installation playing the other machine (as in `tests/tui_hosts_e2e.rs`).
//! After each action the test looks at the other machine itself (its own
//! `list --json`) and at the viewer's config (the groups shown). Every ssh
//! call is checked: exactly one login (the connect key), every other call
//! guarded. No network, no real ssh, never the user's tmux.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/screen.rs"]
mod screen;
#[path = "common/ssh.rs"]
mod ssh_fixture;
#[path = "common/tui.rs"]
mod tui_term;

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{Env, secs};
use serde_json::Value;
use ssh_fixture::{FakeSsh, ShortDir, processes_with, ssh_toml};
use tui_term::{Host, WAIT};

/// The other machine: `getaway` (running) and `spare` in herald, a Claude
/// session `talker` with a conversation in herald, `else` in other,
/// `loose` ungrouped.
fn remote_env() -> Env {
    let r = Env::new();
    let w = r.work.to_string_lossy().into_owned();
    r.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    r.run(&["add", &w, "-t", "spare", "-g", "herald"]);
    r.run(&["add", &w, "-t", "else", "-g", "other"]);
    r.run(&["add", &w, "-t", "loose"]);
    let talker = r.json(&["add", &w, "-t", "talker", "-c", "claude", "-g", "herald"])["id"]
        .as_str()
        .unwrap()
        .to_string();
    let o = r.hook(
        "SessionStart",
        &talker,
        r#"{"session_id":"0a1b2c3d-1111-4222-8333-444455556666","source":"resume"}"#,
    );
    assert!(o.status.success());
    r.run(&["session", "start", "getaway"]);
    r
}

/// This machine (the viewer) with the fake ssh and machine nugget, its
/// group herald shown; a session `here` of its own.
struct Rig {
    remote: Env,
    fake: FakeSsh,
    viewer: Env,
    _rt: ShortDir,
}

fn rig(command_timeout_ms: u64) -> Rig {
    rig_polled(command_timeout_ms, 500)
}

/// [`rig`] with nugget polled every `interval_ms`.
fn rig_polled(command_timeout_ms: u64, interval_ms: u64) -> Rig {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let cfg = fake.ssh_config(command_timeout_ms);
    let rt = ShortDir::new();
    let nugget = format!(
        "[hosts.nugget]\nbin = \"~/bin/agent-swarm\"\ninterval_ms = {interval_ms}\n\
         groups = [\"herald\"]\n"
    );
    let mut viewer = Env::with_config(&format!("{}{nugget}", ssh_toml(&cfg)));
    viewer.runtime = rt.path().to_path_buf();
    let w = viewer.work.to_string_lossy().into_owned();
    viewer.run(&["add", &w, "-t", "here", "-g", "mine"]);
    Rig {
        remote,
        fake,
        viewer,
        _rt: rt,
    }
}

impl Rig {
    fn config_text(&self) -> String {
        std::fs::read_to_string(self.viewer.paths().config_file()).unwrap()
    }

    /// The `groups = [...]` line of `[hosts.nugget]`.
    fn shown(&self) -> String {
        self.config_text()
            .lines()
            .find(|l| l.starts_with("groups"))
            .unwrap_or("")
            .to_string()
    }

    /// The fake's calls, one each (a line that does not start with an
    /// option continues a text with a newline in the call before).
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

    /// Exactly one login (the connect key); every other call is a control
    /// command or carries the guard.
    fn assert_one_login_and_guarded(&self) {
        let mut opens = 0;
        for c in self.calls() {
            if c.contains(" -O check -- ") || c.contains(" -O exit -- ") {
                continue;
            }
            if c.contains("-o ControlMaster=yes ") {
                opens += 1;
                continue;
            }
            assert!(
                c.contains("-o ControlMaster=no -o ProxyCommand=false"),
                "a call without the guard: {c}"
            );
        }
        assert_eq!(opens, 1, "{:#?}", self.calls());
    }

    /// The fake's processes still running (of this test only: its own
    /// directory is in their command line).
    fn ssh_children(&self) -> Vec<String> {
        processes_with(&self.fake.binary.to_string_lossy())
    }

    /// A guard that ends the fake's processes when it goes, in every
    /// outcome of the test (an assertion that fails before
    /// [`Rig::kill_leftovers`] too).
    fn leftovers_guard(&self) -> KillFakes {
        KillFakes(self.fake.binary.to_string_lossy().into_owned())
    }

    /// End the fake's processes left running (a `hang` loops for ever once
    /// its caller is gone), by pid, and check that they are gone.
    fn kill_leftovers(&self) {
        kill_fakes(&self.fake.binary.to_string_lossy());
        let deadline = Instant::now() + secs(10);
        while !self.ssh_children().is_empty() {
            assert!(Instant::now() < deadline, "{:?}", self.ssh_children());
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn wait_gone(&self) {
        let deadline = Instant::now() + secs(10);
        while !self.ssh_children().is_empty() {
            assert!(Instant::now() < deadline, "{:?}", self.ssh_children());
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// End, by pid, the processes whose command line holds `binary` (the
/// fake ssh of one test; its `sleep` children end with it). Never asserts.
fn kill_fakes(binary: &str) {
    for line in processes_with(binary) {
        if let Some(pid) = line.split_whitespace().next() {
            let _ = Command::new("kill")
                .args(["-KILL", pid])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// Ends the fakes of a test when dropped (see [`Rig::leftovers_guard`]).
struct KillFakes(String);

impl Drop for KillFakes {
    fn drop(&mut self) {
        kill_fakes(&self.0);
    }
}

fn list(env: &Env) -> Vec<Value> {
    env.json(&["list", "--all"]).as_array().unwrap().clone()
}

fn find(env: &Env, title: &str) -> Option<Value> {
    list(env).into_iter().find(|s| s["title"] == title)
}

/// Wait until `title` on `env` satisfies `pred` (`None`: it is gone).
fn wait_session(env: &Env, title: &str, what: &str, pred: impl Fn(Option<&Value>) -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        let s = find(env, title);
        if pred(s.as_ref()) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{title}: {what}; now {s:#?}\nall: {:#?}",
            list(env)
        );
        std::thread::sleep(Duration::from_millis(150));
    }
}

fn status_is(want: &'static str) -> impl Fn(Option<&Value>) -> bool {
    move |s| s.is_some_and(|s| s["status"] == want)
}

fn live(s: Option<&Value>) -> bool {
    s.is_some_and(|s| {
        ["starting", "running", "waiting", "idle"].contains(&s["status"].as_str().unwrap_or(""))
    })
}

/// The list rows of a screen: the lines strictly between the one with
/// the preview divider's top (`┬`) and the first later one with its foot
/// (`┴`, in that column: a pane shown in the preview may draw one of its
/// own), each cut at that column. Never the status line or the footer
/// (a successful action's message there names the rows it made).
fn list_column(screen: &str) -> String {
    let lines: Vec<&str> = screen.lines().collect();
    let Some((top, col)) = lines
        .iter()
        .enumerate()
        .find_map(|(i, l)| Some((i, l.chars().position(|c| c == '┬')?)))
    else {
        return String::new();
    };
    lines[top + 1..]
        .iter()
        .take_while(|l| l.chars().nth(col) != Some('┴'))
        .map(|l| l.chars().take(col).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Wait until the `groups = [...]` line of `[hosts.nugget]` is `want`
/// (the store thread writes the file after the rows here may show it).
#[track_caller]
fn wait_shown(r: &Rig, want: &str) {
    let deadline = Instant::now() + WAIT;
    while r.shown() != want {
        assert!(Instant::now() < deadline, "want {want}, now {}", r.shown());
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Connect nugget (the one login) and wait for its herald sessions.
fn connect(host: &Host) {
    host.wait_for("nugget  not connected");
    host.select("nugget");
    host.keys(&["C"]);
    host.wait("its herald sessions", |s| {
        let l = list_column(s);
        l.contains("getaway") && l.contains("talker") && s.contains("nugget  connected")
    });
}

/// Clear the focused text field and type `text`.
fn retype(host: &Host, text: &str) {
    host.keys(&["C-u"]);
    host.text(text);
}

#[test]
fn tui_carries_out_every_action_on_another_machine() {
    let r = rig(10_000);
    let rem = &r.remote;
    let host = Host::start(&r.viewer, 160, 45, &[]);
    connect(&host);

    // stop, start, restart: there
    host.select("getaway");
    host.keys(&["x"]);
    wait_session(rem, "getaway", "stopped", status_is("stopped"));
    host.wait_for("stopped getaway");
    host.keys(&["s"]);
    wait_session(rem, "getaway", "running", live);
    host.wait_for("started getaway");
    host.keys(&["r"]);
    host.wait_for("restarted getaway");
    wait_session(rem, "getaway", "running again", live);

    // rename: there
    host.select("spare");
    host.keys(&["R"]);
    host.wait_for("Rename");
    retype(&host, "spare2");
    host.keys(&["Enter"]);
    wait_session(rem, "spare2", "renamed", |s| s.is_some());
    host.wait("its new title", |s| list_column(s).contains("spare2"));

    // move into a group not shown: there, and the selection follows
    host.select("spare2");
    host.keys(&["m"]);
    host.wait_for("Move");
    retype(&host, "moved");
    host.keys(&["Enter"]);
    wait_session(rem, "spare2", "moved", |s| {
        s.is_some_and(|s| s["group"] == "moved")
    });
    host.wait("the group shown", |s| {
        list_column(s).contains("moved") && list_column(s).contains("spare2")
    });
    wait_shown(&r, r#"groups = ["herald", "moved"]"#);

    // a new session: on the machine of the row, into a new group
    host.select("getaway");
    host.keys(&["n"]);
    let s = host.wait_for("Machine");
    assert!(s.contains("nugget"), "{s}");
    host.text("fresh");
    host.keys(&["Tab", "Tab"]);
    retype(&host, "newg");
    host.keys(&["Enter"]);
    wait_session(rem, "fresh", "created and started there", live);
    host.wait("its row", |s| list_column(s).contains("fresh"));
    wait_shown(&r, r#"groups = ["herald", "moved", "newg"]"#);
    assert!(find(&r.viewer, "fresh").is_none(), "not on this machine");
    // selected once it appeared
    host.wait("fresh selected", |_| host.selected().contains("fresh"));

    // a fork with options: into a new group, not started
    host.select("talker");
    host.keys(&["F"]);
    host.wait_for("Fork 'talker'");
    host.keys(&["Tab"]);
    retype(&host, "forks");
    host.keys(&["Tab", "Space", "Enter"]);
    wait_session(rem, "talker-fork", "forked there", |s| {
        s.is_some_and(|s| s["group"] == "forks" && s["status"] == "stopped")
    });
    host.wait("the fork's row", |s| list_column(s).contains("talker-fork"));
    wait_shown(&r, r#"groups = ["herald", "moved", "newg", "forks"]"#);

    // group rename there: the selection follows the name
    host.select("▾ forks");
    host.keys(&["R"]);
    host.wait_for("Rename group");
    retype(&host, "forked");
    host.keys(&["Enter"]);
    wait_session(rem, "talker-fork", "in the renamed group", |s| {
        s.is_some_and(|s| s["group"] == "forked")
    });
    host.wait("the renamed group", |s| list_column(s).contains("forked"));
    wait_shown(&r, r#"groups = ["herald", "moved", "newg", "forked"]"#);

    // group delete there: its name leaves the selection, and its session,
    // now ungrouped, stays shown (the ungrouped sessions are added)
    host.select("▾ forked");
    host.keys(&["d"]);
    host.wait_for("Delete the group 'forked'");
    host.keys(&["y"]);
    wait_session(rem, "talker-fork", "ungrouped", |s| {
        s.is_some_and(|s| s["group"].is_null())
    });
    wait_shown(&r, r#"groups = ["herald", "moved", "newg", ""]"#);

    // delete a session there
    host.select("fresh");
    host.keys(&["d"]);
    host.wait_for("Delete 'fresh'");
    host.keys(&["y"]);
    wait_session(rem, "fresh", "deleted", |s| s.is_none());
    // (with the list on screen: without it `list_column` is empty)
    host.wait("its row gone", |s| {
        s.contains('┬') && !list_column(s).contains("fresh")
    });

    // Enter on a stopped session there: start there, then attach there
    host.select("spare2");
    host.keys(&["Enter"]);
    host.wait_for("Start it and attach?");
    host.keys(&["y"]);
    host.wait("attached", |s| !s.contains("SESSIONS"));
    host.text("echo started-there-$((40+2))");
    host.keys(&["Enter"]);
    host.wait_for("started-there-42");
    host.keys(&["C-q"]);
    host.wait("back in the TUI", |s| s.contains("SESSIONS"));
    assert!(live(find(rem, "spare2").as_ref()));
    // (the calls for this session: earlier steps started others)
    let id = find(rem, "spare2").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let calls = r.calls();
    let start = calls
        .iter()
        .position(|c| c.contains("session start --") && c.contains(&id))
        .unwrap_or_else(|| panic!("no start of {id}: {calls:#?}"));
    let attach = calls
        .iter()
        .rposition(|c| c.contains("session attach --no-start --") && c.contains(&id))
        .unwrap_or_else(|| panic!("no attach to {id}: {calls:#?}"));
    assert!(start < attach, "{calls:#?}");

    // this machine's session was never touched
    let here = find(&r.viewer, "here").unwrap();
    assert_eq!(
        (here["group"].as_str(), here["status"].as_str()),
        (Some("mine"), Some("stopped"))
    );

    host.quit_and_check_restored();
    r.assert_one_login_and_guarded();
    r.wait_gone();
}

#[test]
fn tui_recovers_on_every_machine_and_the_new_dialog_offers_the_machines() {
    let r = rig(10_000);
    let rem = &r.remote;
    // a session here that should be running but is not
    r.viewer.run(&["session", "start", "here"]);
    let host = Host::start(&r.viewer, 160, 45, &[]);
    connect(&host);
    // getaway there dies behind its back; so does `here`
    let tmux_of = |env: &Env, t: &str| {
        find(env, t).unwrap()["tmux_session"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let g = tmux_of(rem, "getaway");
    assert!(rem.tmux(&["kill-session", "-t", &g]).status.success());
    let h = tmux_of(&r.viewer, "here");
    assert!(r.viewer.tmux(&["kill-session", "-t", &h]).status.success());
    let s = host.wait_for("(1 here, 1 on nugget)");
    assert!(s.contains("2 sessions to recover"), "{s}");
    host.keys(&["v"]);
    let s = host.wait_for("Recover sessions");
    assert!(s.contains("(1 here, 1 on nugget)"), "{s}");
    host.keys(&["y"]);
    wait_session(rem, "getaway", "recovered there", live);
    wait_session(&r.viewer, "here", "recovered here", live);
    host.wait("the banner gone", |s| !s.contains("to recover"));
    // recover there ran within its groups shown here
    let calls = r.calls();
    let rec = calls
        .iter()
        .find(|c| c.contains("recover --yes"))
        .unwrap_or_else(|| panic!("{calls:#?}"));
    assert!(rec.contains("--group=herald"), "{rec}");

    // the new-session dialog: this machine, or nugget (connected)
    host.select("here");
    host.keys(&["n"]);
    let s = host.wait_for("Machine");
    assert!(s.contains("local (this machine)"), "{s}");
    host.keys(&["BTab", "Right"]);
    let s = host.wait_for("Machine   ‹ nugget ›");
    assert!(!s.contains("local (this machine)"), "{s}");
    host.keys(&["Escape"]);

    // the connection goes: its rows offer nothing, a key says why
    host.select("nugget");
    host.keys(&["C"]);
    // (while the recover there is still in flight it asks first)
    let s = host.wait("disconnected, or asked first", |s| {
        s.contains("nugget  not connected") || s.contains("anyway?")
    });
    if s.contains("anyway?") {
        assert!(s.contains("still running"), "{s}");
        host.keys(&["y"]);
    }
    host.wait_for("nugget  not connected");
    host.select("getaway");
    host.keys(&["x"]);
    host.wait_for("nugget is not connected");
    std::thread::sleep(Duration::from_millis(500));
    assert!(live(find(rem, "getaway").as_ref()));

    host.quit_and_check_restored();
    r.assert_one_login_and_guarded();
    r.wait_gone();
}

/// The harness: a terminal that is dropped has waited for its TUI to end.
/// The TUI quits by itself when its terminal goes (a hang-up) and writes on
/// the way (the groups to save, its machines' cache): one still running
/// after a test removed its directories would create them again, and leave
/// them behind in /tmp.
#[test]
fn a_dropped_terminal_leaves_no_tui_running() {
    let r = rig(10_000);
    let _fakes = r.leftovers_guard();
    let host = Host::start(&r.viewer, 200, 45, &[]);
    connect(&host);
    let pid = host.tui_pid();
    assert!(common::process_alive(pid), "the TUI is {pid}");
    drop(host);
    assert!(
        !common::process_alive(pid),
        "the TUI ({pid}) still runs after its terminal was dropped"
    );
    r.kill_leftovers();
}

/// The busy text of `title`'s row in the list (`stopping…`).
fn row_busy(screen: &str, title: &str, busy: &str) -> bool {
    list_column(screen)
        .lines()
        .any(|l| l.contains(title) && l.contains(busy))
}

#[test]
fn a_hung_machine_holds_up_nothing_here_and_quitting_is_bounded() {
    // a long limit for the hung call (the stop's: this plus the status
    // pass's allowance, 30 s): a bound below it shows that nothing waited
    // for it
    let r = rig(20_000);
    let _fakes = r.leftovers_guard();
    let host = Host::start(&r.viewer, 160, 45, &[]);
    connect(&host);
    // every command call there hangs from now on (as a hung machine does;
    // `-O check` is still answered by the local connection process)
    r.fake.set("hang-run", true);
    host.select("getaway");
    host.keys(&["x"]);
    host.wait("the stop sent", |s| row_busy(s, "getaway", "stopping…"));
    let deadline = Instant::now() + WAIT;
    while !r.calls().iter().any(|c| c.contains("session stop --")) {
        assert!(Instant::now() < deadline, "{:#?}", r.calls());
        std::thread::sleep(Duration::from_millis(50));
    }
    // this machine's actions go on meanwhile, at once
    host.select("here");
    host.keys(&["R"]);
    host.wait_for("Rename");
    retype(&host, "here2");
    let t = Instant::now();
    host.keys(&["Enter"]);
    let s = host.wait("its new title", |s| list_column(s).contains("here2"));
    let took = t.elapsed();
    assert!(took < secs(4), "the rename here took {took:?}");
    assert!(find(&r.viewer, "here2").is_some());
    // the stop there is still hanging: its row is still busy
    assert!(row_busy(&s, "getaway", "stopping…"), "{s}");
    assert!(live(find(&r.remote, "getaway").as_ref()));
    // quit while it still hangs: within the shutdown's bound (3 s) and a
    // margin, far below the hung call's limit
    let s = host.capture();
    assert!(row_busy(&s, "getaway", "stopping…"), "{s}");
    let t = Instant::now();
    host.keys(&["q"]);
    let s = host.wait_for("TUI-EXITED");
    let took = t.elapsed();
    assert!(s.contains("TUI-EXITED rc=0"), "{s}");
    assert!(took < secs(5), "quitting took {took:?}");
    // the hung calls' ssh children were ended with it (the commands there
    // go on; here nothing is left waiting for them)
    let deadline = Instant::now() + secs(2);
    while !r.ssh_children().is_empty() {
        assert!(Instant::now() < deadline, "left: {:?}", r.ssh_children());
        std::thread::sleep(Duration::from_millis(50));
    }
    r.fake.set("hang-run", false);
    r.kill_leftovers();
    r.assert_one_login_and_guarded();
}

/// Holds the config's lock until dropped, as another agent-swarm writing
/// the config would.
struct ConfigLock {
    _file: std::fs::File,
}

/// Take the config's lock (exclusive, at once or the test fails): the
/// flock on `lock`, the lock file every writer of the config takes
/// (`Paths::config_lock_file`, `config::lock_config`).
fn hold_config_lock(lock: &std::path::Path) -> ConfigLock {
    use rustix::fs::{FlockOperation, flock};
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock)
        .unwrap();
    flock(&file, FlockOperation::NonBlockingLockExclusive).unwrap();
    ConfigLock { _file: file }
}

/// Move `spare` into the group `moved`, which is not shown, while every
/// command call there hangs: the move stays in flight, the groups it would
/// show are not saved yet.
fn move_in_flight(r: &Rig, host: &Host) {
    r.fake.set("hang-run", true);
    host.select("spare");
    host.keys(&["m"]);
    host.wait_for("Move");
    retype(host, "moved");
    host.keys(&["Enter"]);
    let deadline = Instant::now() + WAIT;
    while !r.calls().iter().any(|c| c.contains("group move --")) {
        assert!(Instant::now() < deadline, "{:#?}", r.calls());
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(r.shown(), r#"groups = ["herald"]"#);
}

/// Closing a terminal window can deliver SIGHUP twice in a few
/// milliseconds (the shell passes it on to its jobs, then the kernel sends
/// it to the foreground process group). The second one is not somebody
/// asking twice: the quit started by the first still hands the saves of
/// the actions in flight to the store thread, which waits for the config
/// lock and writes them before the program ends.
#[test]
fn a_second_hangup_during_the_quit_keeps_the_saves_made_at_quit() {
    let r = rig(10_000);
    let _fakes = r.leftovers_guard();
    let host = Host::start(&r.viewer, 160, 45, &[]);
    connect(&host);
    move_in_flight(&r, &host);
    // the store thread will have to wait for the lock
    let lock = hold_config_lock(&r.viewer.paths().config_lock_file());
    let pid = host.tui_pid();
    assert!(Host::signal(pid, "HUP"), "the first hang-up");
    std::thread::sleep(Duration::from_millis(100));
    assert!(Host::signal(pid, "HUP"), "the second hang-up");
    std::thread::sleep(Duration::from_millis(500));
    // the save waits for the lock this test holds (the program's own)
    assert_eq!(r.shown(), r#"groups = ["herald"]"#);
    drop(lock);
    let s = host.wait_for("TUI-EXITED");
    assert!(s.contains("TUI-EXITED rc=129"), "{s}");
    assert!(s.contains("TTY-RESTORED"), "{s}");
    // the move's follow, saved at the quit
    assert_eq!(r.shown(), r#"groups = ["herald", "moved"]"#);
    r.fake.set("hang-run", false);
    r.kill_leftovers();
    r.assert_one_login_and_guarded();
}

/// An action there that succeeds, one that fails there, and one whose
/// call times out: each said on the status line, the last one with the
/// warning that it may still have been carried out there.
#[test]
fn an_action_there_succeeds_fails_or_times_out_and_the_status_line_says_which() {
    // (polled rarely: a row stays while the test removes its session
    // there behind this TUI's back. Every action there still ends with a
    // fetch of its own: the stop's has to have landed before the session
    // goes, or it could take the row away under the selection.)
    let r = rig_polled(4_000, 600_000);
    let _fakes = r.leftovers_guard();
    let host = Host::start(&r.viewer, 200, 45, &[]);
    connect(&host);
    // succeeds
    host.select("getaway");
    host.keys(&["x"]);
    wait_session(&r.remote, "getaway", "stopped", status_is("stopped"));
    let s = host.wait_for("stopped getaway");
    assert!(!s.contains("failed"), "{s}");
    // the stop's own fetch has landed (only a fetch changes the row), and
    // no other comes for 600 s
    host.wait("getaway's row stopped", |s| {
        list_column(s)
            .lines()
            .any(|l| l.contains("getaway") && l.contains('■'))
    });
    // fails there: refused, nothing done
    host.select("spare");
    let id = find(&r.remote, "spare").unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    r.remote.run(&["rm", "--force", "spare"]);
    host.keys(&["x"]);
    let s = host.wait_for("stop spare failed: nugget: no session matches");
    assert!(s.contains(&id), "{s}");
    assert!(!s.contains("may still"), "{s}");
    // times out (every command call there hangs; the ack's limit is the
    // command timeout, 4 s): it may still have been carried out there
    r.fake.set("hang-run", true);
    host.select("getaway");
    let t = Instant::now();
    host.keys(&["a"]);
    let s = host.wait_for("timed out after 4000 ms");
    let took = t.elapsed();
    assert!(took >= Duration::from_secs(4), "{took:?}: {s}");
    let line = s.lines().find(|l| l.contains("timed out")).unwrap();
    assert!(
        line.contains("acknowledge getaway failed: ssh run to nugget"),
        "{line}"
    );
    assert!(
        line.contains("(killed); nugget may still have carried out `session ack`"),
        "{line}"
    );
    r.fake.set("hang-run", false);
    host.quit_and_check_restored();
    r.kill_leftovers();
    r.assert_one_login_and_guarded();
}

/// However the TUI is ended (`q`, SIGTERM, SIGHUP) while an action there
/// is still in flight, the groups that action would show are saved before
/// the program ends, the hung call is ended with it, and the terminal is
/// restored.
#[test]
fn a_quit_with_an_action_in_flight_saves_its_groups_however_it_comes() {
    for (how, rc) in [("q", 0), ("TERM", 143), ("HUP", 129)] {
        let r = rig(10_000);
        let _fakes = r.leftovers_guard();
        let host = Host::start(&r.viewer, 160, 45, &[]);
        connect(&host);
        move_in_flight(&r, &host);
        if how == "q" {
            // (the dialog waits for the action's answer: closed first, the
            // action stays in flight)
            host.keys(&["Escape"]);
            host.wait("the dialog closed", |s| !s.contains("Move to group"));
            host.keys(&["q"]);
        } else {
            assert!(Host::signal(host.tui_pid(), how), "kill -{how}");
        }
        let s = host.wait_for("TUI-EXITED");
        assert!(s.contains(&format!("TUI-EXITED rc={rc}")), "{how}: {s}");
        assert!(s.contains("TTY-RESTORED"), "{how}: {s}");
        assert_eq!(
            r.shown(),
            r#"groups = ["herald", "moved"]"#,
            "{how}: {}",
            r.config_text()
        );
        // the hung call's ssh child went with the TUI
        let deadline = Instant::now() + secs(5);
        while !r.ssh_children().is_empty() {
            assert!(
                Instant::now() < deadline,
                "{how}: left {:?}",
                r.ssh_children()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        r.fake.set("hang-run", false);
        r.kill_leftovers();
        r.assert_one_login_and_guarded();
    }
}

/// With `[ssh] channel` (the default outside these fixtures) the TUI's
/// polls, previews and actions on another machine all go through one
/// long-lived `api serve` there: one guarded ssh call for all of them, and
/// nothing of it is left after the quit.
#[test]
fn with_the_channel_polls_previews_and_actions_share_one_call() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let mut cfg = fake.ssh_config(10_000);
    cfg.channel = true;
    let rt = ShortDir::new();
    let nugget = "[hosts.nugget]\nbin = \"~/bin/agent-swarm\"\ninterval_ms = 500\n\
                  groups = [\"herald\"]\n";
    let mut viewer = Env::with_config(&format!("{}{nugget}", ssh_toml(&cfg)));
    viewer.runtime = rt.path().to_path_buf();
    let r = Rig {
        remote,
        fake,
        viewer,
        _rt: rt,
    };
    let _guard = r.leftovers_guard();
    let rem = &r.remote;
    let host = Host::start(&r.viewer, 160, 45, &[]);
    connect(&host);

    // actions: there, as without the channel
    host.select("getaway");
    host.keys(&["x"]);
    wait_session(rem, "getaway", "stopped", status_is("stopped"));
    host.wait_for("stopped getaway");
    host.keys(&["s"]);
    wait_session(rem, "getaway", "running", live);
    host.wait_for("started getaway");
    // a preview of the running session there was asked for and several
    // polls ran meanwhile
    std::thread::sleep(Duration::from_millis(1500));

    let calls = r.calls();
    let with = |needle: &str| calls.iter().filter(|c| c.contains(needle)).count();
    assert_eq!(with("api serve"), 1, "{calls:#?}");
    assert_eq!(with("api snapshot"), 0, "{calls:#?}");
    assert_eq!(with("session"), 0, "{calls:#?}");
    r.assert_one_login_and_guarded();

    host.quit_and_check_restored();
    r.wait_gone();
}

/// With the channel, opening a session on another machine uses the attach
/// kept ready there (`api standby`, started when the machine answered):
/// no `session attach` call is made when the person presses Enter, a new
/// one is made ready afterwards, and none is left after the quit.
#[test]
fn opening_a_session_there_uses_the_attach_kept_ready() {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let mut cfg = fake.ssh_config(10_000);
    cfg.channel = true;
    let rt = ShortDir::new();
    let nugget = "[hosts.nugget]\nbin = \"~/bin/agent-swarm\"\ninterval_ms = 500\n\
                  groups = [\"herald\"]\n";
    let mut viewer = Env::with_config(&format!("{}{nugget}", ssh_toml(&cfg)));
    viewer.runtime = rt.path().to_path_buf();
    let r = Rig {
        remote,
        fake,
        viewer,
        _rt: rt,
    };
    let _guard = r.leftovers_guard();
    let rem = &r.remote;
    let host = Host::start(&r.viewer, 160, 45, &[]);
    connect(&host);
    let standbys = || {
        r.calls()
            .iter()
            .filter(|c| c.contains("api standby"))
            .count()
    };
    common::wait_until("a standby", secs(20), || standbys() >= 1);
    // (it says that it is ready a moment after it was started)
    std::thread::sleep(Duration::from_millis(1000));

    assert!(live(find(rem, "getaway").as_ref()));
    host.select("getaway");
    host.keys(&["Enter"]);
    host.wait("attached", |s| !s.contains("SESSIONS"));
    host.text("echo through-standby-$((40+2))");
    host.keys(&["Enter"]);
    host.wait_for("through-standby-42");
    host.keys(&["C-q"]);
    host.wait("back in the TUI", |s| s.contains("SESSIONS"));

    let calls = r.calls();
    assert!(
        !calls.iter().any(|c| c.contains("session attach")),
        "{calls:#?}"
    );
    // the next one is made ready once the machine answers again
    common::wait_until("the next standby", secs(20), || standbys() >= 2);
    r.assert_one_login_and_guarded();

    host.quit_and_check_restored();
    r.wait_gone();
}
