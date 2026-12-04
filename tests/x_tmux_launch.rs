//! Sceptical tests for the tmux driver (`core::tmux`), launch building and
//! runtime files (`core::launch`, `core::identity`), where the tmux server
//! runs (`core::systemd`, `[tmux] launch_as`) and `gc`.
//!
//! Safety rules this file follows:
//! * every tmux call goes to a private socket `asx-tl-<pid>-<n>` (helpers
//!   refuse any other name); a Drop guard kills that server and removes its
//!   socket file. The user's default tmux server is never contacted.
//! * every server started here gets `-f /dev/null` or a generated config, so
//!   the real `~/.tmux.conf` is never read.
//! * CLI runs get temp config/data/cache dirs and a temp HOME; `claude` is
//!   always a fake script, and a guard `claude` placed first on PATH fails
//!   loudly if anything tries to run the real one.
//! * fake `tmux`/`systemd-run` binaries are scripts in temp dirs; real
//!   transient units are only created for private sockets, and the tests that
//!   create them wait until they are gone.
//!
//! Tests that demonstrated defects were written `#[ignore = "BUG: ..."]`
//! and un-ignored once the defect was fixed; none is ignored now.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeSet, HashMap};
use std::io::Write as _;
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use agent_swarm::core::config::{AccountConfig, Config, ToolConfig};
use agent_swarm::core::launch::{self, LaunchInputs, LaunchMode};
use agent_swarm::core::tmux::{NewSessionSpec, ServerOptions, Tmux, TmuxError};
use agent_swarm::core::{
    Db, Paths, Session, Status, StatusSource, Tool, hook, identity, systemd, util,
};
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_agent-swarm");
const SOCKET_PREFIX: &str = "asx-tl-";
const END_MARK: &str = "@@ASX-END@@";
static COUNTER: AtomicUsize = AtomicUsize::new(0);

// ----------------------------------------------------------------------------
// generic helpers

fn secs(n: u64) -> Duration {
    Duration::from_secs(n)
}

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_string()).collect()
}

fn tmp() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("asx-tl-")
        .tempdir()
        .unwrap()
}

fn unique_socket() -> String {
    format!(
        "{SOCKET_PREFIX}{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::SeqCst)
    )
}

fn uid() -> u32 {
    std::fs::metadata("/proc/self")
        .map(|m| m.uid())
        .unwrap_or(0)
}

/// Where tmux puts the socket for `-L <socket>`.
fn socket_file(socket: &str) -> PathBuf {
    let base = std::env::var_os("TMUX_TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join(format!("tmux-{}", uid())).join(socket)
}

/// `tmux -L <private socket> -f /dev/null ...`: the only way this file runs
/// tmux directly.
fn raw_tmux(socket: &str, args: &[&str]) -> Output {
    assert!(
        socket.starts_with(SOCKET_PREFIX),
        "refusing to talk to tmux socket '{socket}'"
    );
    Command::new("tmux")
        .args(["-L", socket, "-f", "/dev/null"])
        .args(args)
        .env_remove("TMUX")
        .env_remove("TMUX_PANE")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn kill_private_server(socket: &str) {
    let _ = raw_tmux(socket, &["kill-server"]);
    let _ = std::fs::remove_file(socket_file(socket));
}

fn stdout_of(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout)
        .trim_end_matches('\n')
        .to_string()
}

/// Poll `f` until it yields a value; generous deadlines, never a fixed sleep
/// as an assertion.
fn wait_until<T>(what: &str, timeout: Duration, mut f: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(v) = f() {
            return v;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?} waiting for {what}"
        );
        std::thread::sleep(ms(20));
    }
}

/// Write an executable script. Every script here answers `--probe` with
/// exit 0, which is used to wait out ETXTBSY (another thread forked while
/// the file was open for writing).
fn write_exec(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..500 {
        match Command::new(path)
            .arg("--probe")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
        {
            Ok(s) if s.success() => return,
            Ok(s) => panic!("probe of {} failed: {s}", path.display()),
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(ms(10)),
            Err(e) => panic!("probe of {}: {e}", path.display()),
        }
    }
    panic!("could not execute {}", path.display());
}

fn q(p: &Path) -> String {
    util::sh_quote(&p.to_string_lossy())
}

/// Split `printf '%s\0' "$#"; printf '%s\0' "$@"` output into the args.
fn parse_args0(b: &[u8]) -> Vec<String> {
    let parts: Vec<String> = b
        .split(|c| *c == 0)
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    let argc: usize = parts[0].parse().unwrap();
    parts[1..=argc].to_vec()
}

/// `env -0` output; later entries win.
fn parse_env0(b: &[u8]) -> HashMap<String, String> {
    b.split(|c| *c == 0)
        .filter(|p| !p.is_empty())
        .filter_map(|p| {
            let s = String::from_utf8_lossy(p).into_owned();
            s.split_once('=')
                .map(|(k, v)| (k.to_string(), v.to_string()))
        })
        .collect()
}

/// What a program recorded about how it was started.
#[derive(Debug, Clone)]
struct Dump {
    args: Vec<String>,
    env: HashMap<String, String>,
    cwd: String,
}

fn read_dump(dir: &Path) -> Option<Dump> {
    // `args` is renamed into place last.
    let args = std::fs::read(dir.join("args")).ok()?;
    let env = std::fs::read(dir.join("env")).ok()?;
    let cwd = std::fs::read_to_string(dir.join("cwd")).ok()?;
    Some(Dump {
        args: parse_args0(&args),
        env: parse_env0(&env),
        cwd: cwd.strip_suffix('\n').unwrap_or(&cwd).to_string(),
    })
}

fn wait_dump(dir: &Path) -> Dump {
    wait_until(&format!("dump in {}", dir.display()), secs(20), || {
        read_dump(dir)
    })
}

/// A program that records argv, env and cwd into `$1` (the rest of its
/// arguments are the ones recorded), then sleeps.
const DUMP_SCRIPT: &str = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
out="$1"; shift
mkdir -p "$out"
env -0 > "$out/env.tmp" && mv -f "$out/env.tmp" "$out/env"
pwd -P > "$out/cwd.tmp" && mv -f "$out/cwd.tmp" "$out/cwd"
{ printf '%s\0' "$#"; printf '%s\0' "$@"; } > "$out/args.tmp" && mv -f "$out/args.tmp" "$out/args"
exec sleep 600
"#;

/// The CLI flavour: records into `<dumps>/<AGENT_SWARM_SESSION_ID>/`.
fn cli_dump_script(dumps: &Path) -> String {
    format!(
        r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
out={}/"${{AGENT_SWARM_SESSION_ID:-none}}"
mkdir -p "$out"
env -0 > "$out/env.tmp" && mv -f "$out/env.tmp" "$out/env"
pwd -P > "$out/cwd.tmp" && mv -f "$out/cwd.tmp" "$out/cwd"
{{ printf '%s\0' "$#"; printf '%s\0' "$@"; }} > "$out/args.tmp" && mv -f "$out/args.tmp" "$out/args"
exec sleep 600
"#,
        q(dumps)
    )
}

/// Reads its terminal in raw mode and appends every byte to `$1`
/// (`$2 = bracket` turns bracketed paste on first).
const RECEIVER: &str = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
out="$1"
stty raw -echo
if [ "$2" = bracket ]; then printf '\033[?2004h'; fi
: > "$out"
echo ready > "$out.ready"
exec cat >> "$out"
"#;

const GUARD_CLAUDE: &str = "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho 'the real claude must never run in tests' >&2\nexit 97\n";

fn cgroup_of(pid: u32) -> String {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .unwrap_or_default()
        .lines()
        .find_map(|l| l.strip_prefix("0::"))
        .unwrap_or("")
        .to_string()
}

fn systemd_usable() -> bool {
    systemd::user_manager_available().is_ok()
}

fn assert_uuid_v4(s: &str) {
    let b = s.as_bytes();
    assert_eq!(b.len(), 36, "not a uuid: {s}");
    for (i, c) in s.chars().enumerate() {
        if [8, 13, 18, 23].contains(&i) {
            assert_eq!(c, '-', "not a uuid: {s}");
        } else {
            assert!(c.is_ascii_hexdigit(), "not a uuid: {s}");
        }
    }
    assert_eq!(b[14], b'4', "not a v4 uuid: {s}");
}

/// Run a shell command line the way Claude Code runs hook commands and
/// return the words `sh` sees (`printf '%s\0' <cmd>`).
fn sh_words(cmd: &str) -> Vec<String> {
    let o = Command::new("/bin/sh")
        .arg("-c")
        .arg(format!("printf '%s\\0' {cmd}"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        o.status.success(),
        "sh failed on {cmd:?}: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    let mut parts: Vec<String> = o
        .stdout
        .split(|b| *b == 0)
        .map(|p| String::from_utf8_lossy(p).into_owned())
        .collect();
    assert_eq!(parts.pop().as_deref(), Some(""), "{cmd:?}");
    parts
}

// ----------------------------------------------------------------------------
// a private tmux server driven through the library

struct Server {
    socket: String,
}

impl Server {
    fn new() -> Server {
        Server {
            socket: unique_socket(),
        }
    }

    fn tmux(&self) -> Tmux {
        Tmux::new("tmux", &self.socket, secs(20))
    }

    fn raw(&self, args: &[&str]) -> Output {
        raw_tmux(&self.socket, args)
    }

    fn ok(&self, args: &[&str]) -> String {
        let o = self.raw(args);
        assert!(
            o.status.success(),
            "tmux {args:?}: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        stdout_of(&o)
    }

    fn fmt(&self, target: &str, f: &str) -> String {
        self.ok(&["display-message", "-p", "-t", target, f])
    }

    fn has(&self, name: &str) -> bool {
        self.raw(&["has-session", "-t", &format!("={name}")])
            .status
            .success()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        kill_private_server(&self.socket);
    }
}

/// A `new-session` spec that never reads the user's tmux config.
fn spec<'a>(
    name: &'a str,
    cwd: &'a Path,
    env: &'a [(String, String)],
    argv: &'a [String],
) -> NewSessionSpec<'a> {
    NewSessionSpec {
        name,
        cwd,
        env,
        argv,
        width: 160,
        height: 40,
        server_conf: Some(Path::new("/dev/null")),
        wrap: &[],
        before: &[],
        after: &[],
    }
}

fn sleeper() -> Vec<String> {
    strings(&["sleep", "600"])
}

/// The server-wide options agent-swarm sends with every `new-session`.
fn runtime_commands() -> Vec<Vec<String>> {
    ServerOptions {
        history_limit: 2000,
        detach_key: "C-q".into(),
        load_user_config: false,
        home: None,
    }
    .runtime_commands()
}

struct Receiver {
    /// tmux target of the receiving pane.
    target: String,
    out: PathBuf,
}

fn start_receiver(t: &Tmux, script: &Path, dir: &Path, name: &str, bracket: bool) -> Receiver {
    let out = dir.join(format!("{name}.bytes"));
    let argv = vec![
        script.to_string_lossy().into_owned(),
        out.to_string_lossy().into_owned(),
        (if bracket { "bracket" } else { "raw" }).to_string(),
    ];
    t.new_session(&spec(name, dir, &[], &argv)).unwrap();
    wait_receiver(&out);
    Receiver {
        target: format!("={name}:"),
        out,
    }
}

fn wait_receiver(out: &Path) {
    let ready = PathBuf::from(format!("{}.ready", out.display()));
    wait_until(&format!("receiver {}", out.display()), secs(15), || {
        ready.exists().then_some(())
    });
}

/// Everything the receiver got since the last collect: types an end marker
/// after it (tmux delivers in order) and waits for it.
fn collect(socket: &str, r: &Receiver) -> Vec<u8> {
    let o = raw_tmux(socket, &["send-keys", "-t", &r.target, "-l", END_MARK]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let got = wait_until("the end marker", secs(30), || {
        let b = std::fs::read(&r.out).ok()?;
        b.strip_suffix(END_MARK.as_bytes()).map(<[u8]>::to_vec)
    });
    std::fs::write(&r.out, b"").unwrap();
    got
}

/// What a raw-mode program reads after `send_text(text, enter)`: the text
/// without one trailing newline, LF sent as CR (tmux's paste separator),
/// wrapped in bracketed-paste markers when the program asked for them, then
/// CR for Enter.
fn expected_paste(text: &str, enter: bool, bracket: bool) -> Vec<u8> {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let mut v = Vec::new();
    if !body.is_empty() {
        if bracket {
            v.extend_from_slice(b"\x1b[200~");
        }
        v.extend_from_slice(body.replace('\n', "\r").as_bytes());
        if bracket {
            v.extend_from_slice(b"\x1b[201~");
        }
    }
    if enter {
        v.push(b'\r');
    }
    v
}

fn first_difference(got: &[u8], want: &[u8]) -> String {
    let i = got
        .iter()
        .zip(want)
        .position(|(a, b)| a != b)
        .unwrap_or(got.len().min(want.len()));
    let win = |b: &[u8]| {
        String::from_utf8_lossy(&b[i.saturating_sub(10).min(b.len())..(i + 30).min(b.len())])
            .into_owned()
    };
    format!(
        "got {} bytes, want {}; first difference at byte {i}: got {:?} want {:?}",
        got.len(),
        want.len(),
        win(got),
        win(want)
    )
}

// ----------------------------------------------------------------------------
// the CLI against temp dirs and a private socket

#[derive(Default)]
struct SwarmOpts<'a> {
    /// Name of the data dir under the temp root (default `data`).
    data_name: Option<&'a str>,
    /// Root-level config keys.
    top: &'a str,
    /// Extra lines for `[tmux]`.
    tmux: &'a str,
    /// Body of `[tools.shell]` (default `command = "/bin/sh"`).
    shell: Option<&'a str>,
    /// Extra lines for `[tools.claude]` (its command is the dump script).
    claude: &'a str,
    /// More tables. `@HOME@`, `@FAKE@`, `@RECV@` and `@ROOT@` are replaced.
    tables: &'a str,
}

struct Swarm {
    socket: String,
    base: PathBuf,
    work: PathBuf,
    data: PathBuf,
    home: PathBuf,
    dumps: PathBuf,
    recv: PathBuf,
    guard: PathBuf,
    path: String,
    set_env: Vec<(String, String)>,
    unset_env: Vec<String>,
    // Last: removed after the server is killed.
    _root: tempfile::TempDir,
}

impl Swarm {
    fn new(o: SwarmOpts<'_>) -> Swarm {
        let root = tmp();
        let base = root.path().canonicalize().unwrap();
        for d in ["config", "cache", "home", "work", "dumps", "bin", "guard"] {
            std::fs::create_dir_all(base.join(d)).unwrap();
        }
        let data = base.join(o.data_name.unwrap_or("data"));
        std::fs::create_dir_all(&data).unwrap();
        let dumps = base.join("dumps");
        let fake = base.join("bin/fake-tool");
        write_exec(&fake, &cli_dump_script(&dumps));
        let recv = base.join("bin/receiver");
        write_exec(&recv, RECEIVER);
        let guard = base.join("guard");
        write_exec(&guard.join("claude"), GUARD_CLAUDE);
        let socket = unique_socket();
        let home = base.join("home");
        let mut cfg = String::from("default_tool = \"shell\"\n");
        cfg.push_str(o.top);
        cfg.push('\n');
        let timeout = if o.tmux.contains("command_timeout_ms") {
            ""
        } else {
            "command_timeout_ms = 10000\n"
        };
        cfg.push_str(&format!(
            "[tmux]\nsocket_name = \"{socket}\"\nload_user_config = false\n\
             send_enter_delay_ms = 20\n{timeout}{}\n",
            o.tmux
        ));
        cfg.push_str(&format!(
            "[tools.shell]\n{}\n",
            o.shell.unwrap_or("command = \"/bin/sh\"")
        ));
        cfg.push_str(&format!(
            "[tools.claude]\ncommand = \"@FAKE@\"\n{}\n",
            o.claude
        ));
        cfg.push_str(o.tables);
        let cfg = cfg
            .replace("@HOME@", &home.to_string_lossy())
            .replace("@FAKE@", &fake.to_string_lossy())
            .replace("@RECV@", &recv.to_string_lossy())
            .replace("@ROOT@", &base.to_string_lossy());
        std::fs::write(base.join("config/config.toml"), cfg).unwrap();
        Swarm {
            path: format!(
                "{}:{}",
                guard.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
            socket,
            work: base.join("work"),
            data,
            home,
            dumps,
            recv,
            guard,
            set_env: Vec::new(),
            unset_env: Vec::new(),
            base,
            _root: root,
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(BIN);
        c.env("AGENT_SWARM_CONFIG_DIR", self.base.join("config"))
            .env("AGENT_SWARM_DATA_DIR", &self.data)
            .env("AGENT_SWARM_CACHE_DIR", self.base.join("cache"))
            .env("AGENT_SWARM_RUNTIME_DIR", self.base.join("run"))
            .env("AGENT_SWARM_SOCKET", &self.socket)
            .env("HOME", &self.home)
            .env("PATH", &self.path)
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
        for k in &self.unset_env {
            c.env_remove(k);
        }
        for (k, v) in &self.set_env {
            c.env(k, v);
        }
        c
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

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

    /// Run and require failure; returns stderr.
    fn run_fail(&self, args: &[&str]) -> String {
        let o = self.output(args);
        assert!(
            !o.status.success(),
            "agent-swarm {args:?} unexpectedly succeeded:\n{}",
            String::from_utf8_lossy(&o.stdout)
        );
        String::from_utf8_lossy(&o.stderr).into_owned()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut a = vec!["--json"];
        a.extend_from_slice(args);
        let out = self.run(&a);
        serde_json::from_str(&out).unwrap_or_else(|e| panic!("bad json from {args:?}: {e}\n{out}"))
    }

    /// `add <work> -t <title> <extra...>`; returns the id.
    fn add(&self, title: &str, extra: &[&str]) -> String {
        let work = self.work.to_string_lossy().into_owned();
        let mut a = vec!["add", work.as_str(), "-t", title];
        a.extend_from_slice(extra);
        self.json(&a)["id"].as_str().unwrap().to_string()
    }

    fn show(&self, target: &str) -> Value {
        self.json(&["session", "show", target])
    }

    fn tmux_name(&self, target: &str) -> String {
        self.show(target)["tmux_session"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn tmux(&self) -> Tmux {
        Tmux::new("tmux", &self.socket, secs(20))
    }

    fn raw(&self, args: &[&str]) -> Output {
        raw_tmux(&self.socket, args)
    }

    fn server_pid(&self) -> Option<u32> {
        stdout_of(&self.raw(&["display-message", "-p", "#{pid}"]))
            .trim()
            .parse()
            .ok()
    }

    fn dump_dir(&self, id: &str) -> PathBuf {
        self.dumps.join(id)
    }

    fn wait_dump(&self, id: &str) -> Dump {
        wait_dump(&self.dump_dir(id))
    }

    /// Poll `list --json` (a status pass each) until `title` has `status`.
    fn wait_status(&self, title: &str, status: &str) -> Value {
        wait_until(&format!("{title} to be {status}"), secs(20), || {
            self.json(&["list"])
                .as_array()
                .unwrap()
                .iter()
                .find(|s| s["title"] == title && s["status"] == status)
                .cloned()
        })
    }

    /// The `checks` entry `name` of `doctor --json` (any exit status).
    fn doctor_check(&self, name: &str) -> Value {
        let o = self.output(&["--json", "doctor"]);
        let v: Value = serde_json::from_slice(&o.stdout).unwrap();
        v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no doctor check {name}: {v:#}"))
    }
}

impl Drop for Swarm {
    fn drop(&mut self) {
        kill_private_server(&self.socket);
    }
}

/// Run one hook command from a generated settings file the way Claude Code
/// does (`sh -c`, payload on stdin), with an otherwise empty environment:
/// the command line alone must reach the right database. Only the test
/// run's `LLVM_PROFILE_FILE` is kept: a coverage build would otherwise
/// write `default_*.profraw` into the package directory.
fn run_hook(sw: &Swarm, settings: &Value, event: &str, payload: &Value) {
    let cmd = settings["hooks"][event][0]["hooks"][0]["command"]
        .as_str()
        .unwrap_or_else(|| panic!("no {event} hook in {settings:#}"));
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(cmd)
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &sw.home)
        .envs(std::env::var_os("LLVM_PROFILE_FILE").map(|v| ("LLVM_PROFILE_FILE", v)))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.to_string().as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "hook {event}: {o:?}");
    assert!(o.stdout.is_empty(), "hooks must print nothing: {o:?}");
}

/// Check one generated settings document against Claude Code's hook schema
/// and parse every command back with `sh`.
fn check_settings(v: &Value, exe: &str, sid: &str, data_dir: &str, generation: i64) {
    let top = v.as_object().unwrap();
    assert_eq!(
        top.keys().map(String::as_str).collect::<Vec<_>>(),
        vec!["hooks"],
        "only a hooks section: {v:#}"
    );
    let hooks = top["hooks"].as_object().unwrap();
    let got: BTreeSet<&str> = hooks.keys().map(String::as_str).collect();
    let want: BTreeSet<&str> = launch::CLAUDE_HOOK_EVENTS.iter().copied().collect();
    assert_eq!(got, want);
    for ev in launch::CLAUDE_HOOK_EVENTS {
        let groups = hooks[*ev].as_array().unwrap();
        assert_eq!(groups.len(), 1, "{ev}");
        let g = groups[0].as_object().unwrap();
        let keys: BTreeSet<&str> = g.keys().map(String::as_str).collect();
        if ["PreToolUse", "PostToolUse", "PermissionRequest"].contains(ev) {
            assert_eq!(keys, BTreeSet::from(["hooks", "matcher"]), "{ev}");
            assert_eq!(g["matcher"], "*", "{ev}");
        } else {
            assert_eq!(keys, BTreeSet::from(["hooks"]), "{ev}: no matcher");
        }
        let handlers = g["hooks"].as_array().unwrap();
        assert_eq!(handlers.len(), 1, "{ev}");
        let h = handlers[0].as_object().unwrap();
        let keys: BTreeSet<&str> = h.keys().map(String::as_str).collect();
        assert_eq!(keys, BTreeSet::from(["command", "timeout", "type"]), "{ev}");
        assert_eq!(h["type"], "command");
        assert!(h["timeout"].is_u64(), "integer seconds: {}", h["timeout"]);
        assert_eq!(h["timeout"].as_u64(), Some(launch::HOOK_TIMEOUT_SECS));
        let words = sh_words(h["command"].as_str().unwrap());
        assert_eq!(
            words,
            vec![
                exe.to_string(),
                "hook".into(),
                (*ev).to_string(),
                "--session".into(),
                sid.to_string(),
                "--gen".into(),
                generation.to_string(),
                "--data-dir".into(),
                data_dir.to_string(),
            ],
            "{ev}"
        );
    }
}

fn file_names(dir: &Path) -> BTreeSet<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect()
}

/// Transient units of `socket`'s server (the base name and the unique
/// retry names `<base>-<ms>.scope`), loaded or not.
fn our_units(socket: &str) -> Vec<String> {
    let base = format!("agent-swarm-tmux-{socket}");
    let Ok(o) = Command::new("systemctl")
        .args([
            "--user",
            "list-units",
            "--all",
            "--plain",
            "--no-legend",
            &format!("{base}*"),
        ])
        .stdin(Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&o.stdout)
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|u| {
            u.strip_prefix(&base)
                .and_then(|r| r.strip_suffix(".scope"))
                .is_some_and(|r| {
                    r.is_empty()
                        || r.strip_prefix('-')
                            .is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()))
                })
        })
        .map(str::to_string)
        .collect()
}

fn wait_no_units(socket: &str) {
    wait_until(
        &format!("the transient units of {socket} to be collected"),
        secs(20),
        || our_units(socket).is_empty().then_some(()),
    );
}

/// A PATH directory with just what a session needs: no `systemd-run`.
fn min_path_dir(base: &Path) -> PathBuf {
    let d = base.join("minbin");
    std::fs::create_dir_all(&d).unwrap();
    for tool in ["tmux", "env", "sh", "mv", "mkdir", "sleep", "cat", "stty"] {
        let real = util::which(tool).unwrap_or_else(|| panic!("{tool} not on PATH"));
        std::os::unix::fs::symlink(&real, d.join(tool)).unwrap();
    }
    d
}

/// An `XDG_RUNTIME_DIR` that passes agent-swarm's "is there a user manager"
/// check (a `bus` file exists) but has no working bus behind it.
fn fake_runtime_dir(base: &Path) -> PathBuf {
    let d = base.join("xdg-runtime");
    std::fs::create_dir_all(&d).unwrap();
    std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(d.join("bus"), b"").unwrap();
    d
}

// ============================================================================
// A. the tmux wrapper's process handling (fake binaries)

fn hung_fake(dir: &Path, body_before_hang: &str) -> (PathBuf, PathBuf) {
    let pids = dir.join("pids");
    let fake = dir.join("tmux");
    write_exec(
        &fake,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho $$ >> {}\n{body_before_hang}\nexec sleep 30\n",
            q(&pids)
        ),
    );
    (fake, pids)
}

fn pid_lines(p: &Path) -> Vec<u32> {
    std::fs::read_to_string(p)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// The child of a tmux call must be gone: not running under us, not a zombie.
fn assert_reaped(pid: u32) {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return;
    };
    let rest = &stat[stat.rfind(')').map_or(0, |i| i + 2)..];
    let mut f = rest.split_whitespace();
    let state = f.next().unwrap_or("?").to_string();
    let ppid: u32 = f.next().and_then(|p| p.parse().ok()).unwrap_or(0);
    assert_ne!(
        ppid,
        std::process::id(),
        "the tmux child {pid} is still ours (state {state}): not killed or not reaped"
    );
}

fn kill9(pid: u32) {
    let _ = Command::new("kill")
        .args(["-9", &pid.to_string()])
        .stderr(Stdio::null())
        .status();
}

type Op<'a> = Box<dyn Fn(&Tmux) -> Result<(), TmuxError> + 'a>;

#[test]
fn a_hung_tmux_times_out_on_every_call_and_its_child_is_killed_and_reaped() {
    let dir = tmp();
    let (fake, pids) = hung_fake(dir.path(), "");
    let timeout = ms(600);
    let t = Tmux::new(&fake.to_string_lossy(), &unique_socket(), timeout);
    let big = "y".repeat(4 << 20); // more than a pipe holds; nobody reads it
    let root = Path::new("/");
    let argv = sleeper();
    let ops: Vec<(&str, Op<'_>)> = vec![
        ("list-panes", Box::new(|t: &Tmux| t.list_panes().map(drop))),
        (
            "list-sessions",
            Box::new(|t: &Tmux| t.server_running().map(drop)),
        ),
        (
            "list-sessions",
            Box::new(|t: &Tmux| t.list_session_names().map(drop)),
        ),
        (
            "has-session",
            Box::new(|t: &Tmux| t.has_session("as-x").map(drop)),
        ),
        (
            "kill-session",
            Box::new(|t: &Tmux| t.kill_session("as-x").map(drop)),
        ),
        (
            "capture-pane",
            Box::new(|t: &Tmux| t.capture_pane("as-x", 10, false).map(drop)),
        ),
        (
            "capture-pane",
            Box::new(|t: &Tmux| t.capture_panes(&["%1", "%2"], 10).map(drop)),
        ),
        (
            "kill-pane",
            Box::new(|t: &Tmux| t.kill_panes(&["%1", "%2"])),
        ),
        (
            "paste",
            Box::new(|t: &Tmux| t.send_text("as-x", "hello", true, Duration::ZERO)),
        ),
        (
            "paste",
            Box::new(|t: &Tmux| t.send_text("as-x", &big, false, Duration::ZERO)),
        ),
        (
            "send-keys",
            Box::new(|t: &Tmux| t.send_keys("as-x", &["Enter"])),
        ),
        (
            "display-message",
            Box::new(|t: &Tmux| t.server_info().map(drop)),
        ),
        (
            "list-buffers",
            Box::new(|t: &Tmux| t.list_buffers().map(drop)),
        ),
        (
            "delete-buffer",
            Box::new(|t: &Tmux| t.delete_buffer("as-send-1")),
        ),
        (
            "show-options",
            Box::new(|t: &Tmux| t.show_global_option("history-limit").map(drop)),
        ),
        (
            "source-file",
            Box::new(|t: &Tmux| t.source_file(Path::new("/dev/null"))),
        ),
        ("kill-server", Box::new(|t: &Tmux| t.kill_server())),
        (
            "new-session",
            Box::new(|t: &Tmux| t.new_session(&spec("as-x", root, &[], &argv)).map(drop)),
        ),
    ];
    for (op, call) in &ops {
        let before = pid_lines(&pids).len();
        let start = Instant::now();
        let r = call(&t);
        let took = start.elapsed();
        match &r {
            Err(TmuxError::Timeout { op: o, ms }) => {
                assert_eq!(o, op, "typed with the right op");
                assert_eq!(*ms, 600);
            }
            other => panic!("{op}: expected a timeout, got {other:?}"),
        }
        assert!(
            took >= timeout,
            "{op} gave up before its deadline: {took:?}"
        );
        assert!(
            took < timeout + secs(8),
            "{op} overran its timeout: {took:?}"
        );
        let now = pid_lines(&pids);
        if now.len() > before {
            assert_reaped(*now.last().unwrap());
        }
    }
}

#[test]
fn a_tmux_that_closes_its_pipes_and_hangs_still_times_out_and_is_reaped() {
    let dir = tmp();
    let (fake, pids) = hung_fake(dir.path(), "exec >/dev/null 2>&1 </dev/null");
    let t = Tmux::new(&fake.to_string_lossy(), &unique_socket(), ms(600));
    let start = Instant::now();
    let r = t.list_panes();
    assert!(
        matches!(
            r,
            Err(TmuxError::Timeout {
                op: "list-panes",
                ..
            })
        ),
        "{r:?}"
    );
    assert!(start.elapsed() < secs(9), "{:?}", start.elapsed());
    let p = wait_until("the fake's pid", secs(5), || {
        pid_lines(&pids).last().copied()
    });
    assert_reaped(p);
}

#[test]
fn a_grandchild_holding_the_output_pipes_cannot_stretch_the_timeout() {
    let dir = tmp();
    let gc = dir.path().join("grandchild");
    let fake = dir.path().join("tmux");
    write_exec(
        &fake,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\nsleep 30 &\necho $! > {}\nexit 0\n",
            q(&gc)
        ),
    );
    let t = Tmux::new(&fake.to_string_lossy(), &unique_socket(), ms(800));
    let start = Instant::now();
    let r = t.list_panes();
    let took = start.elapsed();
    if let Some(p) = std::fs::read_to_string(&gc)
        .ok()
        .and_then(|s| s.trim().parse().ok())
    {
        kill9(p);
    }
    // tmux itself exited 0 but its output never reached EOF: either answer
    // is acceptable, waiting for the grandchild is not.
    assert!(matches!(r, Ok(_) | Err(TmuxError::Timeout { .. })), "{r:?}");
    assert!(
        took < secs(9),
        "the call waited for the grandchild: {took:?}"
    );
}

#[test]
fn megabytes_on_stdout_and_stderr_at_once_do_not_deadlock() {
    let dir = tmp();
    let fake = dir.path().join("tmux");
    // Both pipes fill at the same time; the background writer also holds
    // stdout open, so reading one pipe to EOF before the other deadlocks.
    write_exec(
        &fake,
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
         ( head -c 4194304 /dev/zero | tr '\\0' e ) >&2 &\n\
         head -c 4194304 /dev/zero | tr '\\0' o\nwait\nexit 0\n",
    );
    let t = Tmux::new(&fake.to_string_lossy(), &unique_socket(), secs(60));
    let out = t.run("list-panes", &["list-panes"], None).unwrap();
    assert_eq!(out.code, Some(0));
    assert_eq!(out.stdout.len(), 4 << 20);
    assert!(out.stdout.bytes().all(|b| b == b'o'));
    assert_eq!(out.stderr.len(), 4 << 20);
    assert!(out.stderr.bytes().all(|b| b == b'e'));
}

#[test]
fn a_missing_tmux_binary_or_wrapper_is_a_typed_not_found_everywhere() {
    for bin in [
        "/nonexistent/asx-dir/tmux",
        "asx-no-such-tmux-binary-on-path",
    ] {
        let t = Tmux::new(bin, &unique_socket(), secs(5));
        let root = Path::new("/");
        let argv = sleeper();
        let results: Vec<(&str, Result<(), TmuxError>)> = vec![
            ("list_panes", t.list_panes().map(drop)),
            ("server_running", t.server_running().map(drop)),
            ("list_session_names", t.list_session_names().map(drop)),
            ("has_session", t.has_session("as-x").map(drop)),
            ("kill_session", t.kill_session("as-x").map(drop)),
            ("capture_pane", t.capture_pane("as-x", 5, true).map(drop)),
            ("capture_panes", t.capture_panes(&["%1"], 5).map(drop)),
            ("kill_panes", t.kill_panes(&["%1"])),
            ("send_text", t.send_text("as-x", "x", true, Duration::ZERO)),
            (
                "send_text-empty",
                t.send_text("as-x", "", true, Duration::ZERO),
            ),
            ("send_keys", t.send_keys("as-x", &["Enter"])),
            ("server_info", t.server_info().map(drop)),
            ("list_buffers", t.list_buffers().map(drop)),
            ("kill_server", t.kill_server()),
            ("version", t.version().map(drop)),
            (
                "new_session",
                t.new_session(&spec("as-x", root, &[], &argv)).map(drop),
            ),
        ];
        for (what, r) in results {
            assert!(
                matches!(&r, Err(TmuxError::NotFound(b)) if b == bin),
                "{bin} {what}: {r:?}"
            );
            let msg = r.unwrap_err().to_string();
            assert!(msg.contains("not found"), "{msg}");
        }
    }
    // a missing wrapper (systemd-run) is reported by its own name
    let t = Tmux::new("tmux", &unique_socket(), secs(5));
    let wrap = strings(&["/nonexistent/asx-dir/systemd-run", "--user", "--"]);
    let r = t.run_wrapped("new-session", &wrap, &["list-sessions"], None);
    assert!(
        matches!(&r, Err(TmuxError::NotFound(b)) if b == "/nonexistent/asx-dir/systemd-run"),
        "{r:?}"
    );
}

#[test]
fn an_unexecutable_tmux_binary_is_a_spawn_error() {
    let dir = tmp();
    let plain = dir.path().join("tmux-not-executable");
    std::fs::write(&plain, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&plain, std::fs::Permissions::from_mode(0o644)).unwrap();
    for bin in [plain.as_path(), dir.path()] {
        let t = Tmux::new(&bin.to_string_lossy(), &unique_socket(), secs(5));
        let r = t.list_panes();
        assert!(
            matches!(&r, Err(TmuxError::Spawn(e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
            "{}: {r:?}",
            bin.display()
        );
    }
}

#[test]
fn version_respects_the_command_timeout() {
    let dir = tmp();
    let (fake, pids) = hung_fake(dir.path(), "");
    let t = Tmux::new(&fake.to_string_lossy(), &unique_socket(), ms(500));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(t.version().map(drop));
    });
    let r = rx.recv_timeout(secs(5));
    for p in pid_lines(&pids) {
        kill9(p);
    }
    assert!(
        matches!(r, Ok(Err(TmuxError::Timeout { .. }))),
        "tmux -V of a hung binary: {r:?}"
    );
}

#[test]
fn without_a_server_queries_are_soft_actions_are_typed_and_nothing_starts_one() {
    let srv = Server::new();
    let t = srv.tmux();
    let snap = t.list_panes().unwrap();
    assert!(!snap.server_running);
    assert!(snap.sessions.is_empty());
    assert_eq!((snap.server_pid, snap.server_start), (None, None));
    assert!(!t.server_running().unwrap());
    assert!(t.list_session_names().unwrap().is_empty());
    assert!(t.list_buffers().unwrap().is_empty());
    assert!(!t.has_session("as-x").unwrap());
    assert!(!t.kill_session("as-x").unwrap());
    assert_eq!(t.server_info().unwrap(), None);
    t.kill_server().unwrap();
    assert!(t.capture_panes(&["%0", "%1"], 5).unwrap().is_empty());
    t.kill_panes(&["%0", "%1"]).unwrap();
    let no_server = |r: Result<(), TmuxError>, what: &str| {
        assert!(
            matches!(&r, Err(TmuxError::NoServer(s)) if *s == srv.socket),
            "{what}: {r:?}"
        );
    };
    no_server(t.capture_pane("as-x", 5, false).map(drop), "capture_pane");
    no_server(t.send_text("as-x", "hi", true, ms(0)), "send_text");
    no_server(t.send_text("as-x", "", true, ms(0)), "send_text enter only");
    no_server(t.send_keys("as-x", &["Enter"]), "send_keys");
    no_server(
        t.show_global_option("history-limit").map(drop),
        "show_global_option",
    );
    no_server(t.delete_buffer("as-send-1"), "delete_buffer");
    // none of the above may have started a server
    assert!(!socket_file(&srv.socket).exists());
    assert!(!t.server_running().unwrap());
}

#[test]
fn a_stale_socket_file_reads_as_no_server_and_new_session_replaces_it() {
    let srv = Server::new();
    let path = socket_file(&srv.socket);
    let parent = path.parent().unwrap();
    if !parent.exists() {
        std::fs::create_dir_all(parent).unwrap();
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    // a socket nobody listens on (a server killed with SIGKILL)
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    assert!(path.exists());
    let t = srv.tmux();
    assert!(!t.list_panes().unwrap().server_running);
    assert!(!t.server_running().unwrap());
    assert!(!t.has_session("as-x").unwrap());
    assert!(t.list_session_names().unwrap().is_empty());
    t.new_session(&spec("as-fresh", Path::new("/"), &[], &sleeper()))
        .unwrap();
    assert!(t.has_session("as-fresh").unwrap());
    assert!(
        std::fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_socket()
    );
}

/// SIGSTOPs a (private) tmux server; SIGCONT on drop, so the server can
/// still be killed when the test ends or fails.
struct Frozen(u32);

impl Frozen {
    fn new(pid: u32) -> Frozen {
        assert!(
            Command::new("kill")
                .args(["-STOP", &pid.to_string()])
                .status()
                .unwrap()
                .success()
        );
        Frozen(pid)
    }
}

impl Drop for Frozen {
    fn drop(&mut self) {
        let _ = Command::new("kill")
            .args(["-CONT", &self.0.to_string()])
            .status();
    }
}

/// Live child processes of this test process whose command line mentions
/// `needle`.
fn live_children_mentioning(needle: &str) -> Vec<u32> {
    let mut out = Vec::new();
    let Ok(tasks) = std::fs::read_dir("/proc/self/task") else {
        return out;
    };
    for t in tasks.flatten() {
        let kids = std::fs::read_to_string(t.path().join("children")).unwrap_or_default();
        for pid in kids
            .split_whitespace()
            .filter_map(|p| p.parse::<u32>().ok())
        {
            let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            if String::from_utf8_lossy(&cmd).contains(needle) {
                out.push(pid);
            }
        }
    }
    out
}

#[test]
fn a_wedged_tmux_server_never_hangs_the_cli_and_changes_no_status() {
    let sw = Swarm::new(SwarmOpts {
        tmux: "command_timeout_ms = 800",
        ..SwarmOpts::default()
    });
    sw.add("w", &[]);
    sw.run(&["session", "start", "w"]);
    sw.wait_status("w", "idle");
    let frozen = Frozen::new(sw.server_pid().unwrap());

    // a status pass that cannot ask tmux keeps the stored statuses
    let start = Instant::now();
    let o = sw.output(&["--json", "list"]);
    assert!(start.elapsed() < secs(10), "{:?}", start.elapsed());
    assert!(o.status.success(), "{o:?}");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("tmux unavailable") && err.contains("timed out"),
        "{err}"
    );
    let list: Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(list[0]["status"], "idle", "{list:#}");
    // actions fail with the typed timeout instead of hanging
    let start = Instant::now();
    let err = sw.run_fail(&["session", "send", "w", "echo never"]);
    assert!(start.elapsed() < secs(10), "{:?}", start.elapsed());
    assert!(err.contains("timed out"), "{err}");
    // the library's own calls give up too, and leave no tmux client behind
    let t = Tmux::new("tmux", &sw.socket, ms(700));
    let name = format!("as-{}", "0".repeat(12));
    for r in [
        t.list_panes().map(drop),
        t.has_session(&name).map(drop),
        t.send_text(&name, "x", true, Duration::ZERO),
    ] {
        assert!(
            matches!(r, Err(TmuxError::Timeout { ms: 700, .. })),
            "{r:?}"
        );
    }
    assert!(
        live_children_mentioning(&sw.socket).is_empty(),
        "tmux clients left running: {:?}",
        live_children_mentioning(&sw.socket)
    );
    drop(frozen);
    // nothing was lost meanwhile
    let o = sw.output(&["--json", "list"]);
    assert!(
        !String::from_utf8_lossy(&o.stderr).contains("tmux unavailable"),
        "{o:?}"
    );
    sw.wait_status("w", "idle");
}

// ============================================================================
// B. the tmux wrapper against a real private server

#[test]
fn new_session_reports_the_pane_and_server_it_created() {
    let srv = Server::new();
    let t = srv.tmux();
    let info = t
        .new_session(&spec("as-facts", Path::new("/"), &[], &sleeper()))
        .unwrap();
    let target = "=as-facts:";
    assert_eq!(info.pane_pid, srv.fmt(target, "#{pane_pid}").parse().ok());
    assert_eq!(info.pane_id, srv.fmt(target, "#{pane_id}"));
    assert_eq!(info.server_pid, srv.fmt(target, "#{pid}").parse().ok());
    assert_eq!(
        info.server_start,
        srv.fmt(target, "#{start_time}").parse().ok()
    );
    assert_eq!(
        t.server_info().unwrap(),
        info.server_pid.zip(info.server_start)
    );
    // socket_path is where tmux really put the socket
    assert_eq!(
        t.socket_path(),
        PathBuf::from(srv.fmt(target, "#{socket_path}"))
    );
    assert!(
        std::fs::symlink_metadata(t.socket_path())
            .unwrap()
            .file_type()
            .is_socket()
    );
    // the same name again is a typed error naming the session
    let dup = t.new_session(&spec("as-facts", Path::new("/"), &[], &sleeper()));
    assert!(
        matches!(&dup, Err(TmuxError::DuplicateSession(n)) if n == "as-facts"),
        "{dup:?}"
    );
    assert_eq!(t.list_session_names().unwrap(), vec!["as-facts"]);
}

#[test]
fn targets_are_exact_never_a_prefix_a_pattern_or_a_window_name() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let recv = dir.path().join("receiver");
    write_exec(&recv, RECEIVER);
    let long = start_receiver(&t, &recv, dir.path(), "as-abc123def", false);
    // a session whose *window* is named like the target
    t.new_session(&spec("other", dir.path(), &[], &sleeper()))
        .unwrap();
    let win_out = dir.path().join("window.bytes");
    let pane = srv.ok(&[
        "new-window",
        "-P",
        "-F",
        "#{pane_id}",
        "-t",
        "=other:",
        "-n",
        "as-abc123",
        "--",
        &recv.to_string_lossy(),
        &win_out.to_string_lossy(),
        "raw",
    ]);
    wait_receiver(&win_out);
    let window = Receiver {
        target: pane,
        out: win_out,
    };

    for name in ["as-abc123", "as-abc123de", "as-abc*", "as-abc?23def", "*"] {
        assert!(!t.has_session(name).unwrap(), "{name}");
        let r = t.send_text(name, "LEAKED", true, Duration::ZERO);
        assert!(
            matches!(&r, Err(TmuxError::SessionNotFound(n)) if n == name),
            "{name}: {r:?}"
        );
        let r = t.send_keys(name, &["L", "E", "A", "K"]);
        assert!(matches!(r, Err(TmuxError::SessionNotFound(_))), "{name}");
        let r = t.capture_pane(name, 10, false);
        assert!(
            matches!(r, Err(TmuxError::SessionNotFound(_))),
            "{name}: {r:?}"
        );
        assert!(!t.kill_session(name).unwrap(), "{name}");
    }
    assert_eq!(collect(&srv.socket, &long), b"");
    assert_eq!(collect(&srv.socket, &window), b"");
    assert!(srv.has("as-abc123def") && srv.has("other"));

    // once the exact name exists, only it is hit
    let short = start_receiver(&t, &recv, dir.path(), "as-abc123", false);
    t.send_text("as-abc123", "hit", false, Duration::ZERO)
        .unwrap();
    assert_eq!(collect(&srv.socket, &short), b"hit");
    assert_eq!(collect(&srv.socket, &long), b"");
    assert_eq!(collect(&srv.socket, &window), b"");
    assert!(t.kill_session("as-abc123").unwrap());
    assert!(srv.has("as-abc123def") && srv.has("other"));
    assert!(!srv.has("as-abc123"));
}

#[test]
fn send_text_delivers_exactly_the_bytes_of_hostile_payloads() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let recv = dir.path().join("receiver");
    write_exec(&recv, RECEIVER);
    let long_line: String = (0..100_000u32)
        .map(|i| char::from(b'a' + u8::try_from(i % 26).unwrap()))
        .collect();
    let many_lines: String = (1..=2000)
        .map(|i| format!("line {i:04} with 'quotes', \"dq\" and $VARS\n"))
        .collect();
    let cases: Vec<(&str, String, bool, bool)> = vec![
        (
            "multi-line",
            "first line\nsecond line\n\nfourth, after a blank".into(),
            true,
            false,
        ),
        (
            "quotes",
            r#"echo 'single' "double" `backtick` $(subshell) ${VAR} $HOME \back\slash"#.into(),
            true,
            false,
        ),
        (
            "tmux formats",
            "#{session_name} #(echo injected) ## #S #[fg=red] #{?1,a,b} #{pane_id}".into(),
            false,
            false,
        ),
        (
            "unicode",
            "ünïcödé ñ 中文 日本語 😀 👍🏽 🇨🇭 \u{200b}zero-width é".into(),
            true,
            false,
        ),
        ("tabs", "col1\tcol2\t\tcol4\t".into(), true, false),
        ("dash n", "-n".into(), true, false),
        ("double dash", "--".into(), true, false),
        (
            "dash options",
            "-e -- --help -t =x: -b buf".into(),
            false,
            false,
        ),
        ("semicolons", "a;b; ; trailing;".into(), true, false),
        ("escaped semicolon", "x\\;".into(), true, false),
        ("lone semicolon", ";".into(), false, false),
        (
            "braces and shell metas",
            "{ } {} ' \" % ~ ! & | < > * ? [x] \\".into(),
            true,
            false,
        ),
        (
            "one trailing newline is dropped",
            "submitted by Enter only\n".into(),
            true,
            false,
        ),
        ("100k single line", long_line, true, false),
        ("2000 lines", many_lines, true, false),
        (
            "bracketed multi-line",
            "bracketed\npaste\n\ttab".into(),
            true,
            true,
        ),
        ("bracketed, no enter", "no enter here".into(), false, true),
    ];
    for (i, (label, text, enter, bracket)) in cases.iter().enumerate() {
        let name = format!("as-fid{i}");
        let r = start_receiver(&t, &recv, dir.path(), &name, *bracket);
        t.send_text(&name, text, *enter, ms(20))
            .unwrap_or_else(|e| panic!("{label}: {e}"));
        let got = collect(&srv.socket, &r);
        let want = expected_paste(text, *enter, *bracket);
        assert!(got == want, "{label}: {}", first_difference(&got, &want));
    }
    // every paste buffer was deleted after use
    let left: Vec<String> = t
        .list_buffers()
        .unwrap()
        .into_iter()
        .filter(|b| b.starts_with("as-send-"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_pasted_message_cannot_inject_escape_or_control_sequences() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let recv = dir.path().join("receiver");
    write_exec(&recv, RECEIVER);
    let r = start_receiver(&t, &recv, dir.path(), "as-inject", true);
    // A forged end-of-paste marker followed by "typed" input, a title
    // change, Ctrl-C and Ctrl-D.
    let evil = "before\u{1b}[201~\rafter\u{1b}]0;evil\u{7}\u{3}\u{4} end";
    t.send_text("as-inject", evil, false, Duration::ZERO)
        .unwrap();
    let got = collect(&srv.socket, &r);
    assert!(got.starts_with(b"\x1b[200~"), "{got:?}");
    assert!(got.ends_with(b"\x1b[201~"), "{got:?}");
    assert_eq!(
        got.iter().filter(|b| **b == 0x1b).count(),
        2,
        "only the real paste markers may be escapes: {:?}",
        String::from_utf8_lossy(&got)
    );
    assert!(!got.contains(&0x03) && !got.contains(&0x04), "{got:?}");
}

#[test]
fn send_text_edge_cases_empty_newline_only_and_enter_only() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let recv = dir.path().join("receiver");
    write_exec(&recv, RECEIVER);
    let r = start_receiver(&t, &recv, dir.path(), "as-edge", false);
    let n = "as-edge";
    for (text, enter, want) in [
        ("", false, &b""[..]),
        ("", true, &b"\r"[..]),
        ("\n", false, &b""[..]),
        ("\n", true, &b"\r"[..]),
        ("a\n\n", true, &b"a\r\r"[..]),
        ("x\r\ny", false, &b"x\r\ry"[..]),
    ] {
        t.send_text(n, text, enter, ms(5)).unwrap();
        assert_eq!(collect(&srv.socket, &r), want, "{text:?} enter={enter}");
    }
    assert!(
        !t.list_buffers()
            .unwrap()
            .iter()
            .any(|b| b.starts_with("as-send-")),
        "no buffer left behind"
    );
}

#[test]
fn send_text_reaches_the_program_while_the_pane_is_in_copy_mode() {
    // A user scrolling back (copy mode) in a session that a parent wake or
    // `session send` targets: the paste itself bypasses the mode.
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let recv = dir.path().join("receiver");
    write_exec(&recv, RECEIVER);
    let r = start_receiver(&t, &recv, dir.path(), "as-copy", false);
    srv.ok(&["copy-mode", "-t", "=as-copy:"]);
    assert_eq!(srv.fmt("=as-copy:", "#{pane_in_mode}"), "1");
    t.send_text("as-copy", "while scrolling", false, Duration::ZERO)
        .unwrap();
    srv.ok(&["send-keys", "-t", "=as-copy:", "-X", "cancel"]);
    assert_eq!(collect(&srv.socket, &r), b"while scrolling");
}

#[test]
fn send_text_submits_the_message_while_the_pane_is_in_copy_mode() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let recv = dir.path().join("receiver");
    write_exec(&recv, RECEIVER);
    let r = start_receiver(&t, &recv, dir.path(), "as-copy", false);
    srv.ok(&["copy-mode", "-t", "=as-copy:"]);
    t.send_text("as-copy", "submit me", true, ms(5)).unwrap();
    let in_mode = srv.fmt("=as-copy:", "#{pane_in_mode}");
    if in_mode == "1" {
        srv.ok(&["send-keys", "-t", "=as-copy:", "-X", "cancel"]);
    }
    assert_eq!(collect(&srv.socket, &r), b"submit me\r");
}

#[test]
fn concurrent_send_text_from_one_process_never_shares_a_buffer() {
    let srv = Server::new();
    let t = srv.tmux();
    // Sessions that are gone: every send loads its buffer, the paste fails
    // and the buffer stays behind, so the names can be counted.
    t.new_session(&spec("as-anchor", Path::new("/"), &[], &sleeper()))
        .unwrap();
    let n = 12;
    let barrier = Arc::new(Barrier::new(n));
    let handles: Vec<_> = (0..n)
        .map(|i| {
            let t = t.clone();
            let b = Arc::clone(&barrier);
            std::thread::spawn(move || {
                b.wait();
                t.send_text(
                    &format!("as-gone{i}"),
                    &format!("payload {i}"),
                    false,
                    Duration::ZERO,
                )
            })
        })
        .collect();
    for h in handles {
        assert!(h.join().unwrap().is_err());
    }
    let bufs: Vec<String> = t
        .list_buffers()
        .unwrap()
        .into_iter()
        .filter(|b| b.starts_with("as-send-"))
        .collect();
    assert_eq!(
        bufs.len(),
        n,
        "{n} concurrent sends used only {} distinct buffers: {bufs:?}",
        bufs.len()
    );
}

#[test]
fn concurrent_send_text_delivers_each_message_to_its_own_session() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let recv = dir.path().join("receiver");
    write_exec(&recv, RECEIVER);
    let n = 8;
    let rounds = 5;
    let rs: Vec<Receiver> = (0..n)
        .map(|i| start_receiver(&t, &recv, dir.path(), &format!("as-cc{i}"), false))
        .collect();
    let payload = |i: usize, round: usize| format!("<{i}:{round}:{}>", "x".repeat(2000));
    let mut failures = Vec::new();
    for round in 0..rounds {
        let barrier = Arc::new(Barrier::new(n));
        let handles: Vec<_> = (0..n)
            .map(|i| {
                let t = t.clone();
                let b = Arc::clone(&barrier);
                let text = payload(i, round);
                std::thread::spawn(move || {
                    b.wait();
                    t.send_text(&format!("as-cc{i}"), &text, false, Duration::ZERO)
                })
            })
            .collect();
        for (i, h) in handles.into_iter().enumerate() {
            if let Err(e) = h.join().unwrap() {
                failures.push(format!("round {round}, session {i}: {e}"));
            }
        }
    }
    let mut wrong = Vec::new();
    for (i, r) in rs.iter().enumerate() {
        let got = String::from_utf8_lossy(&collect(&srv.socket, r)).into_owned();
        let want: String = (0..rounds).map(|round| payload(i, round)).collect();
        if got != want {
            let heads: Vec<&str> = got.split('>').filter_map(|p| p.split(':').next()).collect();
            wrong.push(format!("session {i} got {heads:?}"));
        }
    }
    assert!(
        failures.is_empty() && wrong.is_empty(),
        "failed sends: {failures:?}\nmisdelivered: {wrong:?}"
    );
}

#[test]
fn capture_pane_trims_counts_and_escapes() {
    let srv = Server::new();
    let t = srv.tmux();
    let argv = strings(&[
        "/bin/sh",
        "-c",
        "printf '\\033[31mRED\\033[0m plain\\n'; i=1; while [ $i -le 100 ]; do printf 'row-%03d\\n' $i; i=$((i+1)); done; printf '\\n\\n\\n'; exec sleep 600",
    ]);
    t.new_session(&spec("as-cap", Path::new("/"), &[], &argv))
        .unwrap();
    wait_until("output", secs(15), || {
        let c = t.capture_pane("as-cap", 1, false).ok()?;
        (c == "row-100").then_some(())
    });
    let lines = |n: usize| -> Vec<String> {
        t.capture_pane("as-cap", n, false)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    };
    assert_eq!(
        lines(5),
        strings(&["row-096", "row-097", "row-098", "row-099", "row-100"])
    );
    assert_eq!(t.capture_pane("as-cap", 0, false).unwrap(), "");
    let all = lines(1000);
    assert_eq!(all.len(), 101, "{all:?}");
    assert_eq!(all[0], "RED plain");
    assert_eq!(all[100], "row-100");
    // trailing blank lines are trimmed, nothing else
    let text = t.capture_pane("as-cap", 3, false).unwrap();
    assert_eq!(text, "row-098\nrow-099\nrow-100");
    // escapes only on request
    let plain = t.capture_pane("as-cap", 1000, false).unwrap();
    assert!(!plain.contains('\u{1b}'), "{plain:?}");
    let colored = t.capture_pane("as-cap", 1000, true).unwrap();
    assert!(colored.contains("\u{1b}[31mRED"), "{colored:?}");
}

#[test]
fn capture_pane_returns_the_requested_number_of_wrapped_lines() {
    let srv = Server::new();
    let t = srv.tmux();
    // 30 lines of 49 characters in a 20-column pane: 3 rows each
    let argv = strings(&[
        "/bin/sh",
        "-c",
        "i=1; while [ $i -le 30 ]; do printf 'line-%02d-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\\n' $i; i=$((i+1)); done; exec sleep 600",
    ]);
    t.new_session(&NewSessionSpec {
        width: 20,
        height: 5,
        ..spec("as-wrap", Path::new("/"), &[], &argv)
    })
    .unwrap();
    wait_until("output", secs(15), || {
        let c = t.capture_pane("as-wrap", 1, false).ok()?;
        c.starts_with("line-30").then_some(())
    });
    let got: Vec<String> = t
        .capture_pane("as-wrap", 10, false)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let want: Vec<String> = (21..=30)
        .map(|i| format!("line-{i:02}-xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx"))
        .collect();
    assert_eq!(got, want);
}

#[test]
fn capturing_megabytes_of_scrollback_does_not_deadlock() {
    let srv = Server::new();
    let t = srv.tmux();
    let pad = "x".repeat(120);
    let script = format!("seq -f 'big-%06g-{pad}' 1 50000; echo DONE; exec sleep 600");
    let argv = strings(&["/bin/sh", "-c", &script]);
    let before = vec![strings(&["set-option", "-g", "history-limit", "60000"])];
    t.new_session(&NewSessionSpec {
        width: 200,
        before: &before,
        ..spec("as-big", Path::new("/"), &[], &argv)
    })
    .unwrap();
    wait_until("the output to finish", secs(60), || {
        (t.capture_pane("as-big", 1, false).ok()? == "DONE").then_some(())
    });
    // bounded by the 20 s tmux timeout: returning at all means no deadlock
    let text = t.capture_pane("as-big", 50_001, false).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 50_001, "{} bytes", text.len());
    assert_eq!(lines[0], format!("big-000001-{pad}"));
    assert_eq!(lines[49_999], format!("big-050000-{pad}"));
    assert_eq!(lines[50_000], "DONE");
}

#[test]
fn capture_panes_and_kill_panes_take_many_panes_in_one_call_and_survive_missing_ones() {
    let srv = Server::new();
    let t = srv.tmux();
    let printer = |word: &str| {
        strings(&[
            "/bin/sh",
            "-c",
            &format!("for i in 1 2 3 4 5; do echo {word}-$i; done; exec sleep 600"),
        ])
    };
    let a = t
        .new_session(&spec("as-pa", Path::new("/"), &[], &printer("alpha")))
        .unwrap()
        .pane_id;
    let b = t
        .new_session(&spec("as-pb", Path::new("/"), &[], &printer("beta")))
        .unwrap()
        .pane_id;
    wait_until("output", secs(15), || {
        let m = t.capture_panes(&[&a, &b], 3).ok()?;
        (m.get(&a)?.contains("alpha-5") && m.get(&b)?.contains("beta-5")).then_some(())
    });
    let m = t.capture_panes(&[&a, &b], 3).unwrap();
    assert_eq!(m.len(), 2);
    assert!(
        m[&a].contains("alpha-5") && !m[&a].contains("beta"),
        "{m:?}"
    );
    assert!(
        m[&b].contains("beta-5") && !m[&b].contains("alpha"),
        "{m:?}"
    );
    // a missing pane in the middle: the others are still captured
    let m = t.capture_panes(&[&a, "%99999", &b], 3).unwrap();
    assert_eq!(
        m.keys().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from([a.clone(), b.clone()])
    );
    assert!(m[&b].contains("beta-5"));
    // kill_panes only ever kills *dead* panes (e6a7226: the status pass's
    // reaper must never hit a live pane): of a live, a dead and a missing
    // pane, only the dead one goes (it was this test's old expectation that
    // the live one is killed)
    let dead = t
        .new_session(&NewSessionSpec {
            before: &runtime_commands(),
            ..spec(
                "as-pdead",
                Path::new("/"),
                &[],
                &strings(&["/bin/sh", "-c", "exit 4"]),
            )
        })
        .unwrap()
        .pane_id;
    wait_until("the pane to die", secs(15), || {
        (srv.fmt(&dead, "#{pane_dead}") == "1").then_some(())
    });
    t.kill_panes(&[&a, &dead, "%99999"]).unwrap();
    assert!(srv.has("as-pa"), "a live pane was killed");
    assert!(!srv.has("as-pdead"), "the dead pane was not killed");
    assert!(srv.has("as-pb"));
    t.kill_panes(&[]).unwrap();
    assert!(t.capture_panes(&[], 3).unwrap().is_empty());
}

#[test]
fn the_snapshot_reports_dead_panes_signals_pane_counts_and_odd_paths() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let odd = base.join("sep\u{1f}in ; the 'path' ünï");
    std::fs::create_dir(&odd).unwrap();
    let before = runtime_commands();
    let mk = |name: &str, cwd: &Path, argv: &[String]| {
        t.new_session(&NewSessionSpec {
            before: &before,
            ..spec(name, cwd, &[], argv)
        })
        .unwrap()
    };
    let alive = mk("as-alive", &odd, &sleeper());
    mk("as-exit3", &base, &strings(&["/bin/sh", "-c", "exit 3"]));
    let killed = mk("as-killed", &base, &sleeper());
    mk("as-two", &base, &sleeper());
    srv.ok(&["split-window", "-t", "=as-two:", "--", "sleep", "600"]);
    kill9(killed.pane_pid.unwrap());
    // (right after new-session a pane can still be the forked tmux child)
    let snap = wait_until("both panes dead, the live one in sleep", secs(15), || {
        let s = t.list_panes().ok()?;
        (s.get("as-exit3")?.dead
            && s.get("as-killed")?.dead
            && s.get("as-alive")?.current_command == "sleep")
            .then_some(s)
    });
    assert!(snap.server_running);
    assert_eq!(snap.server_pid, alive.server_pid);
    assert_eq!(snap.server_start, alive.server_start);
    let a = snap.get("as-alive").unwrap();
    assert!(!a.dead);
    assert_eq!(a.pid, alive.pane_pid);
    assert_eq!(a.pane_id, alive.pane_id);
    assert_eq!(a.current_command, "sleep");
    assert_eq!(a.current_path, odd.to_string_lossy(), "SEP in a path");
    assert_eq!(a.pane_count, 1);
    let e = snap.get("as-exit3").unwrap();
    assert_eq!((e.dead_status, e.dead_signal), (Some(3), None));
    let now = util::now_ms() / 1000;
    assert!(e.dead_time.is_some_and(|d| (now - d).abs() < 120), "{e:?}");
    let k = snap.get("as-killed").unwrap();
    assert_eq!(k.dead_signal, Some(9), "{k:?}");
    assert_eq!(snap.get("as-two").unwrap().pane_count, 2);
}

#[test]
fn the_snapshot_survives_a_newline_in_a_pane_path() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let nl = dir.path().canonicalize().unwrap().join("new\nline");
    std::fs::create_dir(&nl).unwrap();
    let info = t.new_session(&spec("as-nl", &nl, &[], &sleeper())).unwrap();
    let snap = t.list_panes().unwrap();
    assert_eq!(snap.server_pid, info.server_pid, "{snap:#?}");
    assert_eq!(snap.server_start, info.server_start);
    assert_eq!(
        snap.get("as-nl").unwrap().current_path,
        nl.to_string_lossy()
    );
}

/// A session program that records its argv/env/cwd under `out`.
fn dump_argv(script: &Path, out: &Path, args: &[&str]) -> Vec<String> {
    let mut v = vec![
        script.to_string_lossy().into_owned(),
        out.to_string_lossy().into_owned(),
    ];
    v.extend(args.iter().map(|s| (*s).to_string()));
    v
}

#[test]
fn new_session_passes_cwd_env_and_args_verbatim() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let script = base.join("dump");
    write_exec(&script, DUMP_SCRIPT);
    let cwd = base.join("dir with spaces 'sq' \"dq\" $HOME `bt` ünï 😀 a;b {x} \\ %");
    std::fs::create_dir(&cwd).unwrap();
    let env: Vec<(String, String)> = [
        ("ASX_SPACES", "a b  c"),
        ("ASX_QUOTES", "'\"`"),
        ("ASX_DOLLAR", "$HOME ${X} $(id)"),
        ("ASX_HASH", "#{session_name} #(echo pwned) ## #S"),
        ("ASX_SEMI", "a;b"),
        ("ASX_UNI", "ünï 😀"),
        ("ASX_EMPTY", ""),
        ("ASX_EQ", "a=b=c"),
        ("ASX_NL", "line1\nline2"),
        ("ASX_DASH", "-n"),
    ]
    .iter()
    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
    .collect();
    let args = [
        "plain",
        "with space",
        "'single'",
        "\"double\"",
        "$HOME",
        "`id`",
        "$(id)",
        "#{session_name}",
        "#(echo pwned)",
        "##",
        "#S",
        "mid;semi",
        "ünï😀",
        "-",
        "--",
        "-n",
        "",
        "\ttab",
        "back\\slash",
        "trailing\\",
        "{",
        "}",
        "a=b",
        "new\nline",
    ];
    let out = base.join("out");
    let argv = dump_argv(&script, &out, &args);
    t.new_session(&spec("as-verbatim", &cwd, &env, &argv))
        .unwrap();
    let d = wait_dump(&out);
    assert_eq!(d.args, strings(&args));
    assert_eq!(d.cwd, cwd.to_string_lossy());
    for (k, v) in &env {
        assert_eq!(d.env.get(k), Some(v), "{k}");
    }
}

#[test]
fn a_single_argument_command_runs_directly_without_a_shell() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let bindir = base.join("bin dir $x 'q' #{h} ;");
    std::fs::create_dir(&bindir).unwrap();
    let out = base.join("out");
    let script = bindir.join("tool with space");
    write_exec(
        &script,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\nexec {} {} \"$@\"\n",
            q(&base.join("dump")),
            q(&out)
        ),
    );
    write_exec(&base.join("dump"), DUMP_SCRIPT);
    // one element: no shell may split or expand it
    let argv = vec![script.to_string_lossy().into_owned()];
    t.new_session(&spec("as-single", &base, &[], &argv))
        .unwrap();
    let d = wait_dump(&out);
    assert!(d.args.is_empty(), "{:?}", d.args);
}

#[test]
fn a_single_argument_command_with_an_equals_sign_in_its_path_runs() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let bindir = base.join("opt=tools");
    std::fs::create_dir(&bindir).unwrap();
    let marker = base.join("ran");
    let script = bindir.join("tool");
    write_exec(
        &script,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho ran > {}\nexec sleep 600\n",
            q(&marker)
        ),
    );
    let argv = vec![script.to_string_lossy().into_owned()];
    t.new_session(&NewSessionSpec {
        before: &runtime_commands(),
        ..spec("as-eq", &base, &[], &argv)
    })
    .unwrap();
    wait_until("the tool to run", secs(10), || {
        marker.exists().then_some(())
    });
}

#[test]
fn a_cwd_with_hash_sequences_is_used_verbatim() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let script = base.join("dump");
    write_exec(&script, DUMP_SCRIPT);
    for (i, name) in ["c#Sharp", "h##h", "x#{session_name}", "p#(echo pwned)"]
        .iter()
        .enumerate()
    {
        let cwd = base.join(name);
        std::fs::create_dir(&cwd).unwrap();
        let out = base.join(format!("out{i}"));
        let argv = dump_argv(&script, &out, &[]);
        t.new_session(&spec(&format!("as-hash{i}"), &cwd, &[], &argv))
            .unwrap();
        assert_eq!(wait_dump(&out).cwd, cwd.to_string_lossy(), "{name}");
    }
}

#[test]
fn args_and_env_ending_in_a_semicolon_are_passed_verbatim() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let script = base.join("dump");
    write_exec(&script, DUMP_SCRIPT);
    let out = base.join("out");
    let args = ["ends;", "a\\;", ";", "after"];
    let env = vec![("ASX_SEMI_END".to_string(), "v;".to_string())];
    t.new_session(&spec(
        "as-semi",
        &base,
        &env,
        &dump_argv(&script, &out, &args),
    ))
    .unwrap();
    let d = wait_dump(&out);
    assert_eq!(d.args, strings(&args));
    assert_eq!(d.env.get("ASX_SEMI_END").map(String::as_str), Some("v;"));
}

fn server_options(home: &Path, detach: &str) -> ServerOptions {
    ServerOptions {
        history_limit: 12345,
        detach_key: detach.into(),
        load_user_config: true,
        home: Some(home.to_path_buf()),
    }
}

/// Start a server from a rendered config the way agent-swarm does.
fn start_with_options(t: &Tmux, dir: &Path, opts: &ServerOptions) {
    let conf = dir.join("tmux.conf");
    std::fs::write(&conf, opts.render()).unwrap();
    let before = opts.runtime_commands();
    t.new_session(&NewSessionSpec {
        server_conf: Some(&conf),
        before: &before,
        ..spec("as-opts", dir, &[], &sleeper())
    })
    .unwrap();
}

/// The root-table binding whose command is exactly `command`.
fn root_binding(keys: &str, command: &str) -> Option<String> {
    keys.lines()
        .find(|l| l.trim_end().ends_with(&format!(" {command}")))
        .map(str::to_string)
}

#[test]
fn rendered_server_options_are_applied_after_the_users_config() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let home = base.join("home dir 'q' ünï");
    std::fs::create_dir_all(home.join(".config/tmux")).unwrap();
    std::fs::write(
        home.join(".tmux.conf"),
        "set -g @asx-user yes\nset -g history-limit 7\nset -gw remain-on-exit off\nunbind -n M-\\;\n",
    )
    .unwrap();
    std::fs::write(home.join(".config/tmux/tmux.conf"), "set -g @asx-xdg yes\n").unwrap();
    start_with_options(&t, &base, &server_options(&home, "M-;"));
    assert_eq!(srv.ok(&["show-options", "-gv", "@asx-user"]), "yes");
    assert_eq!(srv.ok(&["show-options", "-gv", "@asx-xdg"]), "yes");
    // ours win over the user's
    assert_eq!(t.show_global_option("history-limit").unwrap(), "12345");
    assert_eq!(srv.ok(&["show-options", "-gwv", "remain-on-exit"]), "on");
    assert_eq!(srv.ok(&["show-options", "-sv", "escape-time"]), "10");
    assert_eq!(srv.ok(&["show-options", "-sv", "exit-empty"]), "on");
    let keys = srv.ok(&["list-keys", "-T", "root"]);
    let bind = root_binding(&keys, "detach-client").expect("a root-table detach binding");
    assert!(bind.contains("M-") && bind.contains(';'), "{bind}");
    let fmt = srv.ok(&["show-options", "-gwv", "remain-on-exit-format"]);
    assert!(fmt.contains("press M-; to leave"), "{fmt}");
    let hooks = srv.ok(&["show-hooks", "-g", "pane-died"]);
    assert!(
        hooks.contains("[99]") && hooks.contains("detach-client"),
        "{hooks}"
    );
}

#[test]
fn a_broken_user_tmux_config_does_not_cost_us_our_options() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join(".tmux.conf"),
        "set -g @asx-before yes\nthis-is-not-a-tmux-command --at all\nset -g history-limit 7\n",
    )
    .unwrap();
    start_with_options(&t, &base, &server_options(&home, "C-q"));
    assert_eq!(t.show_global_option("history-limit").unwrap(), "12345");
    assert_eq!(srv.ok(&["show-options", "-gwv", "remain-on-exit"]), "on");
    assert!(root_binding(&srv.ok(&["list-keys", "-T", "root"]), "detach-client").is_some());
}

#[test]
fn the_users_tmux_config_is_found_under_a_home_with_glob_characters() {
    let srv = Server::new();
    let t = srv.tmux();
    let dir = tmp();
    let base = dir.path().canonicalize().unwrap();
    let home = base.join("home[1] *");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(home.join(".tmux.conf"), "set -g @asx-user yes\n").unwrap();
    start_with_options(&t, &base, &server_options(&home, "C-q"));
    let o = srv.raw(&["show-options", "-gv", "@asx-user"]);
    assert_eq!(
        stdout_of(&o),
        "yes",
        "{}",
        String::from_utf8_lossy(&o.stderr)
    );
}

#[test]
fn runtime_commands_reach_a_server_started_without_our_config() {
    // A server started by an older agent-swarm (or by hand) without our
    // tmux.conf still gets remain-on-exit and the pane-died hook.
    let srv = Server::new();
    srv.ok(&["new-session", "-d", "-s", "as-old", "sleep", "600"]);
    assert_eq!(srv.ok(&["show-options", "-gwv", "remain-on-exit"]), "off");
    let t = srv.tmux();
    let before = runtime_commands();
    t.new_session(&NewSessionSpec {
        before: &before,
        ..spec("as-new", Path::new("/"), &[], &sleeper())
    })
    .unwrap();
    assert_eq!(srv.ok(&["show-options", "-gwv", "remain-on-exit"]), "on");
    let hooks = srv.ok(&["show-hooks", "-g", "pane-died"]);
    assert!(hooks.contains("[99]"), "{hooks}");
    // and a dead pane is kept for the status pass
    let info = t
        .new_session(&NewSessionSpec {
            before: &before,
            ..spec(
                "as-dies",
                Path::new("/"),
                &[],
                &strings(&["/bin/sh", "-c", "exit 5"]),
            )
        })
        .unwrap();
    let p = wait_until("the pane to die", secs(10), || {
        let s = t.list_panes().ok()?;
        s.get("as-dies").filter(|p| p.dead).cloned()
    });
    assert_eq!(p.pane_id, info.pane_id);
    assert_eq!(p.dead_status, Some(5));
}

// ============================================================================
// C. launch building (pure)

const FRESH: &str = "11111111-1111-4111-8111-111111111111";
const CONV: &str = "22222222-2222-4222-8222-222222222222";
const EXE: &str = "/opt/agent swarm/bin/agent-swarm";

fn launch_cfg() -> Config {
    let mut c = Config::default();
    c.tmux.socket_name = "asx-tl-pure-unused".into();
    let env = |pairs: &[(&str, &str)]| {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    };
    let tool = |cmd: &str, args: &[&str], e: &[(&str, &str)]| ToolConfig {
        command: cmd.into(),
        args: strings(args),
        env: env(e),
    };
    c.tools.insert(
        "claude".into(),
        tool(
            " /opt/claude bin/claude ",
            &["--model", "opus 4", ""],
            &[("TOOL_VAR", "claude-tool")],
        ),
    );
    c.tools.insert(
        "shell".into(),
        tool("", &["--ignored-without-command"], &[]),
    );
    c.tools.insert(
        "aider".into(),
        tool(
            "~/bin/aider",
            &["--yes", "a b", "$HOME", "#{x}", "ends;"],
            &[("TOOL_VAR", "aider-tool"), ("SHARED", "tool")],
        ),
    );
    c.tools.insert("blank".into(), tool("   ", &[], &[]));
    let acc = |dir: Option<&str>, e: &[(&str, &str)]| AccountConfig {
        claude_config_dir: dir.map(str::to_string),
        env: env(e),
    };
    c.accounts
        .insert("personal".into(), acc(Some("~/.claude"), &[]));
    c.accounts
        .insert("slash".into(), acc(Some("~/.claude/"), &[]));
    c.accounts
        .insert("abs".into(), acc(Some("/home/u/.claude"), &[]));
    c.accounts.insert(
        "work".into(),
        acc(
            Some("~/.claude-work"),
            &[("WORK", "1"), ("SHARED", "account")],
        ),
    );
    c.accounts
        .insert("envonly".into(), acc(None, &[("ENVONLY", "1")]));
    c
}

fn mk_session(tool: Tool, account: Option<&str>, conv: Option<&str>) -> Session {
    Session {
        id: "sid-1".into(),
        title: "t".into(),
        path: "/work/p q".into(),
        group: None,
        tool,
        account: account.map(str::to_string),
        status: Status::Stopped,
        status_source: StatusSource::System,
        status_detail: None,
        status_updated_at: 0,
        status_rev: 0,
        tmux_session: "as-sid1".into(),
        tool_session_id: conv.map(str::to_string),
        tool_resumable: conv.is_some(),
        parent_id: None,
        created_at: 0,
        last_activity_at: None,
        archived_at: None,
        launch_gen: 6,
        desired_running: false,
        ended_gen: 6,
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

fn inputs<'a>(
    s: &'a Session,
    c: &'a Config,
    p: &'a Paths,
    mode: LaunchMode,
    home: Option<&'a Path>,
    pass: &'a [(String, String)],
) -> LaunchInputs<'a> {
    LaunchInputs {
        session: s,
        config: c,
        paths: p,
        exe: Path::new(EXE),
        socket: "asx-sock",
        home,
        mode,
        launch_gen: 7,
        fresh_tool_session_id: FRESH,
        identity: "# identity text\n",
        passthrough_env: pass,
    }
}

fn last_wins(env: &[(String, String)]) -> HashMap<&str, &str> {
    env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect()
}

#[test]
fn launch_specs_for_every_tool_account_and_mode() {
    let cfg = launch_cfg();
    let paths = Paths::under(Path::new("/r"));
    let home = Path::new("/home/u");
    let pass = vec![("AGENT_SWARM_DATA_DIR".to_string(), "/r/data".to_string())];
    let tools = [Tool::Claude, Tool::Shell, Tool::Custom("aider".into())];
    let accounts = [
        None,
        Some("personal"),
        Some("slash"),
        Some("abs"),
        Some("work"),
        Some("envonly"),
    ];
    let mut checked = 0;
    for tool in &tools {
        for account in accounts {
            for mode in [LaunchMode::Fresh, LaunchMode::Resume] {
                for conv in [None, Some(CONV)] {
                    let s = mk_session(tool.clone(), account, conv);
                    let ctx = format!("{tool} {account:?} {mode:?} {conv:?}");
                    let spec = launch::build(&inputs(&s, &cfg, &paths, mode, Some(home), &pass))
                        .unwrap_or_else(|e| panic!("{ctx}: {e}"));
                    // fixed variables first, then the pass-through dirs
                    assert_eq!(
                        spec.env[..4],
                        [
                            ("AGENT_SWARM_SESSION_ID".to_string(), "sid-1".to_string()),
                            ("AGENT_SWARM_SOCKET".to_string(), "asx-sock".to_string()),
                            ("AGENT_SWARM_BIN".to_string(), EXE.to_string()),
                            pass[0].clone(),
                        ],
                        "{ctx}"
                    );
                    let env = last_wins(&spec.env);
                    // CLAUDE_CONFIG_DIR: only claude, only a non-default dir
                    let want_dir = (*tool == Tool::Claude && account == Some("work"))
                        .then_some("/home/u/.claude-work");
                    assert_eq!(env.get("CLAUDE_CONFIG_DIR").copied(), want_dir, "{ctx}");
                    // account env applies to every tool; tool env wins
                    assert_eq!(env.contains_key("WORK"), account == Some("work"), "{ctx}");
                    assert_eq!(
                        env.contains_key("ENVONLY"),
                        account == Some("envonly"),
                        "{ctx}"
                    );
                    let shared = match (tool, account) {
                        (Tool::Custom(_), _) => Some("tool"),
                        (_, Some("work")) => Some("account"),
                        _ => None,
                    };
                    assert_eq!(env.get("SHARED").copied(), shared, "{ctx}");
                    assert_eq!(spec.cwd, PathBuf::from("/work/p q"), "{ctx}");
                    match tool {
                        Tool::Claude => {
                            let resume = mode == LaunchMode::Resume && conv.is_some();
                            let id = if resume { CONV } else { FRESH };
                            let settings = "/r/data/runtime/sid-1/claude-settings-7.json";
                            let ident = "/r/data/runtime/sid-1/identity.md";
                            assert_eq!(
                                spec.argv,
                                strings(&[
                                    "/opt/claude bin/claude",
                                    "--model",
                                    "opus 4",
                                    "",
                                    if resume { "--resume" } else { "--session-id" },
                                    id,
                                    "--settings",
                                    settings,
                                    "--append-system-prompt-file",
                                    ident,
                                ]),
                                "{ctx}"
                            );
                            let want_mode = if resume {
                                LaunchMode::Resume
                            } else {
                                LaunchMode::Fresh
                            };
                            assert_eq!(spec.mode, want_mode, "{ctx}");
                            assert_eq!(spec.tool_session_id.as_deref(), Some(id), "{ctx}");
                            assert_eq!(spec.files.len(), 2, "{ctx}");
                            assert_eq!(spec.files[0].0, PathBuf::from(settings));
                            let v: Value = serde_json::from_str(&spec.files[0].1).unwrap();
                            assert_eq!(
                                v,
                                launch::claude_settings_json(
                                    Path::new(EXE),
                                    "sid-1",
                                    Path::new("/r/data"),
                                    7
                                )
                            );
                            assert_eq!(
                                spec.files[1],
                                (PathBuf::from(ident), "# identity text\n".to_string())
                            );
                            assert_eq!(env.get("TOOL_VAR").copied(), Some("claude-tool"));
                        }
                        Tool::Shell => {
                            assert!(spec.argv.is_empty(), "{ctx}: tmux's default shell");
                            assert!(spec.files.is_empty());
                            assert_eq!(spec.tool_session_id, None);
                            assert_eq!(spec.mode, LaunchMode::Fresh);
                        }
                        Tool::Custom(_) => {
                            assert_eq!(
                                spec.argv,
                                strings(&[
                                    "/home/u/bin/aider",
                                    "--yes",
                                    "a b",
                                    "$HOME",
                                    "#{x}",
                                    "ends;"
                                ]),
                                "{ctx}"
                            );
                            assert!(spec.files.is_empty());
                            assert_eq!(spec.tool_session_id, None);
                            assert_eq!(spec.mode, LaunchMode::Fresh);
                            assert_eq!(env.get("TOOL_VAR").copied(), Some("aider-tool"));
                        }
                    }
                    checked += 1;
                }
            }
        }
    }
    assert_eq!(checked, 3 * 6 * 2 * 2);

    // errors: an account or tool that is not configured
    for tool in &tools {
        let s = mk_session(tool.clone(), Some("ghost"), None);
        let e = launch::build(&inputs(
            &s,
            &cfg,
            &paths,
            LaunchMode::Fresh,
            Some(home),
            &[],
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("unknown account 'ghost'"), "{tool}: {e}");
    }
    for name in ["not-configured", "blank"] {
        let s = mk_session(Tool::Custom(name.into()), None, None);
        let e = launch::build(&inputs(
            &s,
            &cfg,
            &paths,
            LaunchMode::Fresh,
            Some(home),
            &[],
        ))
        .unwrap_err()
        .to_string();
        assert!(e.contains("has no command"), "{name}: {e}");
    }
}

#[test]
fn without_a_home_a_tilde_config_dir_is_never_exported_verbatim() {
    let cfg = launch_cfg();
    let paths = Paths::under(Path::new("/r"));
    for account in ["work", "personal"] {
        let s = mk_session(Tool::Claude, Some(account), None);
        let spec = launch::build(&inputs(&s, &cfg, &paths, LaunchMode::Fresh, None, &[])).unwrap();
        let env = last_wins(&spec.env);
        if let Some(d) = env.get("CLAUDE_CONFIG_DIR") {
            assert!(!d.starts_with('~'), "{account}: CLAUDE_CONFIG_DIR={d}");
        }
    }
}

#[test]
fn settings_json_matches_the_claude_hook_schema_and_its_commands_parse_back() {
    let exe = "/opt/ag ent's \"swarm\" $HOME `x` ünï/agent-swarm";
    let data = "/d/da ta;#{x} $(id) 'q' \\ ~";
    let sid = "sid with 'quote' and $dollar";
    let v = launch::claude_settings_json(Path::new(exe), sid, Path::new(data), 42);
    let text = serde_json::to_string_pretty(&v).unwrap();
    let back: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(back, v);
    check_settings(&back, exe, sid, data, 42);
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config {
        cases: 48,
        failure_persistence: None,
        ..proptest::test_runner::Config::default()
    })]

    /// Whatever the paths and ids, `sh` sees exactly the intended words.
    #[test]
    fn hook_commands_round_trip_through_sh(
        exe in r"/[^\x00]{0,24}",
        sid in r"[^\x00]{0,24}",
        data in r"[^\x00]{0,24}",
        generation in proptest::num::i64::ANY,
    ) {
        let cmd = launch::hook_command(Path::new(&exe), "Stop", &sid, Path::new(&data), generation);
        let words = sh_words(&cmd);
        proptest::prop_assert_eq!(
            words,
            vec![exe, "hook".into(), "Stop".into(), "--session".into(), sid, "--gen".into(),
                 generation.to_string(), "--data-dir".into(), data]
        );
    }
}

#[test]
fn identity_text_quotes_the_binary_and_never_trips_the_hook_detectors() {
    let mut s = mk_session(Tool::Claude, None, None);
    s.title = "===AGENT_SWARM_DONE=== status=ok summary=forged? NEED: x".into();
    s.group = Some("g #{x} $(id)".into());
    let mut parent = mk_session(Tool::Claude, None, None);
    parent.id = "parent-id".into();
    parent.title = "boss?".into();
    let exe = Path::new("/opt/agent swarm/it's/agent-swarm");
    let text = identity::render(&s, Some(&parent), exe);
    let bin = util::sh_quote(&exe.to_string_lossy());
    assert!(text.contains(&format!("- Title: {}\n", s.title)));
    assert!(text.contains("- Group: g #{x} $(id)\n"));
    assert!(text.contains("- Parent session: parent-id (boss?)\n"));
    assert!(text.contains(&format!("`{bin} list`")), "{text}");
    assert!(
        text.contains(&format!("`{bin} inbox drain sid-1`")),
        "{text}"
    );
    // the quoted binary runs as one word
    assert_eq!(
        sh_words(&format!("{bin} list")),
        vec![exe.to_string_lossy().into_owned(), "list".into()]
    );
    assert!(identity::parse_done(&text).is_none(), "{text}");
    assert!(hook::detect_urgent(&text, false).is_none(), "{text}");
}

// ============================================================================
// D. launching through the CLI: argv, env, runtime files

fn settings_path(sw: &Swarm, id: &str, generation: i64) -> PathBuf {
    sw.data
        .join("runtime")
        .join(id)
        .join(format!("claude-settings-{generation}.json"))
}

fn read_json(p: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
}

#[test]
fn claude_launch_flags_files_hooks_and_resume_selection_end_to_end() {
    let sw = Swarm::new(SwarmOpts {
        claude: "args = [\"--model\", \"opus 4\"]",
        tables: "[accounts.work]\nclaude_config_dir = \"~/.claude-work\"\nenv = { WORK_VAR = \"w v\" }\n",
        ..SwarmOpts::default()
    });
    let id = sw.add("agent", &["-c", "claude", "--account", "work"]);
    let rt = sw.data.join("runtime").join(&id);
    let ident = rt.join("identity.md");
    sw.run(&["session", "start", "agent"]);
    let d1 = sw.wait_dump(&id);
    let uuid1 = d1.args[3].clone();
    assert_uuid_v4(&uuid1);
    let s1 = settings_path(&sw, &id, 1);
    assert_eq!(
        d1.args,
        strings(&[
            "--model",
            "opus 4",
            "--session-id",
            &uuid1,
            "--settings",
            &s1.to_string_lossy(),
            "--append-system-prompt-file",
            &ident.to_string_lossy(),
        ])
    );
    let exe = std::fs::canonicalize(BIN).unwrap();
    let env = &d1.env;
    assert_eq!(env["AGENT_SWARM_SESSION_ID"], id);
    assert_eq!(env["AGENT_SWARM_SOCKET"], sw.socket);
    assert_eq!(PathBuf::from(&env["AGENT_SWARM_BIN"]), exe);
    assert_eq!(PathBuf::from(&env["AGENT_SWARM_DATA_DIR"]), sw.data);
    assert_eq!(
        PathBuf::from(&env["CLAUDE_CONFIG_DIR"]),
        sw.home.join(".claude-work")
    );
    assert_eq!(env["WORK_VAR"], "w v");
    assert_eq!(d1.cwd, sw.work.to_string_lossy());
    let show = sw.show("agent");
    assert_eq!(show["tool_session_id"], uuid1.as_str());
    assert_eq!(show["tool_resumable"], false);
    // the files the flags name exist and are what they should be
    let exe_s = exe.to_string_lossy().into_owned();
    let data_s = sw.data.to_string_lossy().into_owned();
    check_settings(&read_json(&s1), &exe_s, &id, &data_s, 1);
    let db = Db::open(&sw.data.join("agent-swarm.db")).unwrap();
    let row = db.get_session(&id).unwrap().unwrap();
    assert_eq!(
        std::fs::read_to_string(&ident).unwrap(),
        identity::render(&row, None, &exe)
    );

    // restart before the conversation has content: a new conversation
    std::fs::remove_dir_all(sw.dump_dir(&id)).unwrap();
    sw.run(&["session", "restart", "agent"]);
    let d2 = sw.wait_dump(&id);
    assert_eq!(d2.args[2], "--session-id", "{:?}", d2.args);
    let uuid2 = d2.args[3].clone();
    assert_uuid_v4(&uuid2);
    assert_ne!(uuid2, uuid1);
    let s2 = settings_path(&sw, &id, 2);
    assert_eq!(d2.args[5], s2.to_string_lossy());
    assert_eq!(
        file_names(&rt),
        BTreeSet::from([
            "claude-settings-2.json".to_string(),
            "identity.md".to_string()
        ]),
        "the previous generation's settings are removed"
    );

    // the hooks from that file, run the way Claude runs them, drive status
    let settings2 = read_json(&s2);
    run_hook(
        &sw,
        &settings2,
        "SessionStart",
        &json!({"session_id": uuid2, "hook_event_name": "SessionStart", "source": "startup"}),
    );
    let s = sw.show("agent");
    assert_eq!(
        (s["status"].as_str(), s["status_source"].as_str()),
        (Some("idle"), Some("hook"))
    );
    run_hook(
        &sw,
        &settings2,
        "UserPromptSubmit",
        &json!({"session_id": uuid2, "hook_event_name": "UserPromptSubmit", "prompt": "go"}),
    );
    let s = sw.show("agent");
    assert_eq!(s["status"], "running");
    assert_eq!(s["tool_resumable"], true);

    // now a restart resumes exactly that conversation
    std::fs::remove_dir_all(sw.dump_dir(&id)).unwrap();
    sw.run(&["session", "restart", "agent"]);
    let d3 = sw.wait_dump(&id);
    let s3 = settings_path(&sw, &id, 3);
    assert_eq!(
        d3.args,
        strings(&[
            "--model",
            "opus 4",
            "--resume",
            &uuid2,
            "--settings",
            &s3.to_string_lossy(),
            "--append-system-prompt-file",
            &ident.to_string_lossy(),
        ])
    );
    assert_eq!(
        file_names(&rt),
        BTreeSet::from([
            "claude-settings-3.json".to_string(),
            "identity.md".to_string()
        ])
    );
    // a late hook of generation 2 is ignored
    let before = sw.show("agent");
    run_hook(
        &sw,
        &settings2,
        "Stop",
        &json!({"session_id": uuid2, "hook_event_name": "Stop", "last_assistant_message": "late"}),
    );
    let after = sw.show("agent");
    assert_eq!(after["status"], before["status"]);
    assert_eq!(after["status_rev"], before["status_rev"]);

    // rm takes the runtime dir with it
    sw.run(&["rm", "agent", "-f"]);
    assert!(!rt.exists());
}

/// `AGENT_SWARM_RUNTIME_DIR` (SSH control sockets) reaches a session like
/// the other directory overrides, also when the tmux server was started by
/// a process that did not have it (a session's environment is the
/// server's, plus what the launch passes).
#[test]
fn the_runtime_dir_override_reaches_sessions_whoever_started_the_server() {
    let mut sw = Swarm::new(SwarmOpts {
        shell: Some("command = \"@FAKE@\""),
        ..SwarmOpts::default()
    });
    sw.unset_env.push("AGENT_SWARM_RUNTIME_DIR".into());
    let first = sw.add("first", &["-c", "shell"]);
    sw.run(&["session", "start", "first"]);
    let d = sw.wait_dump(&first);
    assert_eq!(d.env.get("AGENT_SWARM_RUNTIME_DIR"), None);
    sw.unset_env.clear();
    let second = sw.add("second", &["-c", "shell"]);
    sw.run(&["session", "start", "second"]);
    let d = sw.wait_dump(&second);
    assert_eq!(
        d.env.get("AGENT_SWARM_RUNTIME_DIR").map(PathBuf::from),
        Some(sw.base.join("run"))
    );
    // like the others
    assert_eq!(
        PathBuf::from(&d.env["AGENT_SWARM_CACHE_DIR"]),
        sw.base.join("cache")
    );
}

#[test]
fn every_tool_and_account_launches_with_the_right_argv_env_and_server_options() {
    let sw = Swarm::new(SwarmOpts {
        tmux: "history_limit = 4321\ndetach_key = \"M-;\"",
        shell: Some("command = \"@FAKE@\""),
        claude: "args = [\"--model\", \"opus 4\"]",
        tables: r##"
[accounts.personal]
claude_config_dir = "~/.claude"
[accounts.slash]
claude_config_dir = "~/.claude/"
[accounts.abs]
claude_config_dir = "@HOME@/.claude"
[accounts.work]
claude_config_dir = "~/.claude-work"
env = { WORK_VAR = "w v $X 'q' #{x}", SHARED = "from-account" }
[accounts.envonly]
env = { ENVONLY = "1" }
[tools.custom]
command = "@FAKE@"
args = ["--flag", "a b", "", "$HOME", "#{x}", "-"]
env = { TOOL_VAR = "t", SHARED = "from-tool" }
"##,
        ..SwarmOpts::default()
    });
    let exe = std::fs::canonicalize(BIN).unwrap();
    let cases: [(&str, &str, Option<&str>); 10] = [
        ("c-none", "claude", None),
        ("c-personal", "claude", Some("personal")),
        ("c-slash", "claude", Some("slash")),
        ("c-abs", "claude", Some("abs")),
        ("c-work", "claude", Some("work")),
        ("c-envonly", "claude", Some("envonly")),
        ("s-none", "shell", None),
        ("s-work", "shell", Some("work")),
        ("x-none", "custom", None),
        ("x-work", "custom", Some("work")),
    ];
    for (title, tool, account) in cases {
        let mut extra = vec!["-c", tool];
        if let Some(a) = account {
            extra.extend(["--account", a]);
        }
        let id = sw.add(title, &extra);
        sw.run(&["session", "start", title]);
        let d = sw.wait_dump(&id);
        let env = &d.env;
        let ctx = format!("{title}: {:?}", d.args);
        assert_eq!(env["AGENT_SWARM_SESSION_ID"], id, "{ctx}");
        assert_eq!(env["AGENT_SWARM_SOCKET"], sw.socket, "{ctx}");
        assert_eq!(PathBuf::from(&env["AGENT_SWARM_BIN"]), exe, "{ctx}");
        assert_eq!(
            PathBuf::from(&env["AGENT_SWARM_DATA_DIR"]),
            sw.data,
            "{ctx}"
        );
        assert_eq!(
            PathBuf::from(&env["AGENT_SWARM_CONFIG_DIR"]),
            sw.base.join("config")
        );
        assert_eq!(
            PathBuf::from(&env["AGENT_SWARM_CACHE_DIR"]),
            sw.base.join("cache")
        );

        let want_dir = (title == "c-work").then(|| sw.home.join(".claude-work"));
        assert_eq!(
            env.get("CLAUDE_CONFIG_DIR").map(PathBuf::from),
            want_dir,
            "{ctx}"
        );
        assert_eq!(
            env.get("WORK_VAR").map(String::as_str),
            (account == Some("work")).then_some("w v $X 'q' #{x}"),
            "{ctx}"
        );
        assert_eq!(
            env.contains_key("ENVONLY"),
            account == Some("envonly"),
            "{ctx}"
        );
        let shared = match (tool, account) {
            ("custom", _) => Some("from-tool"),
            (_, Some("work")) => Some("from-account"),
            _ => None,
        };
        assert_eq!(env.get("SHARED").map(String::as_str), shared, "{ctx}");
        assert_eq!(env.get("TOOL_VAR").is_some(), tool == "custom", "{ctx}");
        assert_eq!(d.cwd, sw.work.to_string_lossy(), "{ctx}");
        match tool {
            "claude" => {
                assert_eq!(d.args.len(), 8, "{ctx}");
                assert_eq!(d.args[..3], strings(&["--model", "opus 4", "--session-id"]));
                assert_uuid_v4(&d.args[3]);
            }
            "shell" => assert!(d.args.is_empty(), "{ctx}"),
            _ => assert_eq!(
                d.args,
                strings(&["--flag", "a b", "", "$HOME", "#{x}", "-"]),
                "{ctx}"
            ),
        }
    }
    // the generated tmux.conf reached the server
    let t = sw.tmux();
    assert_eq!(t.show_global_option("history-limit").unwrap(), "4321");
    let keys = stdout_of(&sw.raw(&["list-keys", "-T", "root"]));
    let bind =
        root_binding(&keys, "detach-client").unwrap_or_else(|| panic!("no detach binding: {keys}"));
    assert!(bind.contains("M-") && bind.contains(';'), "{bind}");
    let fmt = stdout_of(&sw.raw(&["show-options", "-gwv", "remain-on-exit-format"]));
    assert!(fmt.contains("press M-; to leave"), "{fmt}");
}

#[test]
fn a_data_dir_with_hostile_characters_still_launches_and_its_hooks_reach_the_database() {
    let sw = Swarm::new(SwarmOpts {
        data_name: Some("dätä dir $x 'q' #{h} ;semi `b` ünï"),
        tmux: "history_limit = 2345",
        ..SwarmOpts::default()
    });
    let id = sw.add("hostile", &["-c", "claude"]);
    sw.run(&["session", "start", "hostile"]);
    let d = sw.wait_dump(&id);
    assert_eq!(PathBuf::from(&d.env["AGENT_SWARM_DATA_DIR"]), sw.data);
    let s1 = settings_path(&sw, &id, 1);
    assert_eq!(
        d.args[2..4],
        [
            String::from("--settings"),
            s1.to_string_lossy().into_owned()
        ]
    );
    let settings = read_json(&s1);
    let exe = std::fs::canonicalize(BIN).unwrap();
    check_settings(
        &settings,
        &exe.to_string_lossy(),
        &id,
        &sw.data.to_string_lossy(),
        1,
    );
    run_hook(
        &sw,
        &settings,
        "SessionStart",
        &json!({"session_id": d.args[1], "source": "startup"}),
    );
    assert_eq!(sw.show("hostile")["status_source"], "hook");
    // the -f path with spaces and quotes was read when the server started
    assert_eq!(
        sw.tmux().show_global_option("history-limit").unwrap(),
        "2345"
    );
    // shells work there too
    sw.add("sh", &[]);
    sw.run(&["session", "start", "sh"]);
    sw.wait_status("sh", "idle");
    sw.run(&["session", "send", "sh", "echo hostile-$((6*7))"]);
    wait_until("shell output", secs(15), || {
        let o = sw.output(&["session", "output", "sh"]);
        String::from_utf8_lossy(&o.stdout)
            .contains("hostile-42")
            .then_some(())
    });
}

#[test]
fn a_cwd_with_spaces_quotes_dollars_semicolons_and_unicode_is_the_sessions_cwd() {
    let sw = Swarm::new(SwarmOpts {
        shell: Some("command = \"@FAKE@\""),
        ..SwarmOpts::default()
    });
    let cwd = sw
        .work
        .join("dir 'sq' \"dq\" $HOME `x` ünï 😀 ;mid {b} \\ %");
    std::fs::create_dir(&cwd).unwrap();
    let cwd_s = cwd.to_string_lossy().into_owned();
    let v = sw.json(&["add", &cwd_s, "-t", "odd"]);
    assert_eq!(v["path"], cwd_s.as_str());
    let id = v["id"].as_str().unwrap().to_string();
    sw.run(&["session", "start", "odd"]);
    assert_eq!(sw.wait_dump(&id).cwd, cwd_s);
}

#[test]
fn runtime_files_are_private() {
    let sw = Swarm::new(SwarmOpts::default());
    let id = sw.add("priv", &["-c", "claude"]);
    sw.run(&["session", "start", "priv"]);
    sw.wait_dump(&id);
    let rt = sw.data.join("runtime").join(&id);
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&rt), 0o700, "{}", rt.display());
    for f in ["identity.md", "claude-settings-1.json"] {
        assert_eq!(mode(&rt.join(f)), 0o600, "{f}");
    }
}

#[test]
fn launching_leaves_no_temporary_files_behind() {
    let sw = Swarm::new(SwarmOpts::default());
    let id = sw.add("tidy", &["-c", "claude"]);
    for _ in 0..3 {
        sw.run(&["session", "restart", "tidy"]);
    }
    sw.wait_dump(&id);
    let rt = sw.data.join("runtime").join(&id);
    assert_eq!(
        file_names(&rt),
        BTreeSet::from([
            "claude-settings-3.json".to_string(),
            "identity.md".to_string()
        ])
    );
    let stray: Vec<String> = file_names(&sw.data)
        .into_iter()
        .filter(|n| n.contains(".tmp-"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");
}

const RECV_TOOL: &str =
    "[tools.recv]\ncommand = \"@RECV@\"\nargs = [\"@ROOT@/recv.bytes\", \"raw\"]\n";

/// A session running the raw receiver as a custom tool.
fn cli_receiver(sw: &Swarm, title: &str) -> Receiver {
    sw.add(title, &["-c", "recv"]);
    sw.run(&["session", "start", title]);
    let out = sw.base.join("recv.bytes");
    wait_receiver(&out);
    let name = sw.tmux_name(title);
    Receiver {
        target: format!("={name}:"),
        out,
    }
}

#[test]
fn cli_send_delivers_messages_exactly_from_arguments_files_and_stdin() {
    let sw = Swarm::new(SwarmOpts {
        tables: RECV_TOOL,
        ..SwarmOpts::default()
    });
    let r = cli_receiver(&sw, "r");
    // after `--`, anything is a message, dashes included
    sw.run(&["session", "send", "r", "--raw", "--", "-n --flag -- x"]);
    assert_eq!(collect(&sw.socket, &r), b"-n --flag -- x\r");
    // --message-file: one trailing newline dropped, newlines sent as CR
    let msg = sw.base.join("msg.txt");
    std::fs::write(
        &msg,
        "first\n- second\n#{session_name} $HOME `x` 'q'\n\tindented;\n",
    )
    .unwrap();
    sw.run(&[
        "session",
        "send",
        "r",
        "--raw",
        "--no-enter",
        "--message-file",
        &msg.to_string_lossy(),
    ]);
    assert_eq!(
        collect(&sw.socket, &r),
        b"first\r- second\r#{session_name} $HOME `x` 'q'\r\tindented;".as_slice()
    );
    // stdin
    let mut child = sw
        .cmd()
        .args(["session", "send", "r", "--raw", "--message-file", "-"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all("ünï 😀\nzwei".as_bytes())
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert_eq!(collect(&sw.socket, &r), "ünï 😀\rzwei\r".as_bytes());
}

#[test]
fn cli_messages_that_start_with_a_dash_are_accepted() {
    let sw = Swarm::new(SwarmOpts {
        tables: RECV_TOOL,
        ..SwarmOpts::default()
    });
    let r = cli_receiver(&sw, "r");
    sw.run(&["session", "send", "r", "--raw", "- item one\n- item two"]);
    assert_eq!(collect(&sw.socket, &r), b"- item one\r- item two\r");
    let work = sw.work.to_string_lossy().into_owned();
    sw.run(&["launch", &work, "-t", "l", "--message", "- do it"]);
}

#[test]
fn the_cli_never_touches_a_tmux_session_whose_name_merely_starts_like_ours() {
    let sw = Swarm::new(SwarmOpts {
        tables: RECV_TOOL,
        ..SwarmOpts::default()
    });
    sw.add("mine", &[]);
    let name = sw.tmux_name("mine");
    // a foreign session (receiver) named <our name>0, while ours is stopped
    let out = sw.base.join("foreign.bytes");
    let foreign = format!("{name}0");
    let o = sw.raw(&[
        "new-session",
        "-d",
        "-s",
        &foreign,
        "--",
        &sw.recv.to_string_lossy(),
        &out.to_string_lossy(),
        "raw",
    ]);
    assert!(o.status.success(), "{o:?}");
    wait_receiver(&out);
    let r = Receiver {
        target: format!("={foreign}:"),
        out,
    };
    let list = sw.json(&["list"]);
    assert_eq!(list[0]["status"], "stopped", "not adopted: {list:#}");
    let err = sw.run_fail(&["session", "send", "mine", "--raw", "LEAK"]);
    assert!(err.contains("not running"), "{err}");
    let err = sw.run_fail(&["session", "output", "mine"]);
    assert!(err.contains("not running"), "{err}");
    sw.run(&["session", "stop", "mine"]);
    sw.run(&["rm", "mine", "-f"]);
    assert!(
        sw.raw(&["has-session", "-t", &format!("={foreign}")])
            .status
            .success()
    );
    assert_eq!(collect(&sw.socket, &r), b"");
}

#[test]
fn send_reaches_the_launched_pane_even_after_a_split() {
    let sw = Swarm::new(SwarmOpts {
        tables: RECV_TOOL,
        ..SwarmOpts::default()
    });
    let mut r = cli_receiver(&sw, "r");
    r.target = stdout_of(&sw.raw(&["display-message", "-p", "-t", &r.target, "#{pane_id}"]));
    let second = sw.base.join("second.bytes");
    let o = sw.raw(&[
        "split-window",
        "-t",
        &r.target,
        "--",
        &sw.recv.to_string_lossy(),
        &second.to_string_lossy(),
        "raw",
    ]);
    assert!(o.status.success(), "{o:?}");
    wait_receiver(&second);
    sw.run(&[
        "session",
        "send",
        "r",
        "--raw",
        "--no-enter",
        "for-the-launch-pane",
    ]);
    assert_eq!(collect(&sw.socket, &r), b"for-the-launch-pane");
}

// ============================================================================
// E. where the tmux server runs: launch_as, systemd-run, units

const FAKE_SYSTEMD_RUN: &str = r#"#!/bin/sh
[ "$1" = "--probe" ] && exit 0
dir=$(dirname "$0")
n=$(cat "$dir/count" 2>/dev/null || echo 0)
n=$((n + 1))
echo "$n" > "$dir/count"
printf '%s\0' "$@" > "$dir/call-$n"
case "$(cat "$dir/mode")" in
  fail-once)
    if [ "$n" = 1 ]; then
      echo "Failed to start transient scope unit: Unit agent-swarm-tmux-x.scope was already loaded or has a fragment file." >&2
      exit 1
    fi ;;
  fail-always)
    echo "Failed to start transient scope unit: Unit agent-swarm-tmux-x.scope was already loaded or has a fragment file." >&2
    exit 1 ;;
  unknown-assignment)
    echo "Unknown assignment: ManagedOOMPreference=avoid" >&2
    exit 1 ;;
esac
while [ $# -gt 0 ] && [ "$1" != "--" ]; do shift; done
shift
exec "$@"
"#;

/// A recording `systemd-run` first on PATH, and a runtime dir that makes
/// agent-swarm believe a user manager exists (no real bus behind it, so a
/// real `systemd-run` could not create units either).
struct FakeSystemdRun {
    dir: PathBuf,
}

impl FakeSystemdRun {
    fn install(sw: &mut Swarm, mode: &str) -> FakeSystemdRun {
        let dir = sw.base.join("fake-systemd");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("mode"), mode).unwrap();
        write_exec(&dir.join("systemd-run"), FAKE_SYSTEMD_RUN);
        let xdg = fake_runtime_dir(&sw.base);
        sw.path = format!("{}:{}", dir.display(), sw.path);
        sw.set_env
            .push(("XDG_RUNTIME_DIR".into(), xdg.to_string_lossy().into_owned()));
        sw.unset_env.push("DBUS_SESSION_BUS_ADDRESS".into());
        FakeSystemdRun { dir }
    }

    fn calls(&self) -> Vec<Vec<String>> {
        (1..)
            .map_while(|n| std::fs::read(self.dir.join(format!("call-{n}"))).ok())
            .map(|b| {
                let mut v: Vec<String> = b
                    .split(|c| *c == 0)
                    .map(|p| String::from_utf8_lossy(p).into_owned())
                    .collect();
                v.pop();
                v
            })
            .collect()
    }
}

fn unit_arg(call: &[String]) -> String {
    call.iter()
        .find_map(|a| a.strip_prefix("--unit="))
        .unwrap_or_else(|| panic!("no --unit in {call:?}"))
        .to_string()
}

#[test]
fn the_server_start_is_wrapped_in_systemd_run_once_with_the_documented_flags() {
    let mut sw = Swarm::new(SwarmOpts {
        tmux: "launch_as = \"auto\"",
        ..SwarmOpts::default()
    });
    let fake = FakeSystemdRun::install(&mut sw, "pass");
    sw.add("a", &[]);
    sw.add("b", &[]);
    sw.run(&["session", "start", "a"]);
    let calls = fake.calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let c = &calls[0];
    let unit = format!("agent-swarm-tmux-{}.scope", sw.socket);
    for flag in [
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        "--property=ManagedOOMPreference=avoid",
    ] {
        assert!(c.iter().any(|a| a == flag), "{flag} missing: {c:?}");
    }
    assert_eq!(unit_arg(c), unit);
    let sep = c.iter().position(|a| a == "--").unwrap();
    assert_eq!(
        c[sep + 1..sep + 4],
        strings(&["tmux", "-L", &sw.socket]),
        "{c:?}"
    );
    assert!(c[sep + 1..].iter().any(|a| a == "new-session"));
    // later sessions join the running server directly
    sw.run(&["session", "start", "b"]);
    assert_eq!(fake.calls().len(), 1);
    sw.wait_status("a", "idle");
    sw.wait_status("b", "idle");
    let doc = sw.doctor_check("server launch");
    assert!(doc["message"].as_str().unwrap().contains(&unit), "{doc:#}");
}

#[test]
fn a_taken_unit_name_is_retried_once_with_a_unique_name() {
    let mut sw = Swarm::new(SwarmOpts {
        tmux: "launch_as = \"scope\"",
        ..SwarmOpts::default()
    });
    let fake = FakeSystemdRun::install(&mut sw, "fail-once");
    sw.add("a", &[]);
    sw.run(&["session", "start", "a"]);
    let calls = fake.calls();
    assert_eq!(calls.len(), 2, "{calls:?}");
    let base = format!("agent-swarm-tmux-{}", sw.socket);
    assert_eq!(unit_arg(&calls[0]), format!("{base}.scope"));
    let retry = unit_arg(&calls[1]);
    let digits = retry
        .strip_prefix(&format!("{base}-"))
        .and_then(|r| r.strip_suffix(".scope"))
        .unwrap_or_else(|| panic!("{retry}"));
    assert!(
        digits.len() >= 13 && digits.chars().all(|c| c.is_ascii_digit()),
        "{retry}"
    );
    // everything but the unit name is the same
    let strip = |c: &[String]| -> Vec<String> {
        c.iter()
            .filter(|a| !a.starts_with("--unit="))
            .cloned()
            .collect()
    };
    assert_eq!(strip(&calls[0]), strip(&calls[1]));
    sw.wait_status("a", "idle");
}

#[test]
fn auto_falls_back_to_a_direct_start_when_systemd_run_keeps_failing() {
    let mut sw = Swarm::new(SwarmOpts {
        tmux: "launch_as = \"auto\"",
        ..SwarmOpts::default()
    });
    let fake = FakeSystemdRun::install(&mut sw, "fail-always");
    sw.add("a", &[]);
    sw.run(&["session", "start", "a"]);
    assert_eq!(fake.calls().len(), 2);
    let pid = sw.server_pid().expect("a server");
    assert_eq!(cgroup_of(pid), cgroup_of(std::process::id()));
    sw.wait_status("a", "idle");
}

#[test]
fn scope_mode_fails_cleanly_when_systemd_run_keeps_failing() {
    let mut sw = Swarm::new(SwarmOpts {
        tmux: "launch_as = \"scope\"",
        ..SwarmOpts::default()
    });
    let fake = FakeSystemdRun::install(&mut sw, "fail-always");
    sw.add("a", &[]);
    let err = sw.run_fail(&["session", "start", "a"]);
    assert!(err.contains("Failed to start transient scope"), "{err}");
    assert_eq!(fake.calls().len(), 2);
    let s = sw.show("a");
    assert_eq!(s["status"], "error", "{s:#}");
    assert_eq!(s["deaths"][0]["cause"], "launch_failed", "{s:#}");
    assert_eq!(sw.server_pid(), None, "no server may be left running");
}

#[test]
fn auto_falls_back_when_systemd_run_rejects_a_property() {
    let mut sw = Swarm::new(SwarmOpts {
        tmux: "launch_as = \"auto\"",
        ..SwarmOpts::default()
    });
    FakeSystemdRun::install(&mut sw, "unknown-assignment");
    sw.add("a", &[]);
    sw.run(&["session", "start", "a"]);
    assert!(sw.server_pid().is_some());
}

#[test]
fn auto_starts_directly_when_systemd_run_is_not_on_path_and_scope_mode_refuses() {
    for mode in ["auto", "scope"] {
        let tmux = format!("launch_as = \"{mode}\"");
        let mut sw = Swarm::new(SwarmOpts {
            tmux: &tmux,
            ..SwarmOpts::default()
        });
        let minbin = min_path_dir(&sw.base);
        sw.path = format!("{}:{}", sw.guard.display(), minbin.display());
        let plan = sw.doctor_check("server launch");
        let msg = plan["message"].as_str().unwrap();
        assert!(
            msg.contains("systemd-run not found in PATH"),
            "{mode}: {plan:#}"
        );
        sw.add("a", &[]);
        if mode == "auto" {
            assert!(msg.contains("falls back to direct"), "{plan:#}");
            sw.run(&["session", "start", "a"]);
            let pid = sw.server_pid().expect("a server");
            assert_eq!(cgroup_of(pid), cgroup_of(std::process::id()));
            sw.wait_status("a", "idle");
        } else {
            assert_eq!(plan["level"], "fail", "{plan:#}");
            let err = sw.run_fail(&["session", "start", "a"]);
            assert!(err.contains("systemd-run --user is not usable"), "{err}");
            let s = sw.show("a");
            assert_eq!(s["status"], "error");
            assert_eq!(s["deaths"][0]["cause"], "launch_failed");
            assert_eq!(sw.server_pid(), None);
        }
        if systemd_usable() {
            assert!(our_units(&sw.socket).is_empty(), "{mode}");
        }
    }
}

#[test]
fn an_unreachable_user_bus_falls_back_in_auto_and_fails_in_scope_mode() {
    if util::which("systemd-run").is_none() {
        eprintln!("skipped: systemd-run not installed");
        return;
    }
    for mode in ["auto", "scope"] {
        let tmux = format!("launch_as = \"{mode}\"");
        let mut sw = Swarm::new(SwarmOpts {
            tmux: &tmux,
            ..SwarmOpts::default()
        });
        // the real systemd-run, but no bus it could reach
        let xdg = fake_runtime_dir(&sw.base);
        sw.set_env
            .push(("XDG_RUNTIME_DIR".into(), xdg.to_string_lossy().into_owned()));
        sw.unset_env.push("DBUS_SESSION_BUS_ADDRESS".into());
        sw.add("a", &[]);
        if mode == "auto" {
            sw.run(&["session", "start", "a"]);
            let pid = sw.server_pid().expect("a server");
            assert_eq!(cgroup_of(pid), cgroup_of(std::process::id()));
        } else {
            let err = sw.run_fail(&["session", "start", "a"]);
            assert!(err.contains("Failed to connect"), "{err}");
            assert_eq!(sw.show("a")["deaths"][0]["cause"], "launch_failed");
            assert_eq!(sw.server_pid(), None);
        }
        if systemd_usable() {
            assert!(our_units(&sw.socket).is_empty(), "{mode}");
        }
    }
}

#[test]
fn auto_mode_puts_the_server_in_its_own_scope_which_goes_away_with_it() {
    if !systemd_usable() {
        eprintln!("skipped: systemd-run --user is not usable here");
        return;
    }
    let sw = Swarm::new(SwarmOpts {
        tmux: "launch_as = \"auto\"",
        ..SwarmOpts::default()
    });
    sw.add("a", &[]);
    sw.run(&["session", "start", "a"]);
    let unit = format!("agent-swarm-tmux-{}.scope", sw.socket);
    let pid = sw.server_pid().unwrap();
    assert!(
        cgroup_of(pid).ends_with(&format!("/{unit}")),
        "{}",
        cgroup_of(pid)
    );
    let plan = sw.doctor_check("server launch");
    assert!(
        plan["message"]
            .as_str()
            .unwrap()
            .contains("launch_as = \"auto\""),
        "{plan:#}"
    );
    assert_eq!(our_units(&sw.socket), vec![unit]);
    assert!(sw.raw(&["kill-server"]).status.success());
    wait_no_units(&sw.socket);
}

/// Holds a unit name with a real scope until dropped.
struct Occupier(std::process::Child);

impl Drop for Occupier {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn unit_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["--user", "show", "-p", "ActiveState", "--value", unit])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "active")
}

#[test]
fn a_real_unit_name_collision_is_retried_and_no_unit_is_left_behind() {
    if !systemd_usable() {
        eprintln!("skipped: systemd-run --user is not usable here");
        return;
    }
    let sw = Swarm::new(SwarmOpts {
        tmux: "launch_as = \"scope\"",
        ..SwarmOpts::default()
    });
    let base = format!("agent-swarm-tmux-{}", sw.socket);
    let unit = format!("{base}.scope");
    let occupier = Occupier(
        Command::new("systemd-run")
            .args([
                "--user",
                "--scope",
                "--quiet",
                "--collect",
                &format!("--unit={unit}"),
                "--",
                "sleep",
                "300",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    wait_until("the occupying scope", secs(15), || {
        unit_active(&unit).then_some(())
    });
    sw.add("a", &[]);
    sw.run(&["session", "start", "a"]);
    let pid = sw.server_pid().unwrap();
    let cg = cgroup_of(pid);
    let server_unit = systemd::unit_of_cgroup(&cg);
    let digits = server_unit
        .strip_prefix(&format!("{base}-"))
        .and_then(|r| r.strip_suffix(".scope"))
        .unwrap_or_else(|| panic!("server in {cg}"));
    assert!(digits.chars().all(|c| c.is_ascii_digit()), "{server_unit}");
    // the launch facts name the unit really used
    wait_until("launch facts", secs(10), || {
        (sw.show("a")["launch_server_unit"] == server_unit.as_str()).then_some(())
    });
    drop(occupier);
    assert!(sw.raw(&["kill-server"]).status.success());
    wait_no_units(&sw.socket);
}

// ============================================================================
// F. gc

fn mkfile(p: &Path, text: &str) {
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

fn report_names(v: &Value) -> BTreeSet<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|p| {
            Path::new(p.as_str().unwrap())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        })
        .collect()
}

/// Every file under `dir` with its contents (symlinks not followed).
fn tree(dir: &Path) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap() {
            let p = e.unwrap().path();
            let ft = std::fs::symlink_metadata(&p).unwrap().file_type();
            if ft.is_dir() {
                stack.push(p);
            } else if ft.is_file() {
                let text = std::fs::read_to_string(&p).unwrap_or_default();
                out.push((p, text));
            }
        }
    }
    out.sort();
    out
}

#[test]
fn gc_removes_orphans_keeps_every_known_session_and_never_follows_symlinks() {
    let sw = Swarm::new(SwarmOpts::default());
    let rt = sw.data.join("runtime");
    let live = sw.add("live", &["-c", "claude"]);
    sw.run(&["session", "start", "live"]);
    sw.wait_dump(&live);
    let stopped = sw.add("stopped", &["-c", "claude"]);
    sw.run(&["session", "start", "stopped"]);
    sw.wait_dump(&stopped);
    sw.run(&["session", "stop", "stopped"]);
    let archived = sw.add("archived", &[]);
    sw.run(&["session", "archive", "archived"]);
    mkfile(&rt.join(&archived).join("note.txt"), "archived");
    let never = sw.add("never", &[]);
    mkfile(&rt.join(&never).join("note.txt"), "never started");
    // victims outside the runtime dir
    let outside = sw.base.join("outside");
    mkfile(&outside.join("victim-a/a.txt"), "a");
    mkfile(&outside.join("victim-a/sub/b.txt"), "b");
    mkfile(&outside.join("victim-b/c.txt"), "c");
    mkfile(&outside.join("victim-file.txt"), "f");
    // orphans, some of them pointing out of the runtime dir
    mkfile(&rt.join("orphan-dir/identity.md"), "stale");
    mkfile(&rt.join("orphan-dir/nested/deep.txt"), "deep");
    std::os::unix::fs::symlink(outside.join("victim-a"), rt.join("orphan-dir/escape")).unwrap();
    std::os::unix::fs::symlink(outside.join("victim-b"), rt.join("orphan-link")).unwrap();
    std::os::unix::fs::symlink(outside.join("victim-file.txt"), rt.join("orphan-file-link"))
        .unwrap();
    std::os::unix::fs::symlink(outside.join("nowhere"), rt.join("dangling")).unwrap();
    mkfile(&rt.join("stray-file"), "stray");
    let orphans = BTreeSet::from(
        [
            "orphan-dir",
            "orphan-link",
            "orphan-file-link",
            "dangling",
            "stray-file",
        ]
        .map(str::to_string),
    );
    let known_before: Vec<_> = [&live, &stopped, &archived, &never]
        .iter()
        .map(|id| tree(&rt.join(id)))
        .collect();
    assert!(known_before.iter().all(|t| !t.is_empty()));
    let outside_before = tree(&outside);

    let dry = sw.json(&["gc", "--dry-run"]);
    assert_eq!(report_names(&dry["runtime_dirs"]), orphans, "{dry:#}");
    assert_eq!(dry["dry_run"], true);
    for o in &orphans {
        assert!(
            std::fs::symlink_metadata(rt.join(o)).is_ok(),
            "dry run removed {o}"
        );
    }

    let r = sw.json(&["gc"]);
    assert_eq!(report_names(&r["runtime_dirs"]), orphans, "{r:#}");
    assert_eq!(r["errors"], json!([]), "{r:#}");
    for o in &orphans {
        assert!(
            std::fs::symlink_metadata(rt.join(o)).is_err(),
            "{o} survived"
        );
    }
    assert_eq!(tree(&outside), outside_before, "gc followed a symlink out");
    let known_after: Vec<_> = [&live, &stopped, &archived, &never]
        .iter()
        .map(|id| tree(&rt.join(id)))
        .collect();
    assert_eq!(
        known_after, known_before,
        "gc touched a known session's files"
    );
    assert!(sw.data.join("agent-swarm.db").exists());
    assert!(sw.data.join("tmux.conf").exists());
    assert!(sw.tmux().has_session(&sw.tmux_name("live")).unwrap());
}

#[test]
fn gc_reports_an_unremovable_orphan_and_still_removes_the_others() {
    if uid() == 0 {
        eprintln!("skipped: root can remove anything");
        return;
    }
    let sw = Swarm::new(SwarmOpts::default());
    let rt = sw.data.join("runtime");
    mkfile(&rt.join("orphan-ro/locked/file.txt"), "x");
    mkfile(&rt.join("orphan-ok/file.txt"), "y");
    let locked = rt.join("orphan-ro/locked");
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();
    let r = sw.json(&["gc"]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    let errors = r["errors"].as_array().unwrap();
    assert_eq!(errors.len(), 1, "{r:#}");
    assert!(errors[0].as_str().unwrap().contains("orphan-ro"), "{r:#}");
    assert!(!rt.join("orphan-ok").exists());
    assert!(rt.join("orphan-ro").exists());
}

#[test]
fn startup_gc_also_removes_orphan_symlinks_without_following_them_and_is_rate_limited() {
    let sw = Swarm::new(SwarmOpts::default());
    let rt = sw.data.join("runtime");
    std::fs::create_dir_all(&rt).unwrap();
    let outside = sw.base.join("outside");
    mkfile(&outside.join("victim/keep.txt"), "keep");
    std::os::unix::fs::symlink(outside.join("victim"), rt.join("orphan-link")).unwrap();
    sw.run(&["status"]);
    assert!(std::fs::symlink_metadata(rt.join("orphan-link")).is_err());
    assert_eq!(
        std::fs::read_to_string(outside.join("victim/keep.txt")).unwrap(),
        "keep"
    );
    // the cheap gc runs at most once an hour
    mkfile(&rt.join("later-orphan/x"), "x");
    sw.run(&["status"]);
    assert!(rt.join("later-orphan").exists());
}

#[test]
fn gc_deletes_only_our_leftover_paste_buffers_and_orphan_sessions() {
    let sw = Swarm::new(SwarmOpts::default());
    sw.add("real", &[]);
    sw.run(&["session", "start", "real"]);
    let real = sw.tmux_name("real");
    let t = sw.tmux();
    // a send whose target vanished leaves its paste buffer behind
    let err = t
        .send_text("as-000000000000", "lost", true, Duration::ZERO)
        .unwrap_err();
    assert!(matches!(err, TmuxError::SessionNotFound(_)), "{err}");
    let leaked: Vec<String> = t
        .list_buffers()
        .unwrap()
        .into_iter()
        .filter(|b| b.starts_with("as-send-"))
        .collect();
    assert_eq!(leaked.len(), 1, "{leaked:?}");
    for (name, data) in [
        ("as-send-1-2", "x"),
        ("as-sendx", "keep"),
        ("user-buffer", "keep"),
    ] {
        assert!(sw.raw(&["set-buffer", "-b", name, data]).status.success());
    }
    for s in ["as-deadbeef0000", "asx-foreign", "keepme"] {
        assert!(
            sw.raw(&["new-session", "-d", "-s", s, "sleep", "600"])
                .status
                .success()
        );
    }
    let want_bufs = BTreeSet::from([leaked[0].clone(), "as-send-1-2".to_string()]);
    let set = |v: &Value| -> BTreeSet<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|x| x.as_str().unwrap().to_string())
            .collect()
    };
    let dry = sw.json(&["gc", "--dry-run"]);
    assert_eq!(set(&dry["tmux_buffers"]), want_bufs, "{dry:#}");
    assert_eq!(
        set(&dry["tmux_sessions"]),
        BTreeSet::from(["as-deadbeef0000".to_string()])
    );
    assert_eq!(t.list_buffers().unwrap().len(), 4);
    let r = sw.json(&["gc"]);
    assert_eq!(set(&r["tmux_buffers"]), want_bufs, "{r:#}");
    assert_eq!(
        set(&r["tmux_sessions"]),
        BTreeSet::from(["as-deadbeef0000".to_string()])
    );
    let left: BTreeSet<String> = t.list_buffers().unwrap().into_iter().collect();
    assert_eq!(
        left,
        BTreeSet::from(["as-sendx".to_string(), "user-buffer".to_string()])
    );
    let names: BTreeSet<String> = t.list_session_names().unwrap().into_iter().collect();
    assert_eq!(
        names,
        BTreeSet::from([real, "asx-foreign".to_string(), "keepme".to_string()])
    );
}
