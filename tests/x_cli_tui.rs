//! Sceptical tests of the CLI surface, the TUI (reducer, view, ANSI parser,
//! width helpers) and long end-to-end scenarios.
//!
//! Safety: every tmux call goes to a private socket (`xct-<pid>-<n>` for the
//! managed sessions, `xct-host-<pid>-<n>` for the terminal the TUI runs in),
//! killed by a `Drop` guard. All agent-swarm paths (config, data, cache,
//! HOME) live in a temp dir; `AGENT_SWARM_SOCKET` is always set, so even a
//! broken or missing config never falls back to the default socket. Claude
//! is a fake script (as in `tests/common`), and a guard `claude` first on
//! PATH fails loudly if the real one were ever started.
//!
//! Tests that expose a bug are kept and marked `#[ignore = "BUG: ..."]`
//! until it is fixed.
#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "common/screen.rs"]
mod screen;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

// =============================================================================
// Harness (adapted copy of tests/common, self-contained)
// =============================================================================

const BIN: &str = env!("CARGO_BIN_EXE_agent-swarm");

/// Generous: the machine may be heavily loaded by parallel tests.
const WAIT: Duration = Duration::from_secs(40);

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A fake Claude Code: records argv/env, runs the hook commands from the
/// `--settings` file like Claude would, echoes input lines.
///
/// Its shebang is prepended by [`shared`]: the interpreter is a `claude-sh`
/// symlink to `/bin/sh`, so tmux's `pane_current_command` is not a shell
/// name, like the real Claude Code's (wakes are never typed into a shell).
const FAKE_CLAUDE: &str = r#"
[ "$1" = "--probe" ] && exit 0
log="$AGENT_SWARM_DATA_DIR/fake-args-$AGENT_SWARM_SESSION_ID"
printf '%s\n' "$@" > "$log"
env | grep -E '^(AGENT_SWARM|CLAUDE_CONFIG_DIR)' | sort > "$log.env"
settings=""; sid=""; source="startup"
while [ $# -gt 0 ]; do
  case "$1" in
    --settings) settings="$2"; shift 2;;
    --session-id) sid="$2"; shift 2;;
    --resume) sid="$2"; source="resume"; shift 2;;
    *) shift;;
  esac
done
hook() {
  cmd=$(grep '"command":' "$settings" | grep " hook $1 " | sed 's/^ *"command": "//; s/",\{0,1\} *$//')
  out=$(printf '%s' "$2" | sh -c "$cmd")
  if [ -n "$out" ]; then echo "HOOK PRINTED: $out"; fi
}
hook SessionStart "{\"session_id\":\"$sid\",\"hook_event_name\":\"SessionStart\",\"source\":\"$source\"}"
echo "fake-claude ready ($source)"
while IFS= read -r line; do
  hook UserPromptSubmit "{\"session_id\":\"$sid\",\"hook_event_name\":\"UserPromptSubmit\",\"prompt\":\"x\"}"
  echo "got: $line"
  case "$line" in
    exit) hook SessionEnd "{\"session_id\":\"$sid\",\"reason\":\"other\"}"; exit 0;;
    crash) echo "crashing"; exit 3;;
    done*) hook Stop "{\"session_id\":\"$sid\",\"last_assistant_message\":\"finished\\n===AGENT_SWARM_DONE=== status=ok summary=fake work complete\"}";;
    perm*) hook Notification "{\"session_id\":\"$sid\",\"notification_type\":\"permission_prompt\",\"message\":\"needs permission\"}";;
    *) hook Stop "{\"session_id\":\"$sid\",\"last_assistant_message\":\"ok\"}";;
  esac
done
"#;

/// A `claude` placed first in PATH so that a misconfiguration could never
/// reach the real Claude Code.
const GUARD_CLAUDE: &str = "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho 'the real claude must never run in tests' >&2\nexit 97\n";

struct Shared {
    fake_claude: PathBuf,
    guard_bin: PathBuf,
}

fn write_exec(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // A freshly written file can fail with ETXTBSY while another thread is
    // between fork and exec; probe until it runs.
    for _ in 0..300 {
        match Command::new(path).arg("--probe").status() {
            Ok(s) if s.success() => return,
            Ok(s) => panic!("probe of {} failed: {s}", path.display()),
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("probe of {}: {e}", path.display()),
        }
    }
    panic!("could not execute {}", path.display());
}

fn shared() -> &'static Shared {
    static S: OnceLock<Shared> = OnceLock::new();
    S.get_or_init(|| {
        let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
        // statics are never dropped: prune the dirs of earlier runs whose
        // process is gone (only our own prefix)
        if let Ok(rd) = std::fs::read_dir(&base) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if let Some(pid) = name.strip_prefix("xct-shared-") {
                    if pid.parse::<u32>().is_ok() && !Path::new(&format!("/proc/{pid}")).exists() {
                        let _ = std::fs::remove_dir_all(e.path());
                    }
                }
            }
        }
        let dir = base.join(format!("xct-shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let interp = dir.join("claude-sh");
        std::os::unix::fs::symlink("/bin/sh", &interp).unwrap();
        let fake_claude = dir.join("fake-claude");
        write_exec(
            &fake_claude,
            &format!("#!{}{FAKE_CLAUDE}", interp.display()),
        );
        let guard_bin = dir.join("bin");
        std::fs::create_dir(&guard_bin).unwrap();
        write_exec(&guard_bin.join("claude"), GUARD_CLAUDE);
        Shared {
            fake_claude,
            guard_bin,
        }
    })
}

fn uid() -> u32 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(0)
}

fn tmux_socket_file(socket: &str) -> PathBuf {
    let base = std::env::var_os("TMUX_TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join(format!("tmux-{}", uid())).join(socket)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Private dirs, a private tmux socket and a config pointing at them.
struct Env {
    root: tempfile::TempDir,
    socket: String,
    work: PathBuf,
}

struct EnvOpts<'a> {
    /// Inserted at the top of config.toml.
    extra: &'a str,
    /// `[tmux] launch_as`.
    launch_as: &'a str,
}

impl Default for EnvOpts<'_> {
    fn default() -> Self {
        EnvOpts {
            extra: "",
            // No systemd scopes for most tests; the day-in-the-life test
            // uses the default ("auto").
            launch_as: "direct",
        }
    }
}

impl Env {
    fn new() -> Env {
        Env::build(EnvOpts::default())
    }

    fn build(o: EnvOpts<'_>) -> Env {
        let sh = shared();
        let root = tempfile::Builder::new().prefix("xct-").tempdir().unwrap();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let socket = format!("xct-{}-{n}", std::process::id());
        assert!(agent_swarm::core::config::validate_socket_name(&socket).is_ok());
        for d in ["config", "data", "cache", "home", "work"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        let env = Env {
            work: root.path().join("work").canonicalize().unwrap(),
            root,
            socket,
        };
        env.write_config(&format!(
            "default_tool = \"shell\"\n{}\n\
             [tmux]\nsocket_name = \"{}\"\nload_user_config = false\nsend_enter_delay_ms = 50\n\
             command_timeout_ms = 10000\nlaunch_as = \"{}\"\n\
             [tools.shell]\ncommand = \"/bin/sh\"\n\
             [tools.claude]\ncommand = \"{}\"\n",
            o.extra,
            env.socket,
            o.launch_as,
            sh.fake_claude.display()
        ));
        env
    }

    fn config_file(&self) -> PathBuf {
        self.root.path().join("config/config.toml")
    }

    fn write_config(&self, text: &str) {
        std::fs::write(self.config_file(), text).unwrap();
    }

    fn data_dir(&self) -> PathBuf {
        self.root.path().join("data")
    }

    fn home(&self) -> PathBuf {
        self.root.path().join("home")
    }

    fn db_file(&self) -> PathBuf {
        self.data_dir().join("agent-swarm.db")
    }

    fn work_s(&self) -> String {
        self.work.to_string_lossy().into_owned()
    }

    /// A fresh directory under `work`.
    fn dir(&self, name: &str) -> String {
        let d = self.work.join(name);
        std::fs::create_dir_all(&d).unwrap();
        d.canonicalize().unwrap().to_string_lossy().into_owned()
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        let path = format!(
            "{}:{}",
            shared().guard_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        c.env("AGENT_SWARM_CONFIG_DIR", self.root.path().join("config"))
            .env("AGENT_SWARM_DATA_DIR", self.data_dir())
            .env("AGENT_SWARM_CACHE_DIR", self.root.path().join("cache"))
            .env("AGENT_SWARM_SOCKET", &self.socket)
            .env("HOME", self.home())
            .env("PATH", path)
            .env("NO_COLOR", "1")
            .env("SHELL", "/bin/sh")
            .env("LC_ALL", "C.UTF-8")
            // the TUI's theme must not depend on the caller's terminal
            .env_remove("COLORTERM")
            .env_remove("AGENT_SWARM_SESSION_ID")
            .env_remove("AGENT_SWARM_BIN")
            .env_remove("AGENT_SWARM_LOG")
            .env_remove("TMUX")
            .env_remove("TMUX_PANE")
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("XDG_DATA_HOME")
            .env_remove("XDG_CACHE_HOME")
            .stdin(Stdio::null());
        c
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    /// Run and require success; returns stdout.
    fn run(&self, args: &[&str]) -> String {
        let o = self.output(args);
        assert!(
            o.status.success(),
            "agent-swarm {args:?} failed ({}):\nstdout: {}\nstderr: {}",
            o.status,
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// Run and require exit code `code`; returns stderr.
    fn run_code(&self, args: &[&str], code: i32) -> String {
        let o = self.output(args);
        assert_eq!(
            o.status.code(),
            Some(code),
            "agent-swarm {args:?}: expected exit {code}, got {}\nstdout: {}\nstderr: {}",
            o.status,
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        String::from_utf8_lossy(&o.stderr).into_owned()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let out = self.run(&a);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json from {args:?}: {e}\n{out}"))
    }

    fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn tmux_has(&self, name: &str) -> bool {
        self.tmux(&["has-session", "-t", &format!("={name}")])
            .status
            .success()
    }

    fn show(&self, target: &str) -> Value {
        self.json(&["session", "show", target])
    }

    fn id_of(&self, target: &str) -> String {
        self.show(target)["id"].as_str().unwrap().to_string()
    }

    fn titles(&self, args: &[&str]) -> Vec<String> {
        let mut a = vec!["list"];
        a.extend_from_slice(args);
        self.json(&a)
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["title"].as_str().unwrap().to_string())
            .collect()
    }

    /// Poll `list --json` (a status pass each) until `title` has `status`.
    fn wait_status(&self, title: &str, status: &str) -> Value {
        let deadline = Instant::now() + WAIT;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            let list = self.json(&["list", "--all"]);
            if let Some(s) = list
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["title"] == title)
            {
                if s["status"] == status {
                    return s.clone();
                }
                last = s.clone();
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("{title} did not reach {status} within {WAIT:?}; last: {last:#}");
    }

    fn wait_output(&self, target: &str, needle: &str) -> String {
        let deadline = Instant::now() + WAIT;
        let mut last = String::new();
        while Instant::now() < deadline {
            let o = self.output(&["session", "output", target, "-n", "200"]);
            last = String::from_utf8_lossy(&o.stdout).into_owned();
            if last.contains(needle) {
                return last;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("output of {target} never contained {needle:?}; last:\n{last}");
    }

    /// Poll `f` until it returns Some.
    fn wait_for<T>(&self, what: &str, mut f: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + WAIT;
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Run the hidden hook command with `payload` on stdin.
    fn hook(&self, event: &str, session_id: &str, payload: &str) -> Output {
        use std::io::Write;
        let mut child = self
            .cmd()
            .args(["hook", event, "--session", session_id, "--data-dir"])
            .arg(self.data_dir())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    }

    fn fake_args(&self, session_id: &str) -> Vec<String> {
        let p = self.data_dir().join(format!("fake-args-{session_id}"));
        std::fs::read_to_string(&p)
            .unwrap_or_else(|e| panic!("reading {}: {e}", p.display()))
            .lines()
            .map(str::to_string)
            .collect()
    }
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        let _ = std::fs::remove_file(tmux_socket_file(&self.socket));
    }
}

static HOSTS: AtomicUsize = AtomicUsize::new(0);

/// A private tmux server whose window `tui` is a terminal: for the TUI, or
/// (bare) for measuring how a terminal lays out text.
struct Host {
    socket: String,
    dir: tempfile::TempDir,
}

impl Host {
    fn new_server(w: u16, h: u16, argv: &[&str]) -> Host {
        let n = HOSTS.fetch_add(1, Ordering::SeqCst);
        let host = Host {
            socket: format!("xct-host-{}-{n}", std::process::id()),
            dir: tempfile::Builder::new()
                .prefix("xct-host-")
                .tempdir()
                .unwrap(),
        };
        let (w, h) = (w.to_string(), h.to_string());
        let mut args = vec!["new-session", "-d", "-s", "tui", "-x", &w, "-y", &h];
        args.extend_from_slice(argv);
        let o = host.tmux(&args);
        assert!(o.status.success(), "host tmux: {}", stderr_of(&o));
        host
    }

    /// A terminal running nothing (a sleeping shell).
    fn bare(w: u16, h: u16) -> Host {
        Host::new_server(w, h, &["/bin/sh", "-c", "exec sleep 600"])
    }

    /// The TUI (with `env`'s environment) in a `w`x`h` terminal.
    fn tui(env: &Env, w: u16, h: u16, args: &[&str]) -> Host {
        Host::tui_with(env, w, h, args, &[])
    }

    /// [`Host::tui`] with extra environment (`None` unsets).
    fn tui_with(env: &Env, w: u16, h: u16, args: &[&str], extra: &[(&str, Option<&str>)]) -> Host {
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
        for (k, v) in extra {
            match v {
                Some(v) => script.push_str(&format!("export {k}={}\n", sh_quote(v))),
                None => script.push_str(&format!("unset {k}\n")),
            }
        }
        script.push_str("export TERM=xterm-256color\n");
        script.push_str(&format!("cd {}\n", sh_quote(&env.work_s())));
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
        let n = HOSTS.load(Ordering::SeqCst);
        let path = env.root.path().join(format!(
            "tui-{n}-{}.sh",
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        // run through /bin/sh (never exec'd directly: no ETXTBSY races)
        std::fs::write(&path, script).unwrap();
        Host::new_server(w, h, &["/bin/sh", &path.to_string_lossy()])
    }

    fn tmux(&self, args: &[&str]) -> Output {
        // -u: UTF-8 whatever the caller's locale (wide characters matter)
        Command::new("tmux")
            .arg("-u")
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
        stdout_of(&self.tmux(&["capture-pane", "-p", "-t", "tui"]))
    }

    fn capture_escapes(&self) -> String {
        stdout_of(&self.tmux(&["capture-pane", "-p", "-e", "-t", "tui"]))
    }

    fn keys(&self, keys: &[&str]) {
        let mut args = vec!["send-keys", "-t", "tui"];
        args.extend_from_slice(keys);
        let o = self.tmux(&args);
        assert!(o.status.success(), "send-keys {keys:?} failed");
    }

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

    /// The selected list row, as plain text ("" if none).
    fn selected(&self) -> String {
        screen::selected_row(&self.capture_escapes())
    }

    fn wait_selected(&self, title: &str) -> String {
        self.wait(&format!("{title} selected"), |_| {
            self.selected().contains(title)
        })
    }

    /// The list column of a captured screen: every line cut (by display
    /// width) at the divider, whose junction `┬` is in the section titles.
    /// The whole lines when there is no preview.
    fn list_rows(screen: &str) -> Vec<String> {
        let col = screen
            .lines()
            .find_map(|l| l.find('┬').map(|i| display_width(&l[..i])))
            .unwrap_or(usize::MAX);
        screen.lines().map(|l| take_cells(l, col)).collect()
    }

    /// The status filter chips (the second line). Only the active chip
    /// names its status ("◉ waiting 0"); the others show glyph and count.
    fn chips(screen: &str) -> &str {
        screen.lines().nth(1).unwrap_or("")
    }

    /// Press `key` until the selected row contains `title`.
    fn select(&self, title: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            if self.selected().contains(title) {
                return;
            }
            let s = self.capture();
            assert!(Instant::now() < deadline, "could not select {title}:\n{s}");
            self.keys(&["j"]);
            std::thread::sleep(Duration::from_millis(150));
        }
    }

    fn display(&self, fmt: &str) -> String {
        stdout_of(&self.tmux(&["display-message", "-p", "-t", "tui", fmt]))
            .trim()
            .to_string()
    }

    fn tui_pid(&self) -> u32 {
        let sh: u32 = self.display("#{pane_pid}").parse().unwrap();
        let deadline = Instant::now() + WAIT;
        loop {
            let o = Command::new("pgrep")
                .args(["-P", &sh.to_string()])
                .output()
                .unwrap();
            if let Some(pid) = stdout_of(&o).lines().find_map(|l| l.trim().parse().ok()) {
                return pid;
            }
            assert!(Instant::now() < deadline, "no TUI process under {sh}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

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

    fn quit_and_check_restored(&self) {
        self.keys(&["q"]);
        self.check_restored(0);
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        let _ = std::fs::remove_file(tmux_socket_file(&self.socket));
    }
}

fn keys_of(v: &Value) -> BTreeSet<String> {
    v.as_object()
        .unwrap_or_else(|| panic!("not an object: {v:#}"))
        .keys()
        .cloned()
        .collect()
}

fn set(keys: &[&str]) -> BTreeSet<String> {
    keys.iter().map(|k| k.to_string()).collect()
}

fn stdout_of(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn stderr_of(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Every key of a serialized `Session`.
const SESSION_KEYS: &[&str] = &[
    "account",
    "archived_at",
    "created_at",
    "desired_running",
    "ended_gen",
    // schema v6: the conversation a fork's next start forks
    "fork_from",
    "group",
    "id",
    "last_activity_at",
    "launch_boot_id",
    "launch_gen",
    // schema v4 (e6a7226): the launch's own pane
    "launch_pane_id",
    "launch_pane_pid",
    "launch_pane_start",
    "launch_server_start",
    "launch_server_unit",
    "launch_unit",
    "parent_id",
    "path",
    "started_at",
    "status",
    "status_detail",
    "status_rev",
    "status_source",
    "status_updated_at",
    "title",
    "tmux_session",
    "tool",
    "tool_resumable",
    "tool_session_id",
];

fn session_keys_plus(extra: &[&str]) -> BTreeSet<String> {
    let mut s = set(SESSION_KEYS);
    s.extend(extra.iter().map(|k| k.to_string()));
    s
}

fn display_width(s: &str) -> usize {
    agent_swarm::core::text::width(s)
}

/// The first `n` display cells of `s` (whole grapheme clusters).
fn take_cells(s: &str, n: usize) -> String {
    use unicode_segmentation::UnicodeSegmentation;
    let mut out = String::new();
    let mut used = 0;
    for g in s.graphemes(true) {
        used += display_width(g);
        if used > n {
            break;
        }
        out.push_str(g);
    }
    out
}

/// Every entry under `dir` (relative path → "dir" or "<len> bytes #<hash>"),
/// for "nothing was written" checks. `skip` filters file names.
fn snapshot_dir(dir: &Path, skip: &dyn Fn(&str) -> bool) -> BTreeMap<String, String> {
    use std::hash::{Hash, Hasher};
    let mut out = BTreeMap::new();
    fn walk(
        base: &Path,
        d: &Path,
        skip: &dyn Fn(&str) -> bool,
        out: &mut BTreeMap<String, String>,
    ) {
        let Ok(rd) = std::fs::read_dir(d) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if skip(&name) {
                continue;
            }
            let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                out.insert(format!("{rel}/"), "dir".into());
                walk(base, &p, skip, out);
            } else {
                let bytes = std::fs::read(&p).unwrap_or_default();
                let mut h = std::collections::hash_map::DefaultHasher::new();
                bytes.hash(&mut h);
                out.insert(rel, format!("{} bytes #{:016x}", bytes.len(), h.finish()));
            }
        }
    }
    walk(dir, dir, skip, &mut out);
    out
}

// =============================================================================
// CLI: help, exit codes, JSON shapes
// =============================================================================

/// Every visible subcommand path (e.g. ["session", "start"]).
fn subcommand_paths() -> Vec<Vec<String>> {
    use clap::CommandFactory;
    fn walk(c: &clap::Command, prefix: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
        for sub in c.get_subcommands() {
            if sub.is_hide_set() {
                continue;
            }
            prefix.push(sub.get_name().to_string());
            out.push(prefix.clone());
            walk(sub, prefix, out);
            prefix.pop();
        }
    }
    let root = agent_swarm::cli::args::Cli::command();
    let mut out = Vec::new();
    walk(&root, &mut Vec::new(), &mut out);
    out
}

#[test]
fn help_works_for_every_subcommand_and_matches_help_subcommand() {
    let env = Env::new();
    let paths = subcommand_paths();
    // the tree as documented in the README
    let flat: Vec<String> = paths.iter().map(|p| p.join(" ")).collect();
    for expected in [
        "add",
        "launch",
        "list",
        "status",
        "rm",
        "rename",
        "session start",
        "session stop",
        "session restart",
        "session fork",
        "session attach",
        "session send",
        "session output",
        "session show",
        "session current",
        "session children",
        "session ack",
        "session archive",
        "session unarchive",
        "group list",
        "group add",
        "group rm",
        "group move",
        "inbox drain",
        "inbox peek",
        "import agent-deck",
        "config path",
        "config show",
        "config init",
        "recover",
        "gc",
        "doctor",
        "version",
        "completion",
    ] {
        assert!(
            flat.contains(&expected.to_string()),
            "missing {expected}: {flat:?}"
        );
    }
    assert!(
        !flat.iter().any(|p| p.starts_with("hook")),
        "hook must stay hidden"
    );

    for path in &paths {
        let mut args: Vec<&str> = path.iter().map(String::as_str).collect();
        args.push("--help");
        let o = env.output(&args);
        assert_eq!(o.status.code(), Some(0), "{args:?}: {}", stderr_of(&o));
        let out = stdout_of(&o);
        assert!(
            out.contains(&format!("Usage: agent-swarm {}", path.join(" "))),
            "{args:?}:\n{out}"
        );
        assert!(o.stderr.is_empty(), "{args:?} wrote to stderr");
        // `help <path>` prints the same text
        let mut h: Vec<&str> = vec!["help"];
        h.extend(path.iter().map(String::as_str));
        let o2 = env.output(&h);
        assert_eq!(o2.status.code(), Some(0), "{h:?}");
        assert_eq!(stdout_of(&o2), out, "{h:?} differs from --help");
        // -h (short help) works too and is no longer than --help
        args.pop();
        args.push("-h");
        let o3 = env.output(&args);
        assert_eq!(o3.status.code(), Some(0), "{args:?}");
        assert!(o3.stdout.len() <= o.stdout.len(), "{args:?}");
    }
    // the root help names the TUI and every top-level command
    let root = env.run(&["--help"]);
    assert!(
        root.contains("Run without a subcommand to open the TUI"),
        "{root}"
    );
    for p in paths.iter().filter(|p| p.len() == 1) {
        assert!(
            root.contains(&format!("  {}", p[0])),
            "{} missing:\n{root}",
            p[0]
        );
    }
    let v = env.run(&["--version"]);
    assert_eq!(
        v.trim(),
        format!("agent-swarm {}", env!("CARGO_PKG_VERSION"))
    );
    // nested --version propagates
    let v = env.run(&["session", "--version"]);
    assert!(v.contains(env!("CARGO_PKG_VERSION")), "{v}");
    // nothing was created by asking for help
    assert!(!env.db_file().exists());
}

#[test]
fn exit_codes_for_success_usage_user_error_not_found_and_ambiguous() {
    let env = Env::new();
    let work = env.work_s();
    // success
    env.run_code(&["version"], 0);
    // usage errors are clap's exit 2, with a usage line, on stderr
    for args in [
        vec!["rm"],
        vec!["list", "--bogus"],
        vec!["completion", "nosuchshell"],
        vec!["session"],
        vec!["nosuchcommand"],
        vec!["list", "--all", "--archived"],
        vec!["add", &work, "--parent", "x", "--no-parent"],
        vec!["session", "send", "x", "msg", "--message-file", "f"],
        vec!["recover", "--spacing", "soon"],
        vec!["session", "output", "x", "-n", "-1"],
    ] {
        let err = env.run_code(&args, 2);
        assert!(
            err.starts_with("error:") || err.starts_with("Usage:") || err.contains("\nUsage:"),
            "{args:?}: {err}"
        );
        assert!(
            err.contains("--help") || err.contains("Usage:"),
            "{args:?}: {err}"
        );
    }
    // user errors: exit 1, "agent-swarm: ..." on stderr, nothing on stdout
    let o = env.output(&["--json", "add", "/definitely/not/here"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(
        o.stdout.is_empty(),
        "partial JSON on error: {}",
        stdout_of(&o)
    );
    let err = stderr_of(&o);
    assert!(err.starts_with("agent-swarm: "), "{err}");
    assert!(err.contains("No such file"), "{err}");
    let err = env.run_code(&["add", &work, "-c", "nosuchtool"], 1);
    assert!(err.contains("unknown tool 'nosuchtool'"), "{err}");
    let err = env.run_code(&["add", &work, "--account", "ghost"], 1);
    assert!(err.contains("unknown account 'ghost'"), "{err}");
    let file = env.work.join("plain-file");
    std::fs::write(&file, "x").unwrap();
    let err = env.run_code(&["add", &file.to_string_lossy()], 1);
    assert!(err.contains("not a directory"), "{err}");
    // -g before a subcommand only applies to the TUI
    let err = env.run_code(&["-g", "team", "list"], 1);
    assert!(err.contains("only applies to the TUI"), "{err}");
    // not found
    let o = env.output(&["--json", "session", "show", "nobody"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(o.stdout.is_empty());
    assert!(stderr_of(&o).contains("no session matches 'nobody'"));
    env.run_code(&["rm", "nobody"], 1);
    env.run_code(&["rename", "nobody", "x"], 1);
    env.run_code(&["session", "start", "nobody"], 1);
    env.run_code(&["inbox", "peek", "nobody"], 1);
    env.run_code(&["group", "move", "nobody", "g"], 1);
    // ambiguous (case-insensitive title match of two titles)
    env.run(&["add", &work, "-t", "Api"]);
    env.run(&["add", &work, "-t", "API"]);
    let err = env.run_code(&["session", "show", "api"], 1);
    assert!(err.contains("'api' is ambiguous; candidates:"), "{err}");
    // missing message for send
    env.run(&["add", &work, "-t", "quiet"]);
    let err = env.run_code(&["session", "send", "quiet"], 1);
    assert!(err.contains("nothing to send"), "{err}");
    // send to a stopped session
    let err = env.run_code(&["session", "send", "quiet", "hi"], 1);
    assert!(err.contains("is not running"), "{err}");
    // output of a session that never ran
    let err = env.run_code(&["session", "output", "quiet"], 1);
    assert!(err.contains("is not running"), "{err}");
    // attach without a terminal
    let err = env.run_code(&["session", "attach", "quiet"], 1);
    assert!(err.contains("interactive terminal"), "{err}");
    // recover without --yes and without a terminal, nothing to do: success
    env.run_code(&["recover"], 0);
}

/// `--json` output of every command parses and has exactly the documented
/// keys (a consumer can rely on the shape).
#[test]
fn json_output_of_every_command_has_a_stable_shape() {
    let env = Env::new();
    let work = env.work_s();

    let v = env.json(&["version"]);
    assert_eq!(keys_of(&v), set(&["name", "version"]));

    let added = env.json(&["add", &work, "-t", "one", "-g", "grp"]);
    assert_eq!(keys_of(&added), set(SESSION_KEYS));
    let id = added["id"].as_str().unwrap().to_string();
    assert_eq!(
        added["tmux_session"],
        format!("as-{}", id.replace('-', "")[..12].to_owned())
    );
    assert_eq!(added["status"], "stopped");
    assert_eq!(added["status_detail"], "created");
    assert_eq!(added["launch_gen"], 0);

    let list = env.json(&["list"]);
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(
        keys_of(&list[0]),
        session_keys_plus(&["reason", "last_death"])
    );
    assert_eq!(list[0]["reason"], "new");
    let list_nr = env.json(&["list", "--no-refresh"]);
    assert_eq!(
        keys_of(&list_nr[0]),
        session_keys_plus(&["reason", "last_death"])
    );
    assert!(
        env.json(&["list", "--archived"])
            .as_array()
            .unwrap()
            .is_empty()
    );

    let st = env.json(&["status"]);
    assert_eq!(
        keys_of(&st),
        set(&[
            "total", "starting", "running", "waiting", "idle", "stopped", "error"
        ])
    );
    assert_eq!(st["total"], 1);
    assert_eq!(st["stopped"], 1);

    let started = env.json(&["session", "start", "one"]);
    assert_eq!(keys_of(&started), set(SESSION_KEYS));
    assert_eq!(started["status"], "starting");
    env.wait_status("one", "idle");

    let show = env.show("one");
    assert_eq!(
        keys_of(&show),
        session_keys_plus(&["imported_from", "deaths", "oom", "pane_live", "tmux_error"])
    );
    assert!(show["deaths"].as_array().unwrap().is_empty());
    assert_eq!(show["desired_running"], true);
    // whether it runs, by its pane (null when tmux cannot be asked)
    assert_eq!(show["pane_live"], true);
    assert_eq!(show["tmux_error"], Value::Null);

    let sent = env.json(&["session", "send", "one", "echo json-$((2*21))"]);
    assert_eq!(keys_of(&sent), set(&["sent", "session", "from"]));
    assert_eq!(sent["sent"], true);
    assert_eq!(sent["from"], Value::Null);
    env.wait_output("one", "json-42");

    let out = env.json(&["session", "output", "one", "-n", "3"]);
    assert_eq!(keys_of(&out), set(&["id", "title", "lines"]));
    assert!(out["lines"].as_array().unwrap().len() <= 3);

    let ack = env.json(&["session", "ack", "one"]);
    assert_eq!(keys_of(&ack), set(&["acknowledged", "session", "title"]));
    assert_eq!(ack["title"], "one");
    assert_eq!(ack["acknowledged"], false);

    let kids = env.json(&["session", "children", "one"]);
    assert!(kids.as_array().unwrap().is_empty());

    let cur = env.output(&["--json", "session", "current"]);
    assert_eq!(cur.status.code(), Some(1));
    assert_eq!(
        serde_json::from_slice::<Value>(&cur.stdout).unwrap(),
        Value::Null
    );

    let restarted = env.json(&["session", "restart", "one"]);
    assert_eq!(keys_of(&restarted), set(SESSION_KEYS));
    assert_eq!(restarted["launch_gen"], 2);
    env.wait_status("one", "idle");

    let stopped = env.json(&["session", "stop", "one"]);
    assert_eq!(keys_of(&stopped), set(SESSION_KEYS));
    assert_eq!(stopped["status"], "stopped");

    let renamed = env.json(&["rename", "one", "uno"]);
    assert_eq!(keys_of(&renamed), set(SESSION_KEYS));
    assert_eq!(renamed["title"], "uno");

    let groups = env.json(&["group", "list"]);
    assert_eq!(
        keys_of(&groups[0]),
        set(&[
            "name",
            "sort_order",
            "collapsed",
            "created_at",
            "session_count"
        ])
    );
    let gadd = env.json(&["group", "add", "other"]);
    assert_eq!(keys_of(&gadd), set(&["group"]));
    let moved = env.json(&["group", "move", "uno", "other"]);
    assert_eq!(keys_of(&moved), set(SESSION_KEYS));
    assert_eq!(moved["group"], "other");
    let grm = env.json(&["group", "rm", "grp"]);
    assert_eq!(keys_of(&grm), set(&["removed"]));

    let archived = env.json(&["session", "archive", "uno"]);
    assert_eq!(keys_of(&archived), set(SESSION_KEYS));
    assert!(archived["archived_at"].is_i64());
    let un = env.json(&["session", "unarchive", "uno"]);
    assert_eq!(keys_of(&un), set(SESSION_KEYS));
    assert_eq!(un["archived_at"], Value::Null);

    // inbox items (made by a child's Stop hook)
    let child = env.json(&["add", &work, "-t", "kid", "-c", "claude", "--parent", "uno"]);
    let kid = child["id"].as_str().unwrap();
    let o = env.hook(
        "Stop",
        kid,
        r#"{"last_assistant_message":"x\n===AGENT_SWARM_DONE=== status=ok summary=shape"}"#,
    );
    assert!(o.status.success());
    let peek = env.json(&["inbox", "peek", "uno"]);
    assert_eq!(peek.as_array().unwrap().len(), 1);
    assert_eq!(
        keys_of(&peek[0]),
        set(&[
            "id",
            "session_id",
            "from_session_id",
            "kind",
            "body",
            "created_at"
        ])
    );
    assert_eq!(peek[0]["from_session_id"], kid);
    let kids = env.json(&["session", "children", "uno"]);
    assert_eq!(keys_of(&kids[0]), set(SESSION_KEYS));

    // a fork (of a session with a conversation): the session object
    let o = env.hook(
        "SessionStart",
        kid,
        r#"{"session_id":"0a1b2c3d-1111-4222-8333-444455556666","source":"resume"}"#,
    );
    assert!(o.status.success());
    let forked = env.json(&["session", "fork", kid, "--no-start"]);
    assert_eq!(
        keys_of(&forked),
        session_keys_plus(&["source", "start_error"])
    );
    assert_eq!(forked["source"]["id"], kid);
    assert_eq!(forked["source"]["title"], "kid");
    assert_eq!(forked["start_error"], Value::Null);
    assert_eq!(forked["title"], "kid-fork");
    assert_eq!(forked["fork_from"], "0a1b2c3d-1111-4222-8333-444455556666");
    assert_eq!(forked["parent_id"], Value::Null);

    let launched = env.json(&["launch", &work, "-t", "fly"]);
    assert_eq!(
        keys_of(&launched),
        set(&["session", "message_sent", "note", "start_error"])
    );
    assert_eq!(launched["start_error"], Value::Null);
    assert_eq!(keys_of(&launched["session"]), set(SESSION_KEYS));
    assert_eq!(launched["message_sent"], false);
    assert_eq!(launched["note"], Value::Null);

    let gc = env.json(&["gc", "--dry-run"]);
    assert_eq!(
        keys_of(&gc),
        set(&[
            "dry_run",
            "runtime_dirs",
            "tmux_sessions",
            "tmux_buffers",
            "events_pruned",
            "errors"
        ])
    );
    let rec = env.json(&["recover", "--dry-run"]);
    assert_eq!(keys_of(&rec), set(&["dry_run", "items"]));
    let rec = env.json(&["recover"]);
    assert_eq!(keys_of(&rec), set(&["dry_run", "items"]));

    let doc = env.json(&["doctor"]);
    assert_eq!(keys_of(&doc), set(&["ok", "checks", "timings"]));
    for c in doc["checks"].as_array().unwrap() {
        assert_eq!(keys_of(c), set(&["name", "level", "message"]));
        assert!(
            ["ok", "info", "warn", "fail"].contains(&c["level"].as_str().unwrap()),
            "{c}"
        );
    }
    for t in doc["timings"].as_array().unwrap() {
        assert_eq!(
            keys_of(t),
            set(&["name", "count", "mean_us", "ewma_us", "max_us", "last_us"])
        );
    }

    let cp = env.json(&["config", "path"]);
    assert_eq!(keys_of(&cp), set(&["path", "exists"]));
    let cs = env.json(&["config", "show"]);
    assert_eq!(
        keys_of(&cs),
        set(&[
            "default_tool",
            "tmux",
            "status",
            "log",
            "inbox",
            "notify",
            "tui",
            "accounts",
            "tools"
        ])
    );

    // a session that died: show has a death record with a stable shape
    env.run(&["session", "send", "fly", "exit 7"]);
    env.wait_status("fly", "error");
    let show = env.show("fly");
    let d = &show["deaths"][0];
    assert_eq!(
        keys_of(d),
        set(&[
            "id",
            "session_id",
            "launch_gen",
            "cause",
            "exit_status",
            "exit_signal",
            "started_at",
            "died_at",
            "detected_at",
            "uptime_ms",
            "fast",
            "summary",
            "tail",
            "unit",
            "server_unit"
        ])
    );
    assert_eq!(d["cause"], "exit_code");
    assert_eq!(d["exit_status"], 7);
    let list = env.json(&["list"]);
    let fly = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["title"] == "fly")
        .unwrap();
    assert!(fly["last_death"].is_string(), "{fly:#}");
    assert!(!fly["reason"].as_str().unwrap().is_empty());

    let rm = env.json(&["rm", "fly"]);
    assert_eq!(keys_of(&rm), set(&["removed", "title"]));
    assert_eq!(rm["title"], "fly");

    // last: config init (replaces this test's config with the template;
    // AGENT_SWARM_SOCKET still keeps everything on the private socket)
    let err = env.run_code(&["--json", "config", "init"], 1);
    assert!(err.contains("already exists"), "{err}");
    let ci = env.json(&["config", "init", "--force"]);
    assert_eq!(keys_of(&ci), set(&["path"]));
    assert_eq!(ci["path"], env.config_file().to_string_lossy().as_ref());
    let cs = env.json(&["config", "show"]);
    assert_eq!(cs["default_tool"], "claude", "the template's default");
    let cp = env.json(&["config", "path"]);
    assert_eq!(cp["exists"], true);
}

// =============================================================================
// CLI: session lookup
// =============================================================================

#[test]
fn lookup_by_id_prefix_tmux_name_title_case_and_whitespace() {
    let env = Env::new();
    let work = env.work_s();
    let a = env.json(&["add", &work, "-t", "Ärger Café"]);
    let id = a["id"].as_str().unwrap().to_string();
    let tmux = a["tmux_session"].as_str().unwrap().to_string();
    let by = |q: &str| env.id_of(q);
    assert_eq!(by(&id), id);
    assert_eq!(by(&id.to_uppercase()), id, "upper-case ids/prefixes work");
    assert_eq!(by(&id[..8]), id);
    assert_eq!(by(&tmux), id);
    assert_eq!(by("Ärger Café"), id);
    assert_eq!(by("  Ärger Café\t"), id, "the query is trimmed");
    assert_eq!(by("ärger café"), id, "unicode case-insensitive title");
    assert_eq!(by("ÄRGER CAFÉ"), id);
    // empty and whitespace-only queries match nothing
    for q in ["", "   "] {
        let err = env.run_code(&["session", "show", q], 1);
        assert!(err.contains("no session matches"), "{q:?}: {err}");
    }
    // a prefix that is not a prefix of the id
    env.run_code(&["session", "show", &id[1..9]], 1);
    // ambiguity lists every candidate (short id and group/title, `/title`
    // when ungrouped) and changes nothing
    let b = env.json(&["add", &work, "-t", "ärger café"]);
    let err = env.run_code(&["rm", "ÄRGER CAFÉ"], 1);
    assert!(err.contains("is ambiguous; candidates:"), "{err}");
    assert!(
        err.contains(&format!("  {}  /Ärger Café", &id[..8])),
        "{err}"
    );
    assert!(
        err.contains(&format!(
            "  {}  /ärger café",
            &b["id"].as_str().unwrap()[..8]
        )),
        "{err}"
    );
    assert_eq!(by("/Ärger Café"), id, "a candidate as listed resolves");
    assert_eq!(env.titles(&[]).len(), 2);
    // an exact title still wins over the case-insensitive match
    assert_eq!(by("Ärger Café"), id);
}

#[test]
fn an_ambiguous_id_prefix_lists_all_candidates_and_touches_nothing() {
    let env = Env::new();
    let work = env.work_s();
    // An id prefix needs at least 4 characters (e6a7226): random ids
    // practically never share 4, so 16 rows with chosen ids are written
    // next to one added through the CLI; three share the prefix `abcd`.
    let mut ids = vec![
        env.json(&["add", &work, "-t", "s00"])["id"]
            .as_str()
            .unwrap()
            .to_string(),
    ];
    {
        let conn = rusqlite::Connection::open(env.db_file()).unwrap();
        for i in 1..17u32 {
            let id = match i {
                1..=3 => format!("abcd{i}{i}{i}{i}-0000-4000-8000-00000000000{i}"),
                _ => format!("{i:08x}-1111-4000-8000-{i:012x}"),
            };
            conn.execute(
                "INSERT INTO sessions (id, title, path, tool, status, status_source, \
                 status_updated_at, tmux_session, created_at) \
                 VALUES (?1, ?2, ?3, 'shell', 'stopped', 'system', 1, ?4, 1)",
                rusqlite::params![
                    id,
                    format!("s{i:02}"),
                    work,
                    agent_swarm::core::manager::tmux_name_for(&id)
                ],
            )
            .unwrap();
            ids.push(id);
        }
    }
    let group: Vec<&String> = ids.iter().filter(|i| i.starts_with("abcd")).collect();
    assert_eq!(group.len(), 3);
    let q = "abcd".to_string();
    for cmd in [
        vec!["rm", q.as_str()],
        vec!["rename", q.as_str(), "zzz"],
        vec!["session", "start", q.as_str()],
        vec!["session", "archive", q.as_str()],
    ] {
        let err = env.run_code(&cmd, 1);
        assert!(
            err.contains(&format!("'{q}' is ambiguous")),
            "{cmd:?}: {err}"
        );
        for id in &group {
            assert!(err.contains(&id[..8]), "{id} not listed: {err}");
        }
    }
    let list = env.json(&["list"]);
    assert_eq!(list.as_array().unwrap().len(), 17);
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|s| s["status"] == "stopped")
    );
    assert!(
        list.as_array()
            .unwrap()
            .iter()
            .all(|s| s["archived_at"].is_null())
    );
    // a longer unique prefix (of at least 4 characters) resolves
    for id in &ids {
        let unique = (4..=36)
            .map(|n| &id[..n])
            .find(|p| ids.iter().filter(|o| o.starts_with(p)).count() == 1)
            .unwrap();
        assert_eq!(env.id_of(unique), *id);
    }
    // a shorter one never does, even when it is unique (e6a7226)
    let err = env.run_code(&["session", "show", "abc"], 1);
    assert!(err.contains("no session matches 'abc'"), "{err}");
}

fn mk_session(id: &str, title: &str) -> agent_swarm::core::Session {
    use agent_swarm::core::model::{Session, Status, StatusSource, Tool};
    Session {
        id: id.to_string(),
        title: title.to_string(),
        path: "/w".into(),
        group: None,
        tool: Tool::Shell,
        account: None,
        status: Status::Stopped,
        status_source: StatusSource::System,
        status_detail: None,
        status_updated_at: 0,
        status_rev: 0,
        tmux_session: agent_swarm::core::manager::tmux_name_for(id),
        tool_session_id: None,
        tool_resumable: false,
        parent_id: None,
        created_at: 0,
        last_activity_at: None,
        archived_at: None,
        launch_gen: 0,
        desired_running: false,
        ended_gen: 0,
        started_at: None,
        launch_boot_id: None,
        launch_server_start: None,
        launch_unit: None,
        launch_server_unit: None,
        launch_pane_id: None,
        launch_pane_pid: None,
        launch_pane_start: None,
        fork_from: None,
    }
}

/// KNOWN (being fixed elsewhere): a one-character query matches an id
/// prefix before the case-insensitive title.
#[test]
fn a_case_insensitive_title_beats_a_one_character_id_prefix() {
    use agent_swarm::core::manager::resolve_in;
    let all = vec![
        mk_session("d0000000-0000-4000-8000-000000000000", "other"),
        mk_session("a0000000-0000-4000-8000-000000000000", "D"),
    ];
    let s = resolve_in(&all, "d").unwrap();
    assert_eq!(s.title, "D", "'d' should name the session titled 'D'");
}

mod resolve_props {
    use super::*;
    use agent_swarm::core::Error;
    use agent_swarm::core::manager::resolve_in;
    use proptest::prelude::*;

    /// Moderate case counts; `XCT_CASES` raises them for a bug hunt and
    /// `XCT_SEED` replays a run. Failures are never persisted to files.
    pub fn cfg(cases: u32) -> ProptestConfig {
        let mut c = ProptestConfig {
            cases: std::env::var("XCT_CASES")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(cases),
            failure_persistence: None,
            ..ProptestConfig::default()
        };
        if let Some(seed) = std::env::var("XCT_SEED").ok().and_then(|v| v.parse().ok()) {
            c.rng_seed = proptest::test_runner::RngSeed::Fixed(seed);
        }
        c
    }

    fn uuid_like() -> impl Strategy<Value = String> {
        // a small alphabet makes shared prefixes (of 4+ characters) common
        "[0-1a]{6}[0-3a-c]{2}-[0-9a-f]{4}-4[0-9a-f]{3}-8[0-9a-f]{3}-[0-9a-f]{12}"
    }

    proptest! {
        #![proptest_config(cfg(256))]

        /// Full ids, tmux names and exact titles always resolve to their
        /// session; a prefix of at least 4 characters resolves iff it is
        /// unique (titles here never look like hex, so the title rules do
        /// not interfere); an ambiguous prefix lists every candidate; a
        /// shorter prefix never matches (e6a7226).
        #[test]
        fn resolve_rules(
            ids in proptest::collection::btree_set(uuid_like(), 1..12),
            // stored titles are trimmed (validate_title), never hex-like
            titles in proptest::collection::btree_set("[g-z][g-z ]{0,5}[g-z]", 12),
            plen in 1usize..7,
        ) {
            let all: Vec<_> = ids
                .iter()
                .zip(titles.iter())
                .map(|(id, t)| mk_session(id, t))
                .collect();
            for s in &all {
                prop_assert_eq!(&resolve_in(&all, &s.id).unwrap().id, &s.id);
                prop_assert_eq!(&resolve_in(&all, &s.tmux_session).unwrap().id, &s.id);
                prop_assert_eq!(&resolve_in(&all, &s.title).unwrap().id, &s.id);
                prop_assert_eq!(
                    &resolve_in(&all, &format!(" {} ", s.title.to_uppercase())).unwrap().id,
                    &s.id
                );
                let prefix = &s.id[..plen];
                if plen < agent_swarm::core::manager::MIN_ID_PREFIX {
                    prop_assert!(
                        matches!(resolve_in(&all, prefix), Err(Error::SessionNotFound(_))),
                        "a {plen}-character prefix matched"
                    );
                    continue;
                }
                let matching: Vec<_> = all.iter().filter(|o| o.id.starts_with(prefix)).collect();
                match resolve_in(&all, prefix) {
                    Ok(r) => {
                        prop_assert_eq!(matching.len(), 1);
                        prop_assert_eq!(&r.id, &s.id);
                    }
                    Err(Error::Ambiguous { candidates, .. }) => {
                        prop_assert!(matching.len() > 1);
                        let got: BTreeSet<_> = candidates.iter().map(|(i, _)| i.clone()).collect();
                        let want: BTreeSet<_> = matching.iter().map(|o| o.id.clone()).collect();
                        prop_assert_eq!(got, want);
                    }
                    Err(e) => prop_assert!(false, "unexpected {e}"),
                }
            }
            prop_assert!(matches!(resolve_in(&all, "zz-not-there"), Err(Error::SessionNotFound(_))));
            prop_assert!(matches!(resolve_in(&all, " \t "), Err(Error::SessionNotFound(_))));
        }
    }
}

// =============================================================================
// CLI: hostile titles, groups and paths
// =============================================================================

/// Titles that must survive add / show / list / rename unchanged.
const HOSTILE_TITLES: &[&str] = &[
    "with spaces in it",
    "it's \"quoted\" `back` $HOME",
    "日本語のタイトル",
    "🚀 launch 👨‍👩‍👧 family",
    "e\u{301}cole combining",
    "שלום עולם RTL",
    "مرحبا بالعالم",
    "-leading-dash",
    "--double-dash",
    "semi;colon&amp|pipe>redir",
    "back\\slash",
    "*glob?[x]",
    "\u{200b}zero width",
    "ＦＵＬＬＷＩＤＴＨ",
];

#[test]
fn hostile_titles_groups_and_paths_round_trip() {
    let env = Env::new();
    let weird_dir = env.dir("dir with 'single' \"double\" spaces 日本 🚀 -x");
    let mut ids = Vec::new();
    for (i, t) in HOSTILE_TITLES.iter().enumerate() {
        let group = format!("grp {} «{}»", i % 3, ["β", "日本", "-g"][i % 3]);
        let title_arg = format!("--title={t}");
        let group_arg = format!("--group={group}");
        let s = env.json(&["add", &title_arg, &group_arg, "--", &weird_dir]);
        assert_eq!(s["title"], *t, "title changed");
        assert_eq!(s["group"], group.as_str());
        assert_eq!(s["path"], weird_dir.as_str());
        ids.push(s["id"].as_str().unwrap().to_string());
        // found by its title (needs `--` for titles that look like flags)
        let shown = env.json(&["session", "show", "--", t]);
        assert_eq!(shown["id"], ids[i].as_str());
        // the text output contains it verbatim
        let text = env.run(&["session", "show", "--", t]);
        assert!(text.contains(t), "{t}: {text}");
    }
    let list = env.json(&["list"]);
    let got: BTreeSet<String> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["title"].as_str().unwrap().to_string())
        .collect();
    let want: BTreeSet<String> = HOSTILE_TITLES.iter().map(|s| s.to_string()).collect();
    assert_eq!(got, want);
    // list -g filters on the exact (weird) group name
    let g0 = env.titles(&["-g", "grp 0 «β»"]);
    assert_eq!(g0.len(), HOSTILE_TITLES.len().div_ceil(3), "{g0:?}");
    // the text table shows every title (all fit in 40 cells)
    let table = env.run(&["list"]);
    for t in HOSTILE_TITLES {
        assert!(table.contains(t), "{t} missing from:\n{table}");
    }
    // rename to another hostile title and back
    for (i, t) in HOSTILE_TITLES.iter().enumerate() {
        let tmp = format!("{t} (renamed)");
        let r = env.json(&["rename", "--", &ids[i], &tmp]);
        assert_eq!(r["title"], tmp.as_str());
        let r = env.json(&["rename", "--", &ids[i], t]);
        assert_eq!(r["title"], *t);
    }
    // a 200-character title is the maximum
    let long: String = "長".repeat(200);
    let s = env.json(&["add", &env.work_s(), "-t", &long]);
    assert_eq!(s["title"], long.as_str());
    let table = env.run(&["list"]);
    let line = table.lines().find(|l| l.contains("長長長")).unwrap();
    let cell: String = line.split("  ").nth(1).unwrap().to_string();
    assert!(cell.ends_with('…'), "{cell}");
    assert!(display_width(&cell) <= 40, "{cell}");
}

#[test]
fn a_shell_session_starts_in_a_directory_with_quotes_spaces_and_unicode() {
    let env = Env::new();
    let dir = env.dir("it's a \"dir\" $(echo no) 日本 🚀");
    env.run(&["add", "-t", "weird-cwd", "--", &dir]);
    env.run(&["session", "start", "weird-cwd"]);
    env.wait_status("weird-cwd", "idle");
    env.run(&["session", "send", "weird-cwd", "pwd; echo cwd-done"]);
    let out = env.wait_output("weird-cwd", "cwd-done");
    assert!(out.contains(&dir), "pwd mismatch:\n{out}\nwant {dir}");
    assert!(!env.work.join("no").exists());
    // the command substitution in the directory name never ran
    let shown = env.show("weird-cwd");
    assert_eq!(shown["path"], dir.as_str());
}

#[test]
fn title_and_group_validation_errors() {
    let env = Env::new();
    let work = env.work_s();
    for (t, msg) in [
        ("", "must not be empty"),
        ("   ", "must not be empty"),
        ("a\nb", "control characters"),
        ("tab\there", "control characters"),
        ("esc\u{1b}[31m", "control characters"),
        ("del\u{7f}", "control characters"),
        // (a trailing U+0085 is White_Space and simply trimmed)
        ("ne\u{85}l", "control characters"),
    ] {
        let title_arg = format!("--title={t}");
        let err = env.run_code(&["add", &work, &title_arg], 1);
        assert!(err.contains(msg), "{t:?}: {err}");
    }
    let long = "x".repeat(201);
    let err = env.run_code(&["add", &work, "-t", &long], 1);
    assert!(err.contains("longer than 200"), "{err}");
    // leading/trailing whitespace is trimmed
    let s = env.json(&["add", &work, "-t", "  padded  "]);
    assert_eq!(s["title"], "padded");
    let err = env.run_code(&["rename", "padded", "  "], 1);
    assert!(err.contains("must not be empty"), "{err}");
    let err = env.run_code(&["rename", "padded", "a\u{1b}b"], 1);
    assert!(err.contains("control characters"), "{err}");
    // groups
    for g in ["", "   "] {
        let err = env.run_code(&["group", "add", g], 1);
        assert!(err.contains("must not be empty"), "{g:?}: {err}");
    }
    for g in ["a\nb", "x\u{1b}y", &"g".repeat(101)] {
        let err = env.run_code(&["group", "add", g], 1);
        assert!(err.contains("invalid group name"), "{g:?}: {err}");
        let err = env.run_code(&["group", "move", "padded", g], 1);
        assert!(err.contains("invalid group name"), "{g:?}: {err}");
    }
    // nothing invalid was stored
    assert_eq!(env.titles(&[]), vec!["padded"]);
    assert!(env.json(&["group", "list"]).as_array().unwrap().is_empty());
}

#[test]
fn defaulted_titles_respect_the_length_limit() {
    let env = Env::new();
    let name = "d".repeat(200);
    let a = env.dir(&format!("a/{name}"));
    let b = env.dir(&format!("b/{name}"));
    let first = env.json(&["add", &a]);
    assert_eq!(first["title"].as_str().unwrap().chars().count(), 200);
    let second = env.json(&["add", &b]);
    let t = second["title"].as_str().unwrap().to_string();
    assert!(
        t.chars().count() <= 200,
        "title has {} chars",
        t.chars().count()
    );
    // whatever the title is, renaming a session to its own title works
    env.run(&["rename", second["id"].as_str().unwrap(), &t]);
}

// =============================================================================
// CLI: list table
// =============================================================================

/// Column start (in display cells) of `needle` in `line`, searching after
/// byte offset `from`.
fn col_of(line: &str, needle: &str, from: usize) -> (usize, usize) {
    let i = from
        + line[from..]
            .find(needle)
            .unwrap_or_else(|| panic!("{needle:?} not in {line:?}"));
    (display_width(&line[..i]), i + needle.len())
}

#[test]
fn list_table_aligns_wide_combining_and_rtl_titles() {
    let env = Env::new();
    let titles = [
        "abc",
        "日本語タイトル",
        "🚀rocket",
        "e\u{301}cole",
        "ＦＵＬＬ",
        "שלום",
        "한국어",
        "x",
    ];
    let groups = ["チーム", "g", "-", "日本語グループ"];
    for (i, t) in titles.iter().enumerate() {
        let g = groups[i % groups.len()];
        if g == "-" {
            env.run(&["add", &env.work_s(), "-t", t]);
        } else {
            env.run(&["add", &env.work_s(), "-t", t, "-g", g]);
        }
    }
    let mut c = env.cmd();
    c.env_remove("NO_COLOR"); // stdout is a pipe: still no colours
    let o = c.arg("list").output().unwrap();
    assert!(o.status.success());
    let table = stdout_of(&o);
    assert!(
        !table.contains('\u{1b}'),
        "escape codes in piped output:\n{table}"
    );
    let lines: Vec<&str> = table.lines().collect();
    assert_eq!(lines.len(), titles.len() + 1, "{table}");
    let header = lines[0];
    let (g0, _) = col_of(header, "GROUP", 0);
    let (t0, _) = col_of(header, "TOOL", 0);
    let (s0, _) = col_of(header, "STATUS", 0);
    let (p0, _) = col_of(header, "PATH", 0);
    for line in &lines[1..] {
        let title = titles.iter().find(|t| line.contains(**t)).unwrap();
        let (_, after_title) = col_of(line, title, 9);
        let group = groups
            .iter()
            .find(|g| line[after_title..].trim_start().starts_with(**g))
            .unwrap();
        let (g, after_group) = col_of(line, group, after_title);
        let (t, after_tool) = col_of(line, "shell", after_group);
        let (s, _) = col_of(line, "stopped", after_tool);
        let (p, _) = col_of(line, &env.work_s(), after_tool);
        assert_eq!(
            (g, t, s, p),
            (g0, t0, s0, p0),
            "misaligned row {line:?}\n{table}"
        );
    }
}

/// The same table read back from a real terminal emulator (tmux): every
/// row's GROUP column must start at the same screen column.
fn tmux_columns_of_prefixes(prefixes: &[String]) -> Vec<u16> {
    let host = Host::bare(200, 10);
    let mut cols = Vec::new();
    for (i, p) in prefixes.iter().enumerate() {
        let f = host.dir.path().join(format!("prefix-{i}"));
        std::fs::write(&f, p).unwrap();
        let win = format!("w{i}");
        let o = host.tmux(&[
            "new-window",
            "-d",
            "-n",
            &win,
            "/bin/sh",
            "-c",
            &format!("cat {}; exec sleep 600", sh_quote(&f.to_string_lossy())),
        ]);
        assert!(o.status.success(), "{}", stderr_of(&o));
        let target = format!("tui:{win}");
        // the cursor stops right after the printed prefix
        let deadline = Instant::now() + WAIT;
        let col = loop {
            let o = host.tmux(&["display-message", "-p", "-t", &target, "#{cursor_x}"]);
            let x: u16 = stdout_of(&o).trim().parse().unwrap_or(0);
            let shown = stdout_of(&host.tmux(&["capture-pane", "-p", "-t", &target]));
            if x > 0 && !shown.trim().is_empty() {
                // stable for a moment
                std::thread::sleep(Duration::from_millis(100));
                let o = host.tmux(&["display-message", "-p", "-t", &target, "#{cursor_x}"]);
                let y: u16 = stdout_of(&o).trim().parse().unwrap_or(0);
                if x == y {
                    break x;
                }
            }
            assert!(Instant::now() < deadline, "no cursor position for {p:?}");
            std::thread::sleep(Duration::from_millis(50));
        };
        cols.push(col);
    }
    cols
}

fn list_prefixes_up_to_group(env: &Env) -> Vec<String> {
    let table = env.run(&["list"]);
    let mut out = Vec::new();
    for (i, line) in table.lines().enumerate() {
        let needle = if i == 0 { "GROUP" } else { "  -  " };
        let at = line.find(needle).unwrap();
        let at = if i == 0 { at } else { at + 2 };
        out.push(line[..at].to_string());
    }
    out
}

#[test]
fn list_table_lines_up_in_a_real_terminal() {
    let env = Env::new();
    for t in [
        "abc",
        "日本語",
        "🚀x",
        "e\u{301}e\u{301}",
        "ＦＵＬＬ",
        "שלום",
        "한국어",
    ] {
        env.run(&["add", &env.work_s(), "-t", t]);
    }
    let prefixes = list_prefixes_up_to_group(&env);
    let cols = tmux_columns_of_prefixes(&prefixes);
    assert!(
        cols.iter().all(|c| *c == cols[0]),
        "GROUP column starts at different screen columns: {cols:?} for {prefixes:#?}"
    );
}

#[test]
fn list_table_lines_up_halfwidth_katakana_in_a_real_terminal() {
    let env = Env::new();
    for t in ["abc", "\u{FF76}\u{FF9E}\u{FF77}\u{FF9E}"] {
        env.run(&["add", &env.work_s(), "-t", t]);
    }
    let prefixes = list_prefixes_up_to_group(&env);
    let cols = tmux_columns_of_prefixes(&prefixes);
    assert!(
        cols.iter().all(|c| *c == cols[0]),
        "GROUP column starts at different screen columns: {cols:?} for {prefixes:#?}"
    );
}

#[test]
fn output_into_a_closed_pipe_is_quiet() {
    let env = Env::new();
    for i in 0..3 {
        env.run(&["add", &env.work_s(), "-t", &format!("p{i}")]);
    }
    for args in [
        vec!["list"],
        vec!["--json", "list"],
        vec!["completion", "bash"],
        vec!["doctor"],
        vec!["--help"],
    ] {
        let mut child = env
            .cmd()
            .args(&args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // close the read end before the child writes anything
        drop(child.stdout.take());
        let o = child.wait_with_output().unwrap();
        let err = stderr_of(&o);
        assert!(!err.contains("panicked"), "{args:?} panicked: {err}");
        assert!(!err.contains("Broken pipe"), "{args:?} complained: {err}");
        // exit like `yes | head`: success or killed by SIGPIPE
        use std::os::unix::process::ExitStatusExt;
        assert!(
            o.status.success() || o.status.signal() == Some(13),
            "{args:?}: {}",
            o.status
        );
    }
}

#[test]
fn cli_text_output_never_contains_raw_control_characters() {
    let env = Env::new();
    let evil = env
        .home()
        .join("w")
        .join("evil\u{1b}]0;pwned\u{7}\u{1b}[2J");
    std::fs::create_dir_all(&evil).unwrap();
    env.run(&["add", &evil.to_string_lossy(), "-t", "evil"]);
    for args in [
        vec!["list"],
        vec!["session", "show", "evil"],
        vec!["session", "children", "evil"],
    ] {
        let out = env.run(&args);
        let bad: Vec<char> = out
            .chars()
            .filter(|c| c.is_control() && *c != '\n')
            .collect();
        assert!(
            bad.is_empty(),
            "{args:?} printed control characters {bad:?}:\n{out:?}"
        );
    }
}

// =============================================================================
// CLI: doctor
// =============================================================================

fn check<'a>(doc: &'a Value, name: &str) -> &'a Value {
    doc["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no {name} check: {doc:#}"))
}

fn doctor(env: &Env) -> (i32, Value) {
    let o = env.output(&["--json", "doctor"]);
    let v: Value = serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|e| panic!("doctor json: {e}: {}", stdout_of(&o)));
    (o.status.code().unwrap(), v)
}

/// The data dir without `-shm` (readers update its read marks) and
/// without an empty `-wal` (a read-only open of a cleanly closed WAL
/// database creates one; reported separately by
/// `doctor_creates_no_files_next_to_the_database`).
fn data_snapshot(env: &Env) -> BTreeMap<String, String> {
    let mut s = snapshot_dir(&env.data_dir(), &|n| n.ends_with("-shm"));
    s.retain(|k, v| !(k.ends_with("-wal") && v.starts_with("0 bytes")));
    s
}

#[test]
fn doctor_on_an_empty_setup_reports_defaults_and_creates_nothing() {
    let env = Env::new();
    std::fs::remove_dir_all(env.root.path().join("config")).unwrap();
    std::fs::remove_dir_all(env.data_dir()).unwrap();
    let (code, doc) = doctor(&env);
    assert_eq!(code, 0, "{doc:#}");
    assert_eq!(doc["ok"], true);
    let c = check(&doc, "config");
    assert_eq!(c["level"], "ok");
    assert!(
        c["message"]
            .as_str()
            .unwrap()
            .contains("not present; using defaults"),
        "{c}"
    );
    let d = check(&doc, "database");
    assert_eq!(d["level"], "info");
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("does not exist yet"),
        "{d}"
    );
    let t = check(&doc, "tmux server");
    let msg = t["message"].as_str().unwrap();
    assert!(
        msg.contains(&env.socket),
        "doctor must use AGENT_SWARM_SOCKET: {msg}"
    );
    assert!(msg.contains("not running"), "{msg}");
    assert!(
        check(&doc, "status pass")["message"]
            .as_str()
            .unwrap()
            .contains("0 sessions")
    );
    assert!(doc["timings"].as_array().unwrap().is_empty());
    // the text form says the same and also exits 0
    let text = env.run(&["doctor"]);
    assert!(text.contains("does not exist yet"), "{text}");
    // nothing was created: no data dir, no config dir, no tmux server
    assert!(!env.data_dir().exists(), "doctor created the data dir");
    assert!(
        !env.root.path().join("config").exists(),
        "doctor created the config dir"
    );
    assert!(
        !tmux_socket_file(&env.socket).exists(),
        "doctor started a tmux server"
    );
    // --reset-perf with no database writes nothing either
    env.run(&["doctor", "--reset-perf"]);
    assert!(!env.data_dir().exists());
}

#[test]
fn doctor_on_a_healthy_setup_is_read_only() {
    let env = Env::new();
    let work = env.work_s();
    env.run(&["add", &work, "-t", "healthy", "-g", "g"]);
    env.run(&["session", "start", "healthy"]);
    env.wait_status("healthy", "idle");
    env.run(&["list"]);
    let before = data_snapshot(&env);
    let (code, doc) = doctor(&env);
    assert_eq!(code, 0, "{doc:#}");
    assert_eq!(doc["ok"], true);
    let names: Vec<&str> = doc["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    for n in [
        "version",
        "config",
        "log",
        "tmux",
        "tmux server",
        "claude",
        "database",
        "orphans",
        "server launch",
        "status pass",
        "deaths 24h",
        "deaths 7d",
        "inbox",
    ] {
        assert!(names.contains(&n), "missing {n}: {names:?}");
    }
    assert!(
        check(&doc, "tmux server")["message"]
            .as_str()
            .unwrap()
            .contains("running, 1 sessions")
    );
    assert!(
        check(&doc, "database")["message"]
            .as_str()
            .unwrap()
            .contains("integrity ok")
    );
    assert_eq!(check(&doc, "orphans")["level"], "ok");
    let sp = check(&doc, "status pass")["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        sp.contains("1 sessions") && sp.contains("0 pending"),
        "{sp}"
    );
    assert!(!names.contains(&"recover"), "nothing to recover: {names:?}");
    assert!(!doc["timings"].as_array().unwrap().is_empty());
    // doctor wrote nothing (database file, WAL, runtime dirs, tmux.conf)
    assert_eq!(data_snapshot(&env), before, "doctor changed the data dir");
    // a pending change is only reported: kill the session behind its back
    let name = env.show("healthy")["tmux_session"]
        .as_str()
        .unwrap()
        .to_string();
    let before = data_snapshot(&env);
    assert!(
        env.tmux(&["kill-session", "-t", &format!("={name}")])
            .status
            .success()
    );
    let (_, doc) = doctor(&env);
    let sp = check(&doc, "status pass")["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(sp.contains("1 pending"), "{sp}");
    let rec = check(&doc, "recover");
    assert_eq!(rec["level"], "warn");
    assert!(rec["message"].as_str().unwrap().contains("healthy"));
    assert_eq!(data_snapshot(&env), before, "the dry pass wrote something");
    assert_eq!(env.json(&["list", "--no-refresh"])[0]["status"], "idle");
    // --reset-perf is the one write: timings are gone afterwards
    env.run(&["doctor", "--reset-perf"]);
    let (_, doc) = doctor(&env);
    let names: Vec<&str> = doc["timings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.is_empty(), "timings survived --reset-perf: {names:?}");
}

#[test]
fn doctor_reports_a_missing_tmux_binary_and_list_degrades() {
    let env = Env::new();
    env.run(&["add", &env.work_s(), "-t", "x"]);
    let cfg = std::fs::read_to_string(env.config_file())
        .unwrap()
        .replacen(
            "[tmux]\n",
            "[tmux]\nbinary = \"/nonexistent/tmux-xyz\"\n",
            1,
        );
    env.write_config(&cfg);
    let before = data_snapshot(&env);
    let (code, doc) = doctor(&env);
    assert_eq!(code, 1, "{doc:#}");
    assert_eq!(doc["ok"], false);
    let t = check(&doc, "tmux");
    assert_eq!(t["level"], "fail");
    assert!(t["message"].as_str().unwrap().contains("not found"), "{t}");
    assert_eq!(check(&doc, "status pass")["level"], "fail");
    assert_eq!(data_snapshot(&env), before);
    // list still answers from the database, with a warning, exit 0
    let o = env.output(&["--json", "list"]);
    assert!(o.status.success(), "{}", stderr_of(&o));
    assert!(
        stderr_of(&o).contains("tmux unavailable"),
        "{}",
        stderr_of(&o)
    );
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v[0]["title"], "x");
    // starting cannot work and says why
    let err = env.run_code(&["session", "start", "x"], 1);
    assert!(err.contains("not found"), "{err}");
}

#[test]
fn doctor_rejects_a_binary_that_is_not_tmux() {
    let env = Env::new();
    let cfg = std::fs::read_to_string(env.config_file())
        .unwrap()
        .replacen("[tmux]\n", "[tmux]\nbinary = \"/bin/false\"\n", 1);
    env.write_config(&cfg);
    let (_, doc) = doctor(&env);
    let t = check(&doc, "tmux");
    assert_ne!(t["level"], "ok", "{t}");
}

/// Breaks the config of an [`Env`].
type Breaker = Box<dyn Fn(&Env)>;

#[test]
fn doctor_reports_broken_configs_but_still_uses_the_private_socket() {
    let env = Env::new();
    let cases: Vec<(&str, Breaker, &str)> = vec![
        (
            "unknown key",
            Box::new(|e: &Env| e.write_config("bogus_key = 1\n")),
            "bogus_key",
        ),
        (
            "bad toml",
            Box::new(|e: &Env| e.write_config("[tmux\nsocket_name = 3\n")),
            "line",
        ),
        (
            "socket named default",
            Box::new(|e: &Env| e.write_config("[tmux]\nsocket_name = \"default\"\n")),
            "default",
        ),
        (
            "config is a directory",
            Box::new(|e: &Env| {
                std::fs::remove_file(e.config_file()).unwrap();
                std::fs::create_dir(e.config_file()).unwrap();
            }),
            "config.toml",
        ),
    ];
    for (what, setup, needle) in cases {
        if env.config_file().is_dir() {
            std::fs::remove_dir(env.config_file()).unwrap();
        }
        setup(&env);
        let (code, doc) = doctor(&env);
        assert_eq!(code, 1, "{what}: {doc:#}");
        let c = check(&doc, "config");
        assert_eq!(c["level"], "fail", "{what}: {c}");
        assert!(
            c["message"].as_str().unwrap().contains(needle),
            "{what}: {c}"
        );
        // the remaining checks ran against the private socket
        let t = check(&doc, "tmux server")["message"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(t.contains(&env.socket), "{what}: {t}");
        // other commands refuse to run with a broken config
        let err = env.run_code(&["list"], 1);
        assert!(err.contains("config"), "{what}: {err}");
    }
    assert!(
        !env.db_file().exists(),
        "nothing ran far enough to create the database"
    );
}

#[test]
fn doctor_reports_an_unreadable_config() {
    if uid() == 0 {
        eprintln!("skipped: root can read a mode-000 file");
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    std::fs::set_permissions(env.config_file(), std::fs::Permissions::from_mode(0o000)).unwrap();
    let (code, doc) = doctor(&env);
    std::fs::set_permissions(env.config_file(), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(code, 1);
    let c = check(&doc, "config");
    assert_eq!(c["level"], "fail");
    assert!(
        c["message"].as_str().unwrap().contains("Permission denied"),
        "{c}"
    );
    assert!(
        check(&doc, "tmux server")["message"]
            .as_str()
            .unwrap()
            .contains(&env.socket)
    );
    assert!(!env.db_file().exists());
}

#[test]
fn doctor_and_list_leave_corrupt_and_too_new_databases_untouched() {
    let env = Env::new();
    // only the database files matter here (other commands create runtime/)
    let db_files = |env: &Env| {
        let mut s = data_snapshot(env);
        s.retain(|k, _| k.starts_with("agent-swarm.db"));
        s
    };
    // garbage
    std::fs::write(env.db_file(), [0x5au8; 4096]).unwrap();
    let before = data_snapshot(&env);
    let (code, doc) = doctor(&env);
    assert_eq!(code, 1);
    let d = check(&doc, "database");
    assert_eq!(d["level"], "fail");
    assert!(
        d["message"].as_str().unwrap().contains("not a database"),
        "{d}"
    );
    assert_eq!(data_snapshot(&env), before);
    let err = env.run_code(&["list"], 1);
    assert!(err.contains("not a database"), "{err}");
    assert_eq!(db_files(&env), before, "list modified a corrupt database");
    // a newer schema than this binary knows: never migrated, never written
    std::fs::remove_file(env.db_file()).unwrap();
    {
        let conn = rusqlite::Connection::open(env.db_file()).unwrap();
        conn.execute_batch("CREATE TABLE future (x); PRAGMA user_version = 99;")
            .unwrap();
    }
    let before = db_files(&env);
    let (code, doc) = doctor(&env);
    assert_eq!(code, 1);
    let d = check(&doc, "database");
    assert!(
        d["message"].as_str().unwrap().contains("schema version 99"),
        "{d}"
    );
    assert_eq!(db_files(&env), before, "doctor modified a too-new database");
    // every other command refuses it (whether they leave it byte-identical
    // is checked by `a_too_new_database_is_not_written_before_it_is_refused`)
    for args in [vec!["list"], vec!["add", &env.work_s()], vec!["gc"]] {
        let err = env.run_code(&args, 1);
        assert!(err.contains("upgrade agent-swarm"), "{args:?}: {err}");
    }
    let conn = rusqlite::Connection::open(env.db_file()).unwrap();
    let v: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(v, 99, "never migrated");
    let tables: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'sessions'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0, "no tables created");
}

#[test]
fn a_too_new_database_is_not_written_before_it_is_refused() {
    let env = Env::new();
    {
        let conn = rusqlite::Connection::open(env.db_file()).unwrap();
        conn.execute_batch("CREATE TABLE future (x); PRAGMA user_version = 99;")
            .unwrap();
    }
    let bytes = std::fs::read(env.db_file()).unwrap();
    for args in [
        vec!["list"],
        vec!["status"],
        vec!["add", &env.work_s()],
        vec!["gc"],
    ] {
        let err = env.run_code(&args, 1);
        assert!(err.contains("upgrade agent-swarm"), "{args:?}: {err}");
        assert!(
            std::fs::read(env.db_file()).unwrap() == bytes,
            "`agent-swarm {}` modified the database it refused",
            args.join(" ")
        );
    }
}

/// The previous release's schema (v2), as in tests/lifecycle.rs.
const V2_SCHEMA: &str = r#"
CREATE TABLE groups (name TEXT PRIMARY KEY, sort_order INTEGER NOT NULL DEFAULT 0,
  collapsed INTEGER NOT NULL DEFAULT 0, created_at INTEGER NOT NULL);
CREATE TABLE sessions (id TEXT PRIMARY KEY, title TEXT NOT NULL, path TEXT NOT NULL,
  group_name TEXT REFERENCES groups(name) ON UPDATE CASCADE ON DELETE SET NULL,
  tool TEXT NOT NULL, account TEXT, status TEXT NOT NULL, status_source TEXT NOT NULL,
  status_detail TEXT, status_updated_at INTEGER NOT NULL, status_rev INTEGER NOT NULL DEFAULT 0,
  tmux_session TEXT NOT NULL UNIQUE, tool_session_id TEXT, tool_resumable INTEGER NOT NULL DEFAULT 0,
  parent_id TEXT REFERENCES sessions(id) ON DELETE SET NULL, created_at INTEGER NOT NULL,
  last_activity_at INTEGER, archived_at INTEGER, launch_gen INTEGER NOT NULL DEFAULT 0);
CREATE INDEX sessions_parent ON sessions(parent_id);
CREATE INDEX sessions_group ON sessions(group_name);
CREATE TABLE inbox (id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE, from_session_id TEXT,
  kind TEXT NOT NULL, body TEXT NOT NULL, created_at INTEGER NOT NULL);
CREATE INDEX inbox_session ON inbox(session_id, id);
CREATE TABLE events (id INTEGER PRIMARY KEY AUTOINCREMENT, session_id TEXT, kind TEXT NOT NULL,
  detail TEXT, created_at INTEGER NOT NULL);
CREATE INDEX events_session ON events(session_id, id);
CREATE TABLE metrics (name TEXT PRIMARY KEY, count INTEGER NOT NULL, total_us INTEGER NOT NULL,
  max_us INTEGER NOT NULL, last_us INTEGER NOT NULL, ewma_us REAL NOT NULL, updated_at INTEGER NOT NULL);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE UNIQUE INDEX sessions_title ON sessions(title);
ALTER TABLE sessions ADD COLUMN imported_from TEXT;
CREATE UNIQUE INDEX sessions_imported_from ON sessions(imported_from) WHERE imported_from IS NOT NULL;
ALTER TABLE inbox ADD COLUMN notice TEXT;
ALTER TABLE inbox ADD COLUMN woke_at INTEGER;
PRAGMA user_version = 2;
"#;

#[test]
fn doctor_on_a_v2_database_is_byte_for_byte_read_only() {
    let env = Env::new();
    {
        let conn = rusqlite::Connection::open(env.db_file()).unwrap();
        conn.execute_batch(V2_SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO groups (name, created_at) VALUES ('old group', 1)",
            [],
        )
        .unwrap();
        for (id, title, status, archived) in [
            (
                "11111111-0000-4000-8000-000000000001",
                "was idle 日本",
                "idle",
                None,
            ),
            (
                "22222222-0000-4000-8000-000000000002",
                "was stopped",
                "stopped",
                None,
            ),
            (
                "33333333-0000-4000-8000-000000000003",
                "archived one",
                "stopped",
                Some(5),
            ),
        ] {
            conn.execute(
                "INSERT INTO sessions (id, title, path, group_name, tool, status, status_source, \
                 status_updated_at, tmux_session, created_at, launch_gen, archived_at) \
                 VALUES (?1, ?2, ?3, 'old group', 'shell', ?4, 'tmux', 1, 'as-' || substr(?1, 1, 8), 1, 2, ?5)",
                rusqlite::params![id, title, env.work_s(), status, archived],
            )
            .unwrap();
        }
    }
    let before = snapshot_dir(&env.data_dir(), &|_| false);
    let (code, doc) = doctor(&env);
    assert_eq!(code, 0, "{doc:#}");
    let d = check(&doc, "database")["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        d.contains("schema v2") && d.contains("will be migrated"),
        "{d}"
    );
    let sp = check(&doc, "status pass")["message"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(sp.contains("3 sessions (1 archived"), "{sp}");
    assert_eq!(check(&doc, "deaths")["level"], "info");
    let text = env.run(&["doctor"]);
    assert!(text.contains("schema v2"), "{text}");
    assert_eq!(
        snapshot_dir(&env.data_dir(), &|_| false),
        before,
        "doctor wrote to a v2 database (or created files next to it)"
    );
}

#[test]
fn doctor_creates_no_files_next_to_the_database() {
    let env = Env::new();
    env.run(&["add", &env.work_s(), "-t", "x"]);
    let before: BTreeSet<String> = snapshot_dir(&env.data_dir(), &|_| false)
        .into_keys()
        .collect();
    let (code, _) = doctor(&env);
    assert_eq!(code, 0);
    let after: BTreeSet<String> = snapshot_dir(&env.data_dir(), &|_| false)
        .into_keys()
        .collect();
    assert_eq!(
        after,
        before,
        "new files: {:?}",
        after.difference(&before).collect::<Vec<_>>()
    );
}

// =============================================================================
// CLI: groups, rename, rm, archive, current, inbox
// =============================================================================

fn groups_of(env: &Env) -> BTreeMap<String, i64> {
    env.json(&["group", "list"])
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["name"].as_str().unwrap().to_string(),
                g["session_count"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn group_of(env: &Env, title: &str) -> Value {
    env.show(title)["group"].clone()
}

#[test]
fn groups_add_rm_move_including_non_empty_groups() {
    let env = Env::new();
    let work = env.work_s();
    env.run(&["add", &work, "-t", "a", "-g", "team"]);
    env.run(&["add", &work, "-t", "b", "-g", "team"]);
    env.run(&["add", &work, "-t", "c"]);
    assert_eq!(groups_of(&env), BTreeMap::from([("team".into(), 2)]));
    // add is idempotent; names are case-sensitive
    env.run(&["group", "add", "team"]);
    env.run(&["group", "add", "Team"]);
    env.run(&["group", "add", "empty one"]);
    assert_eq!(
        groups_of(&env),
        BTreeMap::from([
            ("team".into(), 2),
            ("Team".into(), 0),
            ("empty one".into(), 0)
        ])
    );
    // move into a group, into a new group (created), out of any group
    assert_eq!(
        env.run(&["group", "move", "c", "team"]).trim(),
        "moved c to team"
    );
    assert_eq!(group_of(&env, "c"), "team");
    env.run(&["group", "move", "c", "brand new"]);
    assert_eq!(groups_of(&env)["brand new"], 1);
    assert_eq!(
        env.run(&["group", "move", "c"]).trim(),
        "c is now ungrouped"
    );
    assert_eq!(group_of(&env, "c"), Value::Null);
    env.run(&["group", "move", "c", "team"]);
    env.run(&["group", "move", "c", ""]);
    assert_eq!(
        group_of(&env, "c"),
        Value::Null,
        "an empty group name ungroups"
    );
    // archived sessions do not count, but keep their group
    env.run(&["session", "archive", "b"]);
    assert_eq!(groups_of(&env)["team"], 1);
    assert_eq!(group_of(&env, "b"), "team");
    // removing a non-empty group ungroups its sessions, archived ones too
    assert_eq!(
        env.run(&["group", "rm", "team"]).trim(),
        "removed group team"
    );
    assert_eq!(group_of(&env, "a"), Value::Null);
    assert_eq!(group_of(&env, "b"), Value::Null);
    assert!(!groups_of(&env).contains_key("team"));
    assert_eq!(env.titles(&["--all"]).len(), 3, "no session was deleted");
    let err = env.run_code(&["group", "rm", "team"], 1);
    assert!(err.contains("no group named 'team'"), "{err}");
    // the other case of the name is a different group and still exists
    assert!(groups_of(&env).contains_key("Team"));
    env.run(&["group", "rm", "empty one"]);
    env.run(&["group", "rm", "Team"]);
    // list -g with a removed group shows nothing
    assert!(env.titles(&["-g", "team"]).is_empty());
    // the group header text output
    let text = env.run(&["group", "list"]);
    assert!(text.contains("brand new"), "{text}");
}

#[test]
fn group_names_are_trimmed_consistently() {
    let env = Env::new();
    env.run(&["group", "add", "  spaced  "]);
    env.run(&["add", &env.work_s(), "-t", "s", "-g", "  spaced  "]);
    assert_eq!(env.titles(&["-g", "  spaced  "]), vec!["s"]);
    env.run(&["group", "rm", "  spaced  "]);
}

#[test]
fn rename_collisions_case_changes_and_no_ops() {
    let env = Env::new();
    let work = env.work_s();
    env.run(&["add", &work, "-t", "alpha"]);
    env.run(&["add", &work, "-t", "beta"]);
    for t in ["beta", " beta ", "beta\t"] {
        let err = env.run_code(&["rename", "alpha", t], 1);
        assert!(
            err.contains("a session titled 'beta' already exists"),
            "{t:?}: {err}"
        );
    }
    assert_eq!(env.titles(&[]), vec!["alpha", "beta"]);
    // renaming to the same title is a no-op success
    let r = env.json(&["rename", "alpha", "alpha"]);
    assert_eq!(r["title"], "alpha");
    // case-only changes are allowed (titles are unique case-sensitively)
    env.run(&["rename", "alpha", "ALPHA"]);
    env.run(&["rename", "ALPHA", "Beta"]);
    assert_eq!(env.titles(&[]), vec!["Beta", "beta"]);
    // now "BETA" is ambiguous
    let err = env.run_code(&["rename", "BETA", "x"], 1);
    assert!(err.contains("ambiguous"), "{err}");
    // defaulted titles are de-duplicated; explicit ones are not
    let proj = env.dir("proj");
    let t1 = env.json(&["add", &proj])["title"].clone();
    let t2 = env.json(&["add", &proj])["title"].clone();
    let t3 = env.json(&["add", &proj])["title"].clone();
    assert_eq!(
        (t1, t2, t3),
        ("proj".into(), "proj-2".into(), "proj-3".into())
    );
    let err = env.run_code(&["add", &proj, "-t", "proj"], 1);
    assert!(err.contains("already exists"), "{err}");
    let err = env.run_code(&["rename", "proj-2", "proj-3"], 1);
    assert!(err.contains("already exists"), "{err}");
    // a freed title can be reused
    env.run(&["rm", "proj-3"]);
    env.run(&["rename", "proj-2", "proj-3"]);
    let t4 = env.json(&["add", &proj])["title"].clone();
    assert_eq!(t4, "proj-2");
    // renaming a running session keeps it running under the same tmux name
    env.run(&["session", "start", "proj"]);
    let tmux = env.show("proj")["tmux_session"]
        .as_str()
        .unwrap()
        .to_string();
    env.run(&["rename", "proj", "renamed live"]);
    assert!(env.tmux_has(&tmux));
    let s = env.wait_status("renamed live", "idle");
    assert_eq!(s["tmux_session"], tmux.as_str());
}

#[test]
fn rm_running_with_and_without_force_cleans_everything_up() {
    let env = Env::new();
    let work = env.work_s();
    let p = env.json(&["add", &work, "-t", "parent"]);
    let pid = p["id"].as_str().unwrap().to_string();
    let c = env.json(&[
        "add", &work, "-t", "child", "-c", "claude", "--parent", "parent",
    ]);
    let cid = c["id"].as_str().unwrap().to_string();
    assert_eq!(c["parent_id"], pid.as_str());
    env.run(&["session", "start", "parent"]);
    env.wait_status("parent", "idle");
    let tmux = p["tmux_session"].as_str().unwrap().to_string();
    let runtime = env.data_dir().join("runtime").join(&pid);
    // an inbox item for the parent
    env.hook(
        "Stop",
        &cid,
        r#"{"last_assistant_message":"===AGENT_SWARM_DONE=== status=ok summary=x"}"#,
    );
    assert_eq!(
        env.json(&["inbox", "peek", "parent"])
            .as_array()
            .unwrap()
            .len(),
        1
    );
    // without --force: refused, nothing changed
    let err = env.run_code(&["rm", "parent"], 1);
    assert!(
        err.contains("is running") && err.contains("--force"),
        "{err}"
    );
    assert!(env.tmux_has(&tmux));
    assert_eq!(env.show("parent")["status"], "idle");
    // with --force: tmux session, runtime dir and row gone; child unlinked
    let out = env.run(&["rm", "--force", "parent"]);
    assert!(out.starts_with("removed parent ("), "{out}");
    assert!(!env.tmux_has(&tmux));
    assert!(!runtime.exists(), "runtime dir left behind");
    assert_eq!(env.show("child")["parent_id"], Value::Null);
    env.run_code(&["inbox", "peek", &pid], 1);
    let gc = env.json(&["gc", "--dry-run"]);
    assert!(gc["runtime_dirs"].as_array().unwrap().is_empty(), "{gc:#}");
    assert!(gc["tmux_sessions"].as_array().unwrap().is_empty(), "{gc:#}");
    // a session whose program died is not running: no --force needed
    env.run(&["add", &work, "-t", "dies"]);
    env.run(&["session", "start", "dies"]);
    env.wait_status("dies", "idle");
    env.run(&["session", "send", "dies", "exit 3"]);
    env.wait_status("dies", "error");
    env.run(&["rm", "dies"]);
    // removing a stopped session twice: the second is "not found"
    env.run(&["rm", "child"]);
    let err = env.run_code(&["rm", "child"], 1);
    assert!(err.contains("no session matches"), "{err}");
    assert!(env.json(&["list", "--all"]).as_array().unwrap().is_empty());
}

#[test]
fn archive_unarchive_and_the_list_filters() {
    let env = Env::new();
    let work = env.work_s();
    for (t, g) in [("a", "g1"), ("b", "g1"), ("c", "g2")] {
        env.run(&["add", &work, "-t", t, "-g", g]);
    }
    env.run(&["session", "start", "a"]);
    env.wait_status("a", "idle");
    let tmux = env.show("a")["tmux_session"].as_str().unwrap().to_string();
    // a running session needs --stop
    let err = env.run_code(&["session", "archive", "a"], 1);
    assert!(err.contains("--stop"), "{err}");
    assert!(env.tmux_has(&tmux));
    let s = env.json(&["session", "archive", "a", "--stop"]);
    assert_eq!(s["status"], "stopped");
    assert_eq!(s["desired_running"], false);
    assert!(s["archived_at"].is_i64());
    assert!(!env.tmux_has(&tmux));
    let first = env.json(&["session", "archive", "b"])["archived_at"].clone();
    // archiving again is a no-op that keeps the original time
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(env.json(&["session", "archive", "b"])["archived_at"], first);
    // list filters
    assert_eq!(env.titles(&[]), vec!["c"]);
    assert_eq!(env.titles(&["--all"]), vec!["a", "b", "c"]);
    assert_eq!(env.titles(&["-a"]), vec!["a", "b", "c"]);
    assert_eq!(env.titles(&["--archived"]), vec!["a", "b"]);
    assert_eq!(
        env.titles(&["--archived", "-g", "g2"]),
        Vec::<String>::new()
    );
    assert_eq!(env.titles(&["--archived", "--no-refresh"]), vec!["a", "b"]);
    assert_eq!(env.titles(&["--all", "-g", "g1"]), vec!["a", "b"]);
    assert_eq!(env.titles(&["-g", "g1"]), Vec::<String>::new());
    assert_eq!(env.json(&["status"])["total"], 1);
    assert_eq!(env.json(&["status", "--no-refresh"])["total"], 1);
    assert_eq!(
        env.run(&["list", "-g", "g1"]).trim(),
        "no sessions (add one with `agent-swarm add <path>`)"
    );
    // text output of an archived session says so
    let text = env.run(&["session", "show", "a"]);
    assert!(text.lines().any(|l| l.starts_with("archived ")), "{text}");
    // archived sessions cannot start, are never recovered
    let err = env.run_code(&["session", "start", "a"], 1);
    assert!(err.contains("is archived; unarchive it first"), "{err}");
    let rec = env.json(&["recover", "--dry-run"]);
    assert!(rec["items"].as_array().unwrap().is_empty(), "{rec:#}");
    // archived sessions can still be shown, renamed, moved and removed
    env.run(&["rename", "b", "b2"]);
    env.run(&["group", "move", "b2", "g2"]);
    assert_eq!(env.titles(&["--archived", "-g", "g2"]), vec!["b2"]);
    // unarchive brings them back; it is idempotent
    let u = env.json(&["session", "unarchive", "a"]);
    assert_eq!(u["archived_at"], Value::Null);
    env.run(&["session", "unarchive", "a"]);
    env.run(&["session", "unarchive", "c"]);
    assert_eq!(env.titles(&[]), vec!["a", "c"]);
    env.run(&["session", "start", "a"]);
    env.wait_status("a", "idle");
    env.run(&["rm", "b2"]);
    assert_eq!(
        env.run(&["list", "--archived"]).trim(),
        "no archived sessions"
    );
}

#[test]
fn session_current_inside_and_outside_a_session() {
    let env = Env::new();
    let work = env.work_s();
    let s = env.json(&["add", &work, "-t", "inner 日本"]);
    let id = s["id"].as_str().unwrap().to_string();
    env.run(&["session", "start", "inner 日本"]);
    env.wait_status("inner 日本", "idle");
    // outside: exit 1, `null` with --json, a message without
    let o = env.output(&["--json", "session", "current"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(stdout_of(&o).trim(), "null");
    let err = env.run_code(&["session", "current"], 1);
    assert!(err.contains("not inside"), "{err}");
    // a stale/bogus AGENT_SWARM_SESSION_ID is "not inside" too
    let o = env
        .cmd()
        .env(
            "AGENT_SWARM_SESSION_ID",
            "00000000-0000-4000-8000-000000000000",
        )
        .args(["session", "current"])
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1));
    let o = env
        .cmd()
        .env("AGENT_SWARM_SESSION_ID", &id)
        .args(["--json", "session", "current"])
        .output()
        .unwrap();
    assert!(o.status.success());
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["id"], id.as_str());
    // inside the pane: by $AGENT_SWARM_SESSION_ID, and by $TMUX/$TMUX_PANE
    // alone when the variable is gone
    // (markers are computed so the echoed command line never matches)
    env.run(&[
        "session",
        "send",
        "inner 日本",
        "\"$AGENT_SWARM_BIN\" session current; echo m1-$((6*7))-$?; \
         (unset AGENT_SWARM_SESSION_ID; \"$AGENT_SWARM_BIN\" --json session current \
         | grep -c '\"title\"'; echo m2-$((6*7))-$?)",
    ]);
    let out = env.wait_output("inner 日本", "m2-42-");
    assert!(out.contains(&format!("{id} inner 日本")), "{out}");
    assert!(out.contains("m1-42-0"), "{out}");
    assert!(out.contains("m2-42-0"), "TMUX_PANE fallback failed:\n{out}");
    // inbox/children default to the current session inside it
    env.run(&[
        "session",
        "send",
        "inner 日本",
        "\"$AGENT_SWARM_BIN\" inbox peek; echo m3-$((6*7))-$?; \
         \"$AGENT_SWARM_BIN\" session children; echo m4-$((6*7))-$?",
    ]);
    let out = env.wait_output("inner 日本", "m4-42-");
    assert!(out.contains("m3-42-0") && out.contains("m4-42-0"), "{out}");
    assert!(out.contains("inner 日本 has no children"), "{out}");
    // outside, they need a target
    let err = env.run_code(&["inbox", "drain"], 1);
    assert!(err.contains("not inside an agent-swarm session"), "{err}");
    env.run_code(&["session", "children"], 1);
}

#[test]
fn inbox_peek_keeps_and_drain_deletes_in_order() {
    let env = Env::new();
    let work = env.work_s();
    env.run(&["add", &work, "-t", "boss"]);
    let mut kids = Vec::new();
    for i in 0..3 {
        let k = env.json(&[
            "add",
            &work,
            "-t",
            &format!("kid{i}"),
            "-c",
            "claude",
            "--parent",
            "boss",
        ]);
        kids.push(k["id"].as_str().unwrap().to_string());
    }
    assert!(
        env.json(&["inbox", "peek", "boss"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(env.run(&["inbox", "peek", "boss"]), "");
    // done (sentinel), urgent (NEED:), error (StopFailure)
    env.hook(
        "Stop",
        &kids[0],
        r#"{"last_assistant_message":"all good\n===AGENT_SWARM_DONE=== status=ok summary=first \"quoted\" 日本"}"#,
    );
    env.hook(
        "Stop",
        &kids[1],
        r#"{"last_assistant_message":"NEED: a decision on the schema"}"#,
    );
    env.hook("StopFailure", &kids[2], r#"{"error":"overloaded"}"#);
    let peek = env.json(&["inbox", "peek", "boss"]);
    let kinds: Vec<&str> = peek
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["done", "urgent", "error"], "{peek:#}");
    let froms: Vec<&str> = peek
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["from_session_id"].as_str().unwrap())
        .collect();
    assert_eq!(froms, kids.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(
        peek[0]["body"]
            .as_str()
            .unwrap()
            .contains("first \"quoted\" 日本"),
        "{peek:#}"
    );
    // peek is repeatable; ids increase
    assert_eq!(env.json(&["inbox", "peek", "boss"]), peek);
    let ids: Vec<i64> = peek
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_i64().unwrap())
        .collect();
    assert!(ids.windows(2).all(|w| w[0] < w[1]), "{ids:?}");
    // the text form: one "[kind] body" line per item
    let text = env.run(&["inbox", "peek", "boss"]);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3, "{text}");
    assert!(lines[0].starts_with("[done] "), "{text}");
    assert!(lines[1].starts_with("[urgent] "), "{text}");
    // drain returns them once
    let drained = env.json(&["inbox", "drain", "boss"]);
    assert_eq!(drained, peek);
    assert!(
        env.json(&["inbox", "drain", "boss"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert!(
        env.json(&["inbox", "peek", "boss"])
            .as_array()
            .unwrap()
            .is_empty()
    );
    // children have no inbox items of their own
    for k in &kids {
        assert!(
            env.json(&["inbox", "peek", k])
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
    // a child's items survive its parent's rename and reach it by any name
    env.hook(
        "Stop",
        &kids[0],
        r#"{"last_assistant_message":"===AGENT_SWARM_DONE=== status=fail summary=again"}"#,
    );
    env.run(&["rename", "boss", "chief"]);
    let items = env.json(&["inbox", "drain", "chief"]);
    assert_eq!(items.as_array().unwrap().len(), 1);
    assert!(
        items[0]["body"].as_str().unwrap().contains("status=fail"),
        "{items:#}"
    );
}

// =============================================================================
// CLI: completion
// =============================================================================

fn have(cmd: &str) -> bool {
    Command::new("sh")
        .args(["-c", &format!("command -v {cmd} >/dev/null 2>&1")])
        .status()
        .is_ok_and(|s| s.success())
}

#[test]
fn completion_scripts_for_bash_zsh_and_fish() {
    let env = Env::new();
    let dir = tempfile::tempdir().unwrap();
    for (shell, marker) in [
        ("bash", "_agent__swarm()"),
        ("zsh", "#compdef agent-swarm"),
        ("fish", "complete -c agent-swarm"),
        ("elvish", "agent-swarm"),
        ("powershell", "agent-swarm"),
    ] {
        let script = env.run(&["completion", shell]);
        assert!(script.contains(marker), "{shell}: no {marker:?}");
        for sub in ["launch", "recover", "doctor", "unarchive", "agent-deck"] {
            assert!(script.contains(sub), "{shell}: no {sub}");
        }
        // --json is irrelevant: the script is the same
        assert_eq!(env.run(&["--json", "completion", shell]), script);
        let f = dir.path().join(format!("completion.{shell}"));
        std::fs::write(&f, &script).unwrap();
        let check = match shell {
            "bash" => Some(format!(
                "bash -n {0} && bash -c 'source {0}; complete -p agent-swarm'",
                sh_quote(&f.to_string_lossy())
            )),
            "zsh" if have("zsh") => Some(format!("zsh -n {}", sh_quote(&f.to_string_lossy()))),
            "fish" if have("fish") => Some(format!(
                "fish --no-execute {}",
                sh_quote(&f.to_string_lossy())
            )),
            _ => None,
        };
        if let Some(check) = check {
            let o = Command::new("sh").args(["-c", &check]).output().unwrap();
            assert!(
                o.status.success(),
                "{shell} rejects its script: {}",
                stderr_of(&o)
            );
            if shell == "bash" {
                assert!(stdout_of(&o).contains("agent-swarm"), "{}", stdout_of(&o));
            }
        } else {
            eprintln!("note: {shell} not installed; checked the script's content only");
        }
    }
    // bash: completing `agent-swarm sess` offers `session`
    let f = dir.path().join("completion.bash");
    let probe = format!(
        "source {}; COMP_WORDS=(agent-swarm sess); COMP_CWORD=1; COMP_LINE='agent-swarm sess'; \
         COMP_POINT=${{#COMP_LINE}}; _agent__swarm agent-swarm sess agent-swarm; \
         printf '%s\\n' \"${{COMPREPLY[@]}}\"",
        sh_quote(&f.to_string_lossy())
    );
    let o = Command::new("bash").args(["-c", &probe]).output().unwrap();
    assert!(o.status.success(), "{}", stderr_of(&o));
    assert!(
        stdout_of(&o).lines().any(|l| l == "session"),
        "{}",
        stdout_of(&o)
    );
}

// =============================================================================
// TUI: pure model helpers
// =============================================================================

mod tui_model {
    use super::*;
    pub use agent_swarm::core::death::{Cause, DeathRecord};
    pub use agent_swarm::core::model::{Group, Session, Status, StatusSource, Tool};
    pub use agent_swarm::core::recover::RecoverSummary;
    pub use agent_swarm::core::tmux::{PaneInfo, TmuxSnapshot};
    pub use agent_swarm::tui::app::{
        Action, ActionFailed, ActionOk, ActionOutcome, App, Dialog, Effect, Mode, Msg, Now,
        PreviewUpdate, Settings, StatusUpdate,
    };
    pub use agent_swarm::tui::keys::Cmd;
    pub use agent_swarm::tui::rows::{self, Row};
    pub use agent_swarm::tui::theme::Theme;
    pub use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    pub use ratatui::Terminal;
    pub use ratatui::backend::TestBackend;
    pub use ratatui::buffer::Buffer;

    pub const WALL0: i64 = 1_800_000_000_000;

    /// Titles that stress width, direction, combining and joining logic.
    pub const NASTY: &[&str] = &[
        "日本語のタイトルはとても長いです本当に長い",
        "🚀👨‍👩‍👧🇩🇪❤️ emoji",
        "e\u{301}\u{302}\u{303} combining",
        "שלום עולם",
        "مرحبا بالعالم",
        "\u{FF76}\u{FF9E}\u{FF77}\u{FF9E} halfwidth",
        "\u{200b}\u{200d}zero widths",
        "\u{202e}rtl override\u{202c}",
        "ＦＵＬＬＷＩＤＴＨ",
        "Ω≈ç√∫˜µ≤≥÷",
        "a",
        "api",
        "api-server",
        "한국어 텍스트",
        "ส่ว Thai",
        "x",
    ];

    pub const GROUPS: &[&str] = &["work", "日本", "a b", "🚀", "personal", "ｶﾞ"];

    pub fn settings(scope: Option<String>, no_color: bool) -> Settings {
        Settings {
            tools: vec!["claude".into(), "shell".into(), "aider".into()],
            default_tool: "shell".into(),
            accounts: vec!["work".into(), "日本".into()],
            default_account: None,
            home: Some(PathBuf::from("/home/u")),
            cwd: Some("/home/u/code".into()),
            detach_key: "C-q".into(),
            scope_group: scope,
            machine_name: "local".into(),
            no_color,
            theme: Theme::Terminal,
            notify: Default::default(),
            sounds: vec!["bell".into(), "complete".into()],
        }
    }

    pub fn id(i: usize) -> String {
        format!("{i:08x}-0000-4000-8000-{i:012x}")
    }

    pub fn session(i: usize, title: &str, group: Option<&str>, status: Status) -> Session {
        let id = id(i);
        Session {
            tmux_session: agent_swarm::core::manager::tmux_name_for(&id),
            id,
            title: title.to_string(),
            path: format!("/home/u/code/{title}"),
            group: group.map(str::to_string),
            tool: [Tool::Claude, Tool::Shell, Tool::Custom("aider".into())][i % 3].clone(),
            account: (i % 4 == 0).then(|| "work".to_string()),
            status,
            status_source: StatusSource::Tmux,
            status_detail: (i % 2 == 0).then(|| "detail ✓ 日本".to_string()),
            status_updated_at: WALL0 - (i as i64) * 7_777,
            status_rev: 0,
            tool_session_id: None,
            tool_resumable: false,
            parent_id: None,
            created_at: i as i64,
            last_activity_at: Some(WALL0 - 1_000),
            archived_at: None,
            launch_gen: 1,
            desired_running: i % 3 == 0,
            ended_gen: 0,
            started_at: Some(WALL0 - 60_000),
            launch_boot_id: None,
            launch_server_start: None,
            launch_unit: None,
            launch_server_unit: None,
            launch_pane_id: None,
            launch_pane_pid: None,
            launch_pane_start: None,
            fork_from: None,
        }
    }

    pub fn group(name: &str, collapsed: bool) -> Group {
        Group {
            name: name.to_string(),
            sort_order: 0,
            collapsed,
            created_at: 0,
            session_count: 0,
        }
    }

    pub fn pane(name: &str, activity: i64, dead: bool) -> PaneInfo {
        PaneInfo {
            session_name: name.into(),
            window_index: 0,
            pane_index: 0,
            pane_id: "%1".into(),
            pid: Some(1),
            dead,
            dead_status: dead.then_some(3),
            dead_signal: None,
            dead_time: None,
            current_command: "claude 日本".into(),
            current_path: "/".into(),
            activity,
            attached: u32::from(activity % 2 == 0),
            width: 200,
            height: 50,
            pane_count: 2,
        }
    }

    pub fn snapshot(sessions: &[Session], activity: i64) -> TmuxSnapshot {
        TmuxSnapshot {
            server_running: true,
            taken_at_ms: WALL0,
            sessions: sessions
                .iter()
                .filter(|s| s.status.is_live())
                .map(|s| {
                    (
                        s.tmux_session.clone(),
                        pane(&s.tmux_session, activity, false),
                    )
                })
                .collect(),
            server_start: None,
            server_pid: None,
        }
    }

    pub fn death(s: &Session, cause: Cause, summary: &str) -> DeathRecord {
        DeathRecord {
            id: 1,
            session_id: s.id.clone(),
            launch_gen: s.launch_gen,
            cause,
            exit_status: Some(3),
            exit_signal: None,
            started_at: Some(WALL0 - 60_000),
            died_at: Some(WALL0 - 1_000),
            detected_at: WALL0 - 500,
            uptime_ms: Some(59_000),
            fast: false,
            summary: summary.to_string(),
            tail: None,
            unit: None,
            server_unit: None,
        }
    }

    pub fn status_update(
        sessions: Vec<Session>,
        groups: Vec<Group>,
        recover: usize,
    ) -> StatusUpdate {
        let deaths: HashMap<String, DeathRecord> = sessions
            .iter()
            .filter(|s| !s.status.is_live())
            .map(|s| {
                (
                    s.id.clone(),
                    death(
                        s,
                        Cause::ALL[s.created_at as usize % Cause::ALL.len()],
                        "killed by SIGKILL 日本 💥",
                    ),
                )
            })
            .collect();
        StatusUpdate {
            snapshot: Some(snapshot(&sessions, (WALL0 - 2_000) / 1000)),
            sessions: Some(sessions),
            groups: Some(groups),
            tmux_error: None,
            error: None,
            elapsed: Duration::from_micros(1_234),
            deaths: Some(deaths),
            recover: Some(RecoverSummary {
                count: recover,
                after_server_exit: recover % 2 == 1,
            }),
        }
    }

    pub fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    pub fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    pub fn draw(app: &App) -> Buffer {
        let (w, h) = app.size;
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| agent_swarm::tui::view::render(app, f)).unwrap();
        t.backend().buffer().clone()
    }

    pub fn screen(buf: &Buffer) -> String {
        let area = buf.area;
        let mut out = String::new();
        for y in 0..area.height {
            let mut skip = 0;
            for x in 0..area.width {
                if skip > 0 {
                    skip -= 1;
                    continue;
                }
                let sym = buf[(x, y)].symbol();
                skip = agent_swarm::tui::text::width(sym).saturating_sub(1);
                out.push_str(sym);
            }
            out.push('\n');
        }
        out
    }

    /// No control characters ever reach a cell (they would go to the
    /// terminal raw), and in the main screen the divider between list and
    /// preview (the redesign has no box borders) is intact on every row,
    /// with its junction in the section titles: nothing drew over or past
    /// it from either side.
    pub fn check_buffer(app: &App, buf: &Buffer) -> Result<(), String> {
        for (i, c) in buf.content.iter().enumerate() {
            if c.symbol().chars().any(char::is_control) {
                return Err(format!("control character in cell {i}: {:?}", c.symbol()));
            }
        }
        let overlay = matches!(app.mode, Mode::Keys(_) | Mode::Notify(_) | Mode::Dialog(_));
        if overlay {
            return check_popup(buf);
        }
        let a = app.areas();
        let Some(d) = a.divider else {
            return Ok(());
        };
        let mut cells = Vec::new();
        if let Some(t) = a.titles {
            cells.push((d.x, t.y, "┬"));
        }
        let top = a.titles.map_or(d.y, |t| t.y + t.height);
        cells.extend((top..d.y + d.height).map(|y| (d.x, y, "│")));
        for (x, y, want) in cells {
            let sym = buf[(x, y)].symbol();
            if sym != want {
                return Err(format!(
                    "divider overwritten at ({x},{y}) with {sym:?}:\n{}",
                    screen(buf)
                ));
            }
        }
        Ok(())
    }

    /// An open dialog or the keybinding screen: its frame (the only thick corners on
    /// screen) is intact on its sides and bottom, so nothing drew into its
    /// borders, from inside (text wider than the popup) or outside (a wide
    /// character next to it covering the border). Popups too small for a
    /// whole frame are not checked.
    fn check_popup(buf: &Buffer) -> Result<(), String> {
        let a = buf.area;
        let at = |x: u16, y: u16| buf[(x, y)].symbol();
        for y0 in 0..a.height {
            for x0 in 0..a.width {
                if at(x0, y0) != "┏" {
                    continue;
                }
                let Some(x1) = (x0 + 1..a.width).find(|x| at(*x, y0) == "┓") else {
                    continue;
                };
                let Some(y1) = (y0 + 1..a.height).find(|y| at(x0, *y) == "┗") else {
                    continue;
                };
                let mut want = vec![(x1, y1, "┛")];
                for y in y0 + 1..y1 {
                    want.push((x0, y, "┃"));
                    want.push((x1, y, "┃"));
                }
                for x in x0 + 1..x1 {
                    want.push((x, y1, "━"));
                }
                for (x, y, w) in want {
                    if at(x, y) != w {
                        return Err(format!(
                            "popup frame broken at ({x},{y}): {:?}, not {w:?}:\n{}",
                            at(x, y),
                            screen(buf)
                        ));
                    }
                }
                return Ok(());
            }
        }
        Ok(())
    }
}

// =============================================================================
// TUI: reducer property tests
// =============================================================================

mod reducer_props {
    use super::resolve_props::cfg;
    use super::tui_model::*;
    use super::*;
    use proptest::prelude::*;

    #[derive(Debug, Clone)]
    struct Spec {
        title: String,
        group: Option<usize>,
        status: usize,
        parent: Option<usize>,
        archived: bool,
    }

    fn spec() -> impl Strategy<Value = Spec> {
        let title = prop_oneof![
            4 => proptest::sample::select(NASTY).prop_map(str::to_string),
            1 => "\\PC{1,30}",
            1 => any::<String>(),
        ];
        (
            title,
            proptest::option::of(0..GROUPS.len()),
            0usize..6,
            proptest::option::of(0usize..12),
            proptest::bool::weighted(0.2),
        )
            .prop_map(|(title, group, status, parent, archived)| Spec {
                title,
                group,
                status,
                parent,
                archived,
            })
    }

    fn build(specs: &[Spec], base: usize) -> Vec<Session> {
        let mut seen = HashSet::new();
        let mut out: Vec<Session> = specs
            .iter()
            .enumerate()
            .map(|(i, sp)| {
                let mut t = sp.title.clone();
                if !seen.insert(t.clone()) {
                    t = format!("{t} {i}");
                    seen.insert(t.clone());
                }
                let mut s = session(
                    base + i,
                    &t,
                    sp.group.map(|g| GROUPS[g]),
                    Status::ALL[sp.status],
                );
                if sp.archived {
                    s.archived_at = Some(WALL0 - 5_000);
                }
                s
            })
            .collect();
        let ids: Vec<String> = out.iter().map(|s| s.id.clone()).collect();
        for (i, sp) in specs.iter().enumerate() {
            // any session may be a parent (cycles and self-parents included)
            if let Some(p) = sp.parent {
                if !ids.is_empty() {
                    out[i].parent_id = Some(ids[p % ids.len()].clone());
                }
            }
        }
        out
    }

    #[derive(Debug, Clone)]
    enum Op {
        Key(KeyEvent),
        Release(KeyEvent),
        Paste(String),
        Resize(u16, u16),
        /// A new status pass with these sessions (replacing the list).
        Status(Vec<Spec>, Vec<(usize, bool)>, usize),
        /// A status pass where tmux failed (sessions kept).
        TmuxFailed,
        /// Finish the k-th outstanding action.
        Done(usize, bool, Option<usize>),
        Preview(String, bool),
        Tick(u64),
        AttachDone(bool),
    }

    fn key_strategy() -> impl Strategy<Value = KeyEvent> {
        let chars = proptest::sample::select(
            "jkgGhl nc AvsxrdRm/?wqyYN\u{e9}日🚀.-_~"
                .chars()
                .collect::<Vec<_>>(),
        );
        let codes = proptest::sample::select(vec![
            KeyCode::Tab,
            KeyCode::BackTab,
            KeyCode::Esc,
            KeyCode::Enter,
            KeyCode::Up,
            KeyCode::Down,
            KeyCode::Left,
            KeyCode::Right,
            KeyCode::Home,
            KeyCode::End,
            KeyCode::PageUp,
            KeyCode::PageDown,
            KeyCode::Backspace,
            KeyCode::Delete,
            KeyCode::F(5),
        ]);
        let ctrls = proptest::sample::select("dunpwaekhbf".chars().collect::<Vec<_>>());
        prop_oneof![
            8 => chars.prop_map(|c| key(KeyCode::Char(c))),
            4 => codes.prop_map(key),
            1 => ctrls.prop_map(ctrl),
            1 => any::<char>().prop_map(|c| key(KeyCode::Char(c))),
            1 => (any::<char>()).prop_map(|c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::ALT)),
        ]
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            30 => key_strategy().prop_map(Op::Key),
            1 => key_strategy().prop_map(Op::Release),
            2 => "\\PC{0,40}".prop_map(Op::Paste),
            1 => any::<String>().prop_map(Op::Paste),
            3 => (0u16..=300, 0u16..=100).prop_map(|(w, h)| Op::Resize(w, h)),
            3 => (
                proptest::collection::vec(spec(), 0..14),
                proptest::collection::vec((0..GROUPS.len(), any::<bool>()), 0..5),
                0usize..4,
            )
                .prop_map(|(s, g, r)| Op::Status(s, g, r)),
            1 => Just(Op::TmuxFailed),
            4 => (0usize..8, any::<bool>(), proptest::option::of(0usize..16))
                .prop_map(|(k, ok, sel)| Op::Done(k, ok, sel)),
            2 => ("(\\PC|\u{1b}\\[[0-9;]{0,8}m|\t|\u{1b}){0,60}", any::<bool>())
                .prop_map(|(t, r)| Op::Preview(t, r)),
            3 => (0u64..30_000).prop_map(Op::Tick),
            1 => any::<bool>().prop_map(Op::AttachDone),
        ]
    }

    struct Harness {
        app: App,
        now: Now,
        /// Outstanding actions (req, action), in the order they were issued.
        outstanding: Vec<(u64, Action)>,
        /// Ids of every session the app has been told about.
        known: HashSet<String>,
        render: bool,
    }

    impl Harness {
        fn new(scope: Option<String>, size: (u16, u16), render: bool) -> Harness {
            let now = Now {
                mono: Instant::now(),
                wall_ms: WALL0,
            };
            Harness {
                app: App::new(settings(scope, false), size, now),
                now,
                outstanding: Vec::new(),
                known: HashSet::new(),
                render,
            }
        }

        fn send(&mut self, msg: Msg) -> Result<(), TestCaseError> {
            let busy = self.app.pending.clone();
            let fx = self.app.update(msg, self.now);
            for e in &fx {
                match e {
                    Effect::Run(r) => {
                        if let Some(id) = action_session(&r.action) {
                            prop_assert!(
                                self.known.contains(id),
                                "action on an unknown session: {:?}",
                                r.action
                            );
                        }
                        // the per-session busy guard: no second action
                        // that would mark a session busy while it is
                        // (see start_then_enter_does_not_queue_a_second_start)
                        if let Some(id) = busy_action_session(&r.action) {
                            prop_assert!(
                                !busy.contains_key(id),
                                "{:?} queued while {} is busy ({:?})",
                                r.action,
                                id,
                                busy.get(id)
                            );
                        }
                        self.outstanding.push((r.req, r.action.clone()));
                    }
                    Effect::Attach(k) => {
                        prop_assert!(self.known.contains(&k.id), "attach to unknown {}", k.id)
                    }
                    Effect::Host(h) => {
                        prop_assert!(false, "a machine effect without machines: {h:?}")
                    }
                    Effect::Reload => {
                        prop_assert!(false, "a reload without a changed config")
                    }
                    Effect::RenameMachine { host, .. } => {
                        prop_assert!(false, "renaming {host} without machine rows")
                    }
                    Effect::Capture(c) => {
                        prop_assert!(self.known.contains(&c.id), "capture of unknown {}", c.id);
                        prop_assert!(c.lines > 0);
                    }
                    // (random keys on the keybinding screen rebind keys)
                    Effect::SaveKeys(edits) => {
                        for (id, _) in edits {
                            prop_assert!(Cmd::from_id(id).is_some(), "saving unknown {}", id);
                        }
                    }
                    // (random keys on the notification screen change it)
                    Effect::SaveNotify(edits) => {
                        for (key, _) in edits {
                            prop_assert!(
                                [
                                    "sound",
                                    "input_sound",
                                    "volume",
                                    "desktop",
                                    "timeout_ms",
                                    "events",
                                    "when_attached"
                                ]
                                .contains(&key.as_str()),
                                "saving unknown [notify] {}",
                                key
                            );
                        }
                    }
                    Effect::PlaySound(s) => {
                        prop_assert!(!s.is_empty(), "playing no sound");
                    }
                    Effect::Copy(text) => {
                        prop_assert!(
                            self.app
                                .all_sessions
                                .iter()
                                .any(|s| &s.tmux_session == text),
                            "copying {text:?}, no session's tmux name"
                        );
                    }
                    Effect::Quit
                    | Effect::RefreshStatus
                    | Effect::StopSound
                    | Effect::TestNotify(_) => {}
                }
            }
            self.check()
        }

        fn status(
            &mut self,
            sessions: Vec<Session>,
            groups: Vec<Group>,
            recover: usize,
        ) -> Result<(), TestCaseError> {
            for s in &sessions {
                self.known.insert(s.id.clone());
            }
            self.send(Msg::Status(Box::new(status_update(
                sessions, groups, recover,
            ))))
        }

        fn apply(&mut self, op: Op, generation: &mut usize) -> Result<(), TestCaseError> {
            match op {
                Op::Key(k) => self.send(Msg::Key(k)),
                Op::Release(mut k) => {
                    k.kind = KeyEventKind::Release;
                    let before = (
                        self.app.selected,
                        self.app.mode.clone(),
                        self.app.filter.clone(),
                    );
                    self.send(Msg::Key(k))?;
                    prop_assert_eq!(
                        before,
                        (
                            self.app.selected,
                            self.app.mode.clone(),
                            self.app.filter.clone()
                        ),
                        "a key release changed the state"
                    );
                    Ok(())
                }
                Op::Paste(s) => self.send(Msg::Paste(s)),
                Op::Resize(w, h) => self.send(Msg::Resize(w, h)),
                Op::Status(specs, groups, recover) => {
                    // keep ids of the first sessions stable across passes so
                    // the selection has something to follow
                    *generation += 1;
                    let base = if *generation % 2 == 0 { 0 } else { 3 };
                    let sessions = build(&specs, base);
                    let groups = groups
                        .into_iter()
                        .map(|(g, c)| group(GROUPS[g], c))
                        .collect();
                    self.status(sessions, groups, recover)
                }
                Op::TmuxFailed => self.send(Msg::Status(Box::new(StatusUpdate {
                    sessions: Some(self.app.all_sessions.clone()),
                    groups: Some(self.app.groups.clone()),
                    snapshot: None,
                    tmux_error: Some(
                        "tmux list-panes timed out after 5000 ms (killed) 日本".into(),
                    ),
                    error: None,
                    elapsed: Duration::from_millis(5_000),
                    deaths: None,
                    recover: None,
                }))),
                Op::Done(k, ok, sel) => {
                    if self.outstanding.is_empty() {
                        return Ok(());
                    }
                    let (req, _) = self.outstanding.remove(k % self.outstanding.len());
                    let select = sel.map(id);
                    let result = if ok {
                        Ok(ActionOk {
                            message: Some("done ✓ 日本語のメッセージ".into()),
                            warning: sel.is_some_and(|s| s % 2 == 0),
                            select,
                            attach: None,
                        })
                    } else {
                        Err(ActionFailed::not_done(
                            "boom: session 'x' is already running\nsecond line",
                        ))
                    };
                    self.send(Msg::ActionDone(ActionOutcome { req, result }))
                }
                Op::Preview(text, recorded) => {
                    let target = self
                        .app
                        .preview
                        .target
                        .clone()
                        .or_else(|| self.app.sessions.first().map(|s| s.id.clone()));
                    let Some(target) = target else {
                        return Ok(());
                    };
                    self.send(Msg::Preview(Box::new(PreviewUpdate {
                        id: target,
                        result: Ok(agent_swarm::tui::ansi::parse(&text)),
                        activity: (WALL0 - 2_000) / 1000,
                        captured_at_ms: self.now.wall_ms,
                        lines: 40,
                        recorded,
                    })))
                }
                Op::Tick(ms) => {
                    self.now.mono += Duration::from_millis(ms);
                    self.now.wall_ms += i64::try_from(ms).unwrap();
                    self.send(Msg::Tick)
                }
                Op::AttachDone(ok) => {
                    let Some(id) = self.app.sessions.first().map(|s| s.id.clone()) else {
                        return Ok(());
                    };
                    self.send(Msg::AttachDone {
                        id,
                        result: if ok { Ok(()) } else { Err("no tty".into()) },
                    })
                }
            }
        }

        /// The invariants that must hold after every message.
        fn check(&self) -> Result<(), TestCaseError> {
            let app = &self.app;
            // the selection points at a row (or 0 for an empty list)
            if app.rows.is_empty() {
                prop_assert_eq!(app.selected, 0);
            } else {
                prop_assert!(
                    app.selected < app.rows.len(),
                    "selected {} of {}",
                    app.selected,
                    app.rows.len()
                );
                // and it is on screen
                let h = usize::from(app.areas().list_inner.height).max(1);
                prop_assert!(
                    app.scroll <= app.selected,
                    "scroll {} > selected {}",
                    app.scroll,
                    app.selected
                );
                prop_assert!(
                    app.selected < app.scroll + h,
                    "selected {} below the window {}+{}",
                    app.selected,
                    app.scroll,
                    h
                );
            }
            // the rows are exactly what the current state shows: nothing
            // stale (e.g. after a group delete, failed or not), nothing
            // hidden by the filters
            let expected = rows::build(
                &app.sessions,
                &app.groups,
                rows::View {
                    collapsed: &app.collapsed,
                    filter: &app.filter,
                    status: app.status_filter,
                    archived: app.show_archived,
                },
            );
            prop_assert!(
                app.rows == expected,
                "stale rows:\n{:?}\nexpected\n{:?}",
                app.rows,
                expected
            );
            let how = rows::filter_mode(&app.sessions, &app.filter);
            for r in &app.rows {
                if let Row::Session { index, .. } = r {
                    let s = app.sessions.get(*index);
                    prop_assert!(s.is_some(), "row index {} out of range", index);
                    let s = s.unwrap();
                    prop_assert!(
                        app.show_archived || s.archived_at.is_none(),
                        "archived row shown"
                    );
                    prop_assert!(
                        app.status_filter.is_none_or(|st| st == s.status),
                        "status filter leak"
                    );
                    prop_assert!(
                        rows::matches(s, &app.filter, how),
                        "filter leak: {:?} / {:?}",
                        s.title,
                        app.filter
                    );
                    if let Some(g) = &app.settings.scope_group {
                        prop_assert_eq!(s.group.as_ref(), Some(g), "row outside the group scope");
                    }
                }
            }
            // every session at most once
            let mut seen = HashSet::new();
            for r in &app.rows {
                if let Row::Session { index, .. } = r {
                    prop_assert!(seen.insert(*index), "session row {} twice", index);
                }
            }
            if let Mode::Dialog(Dialog::New(f)) = &app.mode {
                prop_assert!(f.tool < app.settings.tools.len());
                prop_assert!(f.account <= app.settings.accounts.len());
            }
            if self.render {
                let buf = draw(app);
                if let Err(e) = check_buffer(app, &buf) {
                    prop_assert!(false, "{}", e);
                }
            }
            Ok(())
        }
    }

    /// The session an action marks busy while it runs.
    fn busy_action_session(a: &Action) -> Option<&String> {
        match a {
            Action::Start(id)
            | Action::Stop(id)
            | Action::Restart(id)
            | Action::Delete(id)
            | Action::Ack(id)
            | Action::StartThenAttach(id) => Some(id),
            _ => None,
        }
    }

    fn action_session(a: &Action) -> Option<&String> {
        match a {
            Action::Start(id)
            | Action::Stop(id)
            | Action::Restart(id)
            | Action::Delete(id)
            | Action::Ack(id)
            | Action::StartThenAttach(id)
            | Action::Rename { id, .. }
            | Action::Move { id, .. } => Some(id),
            Action::Add(r) => r.parent.as_ref(),
            Action::Fork(r) => Some(&r.source),
            Action::SetCollapsed { .. }
            | Action::DeleteGroup(_)
            | Action::RenameGroup { .. }
            | Action::Recover { .. } => None,
        }
    }

    fn run_ops(
        scope: Option<usize>,
        size: (u16, u16),
        first: (Vec<Spec>, Vec<(usize, bool)>, usize),
        ops: Vec<Op>,
        render: bool,
    ) -> Result<(), TestCaseError> {
        let mut h = Harness::new(scope.map(|g| GROUPS[g].to_string()), size, render);
        let mut generation = 0;
        h.apply(Op::Status(first.0, first.1, first.2), &mut generation)?;
        for op in ops {
            h.apply(op, &mut generation)?;
        }
        // Every mode gets back to normal mode: dialogs and the keybinding
        // screen with Esc (a second Esc when a key capture or a question is
        // open there), the filter input with its clear key (Esc unless the
        // random keys rebound it; it can never be unbound)
        let mut presses = 0;
        while h.app.mode != Mode::Normal && presses < 2 {
            let k = match &h.app.mode {
                Mode::Filter(_) => h.app.keymap.keys(Cmd::FilterClear)[0].event(),
                _ => key(KeyCode::Esc),
            };
            let fx = h.app.update(Msg::Key(k), h.now);
            prop_assert!(!fx.contains(&Effect::Quit));
            presses += 1;
        }
        prop_assert_eq!(
            &h.app.mode,
            &Mode::Normal,
            "Esc did not close {:?}",
            h.app.mode
        );
        h.check()?;
        // in normal mode the clear key (Esc by default) clears every filter
        if let Some(k) = h.app.keymap.keys(Cmd::ClearFilters).first() {
            h.send(Msg::Key(k.event()))?;
            prop_assert!(
                !h.app.filtering(),
                "Esc left a filter: {:?} {:?}",
                h.app.filter,
                h.app.status_filter
            );
        }
        // the key of `quit_anywhere` (^c unless the random keys rebound or
        // unbound it) quits, the quit key (q by default) from normal mode
        if let Some(k) = h.app.keymap.keys(Cmd::QuitAnywhere).first() {
            let fx = h.app.update(Msg::Key(k.event()), h.now);
            prop_assert!(fx.contains(&Effect::Quit));
        }
        if let Some(k) = h.app.keymap.keys(Cmd::Quit).first() {
            let fx = h.app.update(Msg::Key(k.event()), h.now);
            prop_assert!(fx.contains(&Effect::Quit));
        }
        // once every action has completed nothing is left "busy"
        while !h.outstanding.is_empty() {
            h.apply(Op::Done(0, false, None), &mut generation)?;
        }
        prop_assert!(
            h.app.pending.is_empty(),
            "stuck pending: {:?}",
            h.app.pending
        );
        Ok(())
    }

    fn first_pass() -> impl Strategy<Value = (Vec<Spec>, Vec<(usize, bool)>, usize)> {
        (
            proptest::collection::vec(spec(), 0..16),
            proptest::collection::vec((0..GROUPS.len(), any::<bool>()), 0..6),
            0usize..3,
        )
    }

    proptest! {
        #![proptest_config(cfg(160))]

        /// Arbitrary messages over arbitrary session sets: no panic, the
        /// selection stays valid and visible, rows never show what the
        /// filters hide, and Esc always gets back to normal mode.
        #[test]
        fn reducer_invariants(
            scope in proptest::option::weighted(0.15, 0..GROUPS.len()),
            size in (0u16..=200, 0u16..=70),
            first in first_pass(),
            ops in proptest::collection::vec(op(), 0..120),
        ) {
            run_ops(scope, size, first, ops, false)?;
        }
    }

    proptest! {
        #![proptest_config(cfg(48))]

        /// The same, drawing every frame: never panics, no control
        /// characters in the buffer, borders never overwritten.
        #[test]
        fn reducer_invariants_with_rendering(
            scope in proptest::option::weighted(0.1, 0..GROUPS.len()),
            size in (1u16..=160, 1u16..=50),
            first in first_pass(),
            ops in proptest::collection::vec(op(), 0..50),
        ) {
            run_ops(scope, size, first, ops, true)?;
        }
    }
}

/// `s` (start) then Enter on the still-stopped session queues a second,
/// failing start ("already running") instead of saying it is busy.
#[test]
fn start_then_enter_does_not_queue_a_second_start() {
    use tui_model::*;
    let now = Now {
        mono: Instant::now(),
        wall_ms: WALL0,
    };
    let mut app = App::new(settings(None, false), (120, 40), now);
    let s = session(1, "solo", None, Status::Stopped);
    app.update(
        Msg::Status(Box::new(status_update(vec![s], vec![], 0))),
        now,
    );
    let fx = app.update(Msg::Key(key(KeyCode::Char('s'))), now);
    assert!(
        fx.iter()
            .any(|e| matches!(e, Effect::Run(r) if matches!(r.action, Action::Start(_))))
    );
    // the start is in flight; the list still says "stopped"
    app.update(Msg::Key(key(KeyCode::Enter)), now);
    let fx = app.update(Msg::Key(key(KeyCode::Char('y'))), now);
    let second: Vec<_> = fx.iter().filter(|e| matches!(e, Effect::Run(_))).collect();
    assert!(
        second.is_empty(),
        "a second action was queued while starting: {second:?}"
    );
}

/// A confirmed group delete used to drop the group from the collapsed set
/// at once, without rebuilding the rows; when the delete then failed, the
/// header kept showing it collapsed while the state (and every later
/// rebuild) said expanded, and the database still said collapsed. The
/// collapsed state must only go once the delete succeeded.
#[test]
fn a_failed_group_delete_keeps_the_collapsed_state_consistent() {
    use tui_model::*;
    let now = Now {
        mono: Instant::now(),
        wall_ms: WALL0,
    };
    let mut app = App::new(settings(None, false), (120, 40), now);
    let s = session(1, "member", Some("work"), Status::Idle);
    let pass = || status_update(vec![s.clone()], vec![group("work", true)], 0);
    app.update(Msg::Status(Box::new(pass())), now);
    let work = Some("work".to_string());
    assert!(
        matches!(app.selected_row(), Some(Row::Group { name, collapsed: true, .. }) if *name == work)
    );
    app.update(Msg::Key(key(KeyCode::Char('d'))), now);
    let fx = app.update(Msg::Key(key(KeyCode::Char('y'))), now);
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Run(r) if matches!(r.action, Action::DeleteGroup(_)) => Some(r.req),
            _ => None,
        })
        .unwrap();
    app.update(
        Msg::ActionDone(ActionOutcome {
            req,
            result: Err(ActionFailed::not_done("database is locked")),
        }),
        now,
    );
    // the next pass reports the group unchanged (still collapsed in the db)
    app.update(Msg::Status(Box::new(pass())), now);
    let shown = app
        .rows
        .iter()
        .any(|r| matches!(r, Row::Group { name, collapsed: true, .. } if *name == work));
    let state = app.collapsed.contains(&work);
    assert_eq!(
        shown, state,
        "header shows collapsed={shown}, state says collapsed={state}"
    );
    assert!(state, "the group is still collapsed in the database");
    // a delete that succeeds drops the state (with the rows) ...
    app.update(Msg::Key(key(KeyCode::Char('d'))), now);
    let fx = app.update(Msg::Key(key(KeyCode::Char('y'))), now);
    let req = fx
        .iter()
        .find_map(|e| match e {
            Effect::Run(r) if matches!(r.action, Action::DeleteGroup(_)) => Some(r.req),
            _ => None,
        })
        .unwrap();
    app.update(
        Msg::ActionDone(ActionOutcome {
            req,
            result: Ok(ActionOk {
                message: None,
                warning: false,
                select: None,
                attach: None,
            }),
        }),
        now,
    );
    assert!(!app.collapsed.contains(&work));
    assert!(
        !app.rows.iter().any(|r| matches!(
            r,
            Row::Group {
                collapsed: true,
                ..
            }
        )),
        "{:?}",
        app.rows
    );
    // ... and a group created again under that name has its stored state
    let mut moved = s.clone();
    moved.group = None;
    app.update(
        Msg::Status(Box::new(status_update(vec![moved.clone()], vec![], 0))),
        now,
    );
    app.update(
        Msg::Status(Box::new(status_update(
            vec![s.clone()],
            vec![group("work", true)],
            0,
        ))),
        now,
    );
    assert!(
        app.collapsed.contains(&work),
        "the stored state was ignored"
    );
}

// =============================================================================
// TUI: rendering at every size with hostile content
// =============================================================================

mod render_props {
    use super::resolve_props::cfg;
    use super::tui_model::*;
    use super::*;
    use proptest::prelude::*;

    /// An app showing `titles` in groups, the selection moved `down` rows,
    /// with an ANSI-heavy preview for the selected session and optionally
    /// a dialog open.
    fn app_with(
        titles: &[String],
        size: (u16, u16),
        down: usize,
        preview: &str,
        open: Option<char>,
    ) -> App {
        let now = Now {
            mono: Instant::now(),
            wall_ms: WALL0,
        };
        let mut app = App::new(settings(None, false), size, now);
        let sessions: Vec<Session> = titles
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let mut s = session(
                    i,
                    &format!("{t}{i}"),
                    (i % 3 != 0).then(|| GROUPS[i % GROUPS.len()]),
                    Status::ALL[i % 6],
                );
                if i % 5 == 4 {
                    s.parent_id = Some(id(i - 1));
                }
                s
            })
            .collect();
        let groups = GROUPS.iter().map(|g| group(g, false)).collect();
        app.update(
            Msg::Status(Box::new(status_update(sessions, groups, 2))),
            now,
        );
        for _ in 0..down {
            app.update(Msg::Key(key(KeyCode::Down)), now);
        }
        if let Some(id) = app.selected_session().map(|s| s.id.clone()) {
            for recorded in [false, true] {
                app.update(
                    Msg::Preview(Box::new(PreviewUpdate {
                        id: id.clone(),
                        result: Ok(agent_swarm::tui::ansi::parse(preview)),
                        activity: 0,
                        captured_at_ms: WALL0,
                        lines: 100,
                        recorded,
                    })),
                    now,
                );
            }
        }
        if let Some(c) = open {
            app.update(Msg::Key(key(KeyCode::Char(c))), now);
        }
        app
    }

    fn ansi_heavy() -> impl Strategy<Value = String> {
        let piece = prop_oneof![
            4 => proptest::sample::select(NASTY).prop_map(str::to_string),
            3 => "\u{1b}\\[([0-9]{1,3};){0,6}[0-9]{0,3}m",
            1 => "\u{1b}\\[(38|48);(5;[0-9]{1,3}|2;[0-9]{1,3};[0-9]{1,3};[0-9]{1,3})m",
            1 => "\u{1b}\\]8;;https?://[a-z]{1,8}\u{7}",
            1 => Just("\t".to_string()),
            1 => Just("\n".to_string()),
            1 => Just("\r\u{1b}[2K".to_string()),
            2 => "\\PC{1,20}",
        ];
        proptest::collection::vec(piece, 0..60).prop_map(|v| v.concat())
    }

    proptest! {
        #![proptest_config(cfg(96))]

        #[test]
        fn render_never_panics_never_overflows(
            titles in proptest::collection::vec(
                prop_oneof![
                    3 => proptest::sample::select(NASTY).prop_map(str::to_string),
                    1 => "\\PC{0,60}",
                ],
                0..12,
            ),
            w in 1u16..=300,
            h in 1u16..=100,
            down in 0usize..14,
            preview in ansi_heavy(),
            open in proptest::option::weighted(0.4, proptest::sample::select(vec!['?', 'n', 'c', 'd', 'R', 'm', '/', 'v', 'A', '\t'])),
            no_color in any::<bool>(),
            theme in proptest::sample::select(Theme::ALL.to_vec()),
        ) {
            let mut app = app_with(&titles, (w, h), down, &preview, open);
            app.settings.no_color = no_color;
            app.settings.theme = theme;
            let buf = draw(&app);
            if let Err(e) = check_buffer(&app, &buf) {
                prop_assert!(false, "{}", e);
            }
            if no_color {
                prop_assert!(buf.content.iter().all(|c| c.fg == ratatui::style::Color::Reset
                    && c.bg == ratatui::style::Color::Reset));
            }
        }
    }

    /// A deterministic sweep: every listed size from 1x1 to 300x100, every
    /// overlay, the nastiest titles.
    #[test]
    fn render_size_sweep_with_hostile_titles() {
        let titles: Vec<String> = NASTY.iter().map(|s| s.to_string()).collect();
        let preview = "\u{1b}[1;31m日本語\u{1b}[0m\t🚀\u{1b}[38;2;1;2;3me\u{301}\u{1b}]8;;http://x\u{7}link\u{1b}]8;;\u{7}\n\
                       \u{1b}[48;5;196m\u{FF76}\u{FF9E}\u{1b}[0m שלום \u{202e}abc"
            .repeat(30);
        // every width up to 17 (the narrowest layouts, where the bars,
        // guides and dialogs degrade), then the layout thresholds
        let ws: Vec<u16> = (1u16..=17)
            .chain([31, 33, 34, 40, 71, 72, 73, 80, 120, 199, 250, 300])
            .collect();
        let hs = [1u16, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 24, 50, 100];
        for open in [
            None,
            Some('?'),
            Some('n'),
            Some('c'),
            Some('d'),
            Some('R'),
            Some('m'),
            Some('/'),
            Some('v'),
        ] {
            for &w in &ws {
                for &h in &hs {
                    for down in [0usize, 1, 7] {
                        let app = app_with(&titles, (w, h), down, &preview, open);
                        let buf = draw(&app);
                        if let Err(e) = check_buffer(&app, &buf) {
                            panic!("{w}x{h} open={open:?} down={down}: {e}");
                        }
                        if w >= 3 && h >= 1 {
                            assert!(
                                buf.content.iter().any(|c| c.symbol() != " "),
                                "blank screen at {w}x{h} open={open:?}"
                            );
                        }
                    }
                }
            }
        }
    }

    /// The selected row is always on screen and in the bar, whatever the
    /// size.
    #[test]
    fn the_selection_is_visible_at_every_size() {
        let titles: Vec<String> = (0..40).map(|i| format!("s{i:02}")).collect();
        for h in [3u16, 4, 5, 8, 12, 30] {
            for w in [12u16, 40, 100] {
                for down in [0usize, 5, 20, 39, 60] {
                    let app = app_with(&titles, (w, h), down, "", None);
                    let buf = draw(&app);
                    let s = screen(&buf);
                    // one list row has the bar, up to the list's right edge
                    let a = app.areas();
                    let edge = a.list.x + a.list.width - 1;
                    let bars: Vec<u16> = (a.list_inner.y..a.list_inner.y + a.list_inner.height)
                        .filter(|y| {
                            buf[(edge, *y)]
                                .modifier
                                .contains(ratatui::style::Modifier::REVERSED)
                        })
                        .collect();
                    assert_eq!(bars.len(), 1, "{w}x{h} down={down}: no selection bar\n{s}");
                    if let Some(sel) = app.selected_session() {
                        if w >= 40 && h >= 5 {
                            let row = s.lines().nth(usize::from(bars[0])).unwrap_or("");
                            assert!(
                                row.contains(&sel.title),
                                "{w}x{h}: {} not shown\n{s}",
                                sel.title
                            );
                        }
                    }
                }
            }
        }
    }

    /// A confirm dialog always shows its buttons, however long the
    /// message (titles are up to 200 characters).
    #[test]
    fn delete_dialog_always_shows_its_buttons() {
        for len in [
            1usize, 20, 40, 47, 48, 49, 52, 53, 55, 56, 57, 60, 90, 110, 111, 150, 200,
        ] {
            for word in [1usize, 3, 7, 12] {
                let title: String = (0..len)
                    .map(|i| if (i + 1) % (word + 1) == 0 { ' ' } else { 'w' })
                    .collect::<String>()
                    .trim()
                    .to_string();
                if title.is_empty() {
                    continue;
                }
                let app = app_with(std::slice::from_ref(&title), (100, 40), 0, "", Some('d'));
                assert!(
                    matches!(app.mode, Mode::Dialog(Dialog::Confirm(_))),
                    "{title:?}"
                );
                let s = screen(&draw(&app));
                assert!(
                    s.contains("[Y]es") && s.contains("[n]o"),
                    "len {len} word {word}: buttons cut off\n{s}"
                );
            }
        }
    }
}

/// ratatui-widgets 0.3.2's WordWrapper can emit a line wider than its
/// area when a wide grapheme follows other text in a very narrow area
/// (ratatui-core also counts "ｶﾞ" as 3 cells); `render_line` writes it
/// unchecked, so at the right edge of the screen it indexes outside the
/// buffer and the TUI panics. Found by `reducer_invariants_with_rendering`
/// (minimal case: `-g 日本`, empty group, a 2x13 terminal). A sweep of
/// widths 1..=30 over every nasty title/group and every overlay crashed
/// only at widths 2-4, which the random rendering tests therefore skip.
#[test]
fn a_tiny_terminal_with_wide_characters_does_not_panic() {
    use tui_model::*;
    let now = Now {
        mono: Instant::now(),
        wall_ms: WALL0,
    };
    for (scope, w, h) in [
        ("日本", 2u16, 13u16),
        ("\u{FF76}\u{FF9E}", 3, 11),
        ("\u{FF76}\u{FF9E}", 4, 9),
    ] {
        let mut app = App::new(settings(Some(scope.into()), false), (w, h), now);
        app.update(Msg::Status(Box::new(status_update(vec![], vec![], 0))), now);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| draw(&app)));
        assert!(r.is_ok(), "render panicked at {w}x{h} with scope {scope:?}");
    }
}

// =============================================================================
// TUI: ANSI parser
// =============================================================================

mod ansi_props {
    use super::resolve_props::cfg;
    use super::*;
    use agent_swarm::tui::ansi::{parse, plain};
    use proptest::prelude::*;

    const MAX_LINE: usize = 1024;

    fn check_parsed(text: &str) -> Result<(), TestCaseError> {
        let lines = parse(text);
        prop_assert_eq!(lines.len(), text.split('\n').count());
        for l in &lines {
            let p = plain(l);
            prop_assert!(
                !p.chars().any(char::is_control),
                "control char kept: {:?}",
                p
            );
            prop_assert!(!p.contains('\u{1b}'), "escape character kept");
            prop_assert!(
                p.chars().count() <= MAX_LINE,
                "line of {} chars",
                p.chars().count()
            );
            prop_assert!(
                display_width(&p) <= 2 * MAX_LINE,
                "line {} cells wide",
                display_width(&p)
            );
            for s in &l.spans {
                prop_assert!(!s.content.is_empty(), "empty span");
            }
        }
        // the parse of the visible text is the visible text
        for l in &lines {
            let p = plain(l);
            let again = parse(&p);
            prop_assert_eq!(again.len(), 1);
            prop_assert_eq!(plain(&again[0]), p);
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(cfg(512))]

        #[test]
        fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..4096)) {
            check_parsed(&String::from_utf8_lossy(&bytes))?;
        }

        #[test]
        fn escape_soup_never_panics(
            parts in proptest::collection::vec(
                prop_oneof![
                    "\u{1b}\\[[0-9;:<=>?]{0,24}[\u{40}-\u{7e}]",
                    "\u{1b}\\][^\u{7}\u{1b}]{0,30}(\u{7}|\u{1b}\\\\)?",
                    "\u{1b}[\u{20}-\u{7e}]?",
                    "\u{1b}\\[(38|48|58)[:;][0-9:;]{0,20}m",
                    "[\t\r\u{0}-\u{1f}\u{7f}\u{80}-\u{9f}]",
                    "\\PC{0,8}",
                    "[日本🚀e\u{301}\u{FF9E}\u{200d}]{0,4}",
                    Just("\n".to_string()),
                ],
                0..200,
            )
        ) {
            check_parsed(&parts.concat())?;
        }

        /// Plain text without escapes or controls is kept verbatim (up to
        /// the cap), tabs expand to the next multiple of 8.
        #[test]
        fn plain_text_is_kept(s in "[^\u{0}-\u{1f}\u{7f}-\u{9f}]{0,200}", tabs in 0usize..4) {
            let lines = parse(&s);
            prop_assert_eq!(plain(&lines[0]), s.clone());
            let with_tab = format!("{s}{}", "\t".repeat(tabs));
            let p = plain(&parse(&with_tab)[0]);
            if s.chars().count() + 8 * tabs <= MAX_LINE {
                let n = s.chars().count();
                let expect = if tabs == 0 { n } else { (n / 8 + tabs) * 8 };
                prop_assert_eq!(p.chars().count(), expect);
            }
        }
    }

    #[test]
    fn long_and_wide_lines_are_capped() {
        let wide = "日".repeat(5000);
        let p = plain(&parse(&wide)[0]);
        assert_eq!(p.chars().count(), MAX_LINE);
        let tabs = "\t".repeat(500);
        let p = plain(&parse(&tabs)[0]);
        assert!(p.chars().count() <= MAX_LINE, "{}", p.len());
        // an unterminated OSC swallows the rest of the line only
        let l = parse("a\u{1b}]8;;http://x never ends\nnext");
        assert_eq!(plain(&l[0]), "a");
        assert_eq!(plain(&l[1]), "next");
    }

    #[test]
    fn other_escape_sequences_are_dropped_whole() {
        for (input, want) in [
            ("a\u{1b}(Bb", "ab"),
            ("a\u{1b}#8b", "ab"),
            ("a\u{1b}Pq#0;2;0;0;0\u{1b}\\b", "ab"),
            ("a\u{1b}_payload\u{1b}\\b", "ab"),
        ] {
            assert_eq!(plain(&parse(input)[0]), want, "{input:?}");
        }
    }
}

// =============================================================================
// Display-width helpers
// =============================================================================

mod width_props {
    use super::resolve_props::cfg;
    use agent_swarm::core::text::Cells;
    use proptest::prelude::*;
    use unicode_segmentation::UnicodeSegmentation;

    fn text() -> impl Strategy<Value = String> {
        prop_oneof![
            3 => "\\PC{0,40}",
            2 => proptest::collection::vec(
                proptest::sample::select(vec![
                    "a", "日", "🚀", "👨‍👩‍👧", "🇩🇪", "❤️", "e\u{301}", "\u{FF76}\u{FF9E}", "\u{200b}",
                    "\u{1b}", "\t", "\u{202e}", "ש", "가", " ", "\u{301}", "ｶ", "\u{FE0F}",
                ]),
                0..30,
            ).prop_map(|v| v.concat()),
            1 => any::<String>(),
        ]
    }

    /// Both ways of counting cells: like a terminal (the CLI) and like
    /// ratatui's buffer (the TUI; they differ for halfwidth sound marks).
    fn flavour() -> impl Strategy<Value = Cells> {
        prop_oneof![Just(Cells::Terminal), Just(Cells::Ratatui)]
    }

    /// Visible grapheme clusters, as the helpers see them.
    fn clusters(s: &str) -> Vec<&str> {
        s.graphemes(true)
            .filter(|g| !g.contains(char::is_control))
            .collect()
    }

    /// Dropping the control clusters does not re-join the remaining ones
    /// (e.g. "❤ ESC VS16" becomes the wide "❤️"). Only the structure of a
    /// cut (whole clusters of `s`) is checked for stable strings; the
    /// limits hold for every string (see
    /// `truncation_that_rejoins_clusters_stays_within_the_limit`).
    fn stable(s: &str) -> bool {
        let joined = clusters(s).concat();
        clusters(&joined) == clusters(s)
    }

    /// Cells ratatui actually fills when it draws `s` in a wide buffer.
    fn drawn_width(s: &str) -> usize {
        use ratatui::buffer::Buffer;
        use ratatui::layout::Rect;
        use ratatui::text::{Line, Span};
        use ratatui::widgets::{Paragraph, Widget};
        let total = Cells::Ratatui.width(s) + 8;
        let area = Rect::new(0, 0, u16::try_from(total).unwrap(), 1);
        let mut buf = Buffer::empty(area);
        // the marker is found by its unique colour, not its symbol
        let marker = ratatui::style::Style::new().fg(ratatui::style::Color::Indexed(201));
        Paragraph::new(Line::from(vec![
            Span::raw(s.to_string()),
            Span::styled("|", marker),
        ]))
        .render(area, &mut buf);
        (0..area.width)
            .find(|x| buf[(*x, 0)].fg == ratatui::style::Color::Indexed(201))
            .map(usize::from)
            .unwrap_or(usize::MAX)
    }

    /// Strings where dropping a control character re-joins two clusters.
    #[test]
    fn truncation_that_rejoins_clusters_stays_within_the_limit() {
        for cells in [Cells::Terminal, Cells::Ratatui] {
            let s = "\u{2764}\u{1b}\u{fe0f}xxxxx";
            for max in 1..6 {
                let t = cells.truncate(s, max);
                assert!(
                    cells.width(&t) <= max,
                    "{cells:?}: truncate({s:?}, {max}) = {t:?} is {} cells",
                    cells.width(&t)
                );
                assert_eq!(cells.width(&cells.fit(s, max)), max, "fit({s:?}, {max})");
            }
            let s = "xxxxx\u{2764}\u{1b}\u{fe0f}";
            for max in 1..6 {
                let t = cells.truncate_start(s, max);
                assert!(
                    cells.width(&t) <= max,
                    "{cells:?}: truncate_start({s:?}, {max}) = {t:?}"
                );
            }
        }
    }

    /// The CLI counts like a terminal (`list` lines up in a real one, see
    /// `list_table_lines_up_halfwidth_katakana_in_a_real_terminal`), the
    /// TUI like ratatui's buffer; they differ only for halfwidth sound
    /// marks.
    #[test]
    fn terminal_and_buffer_widths() {
        assert_eq!(Cells::Terminal.width("\u{FF76}\u{FF9E}\u{FF77}\u{FF9F}"), 4);
        assert_eq!(Cells::Ratatui.width("\u{FF76}\u{FF9E}\u{FF77}\u{FF9F}"), 6);
        assert_eq!(agent_swarm::core::text::width("\u{FF76}\u{FF9E}"), 2);
        assert_eq!(agent_swarm::tui::text::width("\u{FF76}\u{FF9E}"), 3);
        for s in ["日本語", "🚀x", "e\u{301}", "ＦＵＬＬ", "한국어", "👨‍👩‍👧"]
        {
            assert_eq!(Cells::Terminal.width(s), Cells::Ratatui.width(s), "{s}");
        }
    }

    proptest! {
        #![proptest_config(cfg(512))]

        #[test]
        fn truncate_fits_and_never_splits_a_cluster(s in text(), max in 0usize..50, cells in flavour()) {
            let t = cells.truncate(&s, max);
            prop_assert!(cells.width(&t) <= max, "{:?} -> {:?}", s, t);
            prop_assume!(stable(&s));
            if cells.width(&s) <= max {
                prop_assert_eq!(t.as_ref(), s.as_str());
            } else if max == 0 {
                prop_assert_eq!(t.as_ref(), "");
            } else {
                prop_assert!(t.ends_with('…'));
                let body = &t[..t.len() - '…'.len_utf8()];
                // a prefix of whole visible clusters (controls dropped)
                let cs = clusters(&s);
                let k = (0..=cs.len()).find(|k| cs[..*k].concat() == body);
                prop_assert!(k.is_some(), "{:?} -> {:?} is not a cluster prefix", s, t);
                // and as long as possible
                let k = k.unwrap();
                if k < cs.len() {
                    let used: usize = cs[..k].iter().map(|c| cells.width(c)).sum();
                    prop_assert!(used + cells.width(cs[k]) > max - 1, "{:?} cut early: {:?}", s, t);
                }
            }
        }

        #[test]
        fn truncate_start_fits_and_keeps_whole_clusters(s in text(), max in 0usize..50, cells in flavour()) {
            let t = cells.truncate_start(&s, max);
            prop_assert!(cells.width(&t) <= max, "{:?} -> {:?}", s, t);
            prop_assume!(stable(&s));
            if cells.width(&s) <= max {
                prop_assert_eq!(t.as_ref(), s.as_str());
            } else if max > 0 {
                prop_assert!(t.starts_with('…'));
                let body = &t['…'.len_utf8()..];
                let cs = clusters(&s);
                let k = (0..=cs.len()).find(|k| cs[cs.len() - *k..].concat() == body);
                prop_assert!(k.is_some(), "{:?} -> {:?} is not a cluster suffix", s, t);
            }
        }

        #[test]
        fn fit_is_exactly_w_cells_and_pad_never_cuts(s in text(), w in 0usize..60, cells in flavour()) {
            prop_assert_eq!(cells.width(&cells.fit(&s, w)), w, "{:?}", s);
            let p = cells.pad_right(&s, w);
            prop_assert!(p.starts_with(s.as_str()));
            prop_assert_eq!(cells.width(&p), cells.width(&s).max(w));
        }

        /// What the TUI computes is what ratatui draws: a span cut to `w`
        /// cells ends exactly at column `w` (for every string: controls
        /// and all).
        #[test]
        fn width_agrees_with_ratatui_drawing(s in text(), w in 0usize..40) {
            let cells = Cells::Ratatui;
            prop_assert_eq!(drawn_width(&s), cells.width(&s), "width of {:?}", s);
            prop_assert_eq!(drawn_width(&cells.fit(&s, w)), w, "fit({:?}, {})", s, w);
        }
    }

    /// `TextInput`: arbitrary edits never panic, the cursor stays on a char
    /// boundary, the view fits its field and shows the cursor.
    mod text_input {
        use super::*;
        use agent_swarm::tui::input::TextInput;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        fn edit() -> impl Strategy<Value = KeyEvent> {
            let plain = prop_oneof![
                3 => proptest::sample::select("ab /日🚀e\u{301}".chars().collect::<Vec<_>>()).prop_map(KeyCode::Char),
                1 => any::<char>().prop_map(KeyCode::Char),
                1 => proptest::sample::select(vec!['\u{85}', '\u{9b}', '\u{7f}', '\u{1b}', '\t', '\n', '\0']).prop_map(KeyCode::Char),
                3 => proptest::sample::select(vec![
                    KeyCode::Backspace, KeyCode::Delete, KeyCode::Left, KeyCode::Right,
                    KeyCode::Home, KeyCode::End, KeyCode::Tab, KeyCode::F(2),
                ]),
            ];
            let mods = proptest::sample::select(vec![
                KeyModifiers::NONE,
                KeyModifiers::NONE,
                KeyModifiers::NONE,
                KeyModifiers::CONTROL,
                KeyModifiers::ALT,
                KeyModifiers::SHIFT,
            ]);
            (plain, mods).prop_map(|(c, m)| KeyEvent::new(c, m))
        }

        proptest! {
            #![proptest_config(cfg(256))]

            #[test]
            fn edits_and_views(
                init in "\\PC{0,30}",
                keys in proptest::collection::vec(edit(), 0..80),
                paste in proptest::option::of(any::<String>()),
                w in 0usize..30,
            ) {
                let mut t = TextInput::new(&init);
                for k in keys {
                    t.handle(k);
                    // typed control characters never get in
                    prop_assert!(!t.value().chars().any(char::is_control), "{:?}", t.value());
                    prop_assert!(t.cursor_chars() <= t.value().chars().count());
                    let (shown, cur) = t.view(w);
                    prop_assert!(Cells::Ratatui.width(&shown) <= w, "{:?} in {}", shown, w);
                    prop_assert!(cur <= w);
                }
                if let Some(p) = paste {
                    t.insert_str(&p);
                    prop_assert!(!t.value().chars().any(char::is_control));
                    prop_assert!(t.value().chars().count() <= 4096);
                }
            }
        }

        #[test]
        fn typed_control_characters_are_dropped() {
            let mut t = TextInput::new("ab");
            for c in ['\u{85}', '\u{9b}', '\u{7f}', '\u{1b}', '\t'] {
                t.handle(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
            assert_eq!(t.value(), "ab", "control characters were inserted");
        }
    }
}

// =============================================================================
// TUI end to end: the real binary in a private tmux "terminal"
// =============================================================================

#[test]
fn tui_archived_toggle_text_filter_fuzzy_fallback_and_status_cycle() {
    let env = Env::new();
    env.run(&["add", &env.dir("a"), "-t", "api-server", "-g", "backend"]);
    env.run(&["add", &env.dir("b"), "-t", "beta 日本", "-g", "backend"]);
    env.run(&["add", &env.dir("c"), "-t", "old thing"]);
    env.run(&["session", "archive", "old thing"]);
    env.run(&["session", "start", "beta 日本"]);
    env.wait_status("beta 日本", "idle");
    let host = Host::tui(&env, 120, 30, &[]);
    let s = host.wait("the list", |s| {
        s.contains("api-server") && s.contains("beta 日本") && s.contains("tmux ✓")
    });
    assert!(
        !s.contains("old thing"),
        "archived sessions are hidden:\n{s}"
    );
    // A shows archived sessions (labelled), A again hides them
    host.keys(&["A"]);
    let s = host.wait("archived shown", |s| {
        s.contains("old thing") && s.contains("+archived")
    });
    assert!(s.contains("showing archived sessions (1)"), "{s}");
    // (the redesign: the list row, not the preview title, says so)
    let rows = Host::list_rows(&s);
    let row = rows.iter().find(|l| l.contains("old thing")).unwrap();
    assert!(row.contains("archived"), "{row}\n{s}");
    host.keys(&["A"]);
    host.wait("archived hidden", |s| {
        !s.contains("old thing") && s.contains("archived sessions hidden")
    });
    // fuzzy fallback: "asv" is no substring of anything, a subsequence of api-server
    host.keys(&["/"]);
    host.text("asv");
    host.wait("fuzzy match", |s| {
        s.contains("/asv") && s.contains("api-server") && !s.contains("beta 日本")
    });
    // Enter keeps the filter and leaves the input: `j` is a key again
    host.keys(&["Enter"]);
    host.keys(&["j"]);
    std::thread::sleep(Duration::from_millis(300));
    let s = host.capture();
    assert!(s.contains("/asv") && !s.contains("/asvj"), "{s}");
    host.keys(&["Escape"]);
    host.wait("cleared", |s| {
        s.contains("beta 日本") && s.contains("api-server") && !s.contains("/asv")
    });
    // the group name matches too; then nothing at all
    host.keys(&["/"]);
    host.text("backend");
    host.wait("group match", |s| {
        s.contains("beta 日本") && s.contains("api-server")
    });
    host.keys(&["C-u"]);
    host.text("zzz-nothing");
    host.wait_for("Nothing matches the filter.");
    host.keys(&["Escape"]);
    // Tab cycles the status filter: waiting, running, idle; S-Tab goes back
    // (the redesign: the active chip is the only one naming its status)
    host.keys(&["Tab"]);
    host.wait("waiting filter", |s| Host::chips(s).contains(" waiting "));
    host.keys(&["Tab", "Tab"]);
    host.wait("idle filter", |s| {
        Host::chips(s).contains(" idle ") && s.contains("beta 日本") && !s.contains("api-server")
    });
    host.keys(&["BTab"]);
    host.wait("running filter", |s| Host::chips(s).contains(" running "));
    host.keys(&["Escape"]);
    host.wait("filters cleared", |s| {
        s.contains("api-server") && !Host::chips(s).contains(" running ")
    });
    host.quit_and_check_restored();
}

#[test]
fn tui_new_session_dialog_reports_errors_in_place_and_creates_unicode_sessions() {
    let env = Env::new();
    env.run(&["add", &env.dir("x"), "-t", "taken"]);
    let file = env.work.join("a-file");
    std::fs::write(&file, "x").unwrap();
    let proj = env.dir("proj 日本 'q'");
    let host = Host::tui(&env, 120, 30, &[]);
    host.wait_for("taken");
    // a file is not a directory: the dialog stays open with the error
    host.keys(&["n"]);
    host.wait_for("New session");
    host.keys(&["Tab"]); // the path (the name comes first)
    host.keys(&["C-u"]);
    host.text(&file.to_string_lossy());
    host.keys(&["Enter"]);
    host.wait("not a directory", |s| {
        s.contains("not a directory") && s.contains("New session")
    });
    // a taken title: same
    host.keys(&["C-u"]);
    host.text(&proj);
    host.keys(&["BTab"]); // back to the name
    host.text("taken");
    host.keys(&["Enter"]);
    host.wait("title clash", |s| {
        s.contains("already exists") && s.contains("New session")
    });
    // a unicode title, not started (Tab to "Start", Space toggles it)
    host.keys(&["C-u"]);
    host.text("新しい 🚀");
    host.keys(&["Tab", "Tab", "Tab", "Tab", "Tab", "Space"]);
    host.wait_for("‹ no ›");
    host.keys(&["Enter"]);
    host.wait("created", |s| {
        s.contains("created 新しい 🚀") && !s.contains("New session")
    });
    let s = env.show("新しい 🚀");
    assert_eq!(s["status"], "stopped");
    assert_eq!(s["path"], proj.as_str());
    assert_eq!(
        s["parent_id"],
        Value::Null,
        "the TUI never inherits a parent"
    );
    // Esc cancels without creating anything
    host.keys(&["n"]);
    host.wait_for("New session");
    host.text("zzz");
    host.keys(&["Escape"]);
    host.wait("dialog closed", |s| !s.contains("New session"));
    assert_eq!(env.titles(&[]).len(), 2);
    host.quit_and_check_restored();
}

/// Titles are unique per group: the same title in two groups is listed
/// twice, and a move or rename that would clash inside one group fails
/// with the whole message (wrapped) in the open dialog; nothing changes.
#[test]
fn tui_move_and_rename_dialogs_show_title_clashes_in_full() {
    let env = Env::new();
    let x = env.dir("x");
    env.run(&["add", &x, "-t", "shell", "-g", "alpha"]);
    env.run(&["add", &x, "-t", "shell", "-g", "beta"]);
    env.run(&["add", &x, "-t", "notes", "-g", "beta"]);
    let host = Host::tui(&env, 120, 30, &[]);
    host.wait_for("notes");
    let s = host.capture();
    assert!(s.matches(" shell").count() >= 2, "{s}");
    // move alpha's shell (the first session) into beta
    host.wait_selected("shell");
    host.keys(&["m"]);
    host.wait_for("Move to group");
    host.keys(&["C-u"]);
    host.text("beta");
    host.keys(&["Enter"]);
    host.wait("move clash", |s| {
        s.contains("cannot move 'shell': a session titled 'shell' already exists")
            && s.contains("in group 'beta'; rename one of them first")
            && s.contains("Move to group")
    });
    host.keys(&["Escape"]);
    host.wait("dialog closed", |s| !s.contains("Move to group"));
    assert_eq!(
        env.json(&["session", "show", "alpha/shell"])["group"],
        "alpha"
    );
    // rename beta's notes to beta's other title
    host.select("notes");
    host.keys(&["R"]);
    host.wait_for("Rename 'notes'");
    host.keys(&["C-u"]);
    host.text("shell");
    host.keys(&["Enter"]);
    host.wait("rename clash", |s| {
        s.contains("a session titled 'shell' already exists in group 'beta'")
            && s.contains("Rename 'notes'")
    });
    host.keys(&["Escape"]);
    host.wait("dialog closed", |s| !s.contains("Rename 'notes'"));
    assert_eq!(
        env.json(&["session", "show", "beta/notes"])["title"],
        "notes"
    );
    host.quit_and_check_restored();
}

#[test]
fn tui_recover_banner_after_crashes_is_limited_to_the_group_scope() {
    let env = Env::new();
    for (t, g) in [("team-a", "team"), ("team-b", "team"), ("other-o", "other")] {
        env.run(&["add", &env.dir(t), "-t", t, "-g", g]);
        env.run(&["session", "start", t]);
    }
    for t in ["team-a", "team-b", "other-o"] {
        env.wait_status(t, "idle");
        // (e6a7226: a shell that exits by itself, even non-zero, was closed
        // by its user and is not recovered; a signal is a crash)
        env.run(&["session", "send", t, "kill -9 $$"]);
    }
    for t in ["team-a", "team-b", "other-o"] {
        env.wait_status(t, "error");
    }
    let host = Host::tui(&env, 180, 30, &["-g", "team"]);
    host.wait_for("2 sessions were meant to be running but died — press v to recover");
    let s = host.capture();
    assert!(!s.contains("other-o"), "outside the scope:\n{s}");
    // v asks; n declines and nothing restarts
    host.keys(&["v"]);
    host.wait_for("Recover sessions");
    host.keys(&["n"]);
    host.wait("dialog closed", |s| !s.contains("Recover sessions"));
    assert_eq!(env.json(&["list", "--no-refresh"])[0]["status"], "error");
    // Enter means yes; only the scoped group comes back
    host.keys(&["v"]);
    host.wait_for("Recover sessions");
    host.keys(&["Enter"]);
    host.wait_for("recover: 2 up");
    for t in ["team-a", "team-b"] {
        let name = env.show(t)["tmux_session"].as_str().unwrap().to_string();
        assert!(env.tmux_has(&name), "{t} not restarted");
    }
    let o = env.show("other-o");
    assert!(
        !env.tmux_has(o["tmux_session"].as_str().unwrap()),
        "other-o was restarted"
    );
    assert_eq!(o["desired_running"], true);
    host.wait("banner gone", |s| !s.contains("press v to recover"));
    host.quit_and_check_restored();
    // the other group still needs recovering
    let r = env.json(&["recover", "--dry-run"]);
    let titles: Vec<&str> = r["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, vec!["other-o"]);
}

#[test]
fn tui_children_nest_two_levels_and_c_needs_a_session() {
    let env = Env::new();
    env.run(&["add", &env.dir("p"), "-t", "parent", "-g", "g"]);
    let host = Host::tui(&env, 120, 30, &[]);
    host.wait_for("parent");
    // the first load selects the first session; `g` goes to the top row,
    // the group header, where `c` needs a session
    host.wait_selected("parent");
    host.keys(&["g"]);
    host.wait_selected("g (1)");
    host.keys(&["c"]);
    host.wait_for("select the session that should be the parent");
    host.select("parent");
    let mk = |parent: &str, title: &str, dir: &str| {
        host.keys(&["c"]);
        host.wait_for(&format!("New child of '{parent}'"));
        // the name first, then the path
        host.text(title);
        host.keys(&["Tab"]);
        host.keys(&["C-u"]);
        host.text(&env.dir(dir));
        host.keys(&["Enter"]);
        host.wait(&format!("{title} created"), |s| {
            s.contains(&format!("created and started {title}")) && host.selected().contains(title)
        });
    };
    mk("parent", "kid", "k");
    mk("kid", "grandkid", "gk");
    let s = host.capture();
    // the list rows only: left of the divider between list and preview
    // (the redesign has no box borders)
    let rows = Host::list_rows(&s);
    let row = |t: &str| {
        rows.iter()
            .find(|l| l.split_whitespace().any(|w| w == t))
            .unwrap_or_else(|| panic!("no row {t}:\n{s}"))
            .as_str()
    };
    let col = |l: &str| {
        display_width(
            &l[..l
                .find('└')
                .unwrap_or_else(|| panic!("not nested: {l:?}\n{s}"))],
        )
    };
    assert!(
        col(row("grandkid")) > col(row("kid")),
        "grandkid not nested deeper:\n{s}"
    );
    assert_eq!(env.show("grandkid")["parent_id"], env.show("kid")["id"]);
    assert_eq!(env.show("kid")["parent_id"], env.show("parent")["id"]);
    assert_eq!(env.show("grandkid")["group"], "g");
    host.quit_and_check_restored();
}

#[test]
fn tui_attach_and_detach_acknowledges_a_finished_turn() {
    let env = Env::new();
    let l = env.json(&[
        "launch",
        &env.dir("c"),
        "-t",
        "agent ✓",
        "-c",
        "claude",
        "--message",
        "hello",
    ]);
    assert_eq!(l["message_sent"], true);
    let st = env.wait_status("agent ✓", "waiting");
    assert_eq!(st["status_detail"], "turn-complete");
    let host = Host::tui(&env, 120, 30, &[]);
    host.wait_selected("agent ✓");
    // (the waiting glyph is ◉, not agent-deck's U+25D0, which common
    // terminal fonts lack)
    host.wait("waiting glyph", |_| host.selected().contains('◉'));
    host.keys(&["Enter"]);
    host.wait("attached", |s| {
        s.contains("got: hello") && !s.contains("agent-swarm")
    });
    let rev = env.show("agent ✓")["status_rev"].as_i64().unwrap();
    host.text("second message");
    host.keys(&["Enter"]);
    host.wait_for("got: second message");
    // its hooks ran: running, then a finished turn again
    env.wait_for("the second turn", || {
        let s = env.show("agent ✓");
        (s["status_rev"].as_i64().unwrap() >= rev + 2 && s["status"] == "waiting").then_some(())
    });
    host.keys(&["C-q"]);
    host.wait("back in the TUI", |s| {
        s.contains("agent-swarm") && s.contains("agent ✓")
    });
    // detaching acknowledged the finished turn
    env.wait_for("acknowledged", || {
        let s = env.show("agent ✓");
        (s["status"] == "idle" && s["status_detail"] == "acknowledged").then_some(())
    });
    host.wait("idle glyph", |_| host.selected().contains('○'));
    // the preview shows what happened while attached
    host.wait_for("got: second message");
    host.quit_and_check_restored();
}

/// Titles whose width needs care (CJK, emoji sequences, combining and
/// halfwidth marks), each tagged `#k` to find its row.
const ALIGN_TITLES: &[&str] = &[
    "abc",
    "日本語のタイトル",
    "🚀x",
    "e\u{301}cole",
    "ＦＵＬＬ",
    "한국어",
    "👨‍👩‍👧 family",
    "🇩🇪 flag",
    "❤️ heart",
    "\u{FF76}\u{FF9E}\u{FF77}\u{FF9E}",
    "a日b🚀c",
];

/// The visible text of `line` (with SGR escapes) up to the end of its
/// first reverse-video run, and the visible character right after it.
/// A sequence counts by the state it leaves: `0;7` (dropping the bold of
/// the selected title, reverse kept) does not end the run.
fn reverse_run(line: &str) -> Option<(String, Option<char>)> {
    let mut text = String::new();
    let (mut on, mut end) = (false, None);
    let mut rest = line;
    while !rest.is_empty() {
        if let Some(r) = rest.strip_prefix("\u{1b}[") {
            let n = r.find(|c: char| ('\u{40}'..='\u{7e}').contains(&c))?;
            let was = on;
            for p in r[..n].split(';') {
                match p {
                    "7" => on = true,
                    "" | "0" | "27" => on = false,
                    _ => {}
                }
            }
            if was && !on && end.is_none() {
                end = Some(text.len());
            }
            rest = &r[n + 1..];
            continue;
        }
        let c = rest.chars().next()?;
        text.push(c);
        rest = &rest[c.len_utf8()..];
    }
    let end = end.unwrap_or(text.len());
    let next = text[end..].chars().next();
    text.truncate(end);
    Some((text, next))
}

/// Rows with CJK, emoji, combining and halfwidth titles line up in a real
/// terminal: the tool column and the divider start at the same screen
/// column on every row (measured by tmux, as in
/// `list_table_lines_up_in_a_real_terminal`), and the selection bar is one
/// reverse-video run from the title to the divider.
#[test]
fn tui_rows_line_up_in_a_real_terminal() {
    let env = Env::new();
    let work = env.work_s();
    let titles: Vec<String> = ALIGN_TITLES
        .iter()
        .enumerate()
        .map(|(i, t)| format!("{t} #{i}"))
        .collect();
    for (i, t) in titles.iter().enumerate() {
        let mut args = vec!["add", work.as_str(), "-t", t, "-g", "g"];
        if i > 0 {
            // a tree three levels deep
            args.extend(["--parent", &titles[if i % 3 == 0 { i - 1 } else { 0 }]]);
        }
        env.run(&args);
    }
    let (w, h) = (120u16, 30u16);
    let list_w = agent_swarm::tui::layout::compute(ratatui::layout::Rect::new(0, 0, w, h))
        .list
        .width;
    let host = Host::tui(&env, w, h, &[]);
    let s = host.wait("every row", |s| {
        s.contains("SESSIONS 11") && (0..titles.len()).all(|i| s.contains(&format!("#{i} ")))
    });
    let rows = Host::list_rows(&s);
    let lines: Vec<&str> = s.lines().collect();
    let mut prefixes = Vec::new();
    for i in 0..titles.len() {
        let tag = format!("#{i} ");
        // (the selected one is also in the preview's title)
        let y = rows.iter().position(|l| l.contains(&tag)).unwrap();
        let line = lines[y];
        let at_tag = line.find(&tag).unwrap();
        let tool = at_tag + line[at_tag..].find("shell").unwrap();
        let div = tool + line[tool..].find('│').unwrap();
        prefixes.push(line[..tool].to_string());
        prefixes.push(line[..div].to_string());
    }
    let cols = tmux_columns_of_prefixes(&prefixes);
    let (tool, div): (Vec<u16>, Vec<u16>) = cols.chunks(2).map(|c| (c[0], c[1])).unzip();
    assert!(
        tool.iter().all(|c| *c == tool[0]),
        "tool column at {tool:?}:\n{s}"
    );
    assert!(
        div.iter().all(|c| *c == list_w),
        "divider at {div:?}, not {list_w}:\n{s}"
    );
    // the selection bar, on each kind of title
    for i in 0..titles.len() {
        host.select(&format!("#{i} "));
        let escaped = host.capture_escapes();
        let line = screen::selected_index(&escaped)
            .and_then(|y| escaped.lines().nth(y))
            .unwrap_or_else(|| panic!("no selection bar for #{i}: {escaped:?}"))
            .to_string();
        // one run: no hole before the divider
        let (bar, next) = reverse_run(&line).unwrap();
        assert_eq!(next, Some('│'), "the bar of #{i} has a hole: {line:?}");
        let col = tmux_columns_of_prefixes(std::slice::from_ref(&bar))[0];
        assert_eq!(col, list_w, "the bar of #{i} ends at {col}: {line:?}");
    }
    host.quit_and_check_restored();
}

/// The real binary hits the same ratatui panic as
/// `a_tiny_terminal_with_wide_characters_does_not_panic`.
#[test]
fn tui_survives_a_two_column_terminal_with_a_cjk_group() {
    let env = Env::new();
    env.run(&["add", &env.work_s(), "-t", "elsewhere"]);
    // start wide enough to come up, then shrink the terminal
    let host = Host::tui(&env, 60, 13, &["-g", "日本"]);
    host.wait_for("No sessions in group");
    let o = host.tmux(&["resize-window", "-t", "tui", "-x", "2", "-y", "13"]);
    assert!(o.status.success(), "{}", stderr_of(&o));
    std::thread::sleep(Duration::from_millis(1_500));
    let o = host.tmux(&["resize-window", "-t", "tui", "-x", "60", "-y", "13"]);
    assert!(o.status.success());
    let s = host.wait("redrawn", |s| {
        s.contains("No sessions") || s.contains("TUI-EXITED")
    });
    assert!(!s.contains("TUI-EXITED"), "the TUI died:\n{s}");
    host.quit_and_check_restored();
}

#[test]
fn tui_signals_in_dialogs_and_filter_mode_restore_the_terminal() {
    // (the redesign's footer always shows a " / " key chip, so the filter
    // input is recognised by its own hint)
    for (keys, open, sig, num) in [
        (vec!["n"], "New session", "TERM", 15),
        (vec!["/"], "⏎ keep · Esc clear", "HUP", 1),
        (vec!["?"], "Key bindings", "INT", 2),
    ] {
        let env = Env::new();
        env.run(&["add", &env.work_s(), "-t", "one"]);
        let host = Host::tui(&env, 100, 28, &[]);
        host.wait_for("one");
        host.keys(&keys);
        host.wait_for(open);
        let pid = host.tui_pid();
        let ok = Command::new("kill")
            .args([&format!("-{sig}"), &pid.to_string()])
            .status()
            .unwrap()
            .success();
        assert!(ok);
        host.check_restored(128 + num);
    }
}

/// SGR parameters that select a colour (fg, bg) in `text`.
fn colour_sgrs(text: &str) -> (usize, usize) {
    let (mut colours, mut reverse) = (0, 0);
    let mut rest = text;
    while let Some(i) = rest.find("\u{1b}[") {
        rest = &rest[i + 2..];
        let end = rest
            .find(|c: char| ('\u{40}'..='\u{7e}').contains(&c))
            .unwrap_or(rest.len());
        let (params, fin) = (&rest[..end], rest[end..].chars().next());
        if fin == Some('m') {
            let ps: Vec<u32> = params
                .split([';', ':'])
                .map(|p| p.parse().unwrap_or(0))
                .collect();
            let mut k = 0;
            while k < ps.len() {
                match ps[k] {
                    30..=37 | 40..=47 | 90..=97 | 100..=107 => colours += 1,
                    38 | 48 => {
                        colours += 1;
                        k += if ps.get(k + 1) == Some(&5) { 2 } else { 4 };
                    }
                    7 => reverse += 1,
                    _ => {}
                }
                k += 1;
            }
        }
        rest = &rest[end.min(rest.len())..];
    }
    (colours, reverse)
}

#[test]
fn tui_no_color_draws_without_colour_escapes_but_keeps_reverse_video() {
    let env = Env::new();
    env.run(&["add", &env.dir("a"), "-t", "live", "-g", "g"]);
    env.run(&["add", &env.dir("b"), "-t", "dead", "-g", "g"]);
    env.run(&["session", "start", "live"]);
    env.wait_status("live", "idle");
    env.run(&[
        "session",
        "send",
        "live",
        "printf '\\033[31mred-text\\033[0m\\n'",
    ]);
    env.wait_output("live", "red-text");
    for (value, coloured) in [(Some("1"), false), (None, true), (Some(""), true)] {
        let host = Host::tui_with(&env, 120, 30, &[], &[("NO_COLOR", value)]);
        host.wait("the list", |s| {
            s.contains("live") && s.contains("dead") && s.contains("tmux ✓")
        });
        host.select("live");
        host.wait_for("red-text");
        let screen = host.capture_escapes();
        let (colours, reverse) = colour_sgrs(&screen);
        assert!(
            reverse > 0,
            "NO_COLOR={value:?}: no reverse video for the selection"
        );
        if coloured {
            assert!(colours > 0, "NO_COLOR={value:?}: expected colours");
        } else {
            assert_eq!(colours, 0, "NO_COLOR={value:?}: colours drawn:\n{screen:?}");
        }
        host.quit_and_check_restored();
    }
}

/// 24-bit colour escapes (`38;2;r;g;b`, `48;2;r;g;b`) in `text`.
fn has_rgb(text: &str) -> bool {
    text.contains("38;2;") || text.contains("48;2;")
}

/// The agent-deck theme (the default) where the terminal advertises 24-bit
/// colour: its own background, drawn in RGB, no reverse video. Without
/// that, or with `[tui] theme = "terminal"`, the terminal's own palette.
#[test]
fn tui_theme_follows_the_config_and_the_terminal() {
    let env = Env::new();
    env.run(&["add", &env.dir("a"), "-t", "one", "-g", "g"]);
    let draw = |colorterm: Option<&str>| {
        let extra = [("NO_COLOR", None), ("COLORTERM", colorterm)];
        let host = Host::tui_with(&env, 100, 24, &[], &extra);
        host.wait("the list", |s| s.contains("one") && s.contains("tmux"));
        let screen = host.capture_escapes();
        host.quit_and_check_restored();
        screen
    };
    let deck = draw(Some("truecolor"));
    // Tokyo Night's background #1a1b26 and accent #7aa2f7
    assert!(deck.contains("48;2;26;27;38"), "{deck:?}");
    assert!(deck.contains("38;2;122;162;247"), "{deck:?}");
    assert_eq!(colour_sgrs(&deck).1, 0, "reverse video in {deck:?}");
    assert!(draw(Some("24bit")).contains("48;2;26;27;38"));
    for colorterm in [None, Some("256color")] {
        let screen = draw(colorterm);
        assert!(!has_rgb(&screen), "{colorterm:?}: {screen:?}");
        let (colours, reverse) = colour_sgrs(&screen);
        assert!(colours > 0 && reverse > 0, "{colorterm:?}: {screen:?}");
    }
    let mut cfg = std::fs::read_to_string(env.config_file()).unwrap();
    cfg.push_str("\n[tui]\ntheme = \"terminal\"\n");
    env.write_config(&cfg);
    let screen = draw(Some("truecolor"));
    assert!(!has_rgb(&screen), "{screen:?}");
    assert!(colour_sgrs(&screen).1 > 0, "{screen:?}");
}

// =============================================================================
// A day in the life
// =============================================================================

fn systemd_user_available() -> bool {
    agent_swarm::core::systemd::user_manager_available().is_ok()
}

fn count(hay: &str, needle: &str) -> usize {
    hay.matches(needle).count()
}

#[test]
fn a_day_in_the_life() {
    // the default launch_as ("auto": a systemd scope for the private socket
    // when available) and parent wake-ups on
    let env = Env::build(EnvOpts {
        extra: "[inbox]\nwake_parents = true\n",
        launch_as: "auto",
    });
    let work = env.dir("project 日本");

    // --- morning: a team, a boss and two workers ---------------------------
    env.run(&["group", "add", "team"]);
    let boss = env.json(&[
        "launch",
        &work,
        "-t",
        "Boss 🐝",
        "-c",
        "claude",
        "-g",
        "team",
    ]);
    let boss_id = boss["session"]["id"].as_str().unwrap().to_string();
    env.wait_status("Boss 🐝", "idle");
    let w1 = env.json(&[
        "launch",
        &work,
        "-t",
        "worker-1",
        "-c",
        "claude",
        "-g",
        "team",
        "--parent",
        "Boss 🐝",
        "--message",
        "start on the parser",
    ]);
    assert_eq!(w1["message_sent"], true);
    let w1_id = w1["session"]["id"].as_str().unwrap().to_string();
    let w2 = env.json(&[
        "launch",
        &work,
        "-t",
        "worker-2",
        "-c",
        "claude",
        "-g",
        "team",
        "--parent",
        &boss_id[..8],
        "--message",
        "perm needed for the migration",
    ]);
    let w2_id = w2["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(w2["session"]["parent_id"], boss_id.as_str());
    // hooks drive the statuses
    let s = env.wait_status("worker-1", "waiting");
    assert_eq!(s["status_detail"], "turn-complete");
    env.wait_for("worker-2 permission prompt", || {
        (env.show("worker-2")["status_detail"] == "permission_prompt").then_some(())
    });
    let kids = env.json(&["session", "children", "Boss 🐝"]);
    assert_eq!(kids.as_array().unwrap().len(), 2);
    assert_eq!(env.json(&["status"])["waiting"], 2);

    // --- worker-1 finishes; the boss is woken exactly once ------------------
    env.run(&["session", "send", "worker-1", "done with the parser"]);
    env.wait_for("a done item for the boss", || {
        let items = env.json(&["inbox", "peek", "Boss 🐝"]);
        items
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "done" && i["from_session_id"] == w1_id.as_str())
            .then_some(())
    });
    let woken =
        format!("got: [agent-swarm from:{w1_id}] done status=ok summary=fake work complete");
    env.wait_for("the boss to be woken", || {
        env.run(&["list"]); // a status pass delivers wakes
        let out = env.output(&["session", "output", "Boss 🐝", "-n", "200"]);
        stdout_of(&out).contains(&woken).then_some(())
    });
    for _ in 0..3 {
        env.run(&["status"]);
    }
    std::thread::sleep(Duration::from_millis(300));
    let out = env.wait_output("Boss 🐝", &woken);
    assert_eq!(count(&out, &woken), 1, "woken more than once:\n{out}");

    // --- the boss answers worker-2 from inside its session ------------------
    let o = env
        .cmd()
        .env("AGENT_SWARM_SESSION_ID", &boss_id)
        .args(["--json", "session", "send", "worker-2", "approve it"])
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", stderr_of(&o));
    let v: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["from"], boss_id.as_str());
    env.wait_output(
        "worker-2",
        &format!("got: [agent-swarm from:{boss_id}] approve it"),
    );
    let o = env
        .cmd()
        .env("AGENT_SWARM_SESSION_ID", &boss_id)
        .args(["session", "send", "--raw", "worker-2", "raw words"])
        .output()
        .unwrap();
    assert!(o.status.success());
    env.wait_output("worker-2", "got: raw words");
    // the inbox is drained once
    let drained = env.json(&["inbox", "drain", "Boss 🐝"]);
    assert!(
        drained
            .as_array()
            .unwrap()
            .iter()
            .any(|i| i["kind"] == "done")
    );
    assert!(
        env.json(&["inbox", "drain", "Boss 🐝"])
            .as_array()
            .unwrap()
            .is_empty()
    );

    // --- the tmux server dies under everything -------------------------------
    let conv = env.show("Boss 🐝")["tool_session_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(env.tmux(&["kill-server"]).status.success());
    let list = env.json(&["list"]);
    for s in list.as_array().unwrap() {
        assert!(
            !["idle", "running", "waiting", "starting"].contains(&s["status"].as_str().unwrap()),
            "{s:#}"
        );
        assert!(
            s["reason"].as_str().unwrap().starts_with("server exit"),
            "{s:#}"
        );
        assert_eq!(s["desired_running"], true);
    }
    // the children's ends reached the boss's inbox
    let items = env.json(&["inbox", "peek", "Boss 🐝"]);
    let from: HashSet<&str> = items
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["from_session_id"].as_str())
        .collect();
    assert!(
        from.contains(w1_id.as_str()) && from.contains(w2_id.as_str()),
        "{items:#}"
    );
    // doctor sees what is down (read-only)
    let (code, doc) = doctor(&env);
    assert_eq!(code, 0, "{doc:#}");
    assert_eq!(check(&doc, "recover")["level"], "warn");
    assert_eq!(check(&doc, "deaths 24h")["level"], "warn");
    let dry = env.json(&["recover", "--dry-run"]);
    assert_eq!(dry["items"].as_array().unwrap().len(), 3);
    // without --yes and without a terminal: refused
    let err = env.run_code(&["recover"], 1);
    assert!(err.contains("pass --yes"), "{err}");
    let rec = env.json(&["recover", "--yes", "--spacing", "100ms"]);
    let outcomes: Vec<&str> = rec["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, vec!["up", "up", "up"], "{rec:#}");
    // Claude resumed the same conversation
    let args = env.fake_args(&boss_id);
    assert_eq!(args[..2], ["--resume".to_string(), conv]);
    env.wait_for("boss resumed", || {
        (env.show("Boss 🐝")["status_detail"] == "resume").then_some(())
    });
    assert!(
        env.json(&["recover", "--dry-run"])["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // --- evening: archive, remove, collect garbage ---------------------------
    let err = env.run_code(&["session", "archive", "worker-2"], 1);
    assert!(err.contains("--stop"), "{err}");
    env.run(&["session", "archive", "worker-2", "--stop"]);
    assert_eq!(env.titles(&[]), vec!["Boss 🐝", "worker-1"]);
    assert_eq!(env.titles(&["--archived"]), vec!["worker-2"]);
    env.run_code(&["rm", "worker-1"], 1);
    env.run(&["rm", "worker-1", "--force"]);
    // leftovers of a crash: an orphan runtime dir, an orphan as-* session
    let orphan = env
        .data_dir()
        .join("runtime")
        .join("00000000-dead-4000-8000-00000000beef");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("identity.md"), "stale").unwrap();
    assert!(
        env.tmux(&["new-session", "-d", "-s", "as-0123456789ab", "sleep", "600"])
            .status
            .success()
    );
    let (_, doc) = doctor(&env);
    assert_eq!(check(&doc, "orphans")["level"], "warn");
    let dry = env.json(&["gc", "--dry-run"]);
    assert_eq!(dry["tmux_sessions"], serde_json::json!(["as-0123456789ab"]));
    assert_eq!(dry["runtime_dirs"].as_array().unwrap().len(), 1);
    assert!(orphan.exists());
    env.json(&["gc"]);
    assert!(!orphan.exists());
    assert!(!env.tmux_has("as-0123456789ab"));
    // doctor is clean: nothing failed, no orphans, nothing to recover
    let (code, doc) = doctor(&env);
    assert_eq!(code, 0, "{doc:#}");
    assert_eq!(doc["ok"], true);
    assert_eq!(check(&doc, "orphans")["level"], "ok");
    assert!(
        !doc["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "recover"),
        "{doc:#}"
    );
    assert!(
        check(&doc, "status pass")["message"]
            .as_str()
            .unwrap()
            .contains("0 pending")
    );

    // --- night: the last session stops, the server (and its scope) go away -
    env.run(&["session", "stop", "Boss 🐝"]);
    env.wait_for("the tmux server to exit", || {
        (!env.tmux(&["list-sessions"]).status.success()).then_some(())
    });
    if systemd_user_available() {
        let unit = format!("agent-swarm-tmux-{}.scope", env.socket);
        env.wait_for("the server scope to disappear", || {
            let o = Command::new("systemctl")
                .args(["--user", "list-units", "--all", "--no-legend", &unit])
                .output()
                .unwrap();
            stdout_of(&o).trim().is_empty().then_some(())
        });
    }
    // and nothing is meant to be running any more
    assert!(
        env.json(&["recover", "--dry-run"])["items"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    assert_eq!(env.json(&["status"])["total"], 1);
}
