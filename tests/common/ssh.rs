//! SSH test fixtures (`docs/multi-machine.md` section 9). Include with
//! `#[path = "common/ssh.rs"] mod ssh_fixture;` next to `mod common;`.
//!
//! * [`FakeSsh`]: a script that takes ssh's argument forms, keeps "the
//!   connection is open" as the control path file, and runs the remote
//!   command with `sh -c` in the environment of a second private
//!   installation. Fast, no network.
//! * [`SshServer`]: a private OpenSSH server run as the test user, with
//!   its own host key, user key, `authorized_keys` and client `ssh_config`
//!   (passed with `-F`; the user's `~/.ssh` is never read). No daemon and
//!   no port: the client's `ProxyCommand` runs `sshd -i` for each
//!   connection, over a pipe, so no TCP connection is made.
//!   [`SshServer::start`] returns `None` (the test skips itself) when
//!   `sshd`, `ssh` or `ssh-keygen` is missing or `sshd` rejects the
//!   configuration.
//!
//! The "remote" agent-swarm is [`remote_wrapper`]: a script that sets the
//! second installation's `AGENT_SWARM_*` variables and runs the test
//! binary. Every SSH connection opened by a test belongs to a runtime
//! directory made by [`ShortDir`] (control paths must be short).
#![allow(dead_code, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use agent_swarm::core::config::SshConfig;

use crate::common::{BIN, Env, guarded_path};

static SEQ: AtomicUsize = AtomicUsize::new(0);

/// POSIX `sh` single quoting.
pub fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Write an executable script and wait until it can be run (ETXTBSY while
/// another test thread forks): every script here answers `--probe`.
pub fn write_script(path: &Path, text: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        match Command::new(path)
            .arg("--probe")
            .stdin(Stdio::null())
            .output()
        {
            Ok(o) if o.status.success() => return,
            Ok(o) => panic!("probe of {} failed: {o:?}", path.display()),
            Err(e) if e.raw_os_error() == Some(26) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => panic!("probe of {}: {e}", path.display()),
        }
    }
    panic!("could not execute {}", path.display());
}

/// A private (0700) directory directly under `/tmp` with a short unique
/// name, removed with everything in it on drop. Runtime dirs live here:
/// `std::env::temp_dir()` can be too long for a socket address.
pub struct ShortDir {
    path: PathBuf,
}

impl ShortDir {
    pub fn new() -> ShortDir {
        use std::os::unix::fs::DirBuilderExt;
        loop {
            let n = SEQ.fetch_add(1, Ordering::SeqCst);
            let path = PathBuf::from(format!("/tmp/as{}-{n}", std::process::id()));
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                    return ShortDir { path };
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("creating {}: {e}", path.display()),
            }
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for ShortDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Write the "remote" agent-swarm at `path`: it runs the test binary with
/// `remote`'s private directories, socket and `HOME`, whatever the
/// environment it is started in (an sshd session has the real `HOME`).
/// It also carries the test run's [`profile_file`] there.
pub fn remote_wrapper(remote: &Env, path: &Path) {
    remote_wrapper_running(remote, path, Path::new(BIN));
}

/// Where a coverage build writes its profile: the test run's
/// `LLVM_PROFILE_FILE`, made absolute, or LLVM's default name in the test
/// run's directory. An sshd session starts with an empty environment in
/// the real home directory; without this, every coverage run of the
/// tests over the private server left `default_*.profraw` files in `~`.
/// A build without coverage ignores the variable.
fn profile_file() -> PathBuf {
    let run_dir = std::env::current_dir().unwrap();
    match std::env::var_os("LLVM_PROFILE_FILE").filter(|v| !v.is_empty()) {
        Some(own) => run_dir.join(own),
        None => run_dir.join("default_%m_%p.profraw"),
    }
}

/// [`remote_wrapper`] that runs `bin` in place of the test binary.
pub fn remote_wrapper_running(remote: &Env, path: &Path, bin: &Path) {
    let r = remote.root.path();
    let text = format!(
        "#!/bin/sh\n\
         [ \"$1\" = \"--probe\" ] && exit 0\n\
         AGENT_SWARM_CONFIG_DIR={config}; AGENT_SWARM_DATA_DIR={data}\n\
         AGENT_SWARM_CACHE_DIR={cache}; AGENT_SWARM_RUNTIME_DIR={run}\n\
         AGENT_SWARM_SOCKET={socket}; HOME={home}; PATH={path}\n\
         export AGENT_SWARM_CONFIG_DIR AGENT_SWARM_DATA_DIR AGENT_SWARM_CACHE_DIR \
         AGENT_SWARM_RUNTIME_DIR AGENT_SWARM_SOCKET HOME PATH\n\
         export NO_COLOR=1 SHELL=/bin/sh LLVM_PROFILE_FILE={profile}\n\
         unset AGENT_SWARM_SESSION_ID AGENT_SWARM_BIN AGENT_SWARM_LOG TMUX TMUX_PANE \
         XDG_CONFIG_HOME XDG_DATA_HOME XDG_CACHE_HOME\n\
         exec {bin} \"$@\"\n",
        config = q(&r.join("config").to_string_lossy()),
        data = q(&remote.data_dir().to_string_lossy()),
        cache = q(&r.join("cache").to_string_lossy()),
        run = q(&remote.runtime.to_string_lossy()),
        socket = q(&remote.socket),
        home = q(&r.join("home").to_string_lossy()),
        path = q(&guarded_path()),
        bin = q(&bin.to_string_lossy()),
        profile = q(&profile_file().to_string_lossy()),
    );
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    write_script(path, &text);
}

/// The fake `ssh` (section 9.1). The connection of a control path is open
/// while that file exists and does not say `stale`. Like ssh without `-f`,
/// an opener that finds the control path taken (a stale file too) says
/// "already exists, disabling multiplexing" and stays until killed (every
/// such wait ends by itself after about 60 s, exit 255, so that a fake whose
/// test died does not run on). Switch
/// files in [`FakeSsh::dir`]: `hang` (every call stays until killed; with
/// a destination in it, only calls to that one; [`FakeSsh::set_to`]),
/// `race-open` and `race-gone` (the next opener finds the socket taken by
/// another connection, which is open, or gone again), `refuse-session`
/// (the connection is open but every command is refused a session, as
/// when the machine's `MaxSessions` is used up), `noise` (a line on stdout
/// before the remote command runs), `refuse` (opening fails with
/// "Permission denied"), `slow-exit` (`-O exit` answers before the
/// connection is gone, which takes 400 ms), `exit-leaves-stale` (`-O exit`
/// answers and leaves a stale socket), `exit-reopens` (`-O exit` closes
/// the connection and a new one, another connect's, is at once at the same
/// path: a new file that says `reopened`), `exit-fails` (`-O exit` fails
/// and the connection stays), `check-sigint` (every `-O check` is ended by a
/// signal, like one that got the terminal's Ctrl-C; SIGKILL, which a test
/// run cannot have ignored) and `check-sigint-once` (the next one is, and
/// the switch goes). `check-then-gone`: the next `-O check` that finds
/// the connection open says so and then removes its socket file, as when
/// the connection ends by itself right after a check (the switch goes).
/// `login-shell` ([`FakeSsh::set_to`] with a program's path) makes that
/// program the remote login shell: it gets `-c <command line>`.
/// `hang-run`: every command call (no `-O`, not an opener) stays until
/// killed, while `-O check` still answers.
/// Direct logins (no shared connection, as `host setup` makes them):
/// `unreachable` fails them with "Connection refused"; `changed-hostkey`
/// with ssh's "REMOTE HOST IDENTIFICATION HAS CHANGED" warning;
/// `unknown-hostkey` fails one that may ask nothing (`BatchMode=yes`) with
/// "Host key verification failed" until one that may ask ran (that one
/// accepts the key, unless `hostkey-reject`: declined at ssh's question).
/// Like ssh, the first `StrictHostKeyChecking` counts: `accept-new` and
/// `no` take an unknown key without asking (`no` also logs in past a
/// changed one), `yes` never takes one. `PreferredAuthentications=none`
/// ends a login after the host key (no session, as with ssh).
/// `refuse-key`: one that may ask nothing is refused ("Permission
/// denied") while the remote home has no `.ssh/authorized_keys`;
/// `refuse-batch`: always (a key with a passphrase no agent holds). One
/// that may ask gets in (as with a password). Every direct login is
/// logged to `direct` ([`FakeSsh::direct`]).
/// `slow-connect` (for `tests/hosts_fake.rs`; see [`FakeSsh::slow_connect`])
/// makes opening a connection take the tenths of a second written in it,
/// and logs `begin <dest>` / `end <dest>` to `connects`
/// ([`FakeSsh::connects`]). Like ssh, the first value of a
/// repeated `-o` option wins, and stdin is read (and forwarded to the
/// command) whether or not the command reads it. Each call's arguments are
/// appended to `calls`. Added for `host install` and `doctor`: `-V` prints a
/// version line (on stderr, like ssh), and the file `remote-path` (see
/// [`FakeSsh::set_remote_path`]) is the remote command's `PATH`; without it
/// the command gets the caller's `PATH` without the directories under the
/// real home (no real `~/.local/bin` or `~/.cargo/bin`). A command that
/// names those, or a `remote-path` that holds them, is refused (exit 254):
/// no test reaches the real installation through this fake.
pub struct FakeSsh {
    pub dir: tempfile::TempDir,
    /// The script, for `[ssh] binary`.
    pub binary: PathBuf,
    /// `<remote home>/bin/agent-swarm`, also reachable as
    /// `~/bin/agent-swarm` through this fake.
    pub remote_bin: PathBuf,
}

const FAKE_SSH: &str = r#"
[ "$1" = "--probe" ] && exit 0
[ "$1" = "-V" ] && { echo "OpenSSH_fake, test fixture" >&2; exit 0; }
printf '%s\n' "$*" >> "$dir/calls"
cp=""; master=""; batch=""; shk=""; pref=""; op=""; opt=""; tty=no
while [ $# -gt 0 ]; do
  case "$1" in
    -o) opt=$2; shift 2 ;;
    -O) op=$2; shift 2; continue ;;
    -F) shift 2; continue ;;
    # like ssh: a terminal there with `-tt`, with `-t` only when this
    # side's stdin is one
    -tt) tty=yes; shift; continue ;;
    -t) [ -t 0 ] && tty=yes; shift; continue ;;
    -N|-T) shift; continue ;;
    --) shift; break ;;
    -*) echo "fake ssh: unexpected option $1" >&2; exit 254 ;;
    *) break ;;
  esac
  # like ssh: the first value of an option wins
  case "$opt" in
    ControlPath=*) [ -n "$cp" ] || cp=${opt#ControlPath=} ;;
    ControlMaster=*) [ -n "$master" ] || master=${opt#ControlMaster=} ;;
    BatchMode=*) [ -n "$batch" ] || batch=${opt#BatchMode=} ;;
    StrictHostKeyChecking=*) [ -n "$shk" ] || shk=${opt#StrictHostKeyChecking=} ;;
    PreferredAuthentications=*) [ -n "$pref" ] || pref=${opt#PreferredAuthentications=} ;;
  esac
done
[ $# -ge 1 ] || { echo "fake ssh: no destination" >&2; exit 254; }
dest=$1; shift
# Stay until killed, at most about 60 s (then 255), so that a fake whose
# test died does not run on: a loop in this process, not `exec sleep`, so
# that it stays findable by its command line and a kill leaves nothing
# running.
stay() {
  n=0
  while [ "$n" -lt 600 ]; do sleep 0.1; n=$((n + 1)); done
  echo "fake ssh: gave up waiting" >&2; exit 255
}
# `hang`: every call (or, when the file names a destination, every call
# to it) stays
if [ -e "$dir/hang" ]; then
  only=$(cat "$dir/hang")
  if [ -z "$only" ] || [ "$only" = "$dest" ]; then
    stay
  fi
fi
# `hang-run`: every command call stays; control commands answer
if [ -e "$dir/hang-run" ] && [ -z "$op" ] && [ "$master" != yes ]; then stay; fi
is_open() { [ -f "$cp" ] && [ "$(cat "$cp")" != stale ]; }
# Like ssh: with ControlMaster `yes` or `ask` a `-O` command ignores the
# control socket and logs in by itself; recorded in `logins`
# ([`FakeSsh::logins`]) and failed as the guard would stop it.
if [ -n "$op" ] && { [ "$master" = yes ] || [ "$master" = ask ]; }; then
  echo "-O $op $dest" >> "$dir/logins"
  echo "Connection closed by UNKNOWN port 65535" >&2; exit 255
fi
case "${op:-}" in
  check)
    # ended by a signal, like a check that got the terminal's Ctrl-C
    # (SIGKILL: a test run started with SIGINT ignored passes that on)
    [ -e "$dir/check-sigint-once" ] && { rm -f "$dir/check-sigint-once"; kill -KILL $$; sleep 5; }
    [ -e "$dir/check-sigint" ] && { kill -KILL $$; sleep 5; }
    if is_open; then
      [ -e "$dir/check-then-gone" ] && { rm -f "$dir/check-then-gone" "$cp"; }
      echo "Master running (pid=$$)" >&2; exit 0
    fi
    if [ -e "$cp" ]; then echo "Control socket connect($cp): Connection refused" >&2; exit 255; fi
    echo "Control socket connect($cp): No such file or directory" >&2; exit 255 ;;
  exit)
    if is_open; then
      [ -e "$dir/exit-fails" ] && { echo "fake: exit request failed" >&2; exit 255; }
      if [ -e "$dir/slow-exit" ]; then
        # answers at once, the connection goes a moment later
        (sleep 0.4; rm -f "$cp") >/dev/null 2>&1 </dev/null &
      elif [ -e "$dir/exit-leaves-stale" ]; then
        echo stale > "$cp"
      elif [ -e "$dir/exit-reopens" ]; then
        # gone, and another connect's new connection at once in its place
        rm -f "$cp"; echo reopened > "$cp"
      else
        rm -f "$cp"
      fi
      echo "Exit request sent." >&2; exit 0
    fi
    echo "Control socket connect($cp): No such file or directory" >&2; exit 255 ;;
  "") ;;
  *) echo "fake ssh: unknown -O $op" >&2; exit 254 ;;
esac
if [ "$master" = yes ]; then
  [ -e "$dir/refuse" ] && { echo "fake@$dest: Permission denied (publickey)." >&2; exit 255; }
  if [ -e "$dir/slow-connect" ]; then
    # a login that takes a while (a key touch): tenths of a second in the
    # file; short sleeps, so a killed opener leaves nothing behind for long
    echo "begin $dest" >> "$dir/connects"
    n=$(cat "$dir/slow-connect"); i=0
    while [ "$i" -lt "${n:-0}" ]; do sleep 0.1; i=$((i+1)); done
    echo "end $dest" >> "$dir/connects"
  fi
  # `race-open`: another opener takes the socket just before this one
  # binds it; `race-gone`: it did, and that connection is gone again
  if [ -e "$dir/race-open" ]; then rm -f "$dir/race-open"; echo open > "$cp"; fi
  if [ -e "$dir/race-gone" ]; then
    rm -f "$dir/race-gone"
    echo "ControlSocket $cp already exists, disabling multiplexing" >&2
    stay
  fi
  # like ssh without -f: a socket file that is there already (stale or
  # not) is not replaced; the client stays in the foreground until killed
  if [ -e "$cp" ]; then
    echo "ControlSocket $cp already exists, disabling multiplexing" >&2
    stay
  fi
  echo open > "$cp"; exit 0
fi
# A direct login (`host setup`), logged to `direct` first: `unreachable`
# fails as a closed port does; `changed-hostkey` as a host key that is not
# the known one (like ssh, `StrictHostKeyChecking no` logs in past it);
# `unknown-hostkey` until a login that may ask (no BatchMode) has
# "accepted" it (with `hostkey-reject` that login is declined at ssh's
# question), or one with `StrictHostKeyChecking accept-new` or `no` took
# it without asking; `PreferredAuthentications=none` then ends the login
# (no session); `refuse-key` until the remote has an authorized_keys file,
# `refuse-batch` always (a login that may ask gets in: the password)
if [ "$cp" = none ]; then
  kind=ask; [ "$batch" = yes ] && kind=yes; [ "$pref" = none ] && kind=hostkey
  echo "$kind $*" >> "$dir/direct"
  if [ -e "$dir/unreachable" ]; then
    echo "ssh: connect to host $dest port 22: Connection refused" >&2; exit 255
  fi
  if [ -e "$dir/changed-hostkey" ]; then
    echo "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@" >&2
    echo "@    WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!     @" >&2
    echo "@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@@" >&2
    if [ "$shk" != no ]; then echo "Host key verification failed." >&2; exit 255; fi
    echo "Password authentication is disabled to avoid man-in-the-middle attacks." >&2
  fi
  if [ -e "$dir/unknown-hostkey" ] && [ ! -e "$dir/hostkey-accepted" ]; then
    case "${shk:-ask}" in
      accept-new|no) ;;
      *)
        if [ "$batch" = yes ] || [ "$shk" = yes ] || [ -e "$dir/hostkey-reject" ]; then
          echo "No ED25519 host key is known for $dest and you have requested strict checking." >&2
          echo "Host key verification failed." >&2; exit 255
        fi ;;
    esac
    : > "$dir/hostkey-accepted"
    echo "Warning: Permanently added '$dest' (ED25519) to the list of known hosts." >&2
  fi
  if [ "$pref" = none ]; then
    echo "$dest: Permission denied (publickey,password)." >&2; exit 255
  fi
  if [ "$batch" = yes ] && { [ -e "$dir/refuse-batch" ] || \
     { [ -e "$dir/refuse-key" ] && [ ! -s "$remote_home/.ssh/authorized_keys" ]; }; }; then
    echo "$dest: Permission denied (publickey,keyboard-interactive)." >&2; exit 255
  fi
fi
if [ "$cp" != none ] && ! is_open; then
  # the guard: never a login
  echo "Connection closed by UNKNOWN port 65535" >&2; exit 255
fi
if [ -e "$dir/refuse-session" ]; then
  # the machine's MaxSessions is used up (texts of OpenSSH 10.6p1)
  echo "mux_client_request_session: session request failed: Session open refused by peer" >&2
  echo "Connection closed by UNKNOWN port 65535" >&2; exit 255
fi
[ -e "$dir/noise" ] && echo "Welcome to the fake remote!"
HOME=$remote_home; export HOME
if [ -e "$dir/remote-path" ]; then PATH=$(cat "$dir/remote-path"); else PATH=$safe_path; fi
export PATH
if [ -n "$real_home" ]; then
  case "$*:$PATH" in
    *"$real_home/.local/"*|*"$real_home/.cargo/"*)
      echo "fake ssh: refusing a command that reaches the real installation under $real_home" >&2
      exit 254 ;;
  esac
fi
cd "$HOME" || exit 255
# `login-shell`: the remote login shell is the program named in that file
# (it gets `-c <command line>`, and stdin as it is)
if [ -e "$dir/login-shell" ]; then ls=$(cat "$dir/login-shell"); exec "$ls" -c "$*"; fi
# Like ssh: stdin is read (and forwarded) whether or not the command reads
# it. With a terminal there (`-tt`, or `-t` at a terminal) the command's
# stderr goes where its stdout goes, never to the client's stderr, also
# over pipes; the fake's own messages above are the client's and stay on
# stderr. Without one stderr stays apart. A terminal on this side's stdin
# is left to the command as it is (the forwarding below would read from
# it in the background); this side's stdout and stderr stay apart then.
[ "$tty" = yes ] && exec /bin/sh -c "$*" 2>&1
[ -t 0 ] && exec /bin/sh -c "$*"
fifo="$dir/stdin.$$"
rm -f "$fifo"; mkfifo "$fifo" || exit 255
exec 3<&0
cat <&3 >"$fifo" 3<&- &
feeder=$!
exec 3<&- 0</dev/null
/bin/sh -c "$*" <"$fifo"
rc=$?
kill "$feeder" 2>/dev/null
rm -f "$fifo"
exit $rc
"#;

impl FakeSsh {
    /// A fake ssh whose remote is `remote` (its wrapper is written to
    /// `<remote home>/bin/agent-swarm`).
    pub fn new(remote: &Env) -> FakeSsh {
        let dir = tempfile::Builder::new()
            .prefix("agent-swarm-fake-ssh-")
            .tempdir()
            .unwrap();
        let home = remote.root.path().join("home");
        let remote_bin = home.join("bin/agent-swarm");
        remote_wrapper(remote, &remote_bin);
        let binary = dir.path().join("ssh");
        // The real installation is never reached through this fake: the
        // remote command's default `PATH` is the caller's without the
        // directories under the real home (`~/.local/bin`, `~/.cargo/bin`),
        // and a command that names those is refused.
        let real_home = std::env::var("HOME")
            .ok()
            .filter(|h| h.starts_with('/') && !h.trim_end_matches('/').is_empty())
            .map(|h| h.trim_end_matches('/').to_string())
            .unwrap_or_default();
        let safe_path: Vec<String> =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .map(|d| d.to_string_lossy().into_owned())
                .filter(|d| real_home.is_empty() || !d.starts_with(&format!("{real_home}/")))
                .collect();
        write_script(
            &binary,
            &format!(
                "#!/bin/sh\ndir={}\nremote_home={}\nreal_home={}\nsafe_path={}\n{FAKE_SSH}",
                q(&dir.path().to_string_lossy()),
                q(&home.to_string_lossy()),
                q(&real_home),
                q(&safe_path.join(":"))
            ),
        );
        std::fs::write(
            dir.path().join("ssh_config"),
            "# private, unused by the fake\n",
        )
        .unwrap();
        FakeSsh {
            dir,
            binary,
            remote_bin,
        }
    }

    /// A switch file with `text` in it (`hang` with a destination).
    pub fn set_to(&self, switch: &str, text: &str) {
        std::fs::write(self.dir.path().join(switch), text).unwrap();
    }

    /// Turn a switch file on or off (`hang`, `noise`, `refuse`,
    /// `slow-exit`, `exit-leaves-stale`, `exit-reopens`, `exit-fails`, `check-sigint`,
    /// `check-sigint-once`, `check-then-gone`, `race-open`, `race-gone`,
    /// `refuse-session`).
    pub fn set(&self, switch: &str, on: bool) {
        let p = self.dir.path().join(switch);
        if on {
            std::fs::write(p, "").unwrap();
        } else {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Opening a connection takes `tenths` tenths of a second (0: the
    /// switch is off); see [`FakeSsh::connects`].
    pub fn slow_connect(&self, tenths: u32) {
        let p = self.dir.path().join("slow-connect");
        if tenths == 0 {
            let _ = std::fs::remove_file(p);
        } else {
            std::fs::write(p, tenths.to_string()).unwrap();
        }
    }

    /// `begin <dest>` and `end <dest>` of every connection opened while
    /// `slow-connect` was on, in order.
    pub fn connects(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("connects"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The remote command's `PATH` from now on (`None`: the caller's
    /// again). Tests that let the remote shell look a program up by name
    /// must set one that holds no directory of the real home.
    pub fn set_remote_path(&self, path: Option<&str>) {
        let p = self.dir.path().join("remote-path");
        match path {
            Some(v) => std::fs::write(p, v).unwrap(),
            None => {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    /// `-O <op> <dest>` of every control command that would have logged
    /// in by itself (its effective ControlMaster was `yes` or `ask`).
    pub fn logins(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("logins"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Every direct login (no shared connection): `yes ` (it could ask
    /// nothing), `hostkey ` (it only checks the host key:
    /// `PreferredAuthentications=none`) or `ask `, then the command line.
    pub fn direct(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("direct"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The arguments of every call so far, one line each.
    pub fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.path().join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// `[ssh]` using this fake, with `-F <private ssh_config>`.
    pub fn ssh_config(&self, command_timeout_ms: u64) -> SshConfig {
        SshConfig {
            binary: self.binary.to_string_lossy().into_owned(),
            args: vec![
                "-F".into(),
                self.dir
                    .path()
                    .join("ssh_config")
                    .to_string_lossy()
                    .into_owned(),
            ],
            command_timeout_ms,
            connect_timeout_ms: 5_000,
            idle_exit_s: 60,
            // The switches of this fake act on single ssh calls: the tests
            // that use them are about calls made one by one. The channel
            // has its own tests, which turn it on.
            channel: false,
        }
    }

    /// The same as config text (`[ssh]` plus `[hosts.<name>]`), for a
    /// viewer [`Env`] that runs the binary.
    pub fn config_toml(&self, host: &str, bin: &str) -> String {
        let cfg = self.ssh_config(10_000);
        format!(
            "[ssh]\nbinary = {:?}\nargs = [{:?}, {:?}]\ncommand_timeout_ms = 10000\n\
             channel = false\n[hosts.{host}]\nbin = {bin:?}\n",
            cfg.binary, cfg.args[0], cfg.args[1]
        )
    }
}

/// Find an executable by name on PATH or in the usual sbin directories
/// (an absolute path: it is written into config files).
fn find(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .chain(["/usr/sbin".into(), "/usr/bin".into(), "/sbin".into()])
        .filter(|d: &PathBuf| d.is_absolute())
        .map(|d: PathBuf| d.join(name))
        .find(|p| p.is_file())
}

/// A local port nothing used a moment ago: bound and released at once
/// (binding sends nothing; nothing here ever connects).
pub fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A process told apart from a later one with the same pid: its start
/// time (`/proc/<pid>/stat`, field 22).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub start: String,
}

/// The fields of `/proc/<pid>/stat` after the command name: `[0]` is the
/// state, `[1]` the parent pid, `[19]` the start time.
fn stat_fields(pid: u32) -> Option<Vec<String>> {
    let s = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let rest = &s[s.rfind(')')? + 1..];
    Some(rest.split_whitespace().map(str::to_string).collect())
}

impl Proc {
    pub fn of(pid: u32) -> Option<Proc> {
        let f = stat_fields(pid)?;
        Some(Proc {
            pid,
            start: f.get(19)?.clone(),
        })
    }

    /// Still this process (not gone, not a zombie, not a new one with
    /// its pid).
    pub fn alive(&self) -> bool {
        stat_fields(self.pid)
            .is_some_and(|f| f.first().is_some_and(|s| s != "Z") && f.get(19) == Some(&self.start))
    }

    fn signal(&self, sig: rustix::process::Signal) {
        if !self.alive() {
            return;
        }
        if let Some(pid) = i32::try_from(self.pid)
            .ok()
            .and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process(pid, sig);
        }
    }
}

/// Every process with its parent pid.
fn all_processes() -> Vec<(u32, u32)> {
    let Ok(dir) = std::fs::read_dir("/proc") else {
        return Vec::new();
    };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter_map(|pid| Some((pid, stat_fields(pid)?.get(1)?.parse().ok()?)))
        .collect()
}

/// `roots` (those still alive) and all their descendants.
fn with_descendants(roots: &[Proc]) -> Vec<Proc> {
    let alive: Vec<Proc> = roots.iter().filter(|p| p.alive()).cloned().collect();
    descendants(&alive, &all_processes(), read_stat)
}

/// What one read of `/proc/<pid>/stat` says: the parent pid and the start
/// time.
fn read_stat(pid: u32) -> Option<(u32, String)> {
    let f = stat_fields(pid)?;
    Some((f.get(1)?.parse().ok()?, f.get(19)?.clone()))
}

/// `roots` and all their descendants, found in `snapshot` (pid, parent
/// pid), each read with `read_stat` (parent pid, start time). A pid can go
/// to another process after the snapshot, so a child is kept only if the
/// same read that gives its start time still names the parent, and the
/// parent is still the same process after that read (a reused parent pid
/// would admit a stranger's children): the fixture ends only its own.
pub fn descendants(
    roots: &[Proc],
    snapshot: &[(u32, u32)],
    read_stat: impl Fn(u32) -> Option<(u32, String)>,
) -> Vec<Proc> {
    let mut out: Vec<Proc> = roots.to_vec();
    let mut i = 0;
    while i < out.len() {
        let parent = out[i].clone();
        for &(pid, ppid) in snapshot {
            if ppid != parent.pid || out.iter().any(|p| p.pid == pid) {
                continue;
            }
            let Some((ppid, start)) = read_stat(pid) else {
                continue;
            };
            let parent_same = read_stat(parent.pid).is_some_and(|(_, s)| s == parent.start);
            if ppid == parent.pid && parent_same {
                out.push(Proc { pid, start });
            }
        }
        i += 1;
    }
    out
}

/// The ssh clients that use the config file `cfg`.
fn ssh_clients(cfg: &Path) -> Vec<Proc> {
    let pids: Vec<u32> = all_processes().into_iter().map(|(pid, _)| pid).collect();
    clients_with_config(
        &pids,
        cfg,
        |pid| Some(read_stat(pid)?.1),
        |pid| std::fs::read(format!("/proc/{pid}/cmdline")).ok(),
        |pid| std::fs::read_to_string(format!("/proc/{pid}/comm")).ok(),
    )
}

/// Of `pids`, the ssh clients that use the config file `cfg`: the process
/// is named `ssh` (`comm`) and its arguments (`cmdline`) have `-F`, `cfg`
/// next to each other, as every client of the fixture has (the opener, the
/// shared connection, which keeps the opener's arguments, and the calls).
/// Anything else with that path as an argument (an editor someone opened
/// it in) is not the fixture's to end. The start time (`start`) is read
/// first and again after the rest: a process whose pid went to another
/// one in between is left out.
pub fn clients_with_config(
    pids: &[u32],
    cfg: &Path,
    start: impl Fn(u32) -> Option<String>,
    cmdline: impl Fn(u32) -> Option<Vec<u8>>,
    comm: impl Fn(u32) -> Option<String>,
) -> Vec<Proc> {
    use std::os::unix::ffi::OsStrExt;
    let want = cfg.as_os_str().as_bytes();
    pids.iter()
        .filter_map(|&pid| {
            let p = Proc {
                pid,
                start: start(pid)?,
            };
            let is_ssh = comm(pid)?.trim_end_matches('\n') == "ssh";
            let c = cmdline(pid)?;
            let args: Vec<&[u8]> = c.split(|&b| b == 0).collect();
            let uses_cfg = args.windows(2).any(|w| w[0] == b"-F" && w[1] == want);
            (is_ssh && uses_cfg && start(pid).as_ref() == Some(&p.start)).then_some(p)
        })
        .collect()
}

/// End `procs` (SIGTERM, then SIGKILL for what is left after 5 s) and
/// wait until they are gone.
fn end_all(procs: &[Proc]) {
    use rustix::process::Signal;
    for p in procs {
        p.signal(Signal::TERM);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while procs.iter().any(Proc::alive) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    for p in procs {
        p.signal(Signal::KILL);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while procs.iter().any(Proc::alive) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The server side of one connection: the `ProxyCommand` of every alias
/// but `closed`. It writes its pid and start time to `servers` and
/// becomes `sshd -i` (which serves this one connection on its stdin and
/// stdout and calls itself `sshd-session`). A watcher (`as-sshd-watch`, a
/// child of it) ends it when the test process that owns the fixture is
/// gone, also after a SIGKILL, and goes when it goes.
const SSHD_PROXY: &str = r#"
[ "$1" = "--probe" ] && exit 0
read -r s < "/proc/$$/stat" || exit 255
s=${s##*) }
set -- $s
echo "$$ ${20}" >> "$dir/servers"
/bin/sh -c '
  proxy=$1 owner=$2 start=$3
  while :; do
    read -r s < "/proc/$$/stat" || exit 0
    s=${s##*) }; set -- $s
    [ "$2" = "$proxy" ] || exit 0
    o=; read -r o < "/proc/$owner/stat"
    o=${o##*) }; set -- $o
    if [ "${20}" != "$start" ]; then kill -TERM "$proxy"; exit 0; fi
    sleep 0.2
  done' as-sshd-watch "$$" "$owner" "$owner_start" </dev/null >/dev/null 2>&1 &
exec "$sshd" -i -f "$dir/sshd_config" -E "$dir/sshd.log"
"#;

/// The private SSH server (section 9.2): no daemon and no port. Each
/// connection runs its own `sshd -i` through the client's
/// `ProxyCommand`, over a pipe: nothing listens and nothing connects over
/// TCP. Host aliases in its client config ([`SshServer::ssh_config`]):
/// `probe` (logs in), `badkey` (a key the server does not accept),
/// `unknownkey` (strict checking against an empty known-hosts file), and
/// `quiet` (`LogLevel QUIET`), `remotecmd` (a `RemoteCommand`) and
/// `forwards` (a `LocalForward` of [`SshServer::forward_port`] with
/// `ExitOnForwardFailure yes`), which are `probe` with settings a user's
/// own config may have. `closed` (real TCP to a closed port) exists only
/// after [`SshServer::add_closed_alias`].
///
/// The server runs as the test user with `PermitUserRC no` and `HOME` set
/// to a directory of its own ([`SshServer::home`]); a session still starts
/// in the real home directory and runs the user's login shell. Dropping
/// it ends every ssh client that uses its config, every server side and
/// what they started.
pub struct SshServer {
    pub dir: ShortDir,
    /// The local port of the `forwards` alias's `LocalForward` (free when
    /// picked; nothing here listens on it).
    pub forward_port: u16,
}

/// Set (to anything but empty) to make every test that needs the private
/// SSH server fail instead of skipping itself when it cannot start.
pub const REQUIRE_SSHD: &str = "AGENT_SWARM_TEST_REQUIRE_SSHD";

impl SshServer {
    /// Set it up; `None` (after printing why) when it cannot run here.
    /// With [`REQUIRE_SSHD`] set, that is a panic instead.
    pub fn start() -> Option<SshServer> {
        match SshServer::try_start() {
            Ok(server) => Some(server),
            Err(why) => {
                if std::env::var_os(REQUIRE_SSHD).is_some_and(|v| !v.is_empty()) {
                    panic!(
                        "the private SSH server is required ({REQUIRE_SSHD} is set) but \
                         unavailable: {why}"
                    );
                }
                eprintln!("skipping: private SSH server unavailable: {why}");
                None
            }
        }
    }

    fn try_start() -> Result<SshServer, String> {
        let sshd = find("sshd").ok_or("no sshd")?;
        let keygen = find("ssh-keygen").ok_or("no ssh-keygen")?;
        let ssh = find("ssh").ok_or("no ssh")?;
        let owner = Proc::of(std::process::id()).ok_or("no /proc/self/stat")?;
        let dir = ShortDir::new();
        let d = dir.path();
        for key in ["hostkey", "userkey", "otherkey"] {
            let ok = Command::new(&keygen)
                .args([
                    "-q",
                    "-t",
                    "ed25519",
                    "-N",
                    "",
                    "-C",
                    "agent-swarm-test",
                    "-f",
                ])
                .arg(d.join(key))
                .stdin(Stdio::null())
                .status()
                .is_ok_and(|s| s.success());
            if !ok {
                return Err("ssh-keygen failed".into());
            }
        }
        std::fs::copy(d.join("userkey.pub"), d.join("authorized_keys")).unwrap();
        std::fs::create_dir(d.join("home")).unwrap();
        let forward_port = free_port();
        // `PermitUserRC no` and a private `HOME`: less of the user's own
        // setup runs in the sessions (no ~/.ssh/rc; shells read their
        // startup files from that HOME).
        let sshd_config = format!(
            "HostKey {d}/hostkey\nPidFile none\nAuthorizedKeysFile {d}/authorized_keys\n\
             PasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\n\
             StrictModes no\nPermitUserRC no\nSetEnv HOME={d}/home\n",
            d = d.display()
        );
        let cfg = d.join("sshd_config");
        std::fs::write(&cfg, sshd_config).unwrap();
        let valid = Command::new(&sshd)
            .args(["-t", "-f"])
            .arg(&cfg)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !valid {
            return Err("sshd -t rejects the configuration".into());
        }
        let proxy = d.join("sshd-proxy");
        write_script(
            &proxy,
            &format!(
                "#!/bin/sh\ndir={}\nsshd={}\nowner={}\nowner_start={}\n{SSHD_PROXY}",
                q(&d.to_string_lossy()),
                q(&sshd.to_string_lossy()),
                owner.pid,
                owner.start
            ),
        );
        // `HostName` needs no lookup and is never connected to: the
        // `ProxyCommand` is the connection.
        let client = |alias: &str, key: &str, known: &str, strict: &str| {
            format!(
                "Host {alias}\n  HostName 127.0.0.1\n  ProxyCommand {d}/sshd-proxy\n  \
                 IdentityFile {d}/{key}\n  IdentitiesOnly yes\n  IdentityAgent none\n  \
                 UserKnownHostsFile {d}/{known}\n  GlobalKnownHostsFile /dev/null\n  \
                 StrictHostKeyChecking {strict}\n  PasswordAuthentication no\n  \
                 KbdInteractiveAuthentication no\n",
                d = d.display()
            )
        };
        let probe = client("probe", "userkey", "known_hosts", "accept-new");
        let ssh_config = [
            probe.clone(),
            client("badkey", "otherkey", "known_hosts", "accept-new"),
            client("unknownkey", "userkey", "empty_known_hosts", "yes"),
            // `probe` with settings of the user's own config that must not
            // break anything
            probe.replacen("Host probe", "Host quiet", 1) + "  LogLevel QUIET\n",
            probe.replacen("Host probe", "Host remotecmd", 1)
                + "  RemoteCommand echo hijacked-by-remote-command\n",
            probe.replacen("Host probe", "Host forwards", 1)
                + &format!(
                    "  LocalForward 127.0.0.1:{forward_port} 127.0.0.1:1\n  \
                     ExitOnForwardFailure yes\n"
                ),
        ]
        .concat();
        std::fs::write(d.join("ssh_config"), ssh_config).unwrap();
        // ssh starts the `ProxyCommand` with `$SHELL -c`: the clients made
        // in the test process would run the developer's own shell (fish,
        // zsh, with its startup files) for every connection, and the test
        // process cannot change its own environment. `exec` keeps the
        // client's pid, name (`ssh`) and arguments.
        write_script(
            &d.join("ssh"),
            &format!(
                "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
                 SHELL=/bin/sh; export SHELL\nexec {} \"$@\"\n",
                q(&ssh.to_string_lossy())
            ),
        );
        std::fs::write(d.join("sshd.log"), "").unwrap();
        Ok(SshServer { dir, forward_port })
    }

    /// Add the alias `closed`: real TCP to `127.0.0.1:<port>` (no
    /// `ProxyCommand`), for a port the caller knows to be closed. Only for
    /// tests run by hand: it connects.
    pub fn add_closed_alias(&self, port: u16) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(self.ssh_config_file())
            .unwrap();
        write!(
            f,
            "Host closed\n  HostName 127.0.0.1\n  Port {port}\n  \
             IdentityFile {d}/userkey\n  IdentitiesOnly yes\n  IdentityAgent none\n  \
             UserKnownHostsFile {d}/known_hosts\n  GlobalKnownHostsFile /dev/null\n  \
             StrictHostKeyChecking accept-new\n  PasswordAuthentication no\n  \
             KbdInteractiveAuthentication no\n",
            d = self.dir.path().display()
        )
        .unwrap();
    }

    /// The sessions' `HOME` (empty, private to this server).
    pub fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    pub fn ssh_config_file(&self) -> PathBuf {
        self.dir.path().join("ssh_config")
    }

    /// `[ssh]` for this server: `-F` its private client config, and as
    /// the program a wrapper of ssh that sets `SHELL=/bin/sh`.
    pub fn ssh_config(&self, idle_exit_s: u64) -> SshConfig {
        SshConfig {
            binary: self.dir.path().join("ssh").to_string_lossy().into_owned(),
            args: vec![
                "-F".into(),
                self.ssh_config_file().to_string_lossy().into_owned(),
            ],
            command_timeout_ms: 10_000,
            connect_timeout_ms: 20_000,
            idle_exit_s,
            // (as for the fake: the channel's tests turn it on)
            channel: false,
        }
    }

    /// What the server logged so far (every connection's `sshd -i`).
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("sshd.log")).unwrap_or_default()
    }

    /// How many logins the server accepted so far.
    pub fn logins(&self) -> usize {
        self.log().matches("Accepted publickey").count()
    }

    /// The server sides running now (one `sshd-session` per connection
    /// that reached it, open or still logging in).
    pub fn servers(&self) -> Vec<Proc> {
        std::fs::read_to_string(self.dir.path().join("servers"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| {
                let (pid, start) = l.split_once(' ')?;
                Some(Proc {
                    pid: pid.parse().ok()?,
                    start: start.trim().to_string(),
                })
            })
            .filter(Proc::alive)
            .collect()
    }

    /// [`SshServer::servers`] and everything they started (the session
    /// processes, the commands run in them, the watchers).
    pub fn processes(&self) -> Vec<Proc> {
        with_descendants(&self.servers())
    }

    /// End the server side of every connection now, as a server that goes
    /// away (SIGTERM, by pid), and wait until it and what it started are
    /// gone. The clients see their connection closed. Returns how many
    /// there were.
    pub fn end_servers(&self) -> usize {
        let servers = self.servers();
        end_all(&with_descendants(&servers));
        servers.len()
    }
}

/// Processes whose command line contains `needle` (`pgrep -f`).
pub fn processes_with(needle: &str) -> Vec<String> {
    let out = Command::new("pgrep")
        .args(["-af", "--", needle])
        .stdin(Stdio::null())
        .output();
    match out {
        Ok(o) => String::from_utf8_lossy(&o.stdout)
            .lines()
            .map(str::to_string)
            .collect(),
        Err(_) => Vec::new(),
    }
}

impl Drop for SshServer {
    /// Every ssh client that uses this server's config (shared
    /// connections, calls, openers: [`clients_with_config`]) and every
    /// server side, with all they started, is ended by pid: SIGTERM (a
    /// shared connection removes its socket), then SIGKILL for what is
    /// left after 5 s.
    fn drop(&mut self) {
        let mut roots = ssh_clients(&self.ssh_config_file());
        roots.extend(self.servers());
        end_all(&with_descendants(&roots));
    }
}

/// A child process (a held `host connect`, for one) that is killed and
/// reaped when this is dropped, so that a test that fails half-way leaves
/// nothing running. Declare it after the fixtures it uses: it is then
/// dropped first.
pub struct KillOnDrop(pub Child);

impl std::ops::Deref for KillOnDrop {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for KillOnDrop {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// How long [`Lines`] waits for one line before the test fails.
pub const LINE_WAIT: Duration = Duration::from_secs(30);

/// The lines of a child's pipe, read by a thread of their own, so that no
/// read blocks for ever: each one waits at most [`LINE_WAIT`] (then the
/// test fails); the end of the pipe ends the iteration.
pub struct Lines {
    rx: std::sync::mpsc::Receiver<String>,
}

impl Lines {
    pub fn new(pipe: impl std::io::Read + Send + 'static) -> Lines {
        use std::io::BufRead;
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(pipe).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        Lines { rx }
    }
}

impl Iterator for Lines {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        match self.rx.recv_timeout(LINE_WAIT) {
            Ok(l) => Some(l),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("no line (and no end) within {LINE_WAIT:?}")
            }
        }
    }
}

/// Wait for `child` to end, at most `timeout` (then the test fails; the
/// child is killed by its [`KillOnDrop`]).
pub fn wait_exit(child: &mut Child, timeout: Duration) -> std::process::ExitStatus {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s;
        }
        assert!(Instant::now() < deadline, "still running after {timeout:?}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `cfg` as config text (`[ssh]`), for a viewer [`Env`] that runs the
/// binary.
pub fn ssh_toml(cfg: &SshConfig) -> String {
    let args: Vec<String> = cfg.args.iter().map(|a| format!("{a:?}")).collect();
    format!(
        "[ssh]\nbinary = {:?}\nargs = [{}]\ncommand_timeout_ms = {}\nconnect_timeout_ms = {}\n\
         idle_exit_s = {}\nchannel = {}\n",
        cfg.binary,
        args.join(", "),
        cfg.command_timeout_ms,
        cfg.connect_timeout_ms,
        cfg.idle_exit_s,
        cfg.channel
    )
}

static TERMINALS: AtomicUsize = AtomicUsize::new(0);

/// A terminal for commands that need one: the pane of a private tmux
/// server (`ast-term-<pid>-<n>`, killed on drop) running a shell script
/// with an [`Env`]'s environment.
pub struct Terminal {
    socket: String,
    _dir: tempfile::TempDir,
}

impl Terminal {
    /// Run `body` (sh) in a 200x50 terminal with `env`'s environment
    /// (`Env::cmd`) and `TERM=term`; the pane stays open afterwards.
    pub fn run(env: &Env, term: &str, body: &str) -> Terminal {
        let n = TERMINALS.fetch_add(1, Ordering::SeqCst);
        let dir = tempfile::Builder::new()
            .prefix("agent-swarm-term-")
            .tempdir()
            .unwrap();
        let mut script = String::from("#!/bin/sh\n");
        let cmd = env.cmd();
        for (k, v) in cmd.get_envs() {
            let k = k.to_string_lossy();
            match v {
                Some(v) => script.push_str(&format!("export {k}={}\n", q(&v.to_string_lossy()))),
                None => script.push_str(&format!("unset {k}\n")),
            }
        }
        script.push_str(&format!(
            "unset TMUX TMUX_PANE\nexport TERM={}\ncd {}\n{body}\nexec sleep 600\n",
            q(term),
            q(&env.work.to_string_lossy())
        ));
        let path = dir.path().join("run.sh");
        std::fs::write(&path, script).unwrap();
        let t = Terminal {
            socket: format!("ast-term-{}-{n}", std::process::id()),
            _dir: dir,
        };
        let path = path.to_string_lossy().into_owned();
        let o = t.tmux(&[
            "new-session",
            "-d",
            "-s",
            "t",
            "-x",
            "200",
            "-y",
            "50",
            "/bin/sh",
            &path,
        ]);
        assert!(o.status.success(), "terminal: {o:?}");
        t
    }

    fn tmux(&self, args: &[&str]) -> std::process::Output {
        Command::new("tmux")
            .args(["-u", "-L", &self.socket, "-f", "/dev/null"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// The pane's text, scrollback included.
    pub fn screen(&self) -> String {
        let o = self.tmux(&["capture-pane", "-p", "-J", "-S", "-500", "-t", "t"]);
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    /// `send-keys` to the pane (`-l` text when `literal`).
    pub fn keys(&self, keys: &[&str], literal: bool) {
        let mut a = vec!["send-keys", "-t", "t"];
        if literal {
            a.push("-l");
        }
        a.extend_from_slice(keys);
        assert!(self.tmux(&a).status.success(), "send-keys {keys:?}");
    }

    /// Wait until the pane shows `needle`.
    pub fn wait_for(&self, needle: &str, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let s = self.screen();
            if s.contains(needle) {
                return s;
            }
            assert!(
                Instant::now() < deadline,
                "the terminal never showed {needle:?}:\n{s}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        let _ = self.tmux(&["kill-server"]);
        let uid = agent_swarm::core::util::current_uid();
        let base = std::env::var_os("TMUX_TMPDIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let _ = std::fs::remove_file(base.join(format!("tmux-{uid}")).join(&self.socket));
    }
}
