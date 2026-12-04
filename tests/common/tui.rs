//! The TUI in a terminal for end-to-end tests: the real binary in the
//! single pane of a PRIVATE tmux server (`agent-swarm-tuiterm-<pid>-<n>`,
//! killed with its socket file on drop), driven with `send-keys` and read
//! with `capture-pane`. Never the user's tmux. Include with
//! `#[path = "common/tui.rs"] mod tui_term;` next to `mod common;` and
//! `#[path = "common/screen.rs"] mod screen;`.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use crate::common::{BIN, Env};
use crate::screen;

/// Generous: the machine running the tests may be heavily loaded.
pub const WAIT: Duration = Duration::from_secs(30);

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

static TERMS: AtomicUsize = AtomicUsize::new(0);

/// A private tmux server whose single pane is the TUI's terminal.
pub struct Host {
    socket: String,
}

impl Host {
    pub fn start(env: &Env, w: u16, h: u16, args: &[&str]) -> Host {
        let n = TERMS.fetch_add(1, Ordering::SeqCst);
        let socket = format!("agent-swarm-tuiterm-{}-{n}", std::process::id());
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

    pub fn tmux(&self, args: &[&str]) -> Output {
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

    pub fn capture(&self) -> String {
        String::from_utf8_lossy(&self.tmux(&["capture-pane", "-p", "-t", "tui"]).stdout)
            .into_owned()
    }

    pub fn selected(&self) -> String {
        let s =
            String::from_utf8_lossy(&self.tmux(&["capture-pane", "-p", "-e", "-t", "tui"]).stdout)
                .into_owned();
        screen::selected_row(&s)
    }

    pub fn keys(&self, keys: &[&str]) {
        let mut args = vec!["send-keys", "-t", "tui"];
        args.extend_from_slice(keys);
        assert!(self.tmux(&args).status.success(), "send-keys {keys:?}");
    }

    pub fn text(&self, s: &str) {
        assert!(
            self.tmux(&["send-keys", "-t", "tui", "-l", s])
                .status
                .success()
        );
    }

    pub fn wait<F: Fn(&str) -> bool>(&self, what: &str, pred: F) -> String {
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

    pub fn wait_for(&self, needle: &str) -> String {
        self.wait(needle, |s| s.contains(needle))
    }

    /// Move down (from the top) until the selected row contains `title`.
    /// Each key waits for the selection to move (no overshooting on a slow
    /// machine).
    pub fn select(&self, title: &str) {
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

    /// Wait (briefly) for the selected row to differ from `before`.
    pub fn settle(&self, before: &str) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.selected() == before && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    pub fn display(&self, fmt: &str) -> String {
        String::from_utf8_lossy(
            &self
                .tmux(&["display-message", "-p", "-t", "tui", fmt])
                .stdout,
        )
        .trim()
        .to_string()
    }

    /// The TUI process (the child of the host pane's shell script).
    pub fn tui_pid(&self) -> u32 {
        let sh: u32 = self.display("#{pane_pid}").parse().unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            let o = Command::new("pgrep")
                .args(["-P", &sh.to_string()])
                .stdin(Stdio::null())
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

    /// Send `sig` (`HUP`, `TERM`, ...) to the TUI process `pid`; whether it
    /// was there to get it.
    pub fn signal(pid: u32, sig: &str) -> bool {
        Command::new("kill")
            .args([&format!("-{sig}"), &pid.to_string()])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .success()
    }

    pub fn quit_and_check_restored(&self) {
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
            .map(crate::common::children_of)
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
        crate::common::wait_gone(&tui, Duration::from_secs(10));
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
