//! The TUI with another machine (`docs/multi-machine.md` section 8.1, step
//! 2B) end to end: the real binary in a pane of a PRIVATE tmux server (its
//! terminal, as in `tests/tui_e2e.rs`), the fake `ssh` and a second
//! private installation playing the other machine (as in
//! `tests/host_fake.rs`). No network, no real ssh, never the user's tmux.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/screen.rs"]
mod screen;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agent_swarm::core::ssh::{Remote, Ssh};
use common::{BIN, Env, secs};
use ssh_fixture::{FakeSsh, ShortDir, processes_with, ssh_toml};

static HOSTS: AtomicUsize = AtomicUsize::new(0);

/// Generous: the machine running the tests may be heavily loaded.
const WAIT: Duration = Duration::from_secs(30);

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A private tmux server whose single pane is the TUI's terminal.
struct Host {
    socket: String,
}

impl Host {
    fn start(env: &Env, w: u16, h: u16, args: &[&str]) -> Host {
        let n = HOSTS.fetch_add(1, Ordering::SeqCst);
        let socket = format!("agent-swarm-tuihosts-{}-{n}", std::process::id());
        let mut script = String::from("#!/bin/sh\n");
        for (k, v) in env.cmd().get_envs() {
            let k = k.to_string_lossy();
            match v {
                Some(v) => {
                    script.push_str(&format!("export {k}={}\n", sh_quote(&v.to_string_lossy())))
                }
                None => script.push_str(&format!("unset {k}\n")),
            }
        }
        script.push_str("export TERM=xterm-256color\n");
        script.push_str("before=$(stty -g)\n");
        let mut cmdline = sh_quote(BIN);
        for a in args {
            cmdline.push(' ');
            cmdline.push_str(&sh_quote(a));
        }
        script.push_str(&format!("{cmdline}\nrc=$?\nafter=$(stty -g)\n"));
        script.push_str(
            "if [ \"$before\" = \"$after\" ]; then echo TTY-RESTORED; else echo TTY-CHANGED; fi\n",
        );
        script.push_str("echo \"TUI-EXITED rc=$rc\"\nexec sleep 600\n");
        let path = env.root.path().join(format!("tui-{n}.sh"));
        std::fs::write(&path, script).unwrap();
        let host = Host { socket };
        let o = host.tmux(&[
            "new-session",
            "-d",
            "-s",
            "tui",
            "-x",
            &w.to_string(),
            "-y",
            &h.to_string(),
            "/bin/sh",
            &path.to_string_lossy(),
        ]);
        assert!(
            o.status.success(),
            "starting the host tmux failed: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        host
    }

    fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .arg("-f")
            .arg("/dev/null")
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn capture(&self) -> String {
        String::from_utf8_lossy(&self.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout)
            .into_owned()
    }

    fn selected(&self) -> String {
        let s =
            String::from_utf8_lossy(&self.tmux(&["capture-pane", "-p", "-e", "-t", "tui"]).stdout)
                .into_owned();
        screen::selected_row(&s)
    }

    fn keys(&self, keys: &[&str]) {
        let mut args = vec!["send-keys", "-t", "tui"];
        args.extend_from_slice(keys);
        assert!(self.tmux(&args).status.success(), "send-keys {keys:?}");
    }

    fn text(&self, s: &str) {
        assert!(
            self.tmux(&["send-keys", "-t", "tui", "-l", s])
                .status
                .success()
        );
    }

    fn wait<F: Fn(&str) -> bool>(&self, what: &str, pred: F) -> String {
        let deadline = Instant::now() + WAIT;
        let mut last = String::new();
        while Instant::now() < deadline {
            last = self.capture();
            if pred(&last) {
                return last;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("timed out waiting for {what}; screen:\n{last}");
    }

    fn wait_for(&self, needle: &str) -> String {
        self.wait(needle, |s| s.contains(needle))
    }

    /// Move down (from the top) until the selected row contains `title`.
    /// Each key waits for the selection to move (no overshooting on a slow
    /// machine).
    fn select(&self, title: &str) {
        let first = self.selected();
        self.keys(&["g"]);
        // (at the top already, or moved there)
        self.settle(&first);
        let deadline = Instant::now() + WAIT;
        loop {
            let now = self.selected();
            if now.contains(title) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "cannot select {title}:\n{}",
                self.capture()
            );
            self.keys(&["j"]);
            self.settle(&now);
        }
    }

    /// The line of the screen marked `▶` (the group picker's selection).
    fn marked(&self) -> String {
        self.capture()
            .lines()
            .find(|l| l.contains('▶'))
            .unwrap_or("")
            .to_string()
    }

    /// Move down in the group picker until its marked line contains
    /// `line`. Each key waits for the mark to move (no overshooting on a
    /// slow machine).
    fn mark(&self, line: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let now = self.marked();
            if now.contains(line) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "cannot mark {line}:\n{}",
                self.capture()
            );
            self.keys(&["Down"]);
            let moved = Instant::now() + Duration::from_secs(2);
            while self.marked() == now && Instant::now() < moved {
                std::thread::sleep(Duration::from_millis(30));
            }
        }
    }

    /// Wait (briefly) for the selected row to differ from `before`.
    fn settle(&self, before: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.selected() == before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn display(&self, fmt: &str) -> String {
        String::from_utf8_lossy(
            &self
                .tmux(&["display-message", "-p", "-t", "tui", fmt])
                .stdout,
        )
        .trim()
        .to_string()
    }

    fn quit_and_check_restored(&self) {
        self.keys(&["q"]);
        let s = self.wait_for("TUI-EXITED");
        assert!(s.contains("TUI-EXITED rc=0"), "{s}");
        assert!(s.contains("TTY-RESTORED"), "stty settings changed:\n{s}");
        assert_eq!(self.display("#{alternate_on}"), "0");
        assert_eq!(self.display("#{cursor_flag}"), "1");
    }
}

impl Host {
    /// The processes running under the pane's script: the TUI, while it
    /// runs.
    fn pane_children(&self) -> Vec<u32> {
        self.display("#{pane_pid}")
            .parse()
            .map(common::children_of)
            .unwrap_or_default()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // The TUI quits by itself when its terminal goes (a hang-up), and
        // writes on the way: the groups to save, its machines' cache. Wait
        // for it to end, or it writes into directories the test has
        // removed by then, which creates them again.
        let tui = self.pane_children();
        let _ = self.tmux(&["kill-server"]);
        common::wait_gone(&tui, Duration::from_secs(10));
        let uid = {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata("/proc/self")
                .map(|m| m.uid())
                .unwrap_or(0)
        };
        let base = std::env::var_os("TMUX_TMPDIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let _ = std::fs::remove_file(base.join(format!("tmux-{uid}")).join(&self.socket));
    }
}

/// The other machine: `getaway` (running) and `shell` in herald, `else`
/// in other, `loose` ungrouped.
fn remote_env() -> Env {
    let r = Env::new();
    let w = r.work.to_string_lossy().into_owned();
    r.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    r.run(&["add", &w, "-t", "shell", "-g", "herald"]);
    r.run(&["add", &w, "-t", "else", "-g", "other"]);
    r.run(&["add", &w, "-t", "loose"]);
    r.run(&["session", "start", "getaway"]);
    r
}

/// This machine (the viewer) with the fake ssh and machine nugget.
struct Rig {
    remote: Env,
    fake: FakeSsh,
    viewer: Env,
    rt: ShortDir,
}

const NUGGET: &str = "[hosts.nugget]\nbin = \"~/bin/agent-swarm\"\ninterval_ms = 500\n";

fn rig() -> Rig {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let cfg = fake.ssh_config(10_000);
    let rt = ShortDir::new();
    let mut viewer = Env::with_config(&format!("{}{NUGGET}", ssh_toml(&cfg)));
    viewer.runtime = rt.path().to_path_buf();
    Rig {
        remote,
        fake,
        viewer,
        rt,
    }
}

impl Rig {
    fn control_path(&self) -> PathBuf {
        let cfg = agent_swarm::core::Config::load(&self.viewer.paths().config_file()).unwrap();
        let ssh = Ssh::new(&cfg.ssh, self.rt.path());
        ssh.control_path(&Remote::from_config(&cfg, "nugget").unwrap())
            .unwrap()
    }

    fn openers(&self) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| c.contains("ControlMaster=yes"))
            .count()
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.viewer.paths().config_file()).unwrap()
    }

    /// Worker ssh children still running (of this test's fake).
    fn ssh_children(&self) -> Vec<String> {
        processes_with(&self.fake.binary.to_string_lossy())
    }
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

fn footer(screen: &str) -> String {
    screen
        .lines()
        .rfind(|l| l.contains("quit"))
        .unwrap_or("")
        .to_string()
}

#[test]
fn tui_connects_another_machine_picks_its_groups_previews_and_attaches() {
    let r = rig();
    r.remote
        .run(&["session", "send", "getaway", "echo remote-marker-$((6*7))"]);
    r.remote
        .wait_output("getaway", "remote-marker-42", secs(10));
    let host = Host::start(&r.viewer, 150, 40, &[]);
    // listed, not connected; nothing is called by itself
    let s = host.wait_for("nugget  not connected · ⏎ connects");
    assert!(s.contains("▾ local"), "{s}");
    assert_eq!(r.openers(), 0, "{:?}", r.fake.calls());

    // Enter on its row connects it; with no groups chosen the picker opens
    host.select("nugget");
    host.keys(&["Enter"]);
    let s = host.wait_for("all groups, also new ones");
    assert!(s.contains("Choose which groups"), "{s}");
    assert!(s.contains("herald  2"), "{s}");
    assert!(s.contains("other  1"), "{s}");
    assert!(s.contains("(ungrouped)  1"), "{s}");
    let s = host.wait_for("nugget  connected");
    assert!(
        !list_column(&s).contains("getaway"),
        "nothing chosen yet: {s}"
    );
    // tick herald, save
    host.mark("▶ [ ] herald");
    host.keys(&["Space"]);
    host.wait_for("▶ [x] herald");
    host.keys(&["Enter"]);
    let s = host.wait("its herald sessions", |s| {
        let l = list_column(s);
        l.contains("getaway") && l.contains("shell")
    });
    let l = list_column(&s);
    assert!(!l.contains("else") && !l.contains("loose"), "{s}");
    // (the store thread writes the file; the rows may show first)
    let deadline = Instant::now() + WAIT;
    while !r.config_text().contains("groups = [\"herald\"]") {
        assert!(Instant::now() < deadline, "{}", r.config_text());
        std::thread::sleep(Duration::from_millis(100));
    }
    // the header counts it: getaway runs there
    assert!(
        s.lines().next().unwrap_or("").contains("■ 1 stopped"),
        "{s}"
    );

    // its preview: that machine's pane
    host.select("getaway");
    host.wait_for("remote-marker-42");

    // Enter attaches over the connection; C-q detaches back
    host.keys(&["Enter"]);
    host.wait("attached", |s| {
        !s.contains("SESSIONS") && !s.contains("PREVIEW")
    });
    host.text("echo attached-remote-$((40+2))");
    host.keys(&["Enter"]);
    host.wait_for("attached-remote-42");
    host.keys(&["C-q"]);
    let s = host.wait("back in the TUI", |s| s.contains("SESSIONS"));
    assert!(s.contains("nugget  connected"), "{s}");
    // the attach went through the shared connection, never a login
    let calls = r.fake.calls();
    let attach = calls
        .iter()
        .find(|c| c.contains("session attach --no-start --"))
        .unwrap_or_else(|| panic!("{calls:?}"));
    assert!(attach.contains("-tt"), "{attach}");
    assert!(
        attach.contains("ControlMaster=no -o ProxyCommand=false"),
        "{attach}"
    );
    assert!(attach.contains("BatchMode=yes"), "{attach}");
    // (no call ever went around the shared connection)
    assert!(
        calls.iter().all(|c| !c.contains("ControlPath=none")),
        "{calls:?}"
    );
    assert_eq!(r.openers(), 1, "{calls:?}");
    // what was typed shows in the preview
    host.wait_for("attached-remote-42");

    // the connection goes away: lost, and nothing logs in again
    std::fs::remove_file(r.control_path()).unwrap();
    let s = host.wait_for("⚠ connection lost");
    assert!(s.contains("⏎ reconnects"), "{s}");
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(r.openers(), 1, "{:?}", r.fake.calls());
    // its rows stay, dimmed, as of what was known
    let s = host.wait_for("as of");
    assert!(list_column(&s).contains("getaway"), "{s}");
    assert!(
        !s.lines().next().unwrap_or("").contains("stopped"),
        "not counted: {s}"
    );

    host.quit_and_check_restored();
    // the workers are gone with it: no ssh child of theirs is left
    let deadline = Instant::now() + secs(10);
    while !r.ssh_children().is_empty() {
        assert!(Instant::now() < deadline, "{:?}", r.ssh_children());
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn tui_reopens_with_the_saved_groups_and_folds() {
    let r = rig();
    // groups chosen already: no picker; the cache of a first run shows
    std::fs::write(
        r.viewer.paths().config_file(),
        r.config_text().replace(
            "interval_ms = 500\n",
            "interval_ms = 500\ngroups = [\"other\"]\n",
        ),
    )
    .unwrap();
    let host = Host::start(&r.viewer, 150, 40, &[]);
    host.wait_for("nugget  not connected");
    host.select("nugget");
    host.keys(&["C"]);
    let s = host.wait("its other group", |s| list_column(s).contains("else"));
    assert!(!s.contains("all groups, also new ones"), "{s}");
    assert!(!list_column(&s).contains("getaway"), "{s}");
    // fold its row: kept for the next start
    host.select("nugget");
    host.keys(&["h"]);
    host.wait_for("▸ nugget");
    // C disconnects
    host.keys(&["C"]);
    host.wait_for("nugget  not connected");
    host.quit_and_check_restored();
    drop(host);

    // the next start: folded, its last answer shown dimmed (the cache)
    let host = Host::start(&r.viewer, 150, 40, &[]);
    let s = host.wait_for("▸ nugget  not connected");
    assert!(!list_column(&s).contains("else"), "folded: {s}");
    host.select("nugget");
    host.keys(&["l"]);
    let s = host.wait("cached rows", |s| list_column(s).contains("else"));
    assert!(s.contains("as of"), "{s}");
    host.quit_and_check_restored();
}

#[test]
fn tui_with_g_or_without_hosts_shows_no_machines() {
    // -g: one group of this machine only, no workers
    let r = rig();
    let w = r.viewer.work.to_string_lossy().into_owned();
    r.viewer.run(&["add", &w, "-t", "here", "-g", "mine"]);
    let host = Host::start(&r.viewer, 120, 30, &["-g", "mine"]);
    let s = host.wait("the list", |s| s.contains("here") && s.contains("tmux"));
    assert!(!s.contains("nugget"), "{s}");
    assert!(!s.contains("▾ local"), "{s}");
    assert!(!footer(&s).contains("connect"), "{s}");
    host.keys(&["C"]);
    host.keys(&["p"]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(!host.capture().contains("nugget"));
    host.quit_and_check_restored();
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());

    // no [hosts]: as always
    let env = Env::new();
    let w = env.work.to_string_lossy().into_owned();
    env.run(&["add", &w, "-t", "alone"]);
    let host = Host::start(&env, 120, 30, &[]);
    let s = host.wait("the list", |s| s.contains("alone") && s.contains("tmux"));
    assert!(!s.contains("▾ local"), "{s}");
    assert!(!footer(&s).contains("connect"), "{s}");
    assert!(!footer(&s).contains("groups"), "{s}");
    host.keys(&["?"]);
    let s = host.wait_for("Key bindings");
    assert!(!s.contains("Connect / disconnect"), "{s}");
    host.keys(&["Escape"]);
    host.quit_and_check_restored();
}

#[test]
fn tui_attach_to_a_session_stopped_there_says_it_is_not_running() {
    let r = rig();
    // groups chosen; polled so rarely that its rows stay stale here
    std::fs::write(
        r.viewer.paths().config_file(),
        r.config_text().replace(
            "interval_ms = 500\n",
            "interval_ms = 600000\ngroups = [\"herald\"]\n",
        ),
    )
    .unwrap();
    let host = Host::start(&r.viewer, 150, 40, &[]);
    host.wait_for("nugget  not connected");
    host.select("nugget");
    host.keys(&["C"]);
    host.wait("its herald sessions", |s| {
        list_column(s).contains("getaway")
    });
    host.select("getaway");
    // stopped there; this TUI does not know yet (its row still runs)
    r.remote.run(&["session", "stop", "getaway"]);
    host.keys(&["Enter"]);
    // the status line's own text for this failed attach (the preview pane
    // draws "not running" by itself for a stopped session): with a
    // terminal there the other side's error goes to that terminal, not to
    // the client's stderr, so the exit status is the reason
    let s = host.wait_for("attach getaway failed: it is not running on nugget, or is gone there");
    assert!(s.contains("SESSIONS"), "back in the TUI: {s}");
    // the attach asked for a fresh answer: its row says stopped now
    host.wait("getaway stopped", |s| {
        list_column(s)
            .lines()
            .any(|l| l.contains("getaway") && l.contains('■'))
    });
    let calls = r.fake.calls();
    let attach = calls
        .iter()
        .find(|c| c.contains("session attach --no-start --"))
        .unwrap_or_else(|| panic!("{calls:?}"));
    assert!(attach.contains("BatchMode=yes"), "{attach}");
    assert!(
        calls.iter().all(|c| !c.contains("ControlPath=none")),
        "{calls:?}"
    );
    host.quit_and_check_restored();
}

/// Pick herald in the group picker that is open and save it.
fn pick_herald(host: &Host) {
    host.wait_for("all groups, also new ones");
    host.mark("▶ [ ] herald");
    host.keys(&["Space"]);
    host.wait_for("▶ [x] herald");
    host.keys(&["Enter"]);
}

/// Wait until the config holds `line`.
fn wait_config(r: &Rig, line: &str) {
    let deadline = Instant::now() + WAIT;
    while !r.config_text().contains(line) {
        assert!(Instant::now() < deadline, "{}", r.config_text());
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// A machine that connects and lists, loses its connection, and comes
/// back when the user reconnects it: its rows are live again (no longer
/// "as of"), with one more login and none by itself in between.
#[test]
fn tui_reconnects_a_machine_whose_connection_was_lost() {
    let r = rig();
    std::fs::write(
        r.viewer.paths().config_file(),
        r.config_text().replace(
            "interval_ms = 500\n",
            "interval_ms = 500\ngroups = [\"herald\"]\n",
        ),
    )
    .unwrap();
    let host = Host::start(&r.viewer, 150, 40, &[]);
    host.wait_for("nugget  not connected");
    host.select("nugget");
    host.keys(&["C"]);
    host.wait("its herald sessions", |s| {
        list_column(s).contains("getaway") && s.contains("nugget  connected")
    });
    std::fs::remove_file(r.control_path()).unwrap();
    let s = host.wait_for("⚠ connection lost");
    assert!(s.contains("⏎ reconnects"), "{s}");
    host.wait_for("as of");
    assert_eq!(r.openers(), 1, "{:?}", r.fake.calls());
    // a session made there meanwhile shows once it is back
    let w = r.remote.work.to_string_lossy().into_owned();
    r.remote.run(&["add", &w, "-t", "newcomer", "-g", "herald"]);
    host.select("nugget");
    host.keys(&["Enter"]);
    let s = host.wait("live again", |s| {
        s.contains("nugget  connected") && list_column(s).contains("newcomer")
    });
    assert!(!s.contains("as of"), "{s}");
    assert!(!s.contains("connection lost"), "{s}");
    assert_eq!(r.openers(), 2, "{:?}", r.fake.calls());
    assert!(r.control_path().exists());
    host.quit_and_check_restored();
    let deadline = Instant::now() + secs(10);
    while !r.ssh_children().is_empty() {
        assert!(Instant::now() < deadline, "{:?}", r.ssh_children());
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The groups chosen in the picker are saved to the config and hold at
/// the next start: no picker then, the same groups shown.
#[test]
fn tui_keeps_the_groups_picked_across_a_restart() {
    let r = rig();
    let host = Host::start(&r.viewer, 150, 40, &[]);
    host.wait_for("nugget  not connected");
    host.select("nugget");
    host.keys(&["Enter"]);
    pick_herald(&host);
    host.wait("its herald sessions", |s| {
        list_column(s).contains("getaway")
    });
    wait_config(&r, "groups = [\"herald\"]");
    host.quit_and_check_restored();
    drop(host);

    // (the shared connection outlived the TUI: used again, no login)
    let host = Host::start(&r.viewer, 150, 40, &[]);
    let s = host.wait("its herald sessions again", |s| {
        let l = list_column(s);
        l.contains("getaway") && l.contains("shell") && s.contains("nugget  connected")
    });
    assert!(!s.contains("all groups, also new ones"), "no picker: {s}");
    let l = list_column(&s);
    assert!(!l.contains("else") && !l.contains("loose"), "{s}");
    assert_eq!(
        r.config_text().matches("groups = ").count(),
        1,
        "{}",
        r.config_text()
    );
    assert_eq!(r.openers(), 1, "{:?}", r.fake.calls());
    host.quit_and_check_restored();
}
