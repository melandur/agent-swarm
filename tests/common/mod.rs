//! Test harness: every test gets private XDG dirs, a private tmux socket
//! (`agent-swarm-test-<pid>-<n>`, killed on drop) and a fake `claude`.
//! The user's default tmux server, ~/.claude and agent-deck dirs are never
//! touched: HOME points into the temp dir and every tmux call uses `-L`.
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::Value;

static COUNTER: AtomicUsize = AtomicUsize::new(0);

pub const BIN: &str = env!("CARGO_BIN_EXE_agent-swarm");

/// A fake Claude Code: records argv/env, runs the hook commands from the
/// `--settings` file like Claude would, echoes input lines. Its shebang is
/// prepended by [`shared`]: the interpreter is a `claude-sh` symlink to
/// `/bin/sh`, so tmux's `pane_current_command` (argv[0]) is not a shell name,
/// like the real Claude Code's. `--resume <id> --fork-session` continues
/// under a new conversation id (SessionStart source `fork`). Two switches
/// (files in the data dir) make a launch end with status 7
/// (`fake-fail-before-hooks`) or hang (`fake-silent`) before any hook.
const FAKE_CLAUDE: &str = r#"
[ "$1" = "--probe" ] && exit 0
log="$AGENT_SWARM_DATA_DIR/fake-args-$AGENT_SWARM_SESSION_ID"
printf '%s\n' "$@" > "$log"
env | grep -E '^(AGENT_SWARM|CLAUDE_CONFIG_DIR)' | sort > "$log.env"
[ -e "$AGENT_SWARM_DATA_DIR/fake-fail-before-hooks" ] && { echo "fake: failing before any hook"; exit 7; }
[ -e "$AGENT_SWARM_DATA_DIR/fake-silent" ] && { echo "fake: no hooks"; while :; do sleep 1; done; }
settings=""; sid=""; source="startup"; fork=""
while [ $# -gt 0 ]; do
  case "$1" in
    --settings) settings="$2"; shift 2;;
    --session-id) sid="$2"; shift 2;;
    --resume) sid="$2"; source="resume"; shift 2;;
    --fork-session) fork=1; shift;;
    *) shift;;
  esac
done
if [ -n "$fork" ]; then sid=$(cat /proc/sys/kernel/random/uuid); source="fork"; fi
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
    silent_claude: PathBuf,
    guard_bin: PathBuf,
}

/// A "claude" that never fires hooks (like one stuck at a trust dialog).
const SILENT_CLAUDE: &str = "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho 'silent claude: waiting forever'\nexec sleep 60\n";

fn write_exec(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    // Executing a freshly written file can fail with ETXTBSY while another
    // test thread is between fork and exec; probe until it runs.
    for _ in 0..200 {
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
        // Lives under target/tmp (statics are never dropped, so avoid /tmp).
        let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("shared-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let interp = dir.join("claude-sh");
        std::os::unix::fs::symlink("/bin/sh", &interp).unwrap();
        let fake_claude = dir.join("fake-claude");
        write_exec(
            &fake_claude,
            &format!("#!{}{FAKE_CLAUDE}", interp.display()),
        );
        let silent_claude = dir.join("silent-claude");
        write_exec(&silent_claude, SILENT_CLAUDE);
        let guard_bin = dir.join("bin");
        std::fs::create_dir(&guard_bin).unwrap();
        write_exec(&guard_bin.join("claude"), GUARD_CLAUDE);
        Shared {
            fake_claude,
            silent_claude,
            guard_bin,
        }
    })
}

/// Which fake to configure as `[tools.claude] command`.
#[derive(Clone, Copy)]
pub enum Claude {
    Fake,
    Silent,
}

pub struct Env {
    pub root: tempfile::TempDir,
    pub socket: String,
    pub work: PathBuf,
    /// `AGENT_SWARM_RUNTIME_DIR` (SSH control sockets): `<root>/run`, or a
    /// short directory set by a test that opens SSH connections.
    pub runtime: PathBuf,
}

impl Env {
    pub fn new() -> Env {
        Env::build("", Claude::Fake)
    }

    /// `extra` is inserted at the top of the generated config.toml.
    pub fn with_config(extra: &str) -> Env {
        Env::build(extra, Claude::Fake)
    }

    pub fn build(extra: &str, claude: Claude) -> Env {
        let sh = shared();
        let claude_cmd = match claude {
            Claude::Fake => &sh.fake_claude,
            Claude::Silent => &sh.silent_claude,
        };
        let root = tempfile::Builder::new()
            .prefix("agent-swarm-test-")
            .tempdir()
            .unwrap();
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let socket = format!("agent-swarm-test-{}-{n}", std::process::id());
        for d in ["config", "data", "cache", "home", "work"] {
            std::fs::create_dir_all(root.path().join(d)).unwrap();
        }
        let config = format!(
            "default_tool = \"shell\"\n\
             {extra}\n\
             [tmux]\nsocket_name = \"{socket}\"\nload_user_config = false\nsend_enter_delay_ms = 50\ncommand_timeout_ms = 10000\n\
             [tools.shell]\ncommand = \"/bin/sh\"\n\
             [tools.claude]\ncommand = \"{}\"\n",
            claude_cmd.display()
        );
        std::fs::write(root.path().join("config/config.toml"), config).unwrap();
        let work = root.path().join("work").canonicalize().unwrap();
        let runtime = root.path().join("run");
        Env {
            root,
            socket,
            work,
            runtime,
        }
    }

    pub fn data_dir(&self) -> PathBuf {
        self.root.path().join("data")
    }

    /// Add a line to the `[tmux]` section of the generated config.
    pub fn set_tmux_option(&self, line: &str) {
        let p = self.root.path().join("config/config.toml");
        let text = std::fs::read_to_string(&p).unwrap();
        let text = text.replacen("[tmux]\n", &format!("[tmux]\n{line}\n"), 1);
        std::fs::write(&p, text).unwrap();
    }

    /// `#{fmt}` of the session's active pane (e.g. `#{pane_pid}`).
    pub fn pane_format(&self, tmux_name: &str, fmt: &str) -> String {
        let o = self.tmux(&[
            "display-message",
            "-p",
            "-t",
            &format!("={tmux_name}:"),
            fmt,
        ]);
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    }

    /// The tmux server's pid on the test socket (None: no server).
    pub fn server_pid(&self) -> Option<u32> {
        let o = self.tmux(&["display-message", "-p", "#{pid}"]);
        String::from_utf8_lossy(&o.stdout).trim().parse().ok()
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        let path = guarded_path();
        c.env("AGENT_SWARM_CONFIG_DIR", self.root.path().join("config"))
            .env("AGENT_SWARM_DATA_DIR", self.data_dir())
            .env("AGENT_SWARM_CACHE_DIR", self.root.path().join("cache"))
            .env("AGENT_SWARM_RUNTIME_DIR", &self.runtime)
            .env("AGENT_SWARM_SOCKET", &self.socket)
            .env("HOME", self.root.path().join("home"))
            .env("PATH", path)
            .env("NO_COLOR", "1")
            .env("SHELL", "/bin/sh")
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

    pub fn output(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    /// Run and require success.
    pub fn run(&self, args: &[&str]) -> String {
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

    /// Run and require failure; returns stderr.
    pub fn run_fail(&self, args: &[&str]) -> String {
        let o = self.output(args);
        assert!(
            !o.status.success(),
            "agent-swarm {args:?} unexpectedly succeeded:\n{}",
            String::from_utf8_lossy(&o.stdout)
        );
        String::from_utf8_lossy(&o.stderr).into_owned()
    }

    pub fn json(&self, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let out = self.run(&a);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json from {args:?}: {e}\n{out}"))
    }

    /// `tmux -L <test socket> ...` — the only way tests talk to tmux.
    pub fn tmux(&self, args: &[&str]) -> Output {
        Command::new("tmux")
            .arg("-L")
            .arg(&self.socket)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    pub fn tmux_has(&self, name: &str) -> bool {
        self.tmux(&["has-session", "-t", &format!("={name}")])
            .status
            .success()
    }

    /// The session object from `session show --json`.
    pub fn show(&self, target: &str) -> Value {
        self.json(&["session", "show", target])
    }

    /// Poll `list --json` (each call is a status pass) until `title` has
    /// `status`.
    pub fn wait_status(&self, title: &str, status: &str, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        let mut last = Value::Null;
        while Instant::now() < deadline {
            let list = self.json(&["list"]);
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
        panic!("{title} did not reach {status} within {timeout:?}; last: {last:#}");
    }

    pub fn wait_output(&self, target: &str, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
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

    pub fn db(&self) -> agent_swarm::core::Db {
        agent_swarm::core::Db::open(&self.data_dir().join("agent-swarm.db")).unwrap()
    }

    /// Run the hidden hook command with `payload` on stdin.
    pub fn hook(&self, event: &str, session_id: &str, payload: &str) -> Output {
        use std::io::Write;
        let data = self.data_dir();
        let mut child = self
            .cmd()
            .args(["hook", event, "--session", session_id, "--data-dir"])
            .arg(&data)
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

    pub fn fake_args(&self, session_id: &str) -> Vec<String> {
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

/// `PATH` for the binary under test: the guard `claude` first.
pub fn guarded_path() -> String {
    format!(
        "{}:{}",
        shared().guard_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

pub fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

/// Whether process `pid` exists and has not ended (one that has ended and
/// only waits for its parent, a zombie, counts as gone).
pub fn process_alive(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // (the state is the first field after the name, which is in
        // parentheses and may hold spaces and parentheses itself)
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .is_some_and(|state| state != "Z" && state != "X"),
        Err(_) => false,
    }
}

/// The processes whose parent is `pid` (read from /proc).
pub fn children_of(pid: u32) -> Vec<u32> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
        .filter(|p| {
            std::fs::read_to_string(format!("/proc/{p}/stat"))
                .ok()
                .and_then(|stat| {
                    let (_, rest) = stat.rsplit_once(')')?;
                    rest.split_whitespace().nth(1)?.parse::<u32>().ok()
                })
                == Some(pid)
        })
        .collect()
}

/// Wait (at most `timeout`) until none of `pids` is alive; whether all
/// are gone.
pub fn wait_gone(pids: &[u32], timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if !pids.iter().any(|p| process_alive(*p)) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Poll `f` (every 50 ms) until it returns true; panic with `what` after
/// `timeout`. Never use a fixed sleep as an assertion.
pub fn wait_until(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Env {
    /// The env's directories as [`agent_swarm::core::Paths`].
    pub fn paths(&self) -> agent_swarm::core::Paths {
        agent_swarm::core::Paths {
            config_dir: self.root.path().join("config"),
            data_dir: self.data_dir(),
            cache_dir: self.root.path().join("cache"),
            runtime_dir: self.runtime.clone(),
        }
    }

    /// An in-process library context on this env's store and PRIVATE socket.
    /// The tmux client is set explicitly: `Context::from_parts` honours
    /// `$AGENT_SWARM_SOCKET`, which must never redirect a test to a real
    /// server.
    pub fn ctx(&self) -> agent_swarm::core::Context {
        let paths = self.paths();
        let config = agent_swarm::core::Config::load(&paths.config_file()).unwrap();
        let timeout = Duration::from_millis(config.tmux.command_timeout_ms);
        let mut ctx = agent_swarm::core::Context::from_parts(paths, config).unwrap();
        ctx.tmux = agent_swarm::core::Tmux::new("tmux", &self.socket, timeout);
        ctx
    }

    /// Pane ids of a tmux session on the test socket.
    pub fn pane_ids(&self, tmux_name: &str) -> Vec<String> {
        let o = self.tmux(&[
            "list-panes",
            "-s",
            "-t",
            &format!("={tmux_name}"),
            "-F",
            "#{pane_id}",
        ]);
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Text of one pane (by id) on the test socket.
    pub fn capture_pane_id(&self, pane: &str) -> String {
        let o = self.tmux(&["capture-pane", "-p", "-J", "-S", "-200", "-t", pane]);
        String::from_utf8_lossy(&o.stdout).into_owned()
    }
}
