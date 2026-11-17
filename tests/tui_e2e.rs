//! End-to-end tests of the TUI: the real binary runs inside a tmux session
//! on a PRIVATE host socket (its "terminal"), with the managed sessions on
//! the test's own private socket. Keys go in with `send-keys`, assertions
//! read `capture-pane`. The user's default tmux server is never touched.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use common::{BIN, Env, secs};

static HOSTS: AtomicUsize = AtomicUsize::new(0);

/// Generous: the machine running the tests may be heavily loaded.
const WAIT: Duration = Duration::from_secs(30);

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// A private tmux server whose single pane is the TUI's terminal.
struct Host {
    socket: String,
    script: PathBuf,
}

impl Host {
    /// Start the TUI (with `env`'s environment) in a `w`x`h` pane.
    fn start(env: &Env, w: u16, h: u16) -> Host {
        Host::start_args(env, w, h, &[])
    }

    /// [`Host::start`] with command line arguments for the TUI.
    fn start_args(env: &Env, w: u16, h: u16, args: &[&str]) -> Host {
        let n = HOSTS.fetch_add(1, Ordering::SeqCst);
        let socket = format!("agent-swarm-tuihost-{}-{n}", std::process::id());
        // The exact environment the CLI tests use (private dirs, socket,
        // HOME, guard `claude` first on PATH), replayed in a shell script.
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
        script.push_str(&format!("{cmdline}\n"));
        script.push_str("rc=$?\n");
        script.push_str("after=$(stty -g)\n");
        script.push_str(
            "if [ \"$before\" = \"$after\" ]; then echo TTY-RESTORED; else echo TTY-CHANGED; fi\n",
        );
        script.push_str("echo \"TUI-EXITED rc=$rc\"\nexec sleep 600\n");
        let path = env.root.path().join(format!("tui-{n}.sh"));
        // Run through /bin/sh (never exec'd directly: no ETXTBSY races).
        std::fs::write(&path, script).unwrap();
        let host = Host {
            socket,
            script: path,
        };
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
            &host.script.to_string_lossy(),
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

    fn keys(&self, keys: &[&str]) {
        let mut args = vec!["send-keys", "-t", "tui"];
        args.extend_from_slice(keys);
        let o = self.tmux(&args);
        assert!(o.status.success(), "send-keys {keys:?} failed");
    }

    /// Type literal text.
    fn text(&self, s: &str) {
        let o = self.tmux(&["send-keys", "-t", "tui", "-l", s]);
        assert!(o.status.success());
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

    /// The selected list row (marked with `▶`).
    fn selected(screen: &str) -> String {
        screen
            .lines()
            .find(|l| l.contains('▶'))
            .unwrap_or("")
            .to_string()
    }

    /// The list column of a screen (left of the preview divider; the
    /// whole screen when there is no preview).
    fn list_column(screen: &str) -> String {
        let col = screen
            .lines()
            .find_map(|l| l.chars().position(|c| c == '┬'))
            .unwrap_or(usize::MAX);
        screen
            .lines()
            .map(|l| l.chars().take(col).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn wait_selected(&self, title: &str) -> String {
        self.wait(&format!("{title} selected"), |s| {
            Host::selected(s).contains(title)
        })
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

    /// The TUI process (the child of the host pane's shell script).
    fn tui_pid(&self) -> u32 {
        let sh: u32 = self.display("#{pane_pid}").parse().unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            let o = Command::new("pgrep")
                .args(["-P", &sh.to_string()])
                .output()
                .unwrap();
            if let Some(pid) = String::from_utf8_lossy(&o.stdout)
                .lines()
                .find_map(|l| l.trim().parse().ok())
            {
                return pid;
            }
            assert!(Instant::now() < deadline, "no TUI process under {sh}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Check the terminal came back intact after the TUI exited with `rc`.
    fn check_restored(&self, rc: i32) {
        let s = self.wait_for("TUI-EXITED");
        assert!(s.contains(&format!("TUI-EXITED rc={rc}")), "{s}");
        assert!(s.contains("TTY-RESTORED"), "stty settings changed:\n{s}");
        assert_eq!(
            self.display("#{alternate_on}"),
            "0",
            "still on the alternate screen"
        );
        assert_eq!(self.display("#{cursor_flag}"), "1", "cursor still hidden");
    }

    /// Quit with `q` and check the terminal came back intact.
    fn quit_and_check_restored(&self) {
        self.keys(&["q"]);
        let s = self.wait_for("TUI-EXITED");
        assert!(s.contains("TUI-EXITED rc=0"), "{s}");
        assert!(s.contains("TTY-RESTORED"), "stty settings changed:\n{s}");
        assert_eq!(
            self.display("#{alternate_on}"),
            "0",
            "still on the alternate screen"
        );
        assert_eq!(self.display("#{cursor_flag}"), "1", "cursor still hidden");
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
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

fn dir(env: &Env, name: &str) -> String {
    let d = env.work.join(name);
    std::fs::create_dir_all(&d).unwrap();
    d.to_string_lossy().into_owned()
}

#[test]
fn tui_lists_previews_filters_navigates_and_quits_cleanly() {
    let env = Env::new();
    env.run(&["add", &dir(&env, "a"), "-t", "alpha", "-g", "g1"]);
    env.run(&["add", &dir(&env, "b"), "-t", "beta", "-g", "g1"]);
    env.run(&["add", &dir(&env, "c"), "-t", "gamma"]);
    env.run(&["session", "start", "alpha"]);
    env.run(&["session", "send", "alpha", "echo preview-marker-$((6*7))"]);
    env.wait_output("alpha", "preview-marker-42", secs(10));

    let host = Host::start(&env, 110, 30);
    let s = host.wait("the list", |s| {
        s.contains("alpha") && s.contains("beta") && s.contains("gamma") && s.contains("tmux ✓")
    });
    // groups: ungrouped first, then g1
    assert!(s.contains("(ungrouped)"), "{s}");
    assert!(s.contains("▾ g1 (2)"), "{s}");
    assert!(Host::selected(&s).contains("gamma"), "{s}");
    // gamma is stopped: the preview says so, the footer offers to start it
    assert!(s.contains("Not running"), "{s}");
    assert!(footer(&s).contains("⏎  start+attach"), "{s}");
    assert!(!footer(&s).contains("stop"), "{s}");

    // down twice: the g1 header, then alpha (running, previewed live)
    host.keys(&["j"]);
    host.wait_selected("g1");
    host.keys(&["Down"]);
    host.wait_selected("alpha");
    let s = host.wait_for("preview-marker-42");
    assert!(s.contains("○ idle") || s.contains("● running"), "{s}");

    // collapse g1 from inside it, expand again (the list hides beta; the
    // preview of the selected group still lists its members)
    host.keys(&["h"]);
    let s = host.wait_for("▸ g1 (2)");
    assert!(!Host::list_column(&s).contains("beta"), "{s}");
    host.keys(&["l"]);
    host.wait_for("▾ g1 (2)");

    // incremental filter
    host.keys(&["/"]);
    host.text("bet");
    let s = host.wait("filtered list", |s| {
        s.contains("/bet") && !s.contains("gamma")
    });
    assert!(s.contains("beta"), "{s}");
    host.keys(&["Escape"]);
    host.wait("filter cleared", |s| {
        s.contains("gamma") && s.contains("alpha")
    });

    // ? opens the keybinding screen, Esc closes it
    host.keys(&["?"]);
    host.wait_for("Key bindings");
    host.keys(&["Escape"]);
    host.wait("keys screen closed", |s| !s.contains("Key bindings"));

    // live update: a session added from the CLI shows up without a key press
    env.run(&["add", &dir(&env, "d"), "-t", "delta-from-cli"]);
    host.wait_for("delta-from-cli");

    host.quit_and_check_restored();
}

#[test]
fn tui_actions_start_stop_attach_and_delete() {
    let env = Env::new();
    env.run(&["add", &dir(&env, "a"), "-t", "alpha"]);
    env.run(&["add", &dir(&env, "b"), "-t", "beta"]);
    let host = Host::start(&env, 110, 30);
    host.wait("the list", |s| s.contains("alpha") && s.contains("beta"));
    host.wait_selected("alpha");
    // no server yet: a normal state, not an error
    host.wait_for("tmux: no server");

    // s starts it (off the UI thread), the list follows
    host.keys(&["s"]);
    host.wait_for("started alpha");
    env.wait_status("alpha", "idle", secs(20));
    host.wait("alpha idle", |s| Host::selected(s).contains("○ alpha"));

    // Enter attaches (nested tmux client in the host pane); C-q detaches
    host.keys(&["Enter"]);
    std::thread::sleep(Duration::from_millis(300));
    host.wait("attached", |s| {
        !s.contains("agent-swarm") && s.contains('$')
    });
    host.text("echo attached-$((40+2))");
    host.keys(&["Enter"]);
    host.wait_for("attached-42");
    host.keys(&["C-q"]);
    let s = host.wait("back in the TUI", |s| {
        s.contains("agent-swarm") && s.contains("beta")
    });
    assert!(Host::selected(&s).contains("alpha"), "{s}");
    // the preview shows what was typed while attached
    host.wait_for("attached-42");

    // x stops it
    host.keys(&["x"]);
    host.wait_for("stopped alpha");
    assert_eq!(env.show("alpha")["status"], "stopped");

    // Enter on a stopped session offers to start it (Enter ok, Esc
    // cancel); Esc declines
    host.keys(&["Enter"]);
    host.wait("the start dialog with its keys", |s| {
        s.contains("Start it and attach?") && s.contains("Enter ok   Esc cancel")
    });
    host.keys(&["Escape"]);
    host.wait("dialog closed", |s| !s.contains("Start it and attach?"));
    assert_eq!(env.show("alpha")["status"], "stopped");

    // d asks; Esc keeps it; Enter deletes
    host.keys(&["j"]);
    host.wait_selected("beta");
    host.keys(&["d"]);
    host.wait("the delete dialog with its keys", |s| {
        s.contains("Delete 'beta'?") && s.contains("Enter ok   Esc cancel")
    });
    host.keys(&["Escape"]);
    host.wait("dialog closed", |s| !s.contains("Delete 'beta'?"));
    host.keys(&["d"]);
    host.wait_for("Delete 'beta'?");
    host.keys(&["Enter"]);
    host.wait("beta gone", |s| {
        s.contains("deleted beta") && !Host::selected(s).contains("beta")
    });
    let list = env.json(&["list"]);
    let titles: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, vec!["alpha"]);

    host.quit_and_check_restored();
}

#[test]
fn tui_empty_state_new_session_dialog_and_rename() {
    let env = Env::new();
    let host = Host::start(&env, 100, 28);
    host.wait_for("No sessions yet.");
    host.wait_for("tmux: no server");

    // n: the name first (focused, its placeholder shown), then the path,
    // which defaults to the TUI's working directory
    host.keys(&["n"]);
    host.wait_for("New session");
    host.wait_for("optional: defaults to the directory name");
    host.text("from-dialog");
    host.keys(&["Tab"]);
    host.keys(&["C-u"]);
    host.text(&dir(&env, "proj"));
    host.keys(&["Enter"]);
    let s = host.wait("created", |s| {
        s.contains("created and started from-dialog") && Host::selected(s).contains("from-dialog")
    });
    assert!(!s.contains("New session"), "{s}");
    env.wait_status("from-dialog", "idle", secs(20));

    // a bad path keeps the dialog open with the error
    host.keys(&["n"]);
    host.wait_for("New session");
    host.keys(&["Tab"]);
    host.keys(&["C-u"]);
    host.text("/definitely/not/here");
    host.keys(&["Enter"]);
    host.wait_for("No such file");
    host.keys(&["Escape"]);
    host.wait("dialog closed", |s| !s.contains("New session"));

    // R renames
    host.keys(&["R"]);
    host.wait_for("Rename 'from-dialog'");
    host.keys(&["C-u"]);
    host.text("renamed-in-tui");
    host.keys(&["Enter"]);
    host.wait_for("renamed to renamed-in-tui");
    assert_eq!(env.show("renamed-in-tui")["status"], "idle");

    host.quit_and_check_restored();
}

#[test]
fn tui_refuses_without_a_terminal() {
    let env = Env::new();
    let o = env.output(&[]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("interactive terminal"), "{err}");
}

#[test]
fn tui_restores_the_terminal_on_sigterm_sighup_and_sigint() {
    for (sig, num) in [("TERM", 15), ("HUP", 1), ("INT", 2)] {
        let env = Env::new();
        let host = Host::start(&env, 100, 28);
        host.wait_for("No sessions yet.");
        assert_eq!(host.display("#{alternate_on}"), "1");
        let pid = host.tui_pid();
        let ok = Command::new("kill")
            .args([&format!("-{sig}"), &pid.to_string()])
            .status()
            .unwrap()
            .success();
        assert!(ok, "kill -{sig}");
        // exits like a shell reports a signal (128+n), terminal restored
        host.check_restored(128 + num);
    }
}

#[test]
fn tui_offers_to_recover_sessions_after_the_server_died() {
    let env = Env::new();
    env.run(&["add", &dir(&env, "a"), "-t", "alpha"]);
    env.run(&["add", &dir(&env, "b"), "-t", "beta"]);
    env.run(&["session", "start", "alpha"]);
    env.run(&["session", "start", "beta"]);
    env.wait_status("beta", "idle", secs(10));
    // the server dies under both sessions
    assert!(env.tmux(&["kill-server"]).status.success());
    // wide enough for the whole preview header
    let host = Host::start(&env, 180, 30);
    host.wait_for("2 sessions were running before the last server exit — press v to recover");
    // nothing restarts without the user's action
    std::thread::sleep(Duration::from_millis(1_500));
    assert_eq!(env.show("alpha")["status"], "stopped");
    host.wait_selected("alpha");
    let s = host.capture();
    assert!(s.contains("tmux server exited"), "{s}");
    assert!(s.contains("was running (v recovers)"), "{s}");
    host.keys(&["v"]);
    host.wait_for("Recover sessions");
    host.keys(&["Enter"]);
    host.wait_for("recover: 2 up");
    for t in ["alpha", "beta"] {
        let name = env.show(t)["tmux_session"].as_str().unwrap().to_string();
        assert!(env.tmux_has(&name), "{t} not restarted");
    }
    host.wait("banner gone", |s| !s.contains("press v to recover"));
    host.quit_and_check_restored();
}

#[test]
fn tui_group_scope_and_creating_a_child() {
    let env = Env::new();
    env.run(&["add", &dir(&env, "a"), "-t", "alpha", "-g", "team"]);
    env.run(&["add", &dir(&env, "o"), "-t", "outsider", "-g", "other"]);
    let host = Host::start_args(&env, 110, 30, &["-g", "team"]);
    let s = host.wait("the scoped list", |s| {
        s.contains("alpha") && s.contains("· team")
    });
    assert!(!s.contains("outsider"), "{s}");
    assert!(!s.contains("other"), "{s}");
    host.wait_selected("alpha");
    // c: a new session as a child of the selected one, in the scoped group
    host.keys(&["c"]);
    host.wait_for("New child of 'alpha'");
    host.text("kid");
    host.keys(&["Tab"]);
    host.keys(&["C-u"]);
    host.text(&dir(&env, "kid"));
    host.keys(&["Enter"]);
    let s = host.wait("child created", |s| {
        s.contains("created and started kid") && s.contains("└")
    });
    assert!(Host::selected(&s).contains("kid"), "{s}");
    let alpha = env.show("alpha")["id"].as_str().unwrap().to_string();
    let kid = env.show("kid");
    assert_eq!(kid["parent_id"], alpha.as_str());
    assert_eq!(kid["group"], "team");
    host.quit_and_check_restored();
}

/// The footer line of a screen (the one with the quit chip).
fn footer(screen: &str) -> String {
    screen
        .lines()
        .rfind(|l| l.contains("quit"))
        .unwrap_or("")
        .to_string()
}

#[test]
fn tui_keys_come_from_the_config_and_the_keybinding_screen_saves_them() {
    let env = Env::with_config("[keys]\nnew = \"N\"\nack = \"\"\nrestart = \"ctrl+r\"\n");
    env.run(&["add", &dir(&env, "a"), "-t", "alpha"]);
    // running: the footer offers stop and restart for it
    env.run(&["session", "start", "alpha"]);
    let cfg = env.root.path().join("config/config.toml");
    let before = std::fs::read_to_string(&cfg).unwrap();
    // wide: every hint of the footer fits
    let host = Host::start(&env, 220, 30);
    let s = host.wait("the configured footer", |s| {
        s.contains("alpha") && footer(s).contains(" N  new") && footer(s).contains(" ^r  restart")
    });
    let f = footer(&s);
    assert!(f.contains(" ?  keys") && f.contains(" q  quit"), "{f}");
    // the unbound action is hidden, without a hole
    assert!(!f.split_whitespace().any(|w| w == "ack"), "{f}");
    assert!(f.contains(" d  delete  │   /  filter"), "{f}");
    assert!(!s.contains("[keys]"), "no problems: {s}");
    // the old key does nothing, the configured one works
    host.keys(&["n"]);
    std::thread::sleep(Duration::from_millis(400));
    assert!(!host.capture().contains("New session"));
    host.keys(&["N"]);
    host.wait_for("New session");
    host.keys(&["Escape"]);
    host.wait("dialog closed", |s| !s.contains("New session"));

    // rebind stop on the keybinding screen: select it, press the new key
    host.keys(&["?"]);
    host.wait_for("Key bindings");
    let down = vec!["Down"; agent_swarm::tui::keys::Cmd::Stop as usize];
    host.keys(&down);
    host.wait("Stop selected", |s| s.contains("▶ Stop"));
    host.wait_for("Press a key to bind it to 'Stop'.");
    host.text("X");
    let s = host.wait_for("saved to");
    assert!(s.contains("Stop: X"), "{s}");
    // the footer behind the screen already shows it
    assert!(footer(&s).contains(" X  stop"), "{s}");
    host.keys(&["Escape"]);
    host.wait("keys screen closed", |s| !s.contains("Key bindings"));
    // saved: only the new entry, the rest of the file as it was
    let after = std::fs::read_to_string(&cfg).unwrap();
    assert_eq!(
        after,
        before.replace(
            "restart = \"ctrl+r\"\n",
            "restart = \"ctrl+r\"\nstop = \"X\"\n"
        )
    );
    host.quit_and_check_restored();
    // a restarted TUI reads it back
    let host = Host::start(&env, 220, 30);
    host.wait("the saved key", |s| footer(s).contains(" X  stop"));
    host.quit_and_check_restored();
}

#[test]
fn tui_reports_bad_keys_and_still_starts() {
    let env = Env::with_config("[keys]\nqiut = \"Q\"\nstop = \"ctrl+\"\n");
    env.run(&["add", &dir(&env, "a"), "-t", "alpha"]);
    let host = Host::start(&env, 160, 30);
    let s = host.wait_for("config [keys]: 'qiut' is not an action (did you mean 'quit'?)");
    assert!(s.contains("⚠ [keys]"), "the header marks it: {s}");
    // the keybinding screen lists every problem; the defaults stand in
    host.keys(&["?"]);
    let s = host.wait_for("3 problems in [keys]");
    assert!(s.contains("stop: 'ctrl+' is not a key"), "{s}");
    host.keys(&["Escape"]);
    host.wait("keys screen closed", |s| !s.contains("Key bindings"));
    host.quit_and_check_restored();
}

/// `f` forks the selected Claude session (it has a conversation) and
/// starts the fork in the background; the selection moves to the fork,
/// whose first launch forks the source's conversation.
#[test]
fn tui_f_forks_the_selected_session() {
    let env = Env::new();
    let work = dir(&env, "a");
    let o = env.json(&[
        "launch",
        &work,
        "-t",
        "alpha",
        "-c",
        "claude",
        "--message",
        "hello",
    ]);
    assert_eq!(o["message_sent"], true);
    env.wait_status("alpha", "waiting", secs(15));
    let conv = env.show("alpha")["tool_session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let host = Host::start(&env, 220, 30);
    let s = host.wait("the fork chips", |s| {
        Host::selected(s).contains("alpha") && footer(s).contains(" f  fork ")
    });
    assert!(
        footer(&s).contains(" c  child   f  fork   F  fork…   R  rename"),
        "{s}"
    );
    host.keys(&["f"]);
    host.wait_for("forked alpha as alpha-fork and started it");
    host.wait_selected("alpha-fork");
    let fid = env.show("alpha-fork")["id"].as_str().unwrap().to_string();
    let deadline = Instant::now() + WAIT;
    loop {
        let f = env.show(&fid);
        if f["fork_from"].is_null() && f["tool_session_id"].is_string() {
            assert_ne!(f["tool_session_id"], conv.as_str());
            break;
        }
        assert!(Instant::now() < deadline, "{f:#}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        env.fake_args(&fid)[..3],
        ["--resume", conv.as_str(), "--fork-session"]
    );
    assert_eq!(env.show("alpha")["tool_session_id"], conv.as_str());
    host.quit_and_check_restored();
}

/// An error reported while the process keeps running (a `StopFailure`
/// hook: the pane stays live). Enter decides by the pane, as the core
/// does: it attaches (no "Start it and attach?", which the core would
/// refuse as already running), and the footer offers attach, not start.
/// Once the process has exited, Enter offers to start it again, and the
/// core takes that.
#[test]
fn tui_enter_attaches_an_error_session_whose_pane_is_live() {
    let env = Env::new();
    env.run(&["add", &dir(&env, "a"), "-t", "alpha", "-c", "claude"]);
    env.run(&["session", "start", "alpha"]);
    env.wait_status("alpha", "idle", secs(20));
    let id = env.show("alpha")["id"].as_str().unwrap().to_string();
    let o = env.hook("StopFailure", &id, r#"{"error":"overloaded"}"#);
    assert!(o.status.success(), "{o:?}");
    let shown = env.wait_status("alpha", "error", secs(10));
    assert_eq!(shown["status_detail"], "api error: overloaded", "{shown:#}");
    // the process still runs: its pane is live
    let name = env.show("alpha")["tmux_session"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(env.pane_format(&name, "#{pane_dead}"), "0");

    let host = Host::start(&env, 200, 30);
    let s = host.wait("alpha in error, attach offered", |s| {
        Host::selected(s).contains("alpha") && footer(s).contains("⏎  attach")
    });
    let f = footer(&s);
    assert!(
        !f.contains("start+attach") && !f.contains(" s  start"),
        "{s}"
    );
    assert!(f.contains(" x  stop") && f.contains(" r  restart"), "{s}");
    assert!(s.contains("overloaded"), "{s}");
    assert!(
        !s.contains("Not running") && !s.contains("Ended with an error"),
        "{s}"
    );

    // Enter attaches straight away
    host.keys(&["Enter"]);
    host.wait("attached", |s| {
        !s.contains("agent-swarm") && s.contains("fake-claude ready")
    });
    host.text("seen-the-error");
    host.keys(&["Enter"]);
    host.wait_for("got: seen-the-error");
    host.keys(&["C-q"]);
    let s = host.wait("back in the TUI", |s| {
        s.contains("agent-swarm") && footer(s).contains("quit")
    });
    assert!(!s.contains("Start it and attach?"), "{s}");
    assert!(!s.contains("already running"), "{s}");

    // the process dies: its end is recorded (error) and the pane reaped;
    // now Enter offers to start it, and the core starts it
    env.run(&["session", "send", "alpha", "crash"]);
    host.wait("start offered", |s| {
        Host::selected(s).contains("alpha") && footer(s).contains("⏎  start+attach")
    });
    assert_eq!(env.show("alpha")["status"], "error");
    host.keys(&["Enter"]);
    host.wait_for("Start it and attach?");
    host.keys(&["Enter"]);
    host.wait("attached to the new process", |s| {
        !s.contains("agent-swarm") && s.contains("fake-claude ready")
    });
    host.keys(&["C-q"]);
    host.wait("back in the TUI", |s| {
        s.contains("agent-swarm") && footer(s).contains("⏎  attach")
    });
    host.quit_and_check_restored();
}
