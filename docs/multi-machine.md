# Several machines: design and implementation plan

Status: agreed 2026-12-03. Phases 1 to 4 implemented and reviewed
2026-12-03 (section 11 lists what was built and what the reviews
changed). Not yet run against a real machine: the tests use a fake `ssh`
and a private OpenSSH server. Each phase is usable on its own.
Whoever changes what is built keeps the "Deviations" section at the end
up to date.

## 1. Goal and scope

One agent-swarm shows and controls the sessions of other machines. The
session tree becomes **machine ▸ group ▸ session**. Each machine keeps its
own groups, sessions and shells.

```
 ▾ this-laptop                   ◉ 1 ○ 6 ■ 24
   ▸ Work (1)
   ▾ home (5)                            ◉ 1
     ├─ ○ other                       claude
     └─ ◉ tulip  permission prompt    claude
 ▾ nugget  connected · 14 ms         ● 2 ○ 1
   ▾ herald (2)
     ├─ ● getaway                     claude
     └─ ○ shell                        shell
 ▸ falcon  not connected · ⏎ connects
 ▾ uplink  ⚠ unreachable · ⏎ retries · as of 4m ago   (rows dimmed)
```

In scope:

1. **Phase 1, CLI across machines.** `[hosts.<name>]` in the config, `host`
   commands, `-H/--host` to run any command on another machine, the hidden
   `api snapshot` command, and the setting for which groups of a machine are
   shown here.
2. **Phase 2, TUI read-only plus attach.** The machine level in the tree,
   connection states, preview, attach over SSH, the group picker.
3. **Phase 3, TUI actions on remote sessions.** Start, stop, new, delete,
   rename, move, fork, recover, group operations.
4. **Phase 4, upkeep.** Install and update the remote binary, version
   mismatches, `doctor` checks per machine.

Out of scope (decided):

* **Agents across machines.** No parent/child reports between machines and
  nothing about other machines in `identity.md`. Only the user orchestrates
  other machines, from the TUI or the CLI.
* Moving or forking a session to another machine (conversations live in
  that machine's Claude directory).
* Remotes calling back into the viewing machine. The viewing machine always
  initiates.
* A daemon on the remote machines.
* Sounds and popups on the viewing machine for remote sessions (a possible
  follow-up; not part of this plan).

## 2. Design in short

* **Every machine runs its own agent-swarm**: its own database, tmux server
  and hooks. Nothing about how a single machine works changes. Status comes
  from Claude hooks that write the local database, and a start checks the
  local path, `/proc`, the boot id and systemd; none of that can be done
  from another machine.
* **The viewing machine is one more front end.** It asks the other machine's
  agent-swarm over SSH: one call per status pass returns a snapshot (what
  the TUI's `StatusUpdate` holds today), and every action is the existing
  CLI command run on that machine.
* **Remote sessions are never rows of the local database.** The remote is
  the source of truth. The viewer keeps a cache file of the last snapshot
  so a machine that is not connected can still be shown, dimmed.
* **One shared SSH connection per machine** (OpenSSH connection sharing).
  Opening it may need a YubiKey touch; everything after that (polls,
  actions, previews, attach) reuses it. A connection nothing uses closes by
  itself after `[ssh] idle_exit_s` (60 s). The TUI and `host connect` keep
  it in use while they run.
* **Background work never authenticates.** A call made without a person at
  a terminal (the TUI's workers, scripts, agents) only ever uses an open
  connection. If there is none it fails at once with "not connected". Only
  an explicit connect (a key in the TUI, `host connect`, or a command typed
  at a terminal) opens one.
* **Polling first.** Each connected machine is polled every
  `interval_ms` (2 s). A push channel is a later option if this proves slow.
* **Per machine, the user picks which of its groups are shown here.**
  Unpicked groups are not fetched, counted or shown.

## 3. Rules for implementing this

These are hard rules. They exist because agent-swarm is running live on the
development machine, with dozens of sessions, while this is being built.

1. **Never touch the live installation.** Do not run a built binary against
   the real config, data or tmux server. That means: never run
   `target/*/agent-swarm` (or `cargo run`) without *all* of
   `AGENT_SWARM_CONFIG_DIR`, `AGENT_SWARM_DATA_DIR`, `AGENT_SWARM_CACHE_DIR`,
   `AGENT_SWARM_RUNTIME_DIR` and `AGENT_SWARM_SOCKET` pointing at private
   temporary values, and with `AGENT_SWARM_SESSION_ID`, `AGENT_SWARM_BIN` and
   `TMUX` unset. The development shell is itself an agent-swarm session, so
   `AGENT_SWARM_SOCKET=agent-swarm` is in the environment: a dev binary with
   an empty private database and that socket would treat every live session
   as an orphan (`gc` kills orphans). Prefer the test harness
   (`tests/common`), which does all of this. Never write to
   `~/.config/agent-swarm`, `~/.local/share/agent-swarm` or
   `~/.local/bin/agent-swarm`. Never install.
2. **No database schema change.** `SCHEMA_VERSION` stays 6. A migration
   would be applied to a live database by the first new binary that opens
   it and lock out the installed one. View state goes into the existing
   `meta` table or into files under the cache dir.
3. **Tests that build a `Context` or a `Tmux` pin a private socket**, as the
   existing ones do since commit 313d285. Never rely on
   `$AGENT_SWARM_SOCKET`.
4. **Never contact a real machine and never use the user's `~/.ssh`.** Tests
   use the fake `ssh` or the private SSH server described in section 9, and
   pass `-F <private ssh_config>`. Note that OpenSSH takes `~/.ssh/config`
   from the password database, not from `$HOME`, so a private `HOME` is not
   enough. No test may leave a process behind (check with `pgrep`).
5. **Git: read-only.** `git status`, `diff`, `log`, `show` are fine. Never
   commit, push, pull, merge, rebase, stash, reset, restore, checkout or
   clean. All work stays uncommitted in the working tree; the user commits.
   Undo a change by editing the file.
6. **The repository's own rules apply**: no `unsafe`, no `unwrap`/`expect`
   outside tests, no new dependency without a stated reason, every blocking
   call under a hard timeout, quiet bounded logs (log a state change once,
   not every poll), key operations timed with `perf::record`.
7. **Done means verified**: `cargo fmt --check`,
   `cargo clippy --all-targets -- -D warnings` and `cargo test` pass, and the
   report says which commands ran and what they printed. New logic has tests
   for boundaries, empty input, error paths and concurrent use. A bug fix
   starts with a test that fails.
8. **Existing behaviour stays.** With no `[hosts]` in the config, the CLI
   and the TUI behave exactly as before. An existing test changes only when
   the type it uses changed, never to make a failure go away. The
   exceptions that were made on purpose are listed in section 11 under
   "What changed for everybody"; the README names each of them.
9. **The README is the documentation.** Every user-visible change is
   described there, in its style: plain and exact.

## 4. The SSH layer (`src/core/ssh.rs`)

All SSH goes through one module, built like `src/core/tmux.rs`: a small
struct that builds argument lists, runs the program under a hard timeout
(kill on expiry, typed error), and records `ssh.call` / `ssh.timeout` with
`perf::record`.

### 4.1 Facts this relies on (verified with OpenSSH 10.6, see section 10)

* A connection is opened with
  `ssh -o ControlMaster=yes -o ControlPersist=<s> -o ControlPath=<p> -N <dest>`
  and **without `-f`**. After authentication ssh puts the shared connection
  in the background by itself and the command returns 0 (about 115 ms on
  localhost). With `-f`, a control socket that could not be created ("already
  exists, disabling multiplexing") leaves an authenticated connection
  running in the background that nothing can find again. Without `-f` that
  case stays in the foreground, where it is seen and killed.
* `ssh -O check` answers in a few ms: 0 when a connection is open, 255 when
  not. Each check counts as a use: it restarts the idle countdown.
* `ssh -O exit` closes the connection and removes the socket.
* A shared connection whose process was killed leaves its socket file.
  `-O check` then says "Connection refused" (255, at once). The file must be
  removed before a new connection is opened.
* A client run with `-o ControlMaster=no -o ProxyCommand=false` uses the
  open connection, and when there is none it fails in a few ms (255)
  instead of connecting by itself. This is the guard that keeps background
  work from ever authenticating. `-O check` and `-O exit` need it too:
  with `ControlMaster yes` or `ask` (from `[ssh] args` or the user's ssh
  config) ssh does not ask the control socket for a `-O` command but
  connects by itself. A command-line `ProxyCommand` also wins
  over a `ProxyJump` in the user's config, which is harmless here because a
  client of an open connection never connects.
* stdout, stderr, stdin and the exit status of the remote command pass
  through unchanged (exit 127 when the remote program does not exist).
* `-tt` through the open connection gives the remote command a terminal.
* The control path plus a 17-character temporary suffix must fit a Unix
  socket address (under 108 bytes). So the socket directory must be short.
* ssh keeps the **first** value of each `-o` option, but its **flags set
  options directly and override** an earlier `-o` (`-S`, `-M`, `-q`,
  `-tt`, ...); `-J` after `-o ProxyCommand=false` fails ("Cannot specify
  -J with ProxyCommand"). An earlier `-o LogLevel=...` beats `LogLevel`
  in the ssh config file. With `LogLevel` QUIET, FATAL or ERROR a guarded
  client without a connection prints nothing (ERROR still prints the
  "Control socket connect(...): Connection refused" line of a stale
  socket); `-O check` on a stale socket prints nothing at QUIET.
* A `RemoteCommand` for the host in the ssh config plus a command on the
  command line: "Cannot execute command-line and remote command." (255);
  `-o RemoteCommand=none` first avoids it.
* A control path with a space is cut there ("extra arguments at end of
  line"); a `%` in it is expanded (`%h`; an unknown one is fatal), and so
  is `${VAR}` (from ssh's environment; one that is not set is fatal).

### 4.2 Paths

* New `Paths` member: the runtime dir. `AGENT_SWARM_RUNTIME_DIR` overrides
  it; default `$XDG_RUNTIME_DIR/agent-swarm`; without `XDG_RUNTIME_DIR`,
  `/tmp/agent-swarm-<uid>`.
* Control sockets: `<runtime>/ssh/<host name>.sock`. Our own name, not
  `%C`, so a stale file can be found and removed.
* The directories are created 0700, and only by a connect. Every use of a
  control socket or a lock file there (`check`, `master_pid`, a call, the
  foreground command, the TUI's attach there (`Ssh::attach_command`),
  `remove_stale`, `disconnect`, `connect`) first
  checks the runtime dir and its `ssh` dir without creating anything
  (`ssh::check_private_dir`): an `ssh` dir that does not exist means no
  connection; a directory that is not owned by the user or is accessible
  to others is an error that names it, its owner and mode and what to do
  (also for the foreground command: no quiet fallback to a direct login),
  and so is a symbolic link in its place that another user owns (looked
  at before it is followed; one of the user's own is followed and what it
  leads to is checked). Lock files are opened without following a
  symbolic link. A
  path too long for a socket is an error that names the limit; a path with
  whitespace, `%`, `$`, a quote, a backslash or a control character is an
  error that says to set `AGENT_SWARM_RUNTIME_DIR` to a plain path.
* `AGENT_SWARM_RUNTIME_DIR` is passed into sessions like the other
  directory overrides.

### 4.3 Operations

* `connected(host) -> bool`: `-O check` under a short timeout. A check
  ended by a signal (no exit status) is run once more. (Built as `check`
  returning `Open`, `Closed`, `Stale` or an error; whatever acts on the
  answer uses `check`, so that an error is not taken for "closed".)
* `connect(host, interactive)`: if already open, done. Remove a stale socket
  file only when the check said the listener is gone (refused or no such
  file); if the check timed out, fail and say so. Then open as in 4.1.
  `interactive = false` (the TUI): `BatchMode=yes`, stdin null, stderr into
  a file (not a pipe), up to `[ssh] connect_timeout_ms` because a key touch
  may be pending. `interactive = true` (`host connect` at a terminal): the
  terminal is inherited so prompts work; at the deadline that opener gets
  SIGTERM and a second to end (ssh at a prompt turned echo off and turns
  it back on), then SIGKILL. Afterwards `-O check` must succeed,
  otherwise the child is killed and it is an error. Two connects of one
  machine at the same time must not both open one: an exclusive `flock`
  on `<runtime>/ssh/<name>.lock` (polled until the deadline; released by
  the kernel when its holder dies; the file is never removed) serializes
  them, and the second finds the first's connection. Only one opener runs
  at a time for all agent-swarm processes of the user: the login lock
  `<runtime>/connect.lock`, taken after the machine's own lock and held
  only while the opener runs (not over the checks after it). The deadline
  (`connect_timeout_ms` from the start) covers the waits for both locks
  and the checks between them; when it has passed by the time the login
  lock is taken, no opener is started (`OtherLogin`). The opener then gets
  its own full `connect_timeout_ms`, counted from its start, so a connect
  that waited long for another login does not start one that cannot
  finish in time. A connect can so take about twice `connect_timeout_ms`,
  plus the checks after the opener. `host connect` says when it has to
  wait for another login (the login lock is taken, or the machine's own
  lock stays taken for more than 300 ms), and Ctrl-C ends that wait.
  A client can carry a cancel flag (`Ssh::with_cancel`: the TUI's
  workers, `host connect` while it holds); once it is set, every wait and
  call of that client ends at once with `Cancelled`.
* `disconnect(host)`: the socket file is held open (`O_PATH`, not
  followed if a link), `-O exit`, then wait (up to about 2 s) until that
  file is gone; the same file still there then, like a stale file, is
  removed. "The same file" is the same device and inode as the held one:
  held, its inode cannot be given out again, and a write or `chmod` does
  not make it another file. Another file at the path is a connection that
  another connect opened after this one went: it is left open and the
  answer is "was connected", not an error. A socket file already gone
  when it is looked at (the connection ended by itself after the check)
  is "was connected" too, and no `-O exit` is sent; a file there that
  cannot be looked at is an error, and no exit is sent either. Still
  possible: a newcomer whose socket appears at the path at any time after
  the check and before ssh connects to the path for `-O exit` (before the
  look, so that its file is the one held, or after it) is closed by the
  exit, and the answer is "was connected" (ruling it out would need the
  machine's lock around check, exit and wait, which a disconnect does not
  take).
* `run(host, args, stdin, timeout) -> Output`: a background call. Always
  with the guard (`ControlMaster=no`, `ProxyCommand=false`,
  `BatchMode=yes`), as `-O check` and `-O exit` are. Fails with
  `NotConnected` when no connection is open:
  by the guard's text, or, for an exit 255 that no text explains, when
  `-O check` then does not say `Open` (the guard's text with an open
  connection is `Failed`; a session the machine refused is
  `SessionRefused`). At most 32 MiB per output stream;
  more kills the child (`Protocol`). A client that has exited is never a
  timeout: when only a pipe is still held at the deadline, the output is
  returned.
* `run_foreground(host, args, tty) -> exit status`: for a person at a
  terminal (`-H` commands, attach). Stdio inherited (`-H` gives ssh a
  null stdin unless the remote command reads it, see 11), no timeout. With an
  open connection it uses it. Without one: when stdin and stderr are
  terminals it connects directly for this one command (the person sees the
  touch prompt); otherwise it uses the guard and fails with `NotConnected`.
  A check that fails (no ssh program, timed out) is that error, never a
  direct login.
* Every invocation passes `[ssh] args` before the destination, then `--`,
  then the destination. A destination that starts with `-` or contains
  whitespace or control characters is refused when the config is loaded.
  `[ssh] args` is an allow list: `-F <file>`, `-o <option>`, `-i <file>`,
  `-p <port>`, `-l <user>`, `-4`, `-6` (a value attached or the next
  word); anything else is refused when the config is loaded, with a
  message that names the word and points to `-o Option=value` (a jump
  host: `-o ProxyJump=...`) or the ssh config file.
* Our own `-o` options come first: `ClearAllForwardings=yes`,
  `ForwardAgent=no` and `ForwardX11=no` on every call (none of the user's
  port forwards on our connections, and neither the user's ssh-agent nor
  X display for the other machine; `ClearAllForwardings` clears only port
  forwards; no `GSSAPIDelegateCredentials=no`: an ssh built without
  GSSAPI prints an "Unsupported option" error for it on every call),
  `LogLevel=INFO` on every call whose stderr is read (`-O check|exit`,
  the guarded background call, the non-interactive opener),
  `RemoteCommand=none` on every call that runs a command or opens a
  connection, `EscapeChar=none` on every call that asks for a terminal.
  `[ssh] args` refuses the `-o` options that change how a call runs
  (`ForkAfterAuthentication`, `StdinNull`, `SessionType`, the three
  forwards, in any letter case); they are not pinned on the command line
  (see 10: older ssh programs would fail). A `-o` option must be written
  plainly, `Name=value` or `Name value`: any spaces and tabs (ssh skips
  them, so `"-o User=me"` as one word works; exactly those two, nothing
  else is skipped), then a name of ASCII letters and digits followed
  directly by `=`, a space or a tab (quotes after the name are fine).
  Any other form (a quote, `=`, line break, carriage return or other
  character before or inside the name, or nothing after it) is refused,
  because ssh reads such text in ways a check cannot follow
  (`-o '"StdinNull"yes'`, `-o '=StdinNull yes'` and
  `-o $'\rStdinNull yes'` set `StdinNull`). This guards against a
  mistake in `[ssh] args`, not a boundary: the ssh config file can still
  set these options.
* `ConnectTimeout=10`, `ServerAliveInterval=15`, `ServerAliveCountMax=3`
  on the connection, so a dead peer is noticed within about 45 s.

### 4.4 The remote command line

`ssh` joins its arguments with spaces and hands them to the remote login
shell, so every argument is quoted with `ssh::remote_quote`: runs of
ordinary characters in single quotes, each `'` and `\` outside them as
`\'` and `\\` (`a\` gives `'a'\\`, `it's` gives `'it'\''s'`); a word that starts with
`=` is always quoted (zsh rewrites `=word` into the path of `word`). That reads
the same in POSIX shells and in fish (inside single quotes fish takes
`\\` and `\'` as escapes; `util::sh_quote`, which leaves backslashes
inside the quotes, is kept for local `sh` only). The remote program is
the host's `bin`; a leading `~/` becomes `"$HOME"/…` (a tilde does not
expand inside quotes). A POSIX-like login shell (sh, bash, zsh, dash) or
fish is required on the remote; the README says so.

### 4.5 Errors

`SshError`: `NotConnected(host)`, `AuthFailed`, `HostKey`,
`Unreachable(detail)`, `Timeout { op, ms }`, `NotFound(binary)` (no local
ssh), `SessionRefused` (the connection is open, the machine refused one more
session on it: its `MaxSessions`), `RemoteMissing` (exit 127: no
agent-swarm at `bin`), `RemoteTooOld`
(the remote does not know `api`), `Protocol(detail)` (no or bad answer),
`Failed { code, stderr }`, `OtherLogin` (another process's login kept
the login lock until the deadline), `Cancelled` (the client's cancel
flag was set), `NotRunning` (a session's output asked for, and it is
not running there). Every text field that comes from ssh's or the
other machine's output holds no control character except newline and
tab (the others are written out, `\u{1b}`) and at most 2,000 characters.

Classified from the exit status and stderr (ssh's messages are not
translated): "Permission denied" → `AuthFailed`; "Host key verification
failed" → `HostKey`; "Could not resolve hostname", "Connection refused",
"Connection timed out", "No route to host", "Network is unreachable" →
`Unreachable`. Each has a one-line message that says what to do
(`run agent-swarm host connect nugget`, `run ssh nugget once to accept its
host key`, …).

## 5. Config

```toml
[ssh]
binary = "ssh"               # like [tmux] binary; a leading ~ is expanded
args = []                    # before the destination: -F, -o, -i, -p, -l, -4, -6 only
command_timeout_ms = 10000   # hard timeout of every background call
connect_timeout_ms = 60000   # opening a connection (a key touch may be pending)
idle_exit_s = 60             # an unused connection closes after this (2-3600)
channel = true               # one long-lived `api serve` per machine (section 12)

[hosts.nugget]
ssh = "nugget"               # destination: an ssh alias or user@host (default: the name)
bin = "agent-swarm"          # agent-swarm on that machine: a name on its PATH, or a path (~ allowed)
groups = ["herald", ""]      # groups shown here ("" = its ungrouped sessions); "all"; absent = not chosen yet
connect = "manual"           # manual | auto: the TUI connects when it starts
interval_ms = 2000           # poll interval while connected (min 500)
```

* Host names: letters, digits, `-`, `_`; at most 32 characters; not
  starting with `-`. A `bin` does not start with `-` either.
* `groups` has three states: absent (nothing chosen yet: nothing is
  fetched, the TUI opens the picker), the string `"all"` (everything,
  including groups created later), or a list of names.
* Unknown keys stay errors, as everywhere in the config. So an
  agent-swarm from before this work cannot read a config that has
  `[hosts]` or `[ssh]`: every command of it fails. Its hooks do not read
  the config and go on recording status; only its notifications stop
  (`notify::after_hook` loads the config and gives up quietly). So the
  new version is installed on the viewing machine before the first
  machine is added, and on every machine that reads the same config file
  (README, "Other machines"). `config init` writes both tables commented
  out.
* Written by `host add`, `host rm`, `host groups` and the TUI picker with
  `toml_edit`, the way `[keys]` and `[notify]` are saved today: only the
  changed entries, comments and order kept, atomic write, symlinks followed.
  `save_table` handles one flat table; it needs to learn nested tables
  (`[hosts.nugget]`).
* `config init`'s template and `config show` cover both tables; in the
  template both are commented out (the defaults, shown), so a file written
  by `config init` is still read by an older agent-swarm.

## 6. The snapshot API

A hidden command, run on the remote by the viewer:

```
agent-swarm api snapshot [--group <name>]... [--all-groups]
```

It runs one status pass (like `list`, including the rate-limited startup
gc), then prints exactly one line: the marker `@agent-swarm-api@ ` followed
by compact JSON. The viewer takes the last line that starts with the marker
and ignores everything else on stdout, so a shell startup file that prints
something does not break it. No marker is `Protocol` (with the first 200
characters of what did arrive).

```
Snapshot {
  proto: 1,
  version: "0.1.0",                 // that machine's agent-swarm
  host: { hostname, now_ms },       // its own clock
  config: { default_tool, default_account, tools: [..], accounts: [..] },
  all_groups: [ { name, sessions, archived } ],   // every group; name "" = ungrouped
  groups:   [ Group ],              // the chosen groups that exist there
  sessions: [ Session ],            // all sessions of the chosen groups (archived too)
  panes:    TmuxSnapshot | null,    // only those sessions' panes; null when tmux failed
  tmux_error: string | null,
  deaths:   { session id: DeathRecord },   // newest per session, without tails
  recover:  { count, after_server_exit },  // within the chosen groups
  pass_ms: 2.3,
  error: string | null              // the pass itself failed
}
```

* `--group` may repeat; `--group ""` is the ungrouped sessions;
  `--all-groups` is everything. With neither, `groups`, `sessions`, `panes`
  and `deaths` are empty and only `all_groups` is filled (what the picker
  and `host check` need).
* The wire format is the serde JSON of the existing types (`Session`,
  `Group`, `PaneInfo`, `TmuxSnapshot`, `DeathRecord`, `RecoverSummary`,
  `Status`, `StatusSource`, `Tool`, `Cause`), which gain `Deserialize`.
  Reading is lenient where that is safe: unknown fields are ignored and
  optional fields default. `proto` is bumped when a change is not
  compatible; a viewer that sees another `proto` reports "nugget runs
  another agent-swarm version (snapshot format N); update one of them" and
  shows nothing from it.
* A property test round-trips random snapshots through JSON.
* `recover::summary` takes one group today; it needs a form that takes the
  chosen set.
* A fetch that runs into the time limit here ends only the ssh client
  here. The command there has no terminal and reads nothing, so it is not
  signalled: its pass runs to its end and the process dies at its one
  write (the pipe is closed). Passes there can so overlap for a while on
  a machine that is slow: one more about every 12 s while the machine
  counts as connected (the 10 s limit plus the interval, 2 s unless set),
  one about every 40 s after it failed (the limit plus 30 s, or plus the
  interval where that is longer). That is bounded by the pass's own limits (5 s per tmux
  call, 5 s for a busy database) and harmless: that machine's own TUI and
  `list` run passes at the same time too, and a pass that loses the race
  writes nothing (compare-and-set in `apply_changes_tx`).

## 7. Phase 1: CLI across machines

### 7.1 `host` commands (run locally)

| Command | What it does |
|---|---|
| `host add <name> [--ssh <dest>] [--bin <path>] [--group <g>]... [--all-groups] [--connect auto\|manual]` | Adds `[hosts.<name>]`. No network. Refuses a name that exists. |
| `host rm <name>` | Disconnects, removes the entry and its cache file. When the connection cannot be closed it stops (exit 1) and keeps the entry; a runtime directory that is not private with no socket file of that machine in it does not stop it (nothing can be open there). |
| `host list` | Name, destination, connected or not (a local check; `unknown` when the check itself fails, with the reason on stderr, once per reason), groups shown. `--json`. |
| `host check [<name>]...` | Reaches the machine (open connection, or at a terminal it opens the shared connection and leaves it to idle out, saying so) and reports: reachable, round-trip time, agent-swarm version and snapshot format there, clock difference when over 2 s, its groups with counts and which are shown here, and what is wrong with a hint (no agent-swarm at `bin`: it looks for `agent-swarm` on the PATH and in `~/.local/bin`, `~/.cargo/bin`, `/usr/local/bin` and suggests `bin`). Exit 1 if a check fails. `--json`. |
| `host connect <name>... \| --all` | Opens the connection(s) (one at a time; a key touch may be needed), prints that they are open, and keeps them in use until Ctrl-C, then closes the ones it opened (before printing anything). When a connect has to wait for another login (a key touch in another terminal or in the TUI), it says so, and Ctrl-C ends the wait (that machine is then "not tried"). Exit 1 when a connect failed, was not tried, a held connection was lost, or a connection it opened could not be closed at the end. |
| `host disconnect <name>... \| --all` | Closes the connection now. Exit 1 when one could not be closed. |
| `host groups <name> [--group <g>]... [--all-groups] [--add <g>] [--remove <g>]` | Without options: that machine's groups with counts and which are shown here (the connection as for `host check`). With options: changes the selection. |

### 7.2 `-H/--host <name>`: run a command on another machine

```sh
agent-swarm -H nugget list
agent-swarm -H nugget launch '~/code/api' -t fix -m "fix the failing test"
agent-swarm -H nugget session send herald/getaway "run the tests"
agent-swarm -H nugget session attach getaway
```

* `-H` comes **before** the subcommand, like `-g`. Everything from the
  subcommand on is passed to the remote agent-swarm unchanged, so every
  command works and reports its own errors. The split is done by clap, not
  by hand: a small pre-parser with the top-level options and a trailing
  variable argument that takes the rest verbatim.
* A `--json` given before the subcommand is passed along.
* The exit status is the remote command's. stdout and stderr are its own.
* A terminal is requested (`-tt`) for `session attach` and for a `recover`
  that will ask (no `--yes`, no `--dry-run`), and only when the local stdin
  and stdout are terminals. Everything else runs without one, so output
  stays clean and binary-safe.
* `--message-file <file>` of `session send` and `launch` names a *local*
  file: it is read here and sent as `--message-file -` on stdin.
* Attach falls back to `TERM=xterm-256color` on the remote when it has no
  terminfo entry for the local `TERM` (Ghostty's `xterm-ghostty`, for
  example), with a one-line shell prefix on the remote command.
* Ctrl-C ends the ssh client here (it is in the terminal's process
  group). A command there that has no terminal is not signalled: it ends
  when it next writes (the pipe is closed), so `recover --yes` finishes
  the restart it is in, or the next one when the signal came during the
  pause between two, and with `--json` (one write at the end) all of
  them. Asking for a terminal for every `recover` would make a hang-up
  end it in the middle of a start, which is worse; the README says how to
  stop it there.
* Refused with `-H`: `hook`, `host`, `completion`, `api`, and no
  subcommand at all (the message points to the TUI, which shows the
  machines of `[hosts]` itself).
* Paths belong to the other machine. The local shell expands an unquoted
  `~` before agent-swarm sees it, so `'~/code/api'` must be quoted; the
  remote agent-swarm expands it. The README says so.
* A text sent with `session send` arrives without the
  `[agent-swarm from:…]` prefix (the remote command does not run inside a
  session), which is right: the receiver could not answer across machines.

### 7.3 Tests for phase 1

* Unit: config parsing, validation and editing of `[ssh]` and `[hosts.*]`;
  argument lists for every SSH operation; quoting; the pre-parser split
  (also as a property test); error classification from real stderr texts;
  the snapshot filter by chosen groups; the JSON round trip.
* Integration with the fake `ssh` (section 9.1): two private environments,
  one playing the remote. `host add/list/groups/rm`, `-H … list --json`,
  `add`, `launch`, `session send`, `session output`, exit codes, the
  `--message-file` rewrite, output noise before the marker, a hanging
  `ssh` killed by the hard timeout, `NotConnected` without a terminal.
* Integration with the private SSH server (section 9.2), skipped when it
  cannot start: connect, check, disconnect, idle expiry, stale socket
  removal, the guard (no login from a background call), two connects at
  once, auth failure, closed port, unknown host key, `-tt` attach.

## 8. Phases 2 to 4

### 8.1 Phase 2: the TUI shows other machines

Built in two steps, each leaving every test green.

**Step 2A, refactor only.** The TUI state becomes one "world" per machine
with only the local one existing. No visible change, no SSH.

* `HostId`: this machine, or a remote by name. A session is identified by
  `(HostId, session id)` everywhere the TUI uses a session id as a key
  today (selection, pending actions, preview cache, deaths).
* What `App` holds once (`sessions`, `all_sessions`, `groups`, `snapshot`,
  `deaths`, `recover`, `tmux_error`, `pass_error`, `pass_ms`, `loaded`,
  known and collapsed groups) moves into a per-machine struct.
* `Row::Host`, and `Row::Group` / `Row::Session` / `RowKey` carry their
  machine. `rows::build` builds per machine. Host rows appear only when at
  least one remote machine is configured.
* `CaptureRequest`, `Effect::Attach` and the envelope of an action
  (`ActionRequest`) carry the machine; another machine's status, preview
  and attach end come as `Msg::Host` (see 11). The workers still only
  know the local one.

**Step 2B, remote machines.**

* **One worker thread per configured remote** (`agent-swarm-host-<name>`),
  a small state machine: not connected, waiting to connect, connecting,
  connected, failed (with the reason), connection lost. When connected
  it runs `api snapshot` every `interval_ms` (more slowly while that
  machine's row is folded, and only a keep-alive `-O check` while the TUI
  is suspended in an attach), and sends the result to the UI thread. It
  never authenticates by itself: when the connection is lost it reports
  "connection lost" and waits for the user. The UI thread never calls
  ssh.
* **At start**: a machine whose connection is already open is used as is.
  `connect = "auto"` machines are connected one after the other (never two
  at once: each may need a key touch). The others wait.
* **Host row**: name, state and, when connected, the round-trip time
  (`connected · 14 ms`), then the status counts of its shown sessions.
  States in words: `not connected · ⏎ connects`, `waiting to connect`,
  `connecting… touch your key`, `⚠ unreachable`, `⚠ login failed`,
  `⚠ unknown host key`, `⚠ agent-swarm not found`, `⚠ needs update`,
  `⚠ timed out`, `⚠ ssh not found`, `⚠ no free session`, `⚠ error`
  (a failure without an open connection adds `· ⏎ retries`),
  `⚠ connection lost · ⏎ reconnects`, `⚠ not watched` (its worker died).
  A machine whose rows are not live (see Counts) shows them dimmed with
  `as of 4m ago`.
* **Preview of a host row**: destination, state and reason, round-trip
  time, agent-swarm version there, last contact, how many of its groups are
  shown (`2 of 9 groups`; a chosen `""` counts as a group that is there,
  also while it has no sessions; while no group is known there the field
  only says how many are chosen, `2 chosen`), a chosen group that no
  longer exists there (never `""`: the sessions without a group cannot be
  missing).
* **Keys**: `enter` on a host row connects when not connected, otherwise
  folds. Two new actions in the key table (rebindable, in `?` and the
  footer while machines are configured; without them they have no default
  key): `connect` (default `C`: connect or disconnect the machine of the
  selected row) and `host_groups` (default `p`: the group picker).
* **Group picker**: a checklist of that machine's groups with their session
  counts (`all_groups`), plus "all groups, also new ones". Space toggles,
  Enter saves to `[hosts.<name>] groups` and refreshes at once, Esc
  cancels. Enter saves only what was ticked or unticked in the picker, on
  top of what the groups following an action changed meanwhile, and on a
  picker in which nothing was ticked or unticked it only closes (also on
  the one that opened by itself: the machine stays "not chosen"); after a
  failed save it shows again what the next save builds on. It opens by
  itself after the first connect of a machine whose `groups` is absent
  (once per run of the TUI).
* **Attach** to a running remote session: the TUI suspends as for a local
  attach and runs `session attach <id> --no-start` on that machine with a
  terminal (starting a stopped one: 8.2).
* **Preview** of a remote session: `--json session output -n <lines>
  --escapes -- <id>` on that machine's preview worker, at most once per
  second per session.
  The recorded last lines of an ended session come from the same command.
* **Fold state** of other machines' rows and groups is this machine's
  view: stored in the local `meta` table by name, not on the remote (a
  group renamed or deleted from here: 8.2). This machine's own row folds
  in memory only.
* **Cache**: the last good snapshot per machine in
  `<cache>/hosts/<name>.json` (0600), written when it changed or is 5 min
  old, at most every 60 s (`CACHE_MIN_GAP`; the newest one at stop), not
  over 8 MiB, read at start.
* **Clocks**: ages are shown against the remote's own clock. The offset
  between the two clocks is estimated per machine from the middle of the
  round trip, plus half the other machine's pass, and applied (in whole
  seconds) only when it exceeds 2 s.
* **Counts and filters**: the header counts cover this machine and the
  live ones (connected, with a fresh answer since that connect); cached
  rows are not counted. The status and text filters work across
  machines; the text filter also matches the machine name. `next_waiting`
  jumps across machines. `agent-swarm -g <group>` stays a view of this
  machine only.
* **Quit** leaves connections alone; they close by themselves after
  `idle_exit_s`. Disconnecting is explicit (`C`, `host disconnect`).
* A machine added to the config while the TUI runs appears after a restart.

### 8.2 Phase 3: actions on remote sessions

* An action worker per remote machine runs the matching CLI command
  there with `--json`: `session start/stop/restart/ack/fork`,
  `rm --force`, `rename`, `group move/rm/rename`, `add`, `launch`; a
  recover is `recover --dry-run`, then `recover --yes --limit=<n>` (at
  most 50, see 11). A failure shows the remote's own message, and says
  whether the action may have been carried out all the same (11, D4 and
  G1): such a failure closes the dialog of a new session or a fork, any
  other failure leaves its dialog open with the error. Actions on one
  machine run one after the other; one that waits says so.
* Enter on a stopped remote session offers start and attach, as locally.
  A start that ends while the user has moved on (another row, a dialog,
  the filter) or after the machine's rows stopped being live attaches
  nothing and says `'<title>' on nugget started; Enter attaches` (or why
  not). Confirms and dialog titles name the machine.
* The new-session dialog gets a machine field (default: the machine of the
  selected row; fixed to the parent's machine for a child). Tool and
  account choices come from that machine (`config` in the snapshot). The
  path is a path on that machine, typed as text.
* A group created from here on another machine, or one a session was
  moved or forked into, is added to its selection; a group renamed from
  here is renamed in the selection too, and a deleted one is removed
  (its sessions, now ungrouped, stay shown: see 11). The selection
  follows when the action succeeded, and also when it failed but may have
  been carried out (then only what it would show either way: a rename
  keeps both names, a delete keeps the name and adds the ungrouped
  sessions when the group had sessions), and at a quit for every action
  still in flight, in the same way. It is saved whole, like the picker's.
* Renaming or deleting a folded group there stores this machine's view
  of it (its fold state, by name) under the new name, or without it.
* The recover banner counts remote sessions as well; `v` restarts per
  machine, within its shown groups (`recover` learns to take several `-g`).
* The footer offers for a remote session only what its machine's state
  allows; while its rows are not live (8.1, Counts) only `connect`, its
  groups (`p`) and folding.

### 8.3 Phase 4: upkeep

* Static builds (`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`)
  from a release workflow in the repository, and a README section on
  building them by hand.
* `host install <name> [--from <file>]` and `host update`: copy the binary
  for that machine's architecture over the open connection (write next to
  the target, make executable, check it answers, rename), then check it
  answers through `bin`.
* Version shown in `host list`, `host check` and the TUI when it differs.
* `doctor`: a section on hosts (ssh found, runtime dir, each machine's
  connection); config problems stay with the existing `config` check.

## 9. Test fixtures

### 9.1 Fake `ssh`

`[ssh] binary` points at a script that takes ssh's argument forms
(`-o k=v`, `-O check|exit`, `-N`, `-T`, `-t`, `-tt`, `-F f`, `--`, destination,
command; like ssh it keeps the first value of a repeated `-o`), keeps
"connection open" as a file in a private directory, and
runs the command with `sh -c` in the environment of the second private
installation. A command run with a terminal there (`-tt`, or `-t` while
the fake's own stdin is a terminal) has its stderr on its stdout, also
over pipes, as in a real session with a terminal, where the other side's
errors reach this side's screen and never the client's stderr; with `-T`
stderr stays apart, also when the fake's stdin is a terminal (which is
then left to the command as it is). The fake's own messages stay on
stderr. A `-O` command whose
first `ControlMaster` is `yes` or `ask` is recorded as a login and
failed, as the guard would stop it with a real ssh. It exercises argument
building, quoting, framing, exit
statuses and timeouts quickly and without a network. Like ssh without
`-f`, an opener that finds the control path taken (a stale file too)
prints "ControlSocket <path> already exists, disabling multiplexing" and
stays in the foreground until killed. A hung call (`hang`) loops (`sleep
0.1` in the script's own process) instead of `exec sleep`, so it keeps its
command line (a test can find it) and a kill leaves nothing running; every
such wait gives up after about 60 s (exit 255), so a fake whose test died
does not run on. `hang-run` hangs only command calls, while `-O` control
commands answer (for code that checks the connection before each call).
With `exit-reopens`, `-O exit` closes the connection and a new one
(another connect's) is at the same path at once.

### 9.2 Private SSH server

For what only real OpenSSH shows (connection sharing, idle expiry, stale
sockets, terminals, real error texts): no daemon and no port. Each alias
of the private `ssh_config` has `ProxyCommand <fixture>/sshd-proxy`, a
script that becomes `sshd -i -f <cfg> -E <log>` (absolute path), which
serves that one connection on its stdin and stdout as the test user: no
TCP connection is made and nothing listens. `HostName 127.0.0.1` is
never resolved or connected to. The server has a temporary host key, a
temporary user key as the only authorized key, `PidFile none`, `UsePAM
no`, `StrictModes no`, `PermitUserRC no` (no `~/.ssh/rc`) and `SetEnv
HOME=<a private directory of the fixture>` (shells read their startup
files from there; a session still starts in the real home directory,
gets sshd's default `PATH` and runs the user's login shell, see 10); the
client config has `IdentitiesOnly yes`, `IdentityAgent none` and its own
known-hosts file and is passed with `[ssh] args = ["-F", …]`. The remote
`bin` is a wrapper script that sets the second installation's
`AGENT_SWARM_*` variables and runs the test binary. The runtime dir must
be short (see 4.1).

The script records the pid and start time of each server side (it keeps
its pid as `sshd-session`; with `ControlPersist` its parent, the opener,
is gone and the shared connection's process is not its parent), so a
test can end it by pid (`SshServer::end_servers`: the connection then
closes and removes its socket). A watcher started by the script ends the
server side when the test process that owns the fixture is gone, also
after SIGKILL; the shared connection then ends too. A command still
running there without a terminal is not signalled: it ends by itself, or
when it next writes (broken pipe). Dropping the fixture ends, by pid,
every ssh client of it (a process named `ssh` with `-F <its ssh_config>`
among its arguments), every server side and all they started (SIGTERM,
SIGKILL after 5 s); another program with that path as an argument (an
editor) is left alone. The client is the fixture's `ssh`, a wrapper that
sets `SHELL=/bin/sh` and `exec`s the real ssh: ssh starts the
`ProxyCommand` with `$SHELL -c`, and clients made inside the test process
would otherwise run the developer's own shell and its startup files. Tests skip themselves when `sshd`,
`ssh` or `ssh-keygen` is missing or `sshd -t` rejects the configuration;
with `AGENT_SWARM_TEST_REQUIRE_SSHD` set a skip is a failure. The
hard-kill test, which runs the fixture in a helper process, skips only
when the helper reports that no server can run; a helper that ends
without its pids (also after starting the server) fails it. The alias
`closed` (real TCP to a loopback port the test bound and released) is
added only by `ssh_server::a_closed_port_is_unreachable`, which is
`#[ignore]`d: run by hand. ssh's "unreachable" texts are classified in
unit tests on literal texts.

## 10. What was measured (OpenSSH 10.6p1, localhost, 2026-12-03)

| Probe | Result |
|---|---|
| Open a shared connection (no `-f`) | exit 0 after 116 ms, `-O check` then 0 |
| Guarded client, connection open | output and exit status pass through, 6 ms |
| Guarded client, no connection | exit 255 after 6 ms, no login attempt |
| `-O check` every 1 s with `ControlPersist=4` | still open after 9 s |
| No use for 6 s with `ControlPersist=4` | closed, socket removed |
| Connection process killed | socket file stays; `-O check` 255 "Connection refused" after 4 ms |
| Open with `-f` over a stale socket file | exit 0, "disabling multiplexing", an unfindable background connection |
| Open without `-f` over a stale socket file | stays in the foreground with that message (killed by the timeout) |
| Control path over the socket limit | "too long for Unix domain socket", exit 255 |
| Remote program missing | exit 127 |
| `MaxSessions` (10 by default) used up, guarded call over the open connection (M1) | exit 255, stderr exactly "mux_client_request_session: session request failed: Session open refused by peer" and "Connection closed by UNKNOWN port 65535"; `-O check` still "Master running (pid=N)", exit 0 |
| `LocalForward 127.0.0.1:<port> …` and `ExitOnForwardFailure yes` in the user's config (M2) | calls over the shared connection work; a direct login while another ssh holds the port fails, 255: "bind [127.0.0.1]:<port>: Address already in use", "channel_setup_fwd_listener_tcpip: cannot listen to port: <port>", "Could not request local forwarding."; with `-o ClearAllForwardings=yes` first it works |
| `StdinNull yes` in the user's config (M3) | text piped to a call over the shared connection does not arrive (the command sees an empty stdin, exit 0) |
| `SessionType none` in the user's config (M3) | a call with a command still runs it |
| Unknown `-o` option on the command line (M4) | "command-line: line 0: Bad configuration option: …", 255, unless an earlier `-o IgnoreUnknown=<name>` names it; the first `IgnoreUnknown` wins, so one on the command line switches off the user's own (`IgnoreUnknown UseKeychain` is common) |
| `StdinNull`, `SessionType`, `ForkAfterAuthentication` (M4) | only since OpenSSH 8.7; `-N` with `-o SessionType=default` is fatal |
| sshd `SetEnv HOME=<dir>`, `PermitUserRC no` (M5) | accepted; a session sees `HOME=<dir>` and `~` as `<dir>`, its working directory is still the real home, its `PATH` sshd's default (`/usr/local/sbin:/usr/local/bin:/usr/bin`); bash did not read a `.bashrc` from that `HOME` for a command run this way |
| Escape character, `-tt` over the shared connection | with the default, `~.` after Enter ends the session ("Shared connection to 127.0.0.1 closed.", 255); with `-o EscapeChar=none` the line reaches the remote command (`ssh_server::a_tilde_line_typed_into_a_terminal_reaches_the_remote`) |
| Wrong key / closed port / unknown host key / unknown name | "Permission denied (publickey)." / "Connection refused" / "Host key verification failed." / "Could not resolve hostname", all 255 |
| `-O check` with `ControlMaster` `no` / `auto` / `autoask` against `yes` / `ask` (a control path that does not exist, `ProxyCommand=false`, `BatchMode=yes`, `-F /dev/null`) | `Control socket connect(<path>): No such file or directory` against `Connection closed by UNKNOWN port 65535` (it tried to connect); 255 every time |
| `${VAR}` in a `ControlPath` | expanded from ssh's environment; a variable that is not set is fatal |
| `sshd -i` (as the user, no root) as `ProxyCommand` (9.2) | a login takes about 40 ms; shared connections, `-O check`, the guard and `-O exit` work as over TCP (the guard without a connection: "Connection closed by UNKNOWN port 65535", 255); log lines say "from UNKNOWN port 65535" |
| Server side of a shared connection (`ProxyCommand`, `ControlPersist`) | one `sshd-session` process (and its session child), parent gone (the opener forked the connection into the background), command line retitled; SIGTERM to it ends its child, the connection then exits and removes its socket (closed, not stale) |

## 11. Deviations

Anything built differently from this document, with the reason.

Phase 1, part A (sections 4, 5, 6 and the fixtures of section 9):

* **Errors carry the machine.** `SshError` variants hold what their
  message needs: `AuthFailed { host, dest }`, `HostKey { host, dest }`,
  `Unreachable { host, detail }`, `Timeout { host, op, ms }`,
  `RemoteMissing { host, bin }`, `RemoteTooOld { host }`,
  `Protocol { host, detail }`, `Failed { host, code, stderr }`. Three
  variants were added: `OtherProto { host, proto, ours }` (the "runs
  another agent-swarm version" case of section 6, typed so the TUI can
  show `⚠ needs update`), `Runtime(String)` (runtime dir refused, control
  path too long) and `Spawn(io::Error)`.
* **Stale sockets need a hard kill.** A shared connection ended with
  SIGTERM removes its socket; only SIGKILL (or a crash) leaves the file
  that `-O check` then answers with "Connection refused". The stale-socket
  test kills with SIGKILL.
* **The guard's failure is recognised by its text**: a guarded client
  with no connection prints "Connection closed by UNKNOWN port 65535"
  (exit 255); that is `NotConnected`. Before running ssh at all, a missing
  socket file is `NotConnected` (and `Closed` for `-O check`) at once.
  Since the review fixes, `LogLevel=INFO` comes first so that the text is
  printed, and an unexplained 255 without an open connection is
  `NotConnected` too.
* **Two connects at once**: an exclusive `flock` on
  `<runtime>/ssh/<name>.lock` serializes them, and the waiter re-checks
  and finds the first one's connection (see "Review fixes after phase 1":
  this replaced a pid-and-start-time lock file). As a safety net, a
  non-interactive opener whose stderr says "disabling multiplexing" (it
  lost the socket to another opener and stays in the foreground,
  measured) is killed and the open connection used.
* **Order of options**: ssh takes the first value of each `-o` option, so
  the control and guard options (`LogLevel=INFO` where stderr is read,
  `RemoteCommand=none`, `ControlPath`, `ControlMaster`,
  `ProxyCommand=false`, `BatchMode=yes`; the guard on every guarded call
  and on `-O check` / `-O exit`) come before `[ssh] args`;
  `ConnectTimeout` and `ServerAlive*` come after, so the user's own win.
  A flag sets its option directly and would override an earlier `-o`, so
  `[ssh] args` is an allow list (`-F`, `-o`, `-i`, `-p`, `-l`, `-4`,
  `-6`): only with it can `[ssh] args` not override the guard.
* **Limits not given in section 5**: `command_timeout_ms` and
  `connect_timeout_ms` are at least 500. `-O check` / `-O exit` run under
  the smaller of `command_timeout_ms` and 5 s. The control path limit is
  90 bytes (measured: 90 works, 91 fails).
* **Interactive connect** (`interactive = true`) inherits stderr, so a
  failure there is `Failed { code }` without classification: the person
  saw ssh's own message.
* **`all_groups`** also lists group names that only sessions carry (no
  `groups` row), and `""` only when there are ungrouped sessions.
* **`api snapshot` always prints its line**, also when the config or the
  database cannot be loaded (`error` set, the rest empty), and then exits
  1. A viewer takes the marker line whatever the exit status.
* **JSON round trip of `pass_ms`**: serde_json reads a float back to
  within about an ulp, not always bit-exactly; the property test compares
  it with a relative tolerance of 1e-12 and everything else exactly.
* **`config show`** prints `[ssh]` only when it differs from the
  defaults (and `[hosts]` only when there are hosts), so its output, and
  its `--json` shape, stay exactly as before for a config without other
  machines (an existing test pins that shape).
* **Removing a host** (`config::remove_host`) keeps comment lines above
  its `[hosts.<name>]` header (they go before what follows), as removing a
  `[keys]` entry keeps its comments; an implicit `[hosts]` left empty
  goes too.
* **Test fixtures** (since replaced: no daemon and no TCP, see 9.2):
  the private sshd counts as up when it logs "Server listening on
  127.0.0.1 port N", not by a TCP probe: on the development
  machine a per-program firewall (OpenSnitch) held the test binary's own
  connection to 127.0.0.1 for about two minutes, while `ssh` is allowed.
  The `closed` alias uses port 1 (a port picked free a moment earlier was
  once held until `ConnectTimeout`). The server gets `PerSourcePenalties
  no` when it knows the option, so the auth-failure test cannot lock the
  others out.

Phase 1, part B (sections 7.1, 7.2 and the tests of 7.3; `src/cli/host.rs`,
`src/cli/remote.rs`, `tests/host_fake.rs`, `tests/host_server.rs`):

* **`host connect --no-hold`** (not in 7.1): opens the connection(s),
  prints that they are open and returns at once; such a connection closes
  by itself after `idle_exit_s` without use.
* **Holding.** `host connect` keeps each connection in use with `-O
  check` every third of `idle_exit_s`, at most every 5 s (so a lost one
  is noticed soon) and at least 200 ms apart. A connection whose check
  says it is gone (closed or stale) is reported once and dropped; when
  none is left the command exits 1. A check that fails otherwise (killed,
  timed out) keeps the connection held and is said once (part B review
  fixes). SIGINT, SIGTERM and SIGHUP (handlers installed before the first
  connect, so a signal during the second connect still closes the first)
  close only the connections this command opened (`Connected::Opened`)
  and leave the others; the command then exits 0, or 1 when one of the
  connects had failed, a machine was not tried (a signal came while an
  earlier one was connecting: named on stderr as "not tried", round 3
  review fixes), a held connection was lost, or a connection it opened
  could not be closed (said on stderr as `closing <name>: ...`; the full
  review, third round). `--json` prints one
  object (`connected`, `failed`, `skipped`, `holding`) after connecting.
* **`host check` and viewing `host groups` without an open connection**:
  at a terminal (stdin and stderr) they open the shared connection
  interactively (one key touch for all calls of the command) and leave
  it open; it closes by itself after `idle_exit_s` without use. When they
  opened it they say so on stderr, with `agent-swarm host disconnect
  <name>` to close it now (not with `--json`). (Before the part B review
  fixes they closed it again; see there.) Not at a terminal they never
  try to log in and report "not connected"; `host groups` still prints
  the selection stored here and exits 1.
* **`host check` details** not fixed by 7.1: the round trip is one `true`
  over the connection; the clock difference is the remote's `now_ms`
  minus the middle of the `api snapshot` call; what fails the check is a
  *problem* (not reachable, the login shell failed, no or a broken
  agent-swarm there, its pass reported an error), while a version that
  differs from this one, a clock more than 2 s off, a chosen group that
  does not exist there (never `""`, the sessions without a group: that
  choice is not missing while there are none) and no groups chosen yet
  are *notes* that do not fail it. The search for agent-swarm (no agent-swarm at `bin`) is a
  small `sh -c` script (no single quote or backslash, so it reads the
  same in fish); its finds in the home are printed as `~/…`, each behind
  the marker `@agent-swarm-found@ `, and only marked lines count.
  Everything the other machine sends that is printed here goes through
  `output::clean` or, inside an `SshError`, `ssh::remote_text` (no
  terminal escapes from there).
* **`host groups` changes**: `--group`/`--all-groups` replace the
  selection, then `--add` and `--remove` apply. `--remove` from `"all"`
  is refused (it cannot be expressed: list the groups with `--group`),
  and so is `--remove` alone when nothing is chosen yet; removing the last
  group leaves an empty list (shown as "none"), not "not chosen".
  `--all-groups` conflicts with `--group` and `--add` (clap). The
  user-facing `--group`/`--add`/`--remove` do not take values that start
  with `-` (`--group=-x` does).
* **`--json`** also for `host add`, `rm`, `connect`, `disconnect` and
  `groups` (7.1 names it for `list` and `check`). `host list --json` has
  `connected: null` when the local check failed (it timed out).
* **`host rm`** of an unknown name is an error; a disconnect that fails
  stops it (exit 1) and the entry is kept (part B review fixes). `Paths::host_cache_file`
  names `<cache>/hosts/<name>.json` for phase 2.
* **Reserved host name**: `local`, in any case, is refused by
  `host_name_problem` (it will stand for this machine).
* **The pre-parser** (`args::PreCli`) knows `--json`, `-g`, `-H`, and
  `--help`/`--version` as plain flags; all of them are passed along in
  front of the subcommand. Its trailing argument does *not* allow hyphen
  values: with that, clap took `-Hnugget` or `-gwork` for the start of
  the rest. So an option it does not know before the subcommand makes it
  fail, and the normal parser reports it (exit 2). It never looks at a
  command line whose first word is `hook`, and when it does not find
  `-H` the normal parser decides exactly as before. A `-H` that reaches
  the normal parser anyway is refused with "must come before the
  subcommand"; `-H` after the subcommand is clap's "unexpected argument".
  An argument that is not UTF-8 is refused with `-H` (exit 2).
* **Refused with `-H`** (exit 2): `host`, `completion`, `hook`, `api`,
  no subcommand (also with only `--json` or `-g`), and an option as the
  first word of the rest (only possible after `--`).
* **Exit status of `-H`**: the remote command's own; 255 when the machine
  could not be reached (no open connection without a terminal, ssh's own
  failure); 2 for a refused command line; 1 for a local error (unknown
  host, config, the message file). A remote command ended by a signal
  exits 128 + N: ssh itself reports a remote signal as 255, so every `-H`
  command runs there as `sh -c '"$@"; exit $?' agent-swarm <bin>
  <args>` (the `; exit $?` keeps the shell from exec-ing the command).
  The remote therefore needs `sh`; the login shell (fish included) only
  starts it. Killed here by a signal: 128 + N as well.
* **`TERM` fallback**: the attach wrapper is `infocmp "$TERM" >/dev/null
  2>&1 || export TERM=xterm-256color; "$@"; exit $?`, so a missing
  `infocmp` also falls back.
* **The terminal rule** is decided with this version's parser; a command
  line it does not parse (a newer agent-swarm there) by its leading words
  (`session attach`, or `recover` without `-y`/`--yes`/`--dry-run`). With
  `--help`/`--version` first there is no terminal and no rewrite.
* **`--message-file`** is found with the real parser: each word that ends
  with the parsed file name is replaced by a sentinel in turn, and the
  word whose replacement changes the parsed `--message-file` is the one
  rewritten to `-` (also the `--message-file=<file>` form). A title, path
  or message that equals the file name or reads `--message-file` is never
  taken for it; a command line this version does not parse is passed on
  unchanged. The file is read here with `read_to_string` (a file that is
  not UTF-8 is a local error, as for a local `--message-file`).
* **`-H` at a terminal without an open connection** logs in directly for
  that one command (`Ssh::foreground_command` of part A, section 4.3); it
  does not open the shared connection.
* **tmux `-u` (a fix outside this section).** The `-tt` attach test over
  the private sshd found that a remote agent-swarm saw every session as
  not running: an sshd session usually has no UTF-8 `LANG`, and tmux then
  replaces the unit separators of `list-panes -F` (and non-ASCII text)
  with `_`. Every call to the tmux server except `attach` now passes `-u`
  (after `-L <socket>`, because `x_tmux_launch` pins `tmux -L <socket>`
  after `systemd-run --`; `tmux -V` asks no server and passes neither).
  Regression test:
  `host_fake::a_command_without_a_utf8_locale_still_sees_live_panes`.
  The attach itself is unchanged (it draws for the terminal it runs in).
* **Not done** (since replaced in part: every config edit now holds a
  lock, so edits of different settings keep each other's changes; a
  machine's `groups` are still replaced whole, see K4 under "Review
  fixes after the phase 3 wiring"): config edits by `host add/rm/groups`
  are not locked against each other (a read-modify-write, like saving
  `[keys]`); two at the same moment can lose one change. The README lists
  it under known limitations.

Review fixes after phase 1 (two reviews and a skeptic pass; each fix
started with a test that failed):

* **A quiet ssh hid the texts matched.** With `LogLevel QUIET` in the
  user's ssh config, `-O check` on a stale socket printed nothing (an
  error instead of `Stale`: `connect` failed for good and never removed
  the file), and a guarded call without a connection returned exit 255 as
  output instead of `NotConnected`. `-o LogLevel=INFO` now comes first on
  every call whose stderr is read (not `ERROR`: it hides the guard's
  line), and a guarded call that exits 255 without a text `classify`
  knows asks `-O check`: anything but `Open` is `NotConnected`. The
  foreground client (a person at a terminal) keeps the user's level.
  Test: the private server's `quiet` alias.
* **Flags in `[ssh] args` overrode the guard** (`-J` broke every guarded
  call, `-S`/`-M` replaced the control settings, `-O` made every call a
  control command, `-q` silenced everything): an allow list, see 4.3.
* **A `RemoteCommand` in the user's ssh config broke every call**:
  `-o RemoteCommand=none` on the guarded, direct and opening calls. Test:
  the private server's `remotecmd` alias.
* **Two connects could both hold the lock** (two takers of one stale lock
  file: the second one's removal deleted the first one's new lock; `Drop`
  removed whatever was at the path; another PID namespace always saw the
  owner as gone). Now a kernel lock: `flock` (exclusive, non-blocking,
  polled until the deadline) through `rustix` (already in `Cargo.lock`
  through crossterm; `std::fs::File::lock` needs Rust 1.89, the crate
  declares 1.85, and `unsafe` is forbidden). The file is opened
  close-on-exec (std's default), so the ssh opener never inherits the
  lock; it is never removed. The "disabling multiplexing" stop stays for
  the non-interactive opener.
* **`AGENT_SWARM_RUNTIME_DIR` was not passed into sessions**; now it is,
  like the config, data and cache dir overrides.
* **The remote command line was wrong for fish** (`a\` became `'a\'`, an
  unterminated string there): `ssh::remote_quote`, see 4.4, used for
  every remote command line (`remote_command`, `-H`'s `sh -c` wrapper,
  `host check`'s search script).
* **A space, `%` or `$` in the runtime dir broke the control path**:
  refused, see 4.2 (`$` since the full review: ssh expands `${VAR}` in a
  ControlPath).
* **Hardening**: the runtime dir check looks at a symlink before following
  it (another user's is refused); the opener's `.err` file is created
  with `create_new` after removing an old one, so a planted link is never
  followed. (On a default kernel, `fs.protected_symlinks=1`, neither was
  exploitable.)
* **Hardening**: at most 32 MiB of output per stream; more kills the
  child and is `Protocol`.
* **A finished call could be reported as a timeout** when the deadline
  passed inside the pipe grace period; with the exit status known, the
  output is returned.
* **`disconnect` returned before the connection was gone** (ssh answers
  `-O exit` before the connection has shut down): it now waits up to 2 s
  for the socket to go, and handles one still there like a stale socket.
* **A host written as dotted keys could vanish** (`[hosts]` then
  `nugget.groups = "all"`: removing `groups` left an empty dotted table,
  which prints as nothing, and the result still validated). An edit that
  empties a dotted table gives it a header of its own (`[hosts.nugget]`).
  Removing a host written that way keeps the other hosts (tested).
* **Test fixtures**: the private sshd is started through `setpriv
  --pdeathsig TERM` (since replaced by `sshd -i` per connection and a
  watcher, 9.2); the fake ssh keeps the first value of a
  repeated `-o`, like ssh; the `notify` test's helper tmux server removes
  its socket file.
* **The wire words are pinned**: `Status`, `StatusSource` and `Cause` are
  read strictly (an unknown word fails the whole snapshot, which is
  intended); a unit test pins the words each writes for `PROTO = 1` and
  says to bump `api::PROTO` when they change. The rule is stated next to
  `PROTO`.

Review fixes after phase 1, part B (two reviews and a skeptic pass; each
fix started with a test that failed, unless noted):

* **`host connect` could die while closing** (G1). Its terminal closed
  (writes fail with EIO although SIGHUP is caught) made `println!` panic
  (exit 101), and a gone reader of its piped output made the broken-pipe
  hook exit 141; every connection after that line stayed open (with an
  already-open machine listed first, even the only one it opened). It now
  closes everything it opened first and prints afterwards, and from the
  first connect on writes with `writeln!` and ignores a failed write (the
  `--json` object too: not `print_json`, which exits 141). Tests:
  `host_fake::host_connect_closes_everything_when_its_output_is_gone`
  (a pipe without a reader, then SIGINT) and
  `host_connect_closes_its_connections_when_its_terminal_is_closed`
  (the `Terminal` fixture's tmux server killed: its shell dies of the
  hangup and the kernel sends SIGHUP to the foreground process group, as
  when a terminal window is closed).
* **A killed or failed check counted as a lost connection** (G2). Ctrl-C
  at a terminal reaches the whole foreground process group, including an
  `ssh -O check` running at that moment; the hold loop then dropped a
  connection it had opened and never closed it, and the check right
  after opening made a fresh connection count as failed, left open.
  `Ssh::check` runs a check ended by a signal (no exit status) once more;
  the hold loop drops a connection only on `Closed` or `Stale`, keeps it
  on an error (said once, until it answers again) and closes it at the
  end; and when the check after opening fails, `open_with` sends `-O
  exit` before returning the error. Tests: the fake's `check-sigint-once`
  and `check-sigint` switches (`host_fake::a_check_killed_by_ctrl_c_is_not_a_lost_connection`)
  and `ssh::tests::a_check_killed_by_a_signal_is_run_once_more`.
* **`host check` and `host groups` no longer close the connection they
  opened** (G3). The promise could not be kept (Ctrl-C ended the process
  before the drop guard ran) and broke others (it cut off an attach in
  another terminal that had started to use the connection meanwhile, and
  a `host connect` that found it open reported it lost). They leave it to
  idle out and say so; see the entry under part B above. Test: the
  changed `host_fake::at_a_terminal_commands_open_the_connection_themselves`.
* **Text from the other machine reached the terminal unfiltered** (G4):
  `SshError::Failed { stderr }`, `Unreachable { detail }`, `Protocol
  { detail }` and the `Runtime` text classified from ssh's stderr are now
  built by `SshError::failed`, `unreachable` and `protocol`, which pass
  the text through `ssh::remote_text`: control characters other than
  newline and tab are written out, and it is cut to 2,000 characters
  (then `…`). Fixed at the source, so the TUI gets it clean too. Test:
  `ssh::tests::ssh_errors_built_from_hostile_output_show_no_control_characters`.
* **`host rm` removed the entry although closing failed** (G5); then no
  agent-swarm command could close that connection. It now stops, keeps
  the entry, exits 1 and says to try again. Test: the fake's
  `exit-fails` switch (`host_fake::host_rm_keeps_the_entry_when_closing_fails`).
* **Exit status of `host connect`** (G6): 1 when a connect failed or a
  held connection was lost, also when Ctrl-C ends the hold afterwards;
  0 otherwise. Test:
  `host_fake::host_connect_exits_1_when_a_held_connection_was_lost`.
* **A greeting of the login shell became the "found agent-swarm" hint**
  (G7): every non-empty line of the search script counted. Each find now
  carries the marker `@agent-swarm-found@ ` and only marked lines count
  (also after text without a newline). Test: the fake's `noise` switch in
  `host_fake::host_check_reports_what_is_there_and_what_is_wrong`, with
  agent-swarm elsewhere and nowhere.
* **Every `-H` command handed ssh the caller's stdin** (G8). ssh reads
  and forwards its stdin whether or not the remote command reads it, so
  in `... | while read s; do agent-swarm -H nugget session stop "$s";
  done` the first call swallowed the other lines. ssh now gets a null
  stdin unless a terminal is requested, a local message file is piped,
  this version's parser says the command reads stdin (`--message-file -`
  of `launch` or `session send`), or it does not parse the command line
  and a word is `-` or ends in `=-` (a newer agent-swarm there may read
  stdin). The fake ssh now reads its stdin the way ssh does (through a
  FIFO, whether or not the command reads it). Tests:
  `host_fake::h_in_a_read_loop_leaves_the_remaining_lines` and the same
  loop over the private server with the real ssh in
  `host_server::host_commands_and_h_over_a_real_connection` (it failed
  with the fix switched off: only the first line was handled), and
  `remote::tests::stdin_only_for_commands_that_read_it` (no failing-first
  run: it tests the new `Plan::reads_stdin`, which did not compile
  before).
* **Known limitation, documented** (G9): a program that gives its shell a
  pseudo-terminal (some agent tools do) counts as a person at a
  terminal, so a `-H` command, `host check` or `host groups` from it can
  start a login and make a hardware key ask for a touch; nothing logs in
  without that touch.

Review fixes after phase 1, round 3 (four reviews, each finding challenged
by a skeptic; each fix started with a test that failed, unless noted):

* **R1, an error of the check was "not connected".** `foreground_command`
  and `host check`/`host groups` (`use_connection`) asked `connected()`,
  which turns every error into `false`: a missing ssh program or a check
  that timed out was reported as "not connected; run host connect", and
  at a terminal a check that timed out started a second, direct login.
  Both use `check()?` now. (`connected()` stays, for display only: `host
  list` already used `check`.) The unit tests' `write_script` now waits
  until the script can be executed (ETXTBSY), as the one in
  `tests/common/ssh.rs` does; that was the flaky
  `the_foreground_guard_keeps_the_users_log_level`. Tests:
  `ssh::tests::a_failing_check_is_not_taken_for_a_closed_connection`,
  `host_fake::an_error_of_the_check_is_not_reported_as_not_connected`.
* **R2, a connect at a terminal that timed out could leave the terminal
  without echo** (SIGKILL to an ssh at a passphrase prompt). The opener
  that has the terminal gets SIGTERM, up to 1 s to end, then SIGKILL
  (`rustix::process::kill_process`; rustix's `process` feature was
  added). Other children keep the immediate SIGKILL.
* **R3, a session refused over an open connection was "not connected"**
  (fact M1). `classify` recognises "Session open refused by peer" as the
  new `SshError::SessionRefused { host }` (its message names
  `MaxSessions` and attaches); and `run_line` asks `check` before it
  reports the guard's line as `NotConnected`: with an open connection it
  is `Failed` with ssh's text. `host check` reports such a machine
  reachable, with the problem. README: known limitation.
* **R4, `remote_quote("=foo")` was unquoted**: zsh rewrites a leading
  `=word`. A word starting with `=` is quoted now (`--opt=x` is not).
  (zsh is not installed on the development machine: the zsh round-trip
  test skips itself there.)
* **R5, timing and signal assumptions in unit tests**: the 200 ms call
  is tried again while it times out; the 2 s bound is 2.8 s; the fakes
  end a check with `kill -KILL $$` (a test run started with SIGINT
  ignored, a background job of a non-interactive shell, passes that on:
  `sh -c '<test binary> <name> & wait'` failed before).
* **R6, the user's ssh config could change how a call runs** (facts M2
  to M4). `-o ClearAllForwardings=yes` comes first on every call, the
  opener included; `-o EscapeChar=none` on every call with a terminal
  (measured over the shared connection: with the default, `~.` after
  Enter ended the attach); `[ssh] args` refuses `-o
  ForkAfterAuthentication|StdinNull|SessionType|LocalForward|RemoteForward|DynamicForward`
  (any case, `-o N=v`, `-o "N v"`, `-oN=v`). `StdinNull`, `SessionType`
  and `ForkAfterAuthentication` are not pinned, and `IgnoreUnknown` is not
  used (M4); a host set up for tunnels only in the user's own config is a
  README known limitation. Tests: the argument lists
  (`every_call_clears_forwards_first_and_terminals_have_no_escape_character`),
  `ssh_server::the_port_forwards_of_the_users_config_are_left_alone` and
  `a_tilde_line_typed_into_a_terminal_reaches_the_remote` (both failed
  with the options switched off).
* **R7, adding a host to an inline `hosts = { ... }` lost the file's
  closing comments** (moved into the new table's decor, which an inline
  table drops): they are moved only when the new table is a table.
* **R8, a `$XDG_RUNTIME_DIR` that is not UTF-8 failed every command**:
  it is no longer refused; `resolve` then falls back to
  `/tmp/agent-swarm-<uid>`.
* **R9, comments of a host written with dotted keys or inline.** Removing
  such a host, and removing the last key of a dotted host, move the
  comments of its lines to the next line of the table with the header
  (`[hosts]`), in the order toml_edit prints the lines; without one,
  before the next table or at the end of the file. (toml_edit prints the
  lines of one dotted table together, so "the next line" is the next one
  as printed, which for interleaved dotted keys is not always the next
  one as written.)
* **R10, a hand-written `groups = [" herald "]` was used untrimmed**:
  `GroupSelection::from_config` and `group_rows` normalise like `host
  add` and `host groups`.
* **R11, `host rm` could not remove an entry while the control path was
  refused** (`AGENT_SWARM_RUNTIME_DIR="/tmp/my dir"`): such a path was
  never used, so no connection can exist; the entry is removed. Errors
  of closing a connection still keep it.
* **R12, `host connect a b`: a machine not tried because a signal came
  appeared nowhere.** Named on stderr ("not tried (stopped by a signal):
  b"), `skipped` in `--json`, and exit 1.
* **R13, the private sshd ran more of the user's setup than needed**:
  `PermitUserRC no`, `SetEnv HOME=<fixture>/home` (9.2). No test depended
  on the real home (the remote `bin` wrappers set their own `HOME`).
* **R14, the "no fake ssh left" check could not see a hung fake**
  (`exec sleep 60` replaced its command line): the fake loops instead; the
  test also checks that no opener ran during the hang. Shown to fail with
  the timeout's kill removed from `exec`.
* **R15, the fake opened over an existing socket file**: it now behaves
  like ssh without `-f` (9.1), so `connections_refused_stale_and_concurrent`
  proves that the stale file was removed (shown to fail with the removal
  switched off). New: `ssh_fake::an_opener_that_finds_the_socket_taken_is_stopped`
  (both outcomes of the "disabling multiplexing" branch; no failing-first
  run, it tests existing behaviour).
* **R16, a server test could skip itself unnoticed**:
  `AGENT_SWARM_TEST_REQUIRE_SSHD` makes a skip a panic; a port taken in
  between is tried again (three attempts).
* **R17, `host_check_reports_what_is_there_and_what_is_wrong` depended
  on the machine** (`command -v` on `/usr/bin:/bin`, `/usr/local/bin`):
  the expected hint now includes what this machine has there.
* **R18, a held `host connect` could outlive a failed test, and some
  waits had no limit**: `KillOnDrop`, `Lines` (each line at most 30 s)
  and `wait_exit` in `tests/common/ssh.rs`, used by `host_fake` and
  `host_server`.
* **R19, fixed sleeps as assertions** in `host_fake`: `wait_until` on the
  number of checks.

The private server without TCP, and review fixes Q1 to Q3:

* **No TCP in the default test run**: a desktop firewall (OpenSnitch)
  asked about the fixture's loopback connections and turned unanswered
  questions into deny rules. The server is now `sshd -i` per connection
  through `ProxyCommand` (9.2); `ssh_server::a_closed_port_is_unreachable`
  (real TCP, a port the test bound and released, no longer port 1) is
  `#[ignore]`d, and the unreachable texts are covered by unit tests on
  literal texts and a `connect` through a script.
* **Q1, a quoted name passed the refusal in `[ssh] args`**: ssh removes
  double quotes around and inside an option's name (`-o '"StdinNull" yes'`
  sets it); the name is compared with every `"` removed. (Replaced by P1
  below: that check could still be passed.)
* **Q2, `-H` at a terminal failed with an unusable control path** (a
  space in it, or too long) where it used to log in directly: that error
  of the check now means "no connection can exist", so a terminal gets
  the direct login; without a terminal it is still the error. Every
  other error of the check is still returned.
* **Q3, a hung fake ssh ran on after its test died**: each of its waits
  (`hang`, `race-gone`, "already exists") gives up after about 60 s,
  exit 255.

Review fixes P1 to P5 (each fix started with a test that failed):

* **P1, `[ssh] args` could still set a refused option**: Q1's name check
  was passed by forms ssh reads differently (`"StdinNull"yes`,
  `=StdinNull yes`, a leading line break; measured with `ssh -G`). The
  name is no longer worked out from any text: a `-o` option must be
  `Name=value` or `Name value` with a plain ASCII name (4.3), anything
  else is refused with a message of its own. Test:
  `config::tests::ssh_args_refuse_an_option_not_written_plainly`.
* **P2, the fixture could signal a stranger whose pid was reused**
  between its snapshot of `/proc` and the read of a start time: a child
  is kept only if the read that gives its start time names the parent and
  the parent is still the same afterwards; a client found by its
  arguments only if its start time is the same before and after. Tests:
  `ssh_server::a_pid_reused_after_the_snapshot_is_not_taken_for_a_child`,
  `a_pid_reused_while_its_arguments_are_read_is_left_out`.
* **P3, connections made inside the test process ran the developer's
  `$SHELL`** for the `ProxyCommand`: the fixture's ssh is a wrapper that
  sets `SHELL=/bin/sh` (9.2). Test:
  `ssh_server::the_fixtures_connections_run_with_shell_bin_sh`.
* **P4, a claim too wide**: after the test process is killed, a command
  still running in a session without a terminal is not signalled (9.2).
* **P5, dropping the fixture ended any process with its `ssh_config` as
  an argument** (an editor): only processes named `ssh` with `-F <cfg>`
  next to each other are its clients. Test:
  `ssh_server::dropping_the_server_leaves_other_programs_with_its_config_alone`.

Review fixes N1 and N2 (each fix started with a test that failed):

* **N1, P1 refused a `-o` with blanks before the name**: `["-o User=me"]`
  (one word, the value `" User=me"`) and `["-o", " User=me"]` were
  refused, though ssh skips spaces and tabs before the name and reads
  them correctly (measured with `ssh -G`). Leading spaces and tabs, only
  those two, are skipped before the plain form is checked, so the name
  checked is the one ssh reads (` StdinNull=yes` is refused by name); a
  line break, carriage return, no-break space, `=`, `"` or `#` before the
  name is still refused for the form. Test:
  `config::tests::ssh_args_skip_blanks_before_an_option_name`.
* **N2, the hard-kill test passed without testing anything** when its
  helper failed after starting the server (its output then ends with
  `test result: FAILED` and no pids): it skipped as if no server could
  start. It now skips only when the helper printed `NO-SERVER`; a helper
  that ends without its pids fails the test with the helper's output.
  Test: `ssh_server::the_private_sshd_ends_when_the_test_process_is_killed`.

Phase 2, step 2A (the TUI's state per machine, no visible change;
`src/tui/world.rs`, `src/tui/app.rs`, `src/tui/rows.rs`, `src/tui/runtime.rs`,
`src/tui/view*`):

* **Messages of other machines are wrapped, not extended.** `Msg::Status`,
  `Msg::Preview` and `Msg::AttachDone` keep their fields and mean this
  machine; another machine's arrive as `Msg::Host(HostId, HostMsg)`. The
  constructors `Msg::status`, `Msg::preview` and `Msg::attach_done` pick
  the form. Reason: the property tests in `tests/x_cli_tui.rs` match these
  types exhaustively and were to stay unchanged.
* **`Action` carries no machine**; the envelope does:
  `ActionRequest { host, action, shown }` (`shown` since phase 3). Every id
  and group name in the action is one of `host`'s.
* **`App` derefs to this machine's `World`** (`local`), so `app.sessions`,
  `app.pending` and the rest keep their meaning; the others are
  `remotes: Vec<World>`, kept sorted. `pending` is per `World`.
* **Order of machines**: this machine first, then the others by name,
  compared byte by byte (`HostId`'s derived order: `Beta` before
  `alpha`).
* **Folding while a filter is active**: machine rows show expanded and do
  not fold; the key says "machines stay expanded while a filter is
  active", as groups already did.
* **The header's health** (pass time, tmux state, pass errors) stays this
  machine's; how another machine's shows is its host row and preview.

Phase 2, step 2B core (the workers that watch other machines;
`src/core/hosts.rs`, `tests/hosts_fake.rs`, `tests/hosts_server.rs`):

* **Two states more than 8.1 names**: `Waiting` ("waiting to connect":
  another machine's connect goes first) and `Lost`, kept apart from
  `Failed`. `HostState::label` gives the row's words.
* **`Failed` has two kinds** (`Failure::connection_open`). With the
  connection open (agent-swarm there is missing, too old, another snapshot
  format, or `SOFT_FAILURE_LIMIT` fetches failed) the worker fetches again
  every `RETRY_SLOW` (30 s, or `interval_ms` if longer) and keeps the
  connection alive. Without one (the login failed) it never retries by
  itself: once per interval it looks whether a connection has appeared
  and then uses it. "Retry slowly" never means logging in again.
* **Labels added to 8.1's first list**: `⚠ timed out` (also `OtherLogin`,
  another process's login that did not end in time), `⚠ ssh not found`,
  `⚠ no free session` and `⚠ error`; `Lost` is `⚠ connection lost`.
  `⚠ no free session` (`Problem::SessionsFull`) stands for
  `SshError::SessionRefused`: the connection is open, but that machine's
  sshd gives out no further session on it (its `MaxSessions`; every
  attach through the connection holds one). A fetch refused so is a soft
  failure (below).
* **A failed fetch is soft**: over an open connection a timeout, protocol
  or other error is reported as `HostEventKind::FetchFailed` with a count
  and the machine stays connected; the `SOFT_FAILURE_LIMIT`-th (3) in a
  row makes it `Failed` (open). A good fetch or `Refresh` brings it back.
  A fetch that says `NotConnected` is `Lost` at once. The warning "fetch
  failed" is logged for the first failure of a row, and at most once in
  `FAIL_LOG_GAP` (5 min) per machine; the other failures are logged at
  debug level (the consumer is told about every one).
* **No groups chosen** (`groups` absent, or an empty list): the machine is
  still fetched (only `all_groups` comes back, which the picker needs), at
  the folded rate `SLOW_POLL` (10 s, or `interval_ms` if longer). Only
  "absent" opens the picker by itself.
* **Keep-alive** while connected, also while suspended: `-O check` every
  third of `idle_exit_s`, between 200 ms and 5 s (`keepalive_period`, as
  `host connect` holds).
* **Disconnect** while `Connecting` is ignored; a `Disconnect` that fails
  leaves the state as it was and is reported as
  `DisconnectFailed`. A connection closed elsewhere (`host disconnect` in
  another terminal) is reported as `Lost`.
* **Order of `auto` connects** is the order in which the workers ask for
  the turn (`Turns`), not the order of the config.
* **Cache file**: `{format, proto, groups, saved_ms, clock_ms, snapshot}`
  (`CacheRecord`; `groups` sorted, without duplicates). Only a snapshot
  without a pass error is written; "changed" ignores `host.now_ms`,
  `pass_ms` and `panes.taken_at_ms` (`comparable`). It is read only when
  `CACHE_FORMAT`, `api::PROTO` and the groups match, and arrives as
  `Cached` before the first `State` event. After a change of groups the
  file is for the old ones; the consumer drops its cached rows itself.
  For the write rate see H7 and H10 below.
* **Clock offset**: rounded half away from zero to whole seconds,
  `applied` only above `CLOCK_APPLY_MS` (2,000 ms); a snapshot without a
  clock (`now_ms <= 0`) gives none. The middle of the round trip is
  corrected by half the other machine's pass (H9).
* **Round trip** shown (`Fetched::rtt`) is the whole call minus the
  other machine's `pass_ms`.
* **The preview helper** (`hosts::session_output`) runs `--json session
  output -n <lines> --escapes -- <id>`: `--json` keeps a chatty login
  shell out of the text, `--` keeps an id or title that starts with `-` a
  target.
* **Without `[hosts]`** `Hosts::start` starts no thread.
* **Stop** cancels every ssh call in progress (a pending connect and a
  wait for another process's lock too) and waits at most `STOP_LIMIT`
  (3 s); open connections stay open; no event starts after it returns
  (H3, H5).

Phase 4 (`host install`, `host update`, versions, `doctor`, static builds,
`recover -g`; `src/cli/host/install.rs`, `src/cli/doctor/hosts.rs`,
`.github/workflows/release.yml`, `tests/host_upkeep.rs`):

* **Commands**: `host install <name> [--from <file|dir>]` and
  `host update <name>... | --all [--from <file|dir>]`. `--from <dir>`
  takes its `agent-swarm-<target>`; without `--from` this program's own
  executable is sent, only to a machine of the kind this build runs on.
  `host update` skips a machine with nothing at the target; a skip counts
  as success for the exit status (1 when any machine failed).
* **`--json`** prints an array, also for one machine: `host`, `outcome`
  (`installed`, `same`, `skipped`, `failed`), `path`, `placed`
  (`configured`, `found`, `default`), `platform`, `source`, `bytes`,
  `version`, `replaced`, `previous_version`, `made_executable`, `bin_set`,
  `error`, `ok`.
* **Where it goes** (`destination`): a `bin` with a `/` is used as it is
  (`~/` and a relative path are taken from that machine's `$HOME`); its
  directory is not created. A bare `bin` goes where that machine's shell
  finds it, else to `~/.local/bin/<bin>`, the only directory created. When
  the bare name then does not answer (exit 127: the `PATH` of commands run
  over ssh lacks `~/.local/bin`), `[hosts.<name>] bin` is set to the path
  (`config::set_host_bin`). Paths are shown, and `bin` written, as `~/…`
  when under that home.
* **The steps** differ from 8.3's "write, make executable, rename, then
  check": one marked probe call (`uname -s`, `uname -m`, `$HOME`, where a
  bare `bin` is found), one call for what is at the target (its POSIX
  `cksum`, executable, link, script), the old file's version in a step of
  its own (H5 below), an ELF file for another machine type refused before
  anything is sent, the same file there (equal `cksum`) not sent again.
  Otherwise the bytes go to `<target>.agent-swarm-new.<unique>`
  (`temp_path`, `NEW_SUFFIX`) under `SEND_TIMEOUT` (10 min), the checksum
  is compared there and here, the file made 0755 and run there with
  `version --json`; only when it answers as agent-swarm is it renamed over
  the target (`mv -f`), and agent-swarm must then answer through `bin`.
* **Remote scripts** contain no `'` and no `\` (they read the same in
  fish) and take every path as a positional parameter of `sh -c`; every
  line that counts carries `MARKER` (`@agent-swarm-install@ `), so a
  login shell's greeting is never an answer.
* **Versions**: `install::version_note` ("it runs agent-swarm X, this
  machine Y") is the one text of `host check`, `host list`, `doctor` and
  the TUI's host preview. `host list` asks a machine only over an open
  connection, under `LIST_VERSION_TIMEOUT` (2 s), says nothing when it
  does not answer, and adds the note to the STATE cell; its `--json` has
  `version` only when the machine answered, so the shape an existing test
  pins stays.
* **`doctor`** has a section only when `[hosts]` has an entry: `ssh`
  (`ssh -V` under 5 s), `runtime dir` (read only, creates nothing) and one
  `host` line per machine (its control path, then open, not connected or
  a dead socket file; the version over an open connection under 3 s). It
  never logs in, and every problem there is a warning. Config problems
  stay with the existing `config` check.
* **Release workflow**: on a pushed tag `v*` and on `workflow_dispatch`.
  Each target is built natively (`ubuntu-24.04`, `ubuntu-24.04-arm`) with
  `musl-gcc` (`-mno-outline-atomics` on aarch64), checked to be statically
  linked (`file`, `ldd`) and to answer `version --json`, then
  `SHA256SUMS` is written. A release is made only for a pushed tag (I8);
  a manual run keeps the files as a workflow artifact.
* **`recover -g` repeats** (`RecoverArgs.group: Vec<String>`): a session
  in any of the groups; `-g ""` is the ungrouped sessions (before, it
  matched nothing); names are compared trimmed, as `GroupSelection` does.
  `RecoverOptions` keeps `group` (the TUI's) and gains `groups`;
  `chosen_groups()` joins them. One `-g <name>` behaves as before.

Phase 2, step 2B (other machines in the TUI; `src/tui/app/hosts.rs`,
`src/tui/view/hosts.rs`, `src/tui/runtime.rs`, `tests/tui_hosts_e2e.rs`):

* **Plumbing**: worker events arrive as `Msg::Host(host,
  HostMsg::Event(..))`; the reducer asks with `Effect::Host(HostEffect::
  {Send, SaveGroups, SaveView})`. The UI thread never calls ssh: the
  picker's config write and every `meta` write run on a `store` thread,
  whose answer to a group save is `Msg::HostGroupsSaved`.
* **View state** of another machine is one `meta` entry,
  `tui.host.<name>` (`view_key`), JSON `{"folded": bool, "collapsed":
  [name | null]}` (`null`: the ungrouped sessions). That machine's own
  `collapsed` flags are ignored. This machine's own row folds in memory
  only.
* **Live rows**: another machine's rows count, take actions, previews and
  `next_waiting` only while `World::live()`: connected, a fresh answer
  since that connect (`Link::fresh`) and a worker that has not died
  (P1, P6). Otherwise they are dimmed with `as of …` (`Link::data_ms`) and
  not counted, also right after a connect.
* **Row words beyond 8.1**: `waiting to connect`, `connected · 14 ms`,
  `· ⚠ 2 failed` while fetches fail, `⏎ retries` on a failure without an
  open connection, `⚠ not watched` after the worker died. As the row
  narrows the counts go first, then the hint, the details, the state; the
  name stays longest.
* **Enter and `C` on a host row**: Enter connects a machine that is not
  connected, lost or failed without a connection (`Link::needs_connect`),
  otherwise folds (a failure with the connection open folds too). `C`
  disconnects a machine that is connected, waiting or failed with the
  connection open (asking first while an action runs there, G3); on one
  that is connecting it only says "touch your key if it asks". A login or
  host-key failure says to run `agent-swarm host connect <name>` in a
  terminal: the TUI's connect never asks for input.
* **Keys without machines**: `connect` and `host_groups` are listed on the
  `?` screen only while machines are configured, and without `[hosts]`
  (or with `-g`) they have no default key (`Keymap::with_machines`, P5),
  so the screen and the key conflicts stay as before.
* **The group picker** opens by itself once (`Link::picker_opened`), only
  in normal mode, on the first answer while groups are not chosen; with a
  dialog or the filter open it waits for a later answer. `p` says the
  groups are not known yet before any answer or cache. A save that fails
  shows its error in the picker and changes nothing; names are saved as
  the config holds them (K6).
* **The text filter** matches the machine name only while machine rows
  are shown.
* **Attach** runs the guarded client (`Ssh::guarded_args` with a terminal,
  `BatchMode=yes`) with `session attach --no-start -- <id>`
  (`remote::attach_line`) on the UI thread, without a check first (K7).
  Its stderr is read, not shown (it holds ssh's "Shared connection …
  closed."); a failure is worded by exit status (`attach_failure`, V1).
  `HostCmd::Suspended` is sent around every attach, this machine's too:
  the workers only keep their connections alive, and one granted its turn
  to connect after that gives the turn back. A connect already running
  (or starting in the same instant) is not cancelled; it runs to its end,
  up to `connect_timeout_ms`, while the attached program has the terminal
  (H15).
* **Previews** of another machine run on one thread per machine
  (`preview-<name>`), at most one capture in flight per machine (V2), at
  most once per `REMOTE_PREVIEW_GAP` (1 s) per session, never while its
  rows are not live. Whether the lines are recorded (an ended session) is
  inferred: the session has no pane, or a dead one; the API does not say.
* **Host preview** has more than 8.1 lists: Reason (full text), Fix,
  Problem, Host name, Clock, Last contact, "Shown as of", Missing groups,
  and that machine's own pass and tmux errors.
* **With `-g`, or without `[hosts]`**, no worker starts, no machine row
  shows and no ssh runs.

Review fixes after step 2A (made with step 2B; each started with a test
that failed):

* **The archived toggle could lose the selection**: `toggle_archived` took
  the selected key after `refilter()`; it now takes it first.
* **A late preview reply cleared the in-flight mark of another one**:
  `on_preview` now clears it only for the reply's machine and id.
* **The new-session dialog shortened another machine's path with this
  machine's home**: `~` is used only for this machine's paths.

Phase 3 core (the executor for actions on another machine;
`src/tui/remote_actions.rs`, `tests/remote_actions.rs`):

* **One command per action, with `--json`**; values after `--`, options
  as `--option=value`, so a title, group or path starting with `-` is
  never an option. Delete is `rm --force`; a move to "ungrouped" is
  `group move -- <id>`; renaming the ungrouped sessions is `group rename
  -- '' <to>`. Blank group names are refused here with the local core's
  texts, because `""` means "ungrouped" there.
* **Time limits** (`plan`): `[ssh] command_timeout_ms` for a database
  change; plus `PASS_ALLOWANCE` (10 s) for stop and delete; plus that and
  `START_ALLOWANCE` (20 s) for a start, a launch and a started fork;
  restart one `PASS_ALLOWANCE` more. These are estimates from the code
  paths, not measurements.
* **Recover is two calls**, not 8.2's `recover --yes`: a dry run within
  the groups shown here (none shown: nothing is sent), then `recover --yes
  --limit=<n> --spacing=<ms> --verify=<ms> --group=<g>…`, spelled out so
  that the time limit (`recover_limit`: the dry run's count times pause,
  start, verify and a pass) holds whatever that machine's defaults are.
  Sessions that become candidates between the two calls are left for the
  next run. Progress is one line before each call, not one per session.
  Its messages name the machine ("recover on nugget: 2 up", "nothing to
  recover on nugget").
* **Fold state is never sent**: `SetCollapsed` for another machine is
  refused without a call.
* **Failures** are that machine's own text (`remote_message`: its last
  `agent-swarm:` line that is not a warning, with the lines after it;
  else clap's `error:` line; else the last line), control characters
  written out, cut to `MAX_MESSAGE_CHARS` (300), prefixed with the
  machine's name; exit 127 is the `RemoteMissing` text. Titles in
  messages are cut to 200 characters.
* **New `--json` fields** (output without `--json` unchanged): `launch`
  adds `start_error` and prints its JSON also when the start failed (then
  `agent-swarm: <error>`, exit 1); `session fork` adds `source` (`id`,
  `title`) and `start_error`, likewise; `rm` adds `title`; `session ack`
  adds `session` and `title`. `manager::launch_session` returns the
  created session with `LaunchOutcome::start_error` instead of failing.
  `recover`'s report types gained `Deserialize`, so the viewer words a
  report with `report_line`.

Review fixes after step 2B core (H1 to H16; each started with a test that
failed):

* **H1, a late turn message started a second connect**: a `Msg::Turn` is
  acted on only while the worker holds the turn.
* **H2, connects sent during a connect each started a login**: commands
  carry the time they were sent; a `Connect` sent before the last connect
  ended is dropped.
* **H3, stop waited for another process's connect lock** (up to
  `connect_timeout_ms`) and killed openers found through `/proc`: `Ssh`
  takes a cancel flag (`Ssh::with_cancel`, the workers' `stop`), checked
  in both lock waits, before the opener, in the opener's and the call's
  wait and in the disconnect wait. The `/proc` search is gone.
* **H4, a cancelled or timed-out call left a wrapper's children running**:
  a client with a cancel flag starts ssh in a process group of its own;
  cancel sends SIGTERM to the group, waits up to `TERM_GRACE` (1 s), then
  SIGKILL; a timeout kills the group. The interactive opener and clients
  without a flag are as before.
* **H5, stop waited for a callback that blocked**: `stop` waits at most
  `STOP_LIMIT` (3 s), leaves such a worker behind and logs its name. The
  callback must not block and must not call into `Hosts`.
* **H6, two logins could prompt at once**: one login at a time for all
  agent-swarm processes of the user, a lock `<runtime>/connect.lock`
  (`ssh::LOGIN_LOCK`) taken after the machine's own lock (how long it is
  held and the time limits around it: S2, S3). A connect that waits for
  it until its deadline fails with `SshError::OtherLogin` ("another
  agent-swarm is waiting for a login to finish (perhaps a key touch in
  another terminal)"). It is not in
  `<runtime>/ssh/`: tests require that directory to hold only
  `<name>.lock` and `<name>.sock`, and a host may be named `connect`.
* **H7, the cache file's age was not the age of the last contact**: an
  unchanged snapshot rewrites it once it is `CACHE_REFRESH_MS` (5 min)
  old, and at stop the newest record is written when newer than the file.
* **H8, a failed cache write was not tried again**: it stays due and is
  retried after the gap; only the first failure is logged.
* **H9, the clock offset included the other machine's pass**: it takes
  `now_ms` at the end of its pass, so `ClockOffset::estimate_with_pass`
  takes the middle of the round trip plus half `pass_ms` (between 0 and
  the round trip).
* **H10, the cache was written too often** (the file is read only at
  start, and activity times change on nearly every pass): at most once
  per `CACHE_MIN_GAP`, 60 s (8.1's first draft said 5 s), settable for
  tests (`HostsOptions`, with a floor: W1); a snapshot whose JSON is
  over `MAX_CACHE_BYTES` (8 MiB) is not cached (logged once per run).
* **H11, a stale socket was looked at with ssh every interval**: the
  worker removes it (`Ssh::remove_stale`: the machine's lock taken
  without waiting, checked again, removed only if still stale). When the
  next look comes after a busy lock or a failed removal: W4.
* **H12, text from another machine could break a log line**: the file
  logger writes control characters and U+2028/2029 escaped.
* **H13, interrupted cache writes left temporary files**: each worker
  removes plain files `.<name>.json.tmp-*` older than 10 min at start.
* **H14, tests that could not fail**: the stop test now has a call in
  progress, the cache test watches several gaps.
* **H15, a connect could start while an attach had the terminal**: a turn
  granted while suspended is given back and asked for again on
  `Suspended(false)`. A connect that is already running when the attach
  begins (or whose turn arrived in the same instant, just before the
  suspension reached that worker) is left alone and runs to its end, up
  to `connect_timeout_ms`, while the other program has the terminal: its
  key may blink meanwhile, and the row says "timed out" afterwards when
  nobody touched it. Cancelling it would cost a second touch later.
* **H16, a session not running there was an ordinary failure**: when the
  last stderr line is `agent-swarm: session '<t>' is not running`,
  `parse_output` returns `SshError::NotRunning` (checked before the text
  is cut).

Follow-up review fixes for the workers and the SSH layer (S1 to W7; each
started with a test that failed, apart from the comments):

* **S3, the login lock** `<runtime>/connect.lock` is held only while the
  opener runs: it is let go as soon as the opener's exit is known (and
  when the opener lost a race to another connection), not over the checks
  and a possible `-O exit` after it, which cannot start a login.
* **S2, the opener has its own time limit**: the whole
  `connect_timeout_ms` from its start, apart from the deadline of the
  waits before it (4.3). A login lock taken only after that deadline
  starts no opener (`OtherLogin`; logged as "the deadline passed before
  the login could start").
* **S1, `host connect` and other logins**: in holding mode its connects
  (only they) carry the signal flag as their cancel flag, so a Ctrl-C
  ends a wait for another login at once; the machine counts as "not
  tried", as for a signal before its connect. The checks and the closing
  at the end use the client without the flag. Without `--json` it prints
  `<name>: waiting for another login to finish (a key touch in another
  terminal or in the TUI?); Ctrl-C stops waiting` once per connect, when
  the login lock is taken or the machine's own lock stays taken for more
  than `WAIT_NOTE_AFTER` (300 ms) (`Ssh::with_wait_note`; the TUI's
  workers have none). The test of a connect stopped by Ctrl-C (R12) now
  expects that machine to be "not tried".
* **W3, cancelled calls of the workers** (only `Hosts::stop` cancels them),
  the first check at a worker's start included, are logged at debug
  level, not as failures, and change neither the machine nor the cache
  (`Worker::given_up`).
* **W4, the check after a busy lock**: when a stale socket file cannot be
  removed because a connect of another process holds the machine's lock,
  the next look comes after one interval (that connect may be opening the
  connection); only a failed removal waits `RETRY_SLOW` (30 s).
* **W1, the cache gap set for tests** is at least 100 ms
  (`CACHE_GAP_FLOOR`), so that a write that keeps failing is not retried
  in a tight loop.
* **Y1, `SshError::Spawn` means that no client ran**: a client that was
  started and then could not be waited for is `Failed` ("waiting for the
  ssh client failed").
* **S4 and W2** are comments only (the cancel branch of `exec`; what
  `Hosts::stop` leaves behind). **S5**: the two tests that start a loop
  of their own reap it in a guard (`Reap`) also when an assertion fails.
  **W6 and W7**: the tests of the stale socket's removal and of dropped
  extra connects now fail without the code they test (W6 waits four
  intervals after the removal and counts the calls; W7 holds the
  machine's connect lock while the extra connects arrive).

Review fixes after phase 4, install and update (I1 to I10, J1 to J5;
each Rust fix started with a test that failed):

* **I1, the same file skipped every later check**: with equal checksums
  nothing is sent, but a file that is not executable is made executable
  (`made_executable`, "; made it executable (it was not)"), and the check
  through `bin` and the setting of a bare `bin` still run.
* **I2, two installs at once could leave a broken target**: each run
  writes a name of its own (`<target>.agent-swarm-new.<pid>-<16 hex>`),
  created with `set -C` (a name that exists, a link too, is refused with
  exit 3 and nothing is written through it); the checksum is compared
  there too, a file that differs is removed there (exit 4); `chmod` is a
  step of its own after the checksum. Leftovers of that target older than
  a day are removed first (not when its name holds `*`, `?` or `[`).
* **I3, a failure left the new file and said nothing about the state**:
  every failure from the send on that this side sees removes the new
  file (best effort) and the message ends with the state of the old file
  ("unchanged", "nothing was installed", or "not known") and of the new
  one. A send cut off there (also when this side is gone and nobody reads
  the answer) leaves no partial file: the send script compares the
  checksum before it prints anything, so a wrong one removes the file
  before a write to a closed channel could end the script (SIGPIPE). A
  run interrupted after the send (during `chmod`, the run check, or
  before the rename) can leave the whole new file.
* **I4, the static-build advice came with every run-check failure**: it
  now comes only when the file is for another machine; exit 126 with
  "permission denied" (compared without regard to case: zsh as `sh` says
  it in lower case) says the directory may be mounted `noexec`; a call
  that failed says the check could not be made.
* **I5, an old file that hung on `version` blocked the install**: the old
  version is asked only of an executable file, in its own call under
  `OLD_VERSION_TIMEOUT` (4 s, or the command timeout if shorter), the
  program killed there after 2 s; no answer means "not known".
* **I6, a link or a wrapper at the target was replaced**: both are now
  refused, nothing changed; the message says to point `bin` at the binary
  or replace it by hand.
* **I7**: a path from the other machine is cleaned before it is logged.
* **I8, the release workflow**: a release only for a pushed tag; when it
  exists already the job fails and uploads nothing (no `--clobber`), so
  published files never change under their checksums.
* **I9**: the README text follows I1 to I8.
* **I10, `doctor` could hang on `ssh -V`** when a process held its pipes:
  they are read in threads, at most 64 KiB each, and waited for only
  500 ms after it exited.
* **J1, the `noexec` case depended on the login shell's wording**: the run
  check is `RUN_CHECK_SCRIPT` through `sh -c` with `LC_ALL=C`.
* **J2**: the old-version step's comment and README say what the 2 s kill
  does not reach (a child left behind holding the output).
* **J3, two messages said something false**: "the new file … was removed"
  only when something was removed ("no new file was left" otherwise); a
  rename whose call failed (an ssh error, the client ended by a signal) is
  looked at (`LOOK_SCRIPT`): the target with the new checksum counts as
  installed (a warning in the log), the new file still there is a normal
  failure, anything else is "not known".
* **J4**: the accepted race of the no-clobber write is written next to
  `SEND_SCRIPT`.
* **J5**: only the test that needs a short time limit has one.

Review fixes after phase 3 core, the executor (X1 to X9; each started with
a test that failed, unless noted):

* **X1, a command that was carried out read as failed** when its answer
  could not be read: after exit 0 that is a warning, "nugget carried out
  `<command>`, but its answer could not be read: …", with nothing selected
  or attached.
* **X2, a call that failed after it was sent read as "nothing happened"**:
  unless the error proves the command never ran (`never_ran`), the text
  adds "nugget may still have carried out `<command>`: look at its list
  before you repeat it".
* **X3, an outcome word of a newer recover failed the whole report**:
  `recover::Outcome::Unknown` (`#[serde(other)]`, never written), counted
  as "N with an outcome this version does not know".
* **X4**: sessions recover did not attempt read "N more to restart:
  recover again", not "over --limit" (the user set no limit;
  `report_line_with`).
* **X5, a machine could ask for any number of restarts**: one recover
  there restarts at most `MAX_REMOTE_RECOVER` (50) sessions, so its time
  limit is at most the command timeout plus 2,110 s.
* **X6, a large answer took tens of seconds to read**: an answer over
  `MAX_ANSWER_BYTES` (1 MiB; a recover report `MAX_RECOVER_ANSWER_BYTES`,
  4 MiB) is unreadable; JSON is looked for only at the last
  `MAX_ANSWER_STARTS` (4) lines that start with `{` or `[`.
* **X7, an argument shaped like a session id could match a title**
  (`resolve_in`, every command that takes a session): a full UUID matches
  only ids (any case) or tmux names.
* **X8, X9**: test fixes; the hostile-text test runs its shell in a
  private directory, and the comparison of here and there runs this
  machine's side through the TUI's own action path (`perform_with`).

Phase 3 (actions on other machines in the TUI; `src/tui/app/remote.rs`,
`src/tui/runtime.rs`, `tests/tui_remote_actions_e2e.rs`):

* **One action worker per machine** (`action-<name>`, its own queue), so a
  machine that hangs holds up nothing else (how it ends at quit: T2/V4).
  A request for a machine without a worker fails at once; one whose
  worker has stopped says to restart agent-swarm.
* **The groups shown travel with the request** (`ActionRequest::shown`,
  taken when the key is pressed): a remote recover stays within them.
* **After every action on another machine** (success or not) the reducer
  sends `HostCmd::Refresh` to that machine, instead of a local status
  pass.
* **What 8.2 calls "not connected" is "not live"** (`World::live`, the
  only test): its rows offer connect, its groups and folding; every action
  key, dialog submit and confirm left open refuses with the machine named
  and sends nothing.
* **Enter on a stopped session there** asks, then runs `StartThenAttach`
  there and attaches. An archived one there is refused with the command
  to unarchive it (`agent-swarm -H nugget session unarchive <id>`):
  archiving is not a TUI action.
* **The new-session dialog** has its machine field only while another
  machine is configured; it offers this machine and the live ones; a
  child's is fixed to its parent's machine. Tools and accounts are that
  machine's (`config` of its last answer; `claude` and `shell` when it
  gave none). Path and group follow a change of machine only while not
  edited; for another machine they come from its selected row, else they
  are empty. There are no group suggestions.
* **The groups shown follow more than 8.2 says**: a session created,
  forked or moved into a group not shown adds it; a renamed group is
  renamed in the selection; a deleted one is removed (and see D1).
  `"all"` needs nothing; "not chosen" counts as an empty list. The
  selection is saved like the picker's; a failed save says so, and the
  action counts as done.
* **Recover across machines**: the banner says where ("3 here, 2 on
  nugget"); `v` runs one recover per machine the confirm named (D3, D8),
  each on its machine's worker; this machine's results read "recover
  here: …" while there are other machines.

Review fixes after the phase 3 wiring (each started with a test that
failed):

* **D1, deleting a group hid its sessions**: `group rm` leaves the
  sessions there ungrouped, and the selection only dropped the name, so
  they vanished without a word. A delete of a group that held sessions
  (`Follow::Remove { had_sessions }`, also archived ones) now adds the
  ungrouped sessions (`""`) to the selection once, and says "the
  ungrouped sessions of nugget shown here from now on".
* **D2, an open group picker saved a stale list**: the picker took the
  selection when it opened, so Enter after a follow had changed it
  dropped that change. The picker keeps only the user's own ticks
  (`GroupPicker::rebase` shows a follow's change, `edited` is what Enter
  saves), and its save goes through `save_groups` like a follow's, so
  later follows build on it.
* **D3, the recover ran where it was not confirmed**: `y` recomputed the
  machines, so one that became live after `v` was recovered too.
  `ConfirmKind::Recover` holds the machines and counts shown; `y` runs
  exactly those and skips one no longer live ("nugget is no longer
  connected: not recovered").
* **D5, a failed save left a session to select**: when the save of a
  follow fails and no later save for that machine is in flight, the
  session waiting to be selected when it appears is forgotten.
* **D7, "not shown" while a later save was on its way**: the clause of a
  failed save that names the group not shown is left out while a later
  save for that machine is in flight.
* **D8, `v` during a recover asked again**: machines with a recover in
  flight (`InFlight.recover`) are left out of the confirm; when none is
  left it says "a recover is already running".
* **G2, a late start-and-attach took the terminal**: a start that ends
  attaches only in normal mode with that session still selected;
  otherwise it says "'<title>' started; Enter attaches". Keys typed
  meanwhile could otherwise have gone to the agent.
* **G3, `C` disconnected under a running action**: while an action other
  than a quiet one runs on that machine, `C` asks first ("An action on
  nugget is still running (<label>): disconnect anyway?", default no;
  `ConfirmKind::Disconnect`).
* **G4, a confirm did not say which machine**: the delete confirms, the
  start-and-attach question and the titles of the rename, move, group
  rename and fork dialogs name the other machine (`on_machine`:
  " on nugget"); this machine's texts are unchanged.
* **T1, a quit lost the follows of actions in flight**: their answers
  are never handled after quit, so a group created or renamed there
  stayed out of the selection. Every quit (signal, Ctrl-C, the quit key)
  goes through `App::quit`, which first saves for each machine the
  selection those actions would leave once they succeeded
  (`quit_saves`, built on the last selection asked for); the store
  thread carries the saves out before it ends. This covers every request
  still in flight, also one that waits behind a running call on that
  machine's thread and is then never carried out: its name stays
  selected, and the machine's details show it as missing. Left so on
  purpose: a stale name costs little, a hidden session more, and at quit
  it cannot be known whether a waiting request will still start.
* **T7, a queued action looked like a running one**: an action for a
  machine with another one in flight says "queued on nugget behind
  <label>" (`running_on`: the oldest such action; "queued behind
  <label>" here).
* **T2 and V4, requests still queued at quit were carried out unseen**,
  and the machines' workers had their own time on top of the 3 s:
  `Workers::shutdown` sets a stop flag (`Workers.stop`) first. Every
  action thread, this machine's too, answers a request taken after it
  with `STOPPING` ("agent-swarm is stopping; the action was not carried
  out"); the other machines' action and preview threads use a client
  with that flag as cancel flag (`RemoteAccess::stopped_by`,
  `start_remote_actions(access, stop, tx)`), so a call in progress ends
  at once (its command there runs on to its end; it has no terminal and
  gets no signal). One deadline, `SHUTDOWN_LIMIT` (3 s), covers the
  whole shutdown, the machines' workers included; the threads still get
  at least `SHUTDOWN_FLOOR` (200 ms) at the end to return.
* **T6, a panic in an action ended that machine's thread**: the requests
  queued behind it were lost and their rows stayed "stopping…". Each
  request runs under its own panic guard; a panic answers it with "the
  action on nugget failed unexpectedly; it may still have been carried
  out" ("the action failed unexpectedly; it may have been carried out in
  part" here), and the thread goes on.
* **V5, "not running" was recognised by text**: a remote session's
  output that is not running is `SshError::NotRunning`, a type, and the
  preview maps it.
* **K4, config edits were not locked**: every rewrite of the config file
  (`rewrite_config`: `[keys]`, notify settings, the picker's and the
  follows' groups, `host add`, `host rm`, `host groups`, the `bin` that
  `host install` sets) holds an exclusive `flock` on `<data>/config.lock`
  (`Paths::config_lock_file`, passed to every function that rewrites the
  file; opened read-write, created 0600 with `O_NOFOLLOW` and
  close-on-exec, its directory created 0700 when missing; the file
  stays), waiting at most `CONFIG_LOCK_WAIT` (2 s), then writing without
  it with a warning; a lock file that cannot be created or opened (a
  link, a directory in the way, a read-only directory) means no lock.
  One lock per data directory, whatever config file is written. (The
  first form, a `<file>.lock` next to the file, stayed behind after every
  edit, also for someone without other machines and in a dotfiles
  checkout a config is linked into. The second, a `flock` on the
  directory of the real file, could be held by anybody who can read that
  directory, so that every save waited out the 2 s with the TUI frozen,
  and it stays on one machine with NFS. The full review replaced both.)
  The lock orders whole read-edit-writes, so
  writers that change different keys or tables keep each other's
  changes. A machine's `groups` are still replaced whole, and the last
  writer wins: a running TUI does not take over a change of them made
  elsewhere (it starts over only when `[hosts]` changes otherwise), so its
  next save of a machine's groups (`p`, the groups following an action,
  the save at quit) drops a change made meanwhile with `host groups` or
  in another TUI; two `host groups --add` at the same moment likewise
  (each computes its list from the file it read before the lock).
* **T3, T4, T5 and Z2, tests that could not fail**:
  * the test that a hung machine holds up nothing else (T3) now times
    the rename on this machine from its Enter (under about 4 s, with
    "stopping…" still shown on the other machine) and the quit (under
    about 5 s), with the fake's `hang-run` and a longer limit;
  * a guard kills the fake ssh's processes when a test fails before its
    cleanup (T4, `KillFakes`);
  * the start-and-attach test looks for the start of that session, after
    an earlier start of another one (T5);
  * the attach-failure test waits for the exact result line ("attach
    getaway failed: attaching on nugget ended with exit 1: agent-swarm:
    session 'getaway' is not running"), which the preview pane alone
    cannot satisfy (Z2).
* **A vanished block under a filter** was checked and needed no change:
  the selection stays on a session row and Enter connects nothing
  (kept as a test).

* **D4 and G1, a failure that may have been carried out was treated as
  one that did nothing**: the groups shown did not follow it, and the
  dialog of a new session or a fork stayed filled, so Enter could make a
  second one. A failure is now typed, `ActionFailed { message,
  maybe_done }` (`ActionOutcome.result: Result<ActionOk, ActionFailed>`);
  every place that builds one names its case (`not_done`,
  `maybe_done`), and the flag is never read from the text:
  * `maybe_done`: an error of a call that was sent and may have run
    (`sent_error` when not `never_ran`, the "may still have carried out"
    and "may have created the session" texts), a recover run that ended
    with exit 1 or an unexplained status, and a panic in an action thread;
  * `not_done`: a plan refused here, not connected (or the check's own
    error), an error before anything ran, a refusal there (exit 1, 2, 126,
    127), an answer that cannot be read, `STOPPING`, a request for an
    unknown machine or a stopped worker, and this machine's core errors.

  The reducer (`on_action_done`): for a `maybe_done` failure whose action
  has a follow, the groups shown take what it would show whatever
  happened there (`Follow::superset`, as at a quit: an add adds, a rename
  keeps both names, a delete adds the ungrouped sessions when the group
  had sessions: M2), and the note is appended to
  the error, `<error> (group 'x' of nugget shown here from now on)`. A
  `maybe_done` failure of a new session or a fork closes its dialog and
  goes to the status line (`create session failed: …`, `fork <title>
  failed: …`); every other failure keeps its dialog open with the error
  (a move's dialog shows the note too). A text that says "may" twice
  does not occur (only exit 1 reaches "may have created", and exit 1 is
  a refusal); `read_answer` adds its "may still" sentence only to a
  failure not already `maybe_done` (a guard that cannot be reached
  today: M5), and a test checks the result, one "may" sentence for
  every status.
* **E1 and E2, a failed save of the groups left the picker wrong**: an
  open picker kept ticking a group whose save had failed, and a failed
  save of the picker's own said nothing of a later save in flight that
  carries its changes. On a failed save the open picker of that machine
  is rebased on what the next save builds on (the user's own ticks
  stay); when the picker's save failed and a later one is in flight the
  text ends "; the save in flight after it includes these changes".
* **E3, the fold of a renamed or deleted group there was not stored**:
  another machine's fold state is stored by group name in this machine's
  `meta` table, so renaming a folded group there now stores the view with
  the new name, and deleting it stores the view without it. (This
  machine's own fold flag is a column of the group row and follows it.)
* **E4a, a long title cut the machine out of a dialog's title**: the
  rename, move and group-rename dialogs of another machine's row shorten
  the session title first, then the dialog's own words, so the quotes and
  " on nugget" stay whole as long as the title has room for
  `'…' on nugget` (`prompt_title`); the new-child dialog shortens its
  parent's title for the machine in the same way. This machine's dialogs
  draw their titles as the last commit did, the whole text cut at its
  end (the closing quote goes first): a first version of this fix had
  changed that for everybody, and the full review put it back (its golden
  screen is the old drawing again).
* **E4b and L1, the late start-and-attach**: its text names the machine,
  `'<title>' on nugget started; Enter attaches` (this machine's text is
  unchanged), and when that machine's rows are no longer live it attaches
  nothing and says why instead, `'<title>' on nugget started; <the
  not-connected text>`.
* **U1, end-to-end waits that the status line could satisfy**: the tests
  read the list column only (between its top and bottom rules) and wait
  for the exact `groups = …` line of the config.
* **U2 and U3** corrected texts only: what the config lock protects (K4)
  and that the save at quit also covers a request waiting its turn (T1).
* **L2 and L3** were checked and needed no change: only a fold is a quiet
  action and it never runs on another machine, and `v` right after a
  recover may offer that machine again until its next answer (one round
  trip; a second recover finds nothing to do).
* **M1 to M5, the last look at the typed failure** (the third round for
  D4 and G1; M1 to M4 each started with a test that failed):
  * **M1, a refused `launch` after a shell's greeting read as "may have
    created the session"**, which since G1 also closed the dialog and
    lost what was typed. A refusal prints no answer, so the session may
    have been created only when stdout holds the start of an answer that
    cannot be read (`answer_starts`: a line that begins with `{` or `[`);
    a greeting alone is `not_done` with the machine's own message. A
    greeting line that begins so still counts as "may", the safe side.
  * **M3, a started fork was left out of that case**: with exit 1 and the
    start of an answer that cannot be read it is `maybe_done` like
    `launch`, so its dialog closes.
  * **M2, a group delete that may have been carried out hid the sessions
    it ungrouped**: `Follow::superset` of a delete keeps the name and adds
    the ungrouped sessions when the group had sessions (and they were not
    shown), after a `maybe_done` failure and at a quit; the note reads
    "(the ungrouped sessions of nugget shown here from now on)".
  * **M4, a call that was never sent read as "may still have carried
    out"** when the connection's socket went away between the check (X12)
    and the call: `Ssh::try_run` and `try_run_line` return `RunError {
    error, started }` (`run` and `run_line` are built on them and return
    what they did before; no new `SshError`), and the executor's `send`
    answers a call whose ssh client never started with the error's own
    text, `not_done`. A call that started and lost its connection stays
    `maybe_done`. (`Cancelled` counts as started: `exec` may give it
    before or after the start.)
  * **M5**: the guard in `read_answer` against a second "may" sentence
    cannot be reached today (`maybe_created` comes only with exit 1, which
    `refused` keeps out of that arm); it stays against a later change, its
    comment says so, and its test checks the result for `launch` and a
    started fork at exit 1, 255, 101 and no status.
  * The end-to-end helpers once more (from the look at E and U):
    `list_column` ends the list at a `┴` in the divider's column only (a
    pane shown in the preview may draw one of its own), the "row gone"
    wait needs the list on screen, and `wait_shown` names what it waited
    for and the step that called it. A message lost by the late
    start-and-attach text was checked and refuted (the only action that
    attaches carries no message).

Review fixes after step 2B, the TUI's machine code (each started with a
test that failed, unless noted):

* **P1, cached rows counted as live once connected**: `World::live()`
  needs a fresh answer since the connect (`Link::fresh`); an answer equal
  to the cache now redraws the rows and asks for the preview.
* **P2, a cache took the first selection** from this machine's first
  pass: only live rows count for it.
* **P3, a failed preview of another machine was never asked again**: it is
  tried again after `REMOTE_PREVIEW_GAP` (any failure, not only of ended
  sessions: unchanged answers trigger no capture); "not running" and a
  success are final.
* **P4, capture times were compared across clocks**: another machine's
  capture time is kept in its clock, and "captured … ago" uses it.
* **P5, the machine keys conflicted without machines**: a user's own
  `[keys]` binding of `C` or `p` to another action was reported as a
  conflict (also by `doctor`). Without machines they have no default key;
  `doctor` passes whether `[hosts]` has entries.
* **P6, a dead worker left its rows live**: see P1.
* **P8** (test gap only): the picker drops keys while saving; ages
  follow the machine's clock ahead and behind.
* **K1**: a preview keeps only the lines asked for (`last_lines`).
* **K2, the UI thread waited without limit for the attach's stderr**: it
  waits `ATTACH_PIPE_GRACE` (500 ms) after the client exits and keeps the
  last 64 KiB.
* **K5, Enter after a machine's last session went could start a login**:
  the selection then goes to the row before (`clamp_within`), not to the
  next machine's row.
* **K6**: the picker saves names as the config file holds them
  (`hosts::normalized`).
* **K7, the UI thread ran `ssh -O check` before an attach**: no check; the
  guarded client ends at once without a connection, and exit 255 or
  ssh's text says "lost" or "not connected".
* **V1, a failed attach gave no reason**: `attach_failure` words it by exit
  status (1: "it is not running on nugget, or is gone there"; 2: too old
  to attach; 126; 127; 255: the connection was lost); every attach to
  another machine ends with a `Refresh`.
* **V2, a hung machine held up every preview**: one preview thread per
  machine, `Preview::in_flight` per machine. The thread serves only the
  newest request in its queue (since the full review): the reducer
  forgets a capture in flight after 20 s and asks again, so with `[ssh]
  command_timeout_ms` above that, requests piled up behind a hanging call
  and all ran once the machine answered. The reducer's mark names its
  newest request, so nothing it waits for is dropped.
* **V6, the preview called every state "not connected"**: it is worded by
  state (`not_live_words`), "its output shows once it is connected" only
  where connecting helps.
* **V7, V8**: the end-to-end test waits for each key's effect; new tests
  for the attach arguments, attach failures, preview errors, the store
  thread and the group mapping (the "not running" attach test passed
  before the fix: the fake passed stderr through; since the full review a
  command at a terminal has its stderr on its stdout there, as with a
  real ssh, and the test asserts the wording of exit 1: "it is not
  running on nugget, or is gone there").

Follow-up fixes for the executor and install (X10 to X13, J6; each started
with a test that failed):

* **X10, an exit that cut a command off read as a refusal**: only exit 1,
  2, 126 and 127 are refusals (`refused`); 255, no status, 101, 141 and
  signals add the "may still have carried out" text, also to a recover
  run.
* **X11, exit 1 after work was done**: `launch` (or a started fork) whose
  answer cannot be read adds "may have created the session before the
  start failed" (since M1 and M3: only when stdout holds the start of
  an answer); a recover run that failed without a report adds "may
  have restarted sessions before it failed: look at its list before you
  recover again" (`recover_run_result`).
* **X12, a false "may still have carried out"** where nothing was sent:
  before every call that changes something the executor asks the
  connection (`ssh -O check`, not the socket file): stale or closed is the
  plain not-connected text and no call; a check error is its own text.
  `Spawn` now proves the command never ran (it means that no client ran:
  Y1). Each changing action costs one more `-O check`. The fake ssh's
  `hang` switch then hung that check too, so the time-limit test uses
  the new `hang-run` switch (command calls hang, `-O` calls answer).
* **X13**: a dry-run outcome this version does not know counts as waiting
  (`waiting`), so it is within `--limit`.
* **J6, a rename call that ended with 255 was taken for a failed `mv`**:
  255 is ssh's own code, so the target is looked at (J3), like a call
  without a status.

Full review of the whole change (2026-12-03). Correctness reviewers and
risk reviewers read the change by area, a second reader tried to refute
every finding, and each fix started with a test that failed. A third
round of fresh reviewers then read the fixed state for regressions; what
it found is marked "third round". Its fixes were read again, and the
fixes of that reading once more; what both found is fixed too. What the
review changed:

* **SSH layer.** `-O check` and `-O exit` could log in by themselves:
  with `ControlMaster yes` or `ask` in `[ssh] args` or the user's ssh
  config, ssh connects for a `-O` command instead of asking the socket
  (measured, section 10), so a watcher's background check could have
  started a login. `control_args` passes the guard (`GUARD_OPTS`) right
  after the `ControlPath`, before `[ssh] args`; the fake ssh records such
  a call as a login and fails it. A `$` in the control path is refused
  like `%`. Only `connect` had checked that the runtime dir is private:
  `check`, `master_pid`, `try_run_line`, the foreground command,
  `remove_stale` and `disconnect` used `<runtime>/ssh/<name>.sock` and
  the lock next to it without looking, and lock files followed symbolic
  links; `ssh::check_private_dir` (creates nothing; no `ssh` dir is "no
  socket") now runs before every use (`Ssh::usable_control_path`) and
  lock files are opened with `O_NOFOLLOW`. `exec`'s lines for a call that
  timed out or answered past the size limit are at debug level (the
  caller gets the error and reports it; a machine that does not answer
  repeated a warning at every poll). Third round: the TUI's attach to a
  session there was the one use of a socket left without that check
  (`attach_target` built it from `control_path` and `guarded_args`); it
  goes through `Ssh::attach_command`, which only looks at files, and a
  refusal is on the status line before the TUI leaves the screen.
  `disconnect` waited for, and failed on, whatever file was at the path
  after `-O exit`, so a connection that another connect opened meanwhile
  made it say "still open" after 2 s; it follows only the file it found,
  and another file there is "was connected". The check of these fixes
  changed how that file is known: by time stamps at first, which was
  wrong where a file system keeps no birth time (a stale file rewritten
  in place was taken for another one and left); it is held open now
  (`HeldFile`, `O_PATH`) and known by device and inode. And when the
  socket had already gone by itself, `-O exit` was still sent to the
  path, where it could only close a newcomer's connection; no exit is
  sent then.
* **Watchers.** A stop during a worker's first check was reported as a
  failure of the machine (W3 now covers it). An empty list of groups is
  polled at `SLOW_POLL` like "not chosen" (`GroupSelection::shows_nothing`).
  "fetch failed" is warned about at most once in `FAIL_LOG_GAP` (5 min)
  per machine (`Effect::FetchFailed { log }`, decided in
  `Machine::fetched`); the others are at debug level. H15 says what the
  code does about a connect that runs when an attach begins.
* **Command line.** `host check` and `host groups` reported `""` (the
  sessions without a group) as a chosen group that does not exist there
  whenever that machine had no such session at the moment; `group_rows`
  never lists `""` as missing. `doctor`'s `ssh -V` takes its time limit as
  a parameter (`ssh_version_within`, for its test). Third round:
  `host rm` kept the entry and said "try again" whenever the runtime dir
  or its `ssh` dir was not private, because the new check answers before
  any socket is looked at; with no socket file of that machine there
  nothing can be open and the entry is removed without running ssh, and
  with one the entry is kept and the hint says to fix the directory
  first. `host connect` exited 0 when it could not close a connection it
  had opened; it exits 1. `host list` showed `unknown` and wrote the
  reason only to the log; each different reason is on stderr once, with
  its machines. A machine name or a `bin` that starts with `-` is refused:
  the name was read as an option on every command line and in every hint
  that prints it, and `command -v -x` in the install's probe fails, so
  that a second copy was installed.
* **Install.** The values the probe scripts print (home, the path the
  shell finds, a link's target, the old version line) go through `printf
  "%s"`, not `echo` (dash expands backslashes). The send script compares
  the checksum before it prints anything, so a send cut off with nobody
  reading removes its partial file (I3). "permission denied" is matched
  in any case (zsh as `sh`, I4). A rename call that timed out while the
  `mv` there finished after the look is "not known", not "unchanged"
  (`Failure::rename_unsettled`); a rename call that failed while the same
  bytes reached the target another way removes this run's file; a send
  whose client never started says "nothing was sent"; the line about the
  replaced file says only what is known of it (`OldUnknown`); the locale
  test can fail now. The promise "refused before anything is sent" holds
  for Linux x86_64 and aarch64 only: elsewhere the run check decides
  (README corrected, code unchanged). Third round: the remove script
  said `removed` whenever the new file was there when it looked, but
  `rm -f` succeeds silently on a file that a late `mv` has just renamed,
  and the report then said "the old file is unchanged" with the new file
  in place. It runs plain `rm` (stdin `/dev/null`, its error text kept
  for a failure) and says `removed` only when that `rm` succeeded; a file
  that went from under it is "not known".
* **Configuration.** The config lock was a `<file>.lock` next to the
  config, which stayed behind; then a `flock` on the config's directory,
  which anybody who can read that directory could hold (third round). It
  is a `flock` on `<data>/config.lock` (K4).
  `config init` wrote an uncommented `[ssh]` table, which an older
  agent-swarm refuses; it is commented out like `# [hosts.nugget]`, and a
  test checks that the template holds only tables an older version
  knows.
* **TUI state.** Enter on the untouched picker that opened by itself
  saved an empty list; an untouched picker only closes
  (`GroupPicker::untouched`). Confirming a disconnect after the
  connection went said nothing; it says "nothing to disconnect: …". A
  chosen `""` without such sessions there was shown as missing (details,
  picker, count: `Link::groups_there`). A dialog answered after its
  machine was removed (`App::remove_host`, which nothing calls yet) sent
  its action there; it says "<name> is no longer configured". A test
  drives the reducer with generated sequences of connects, answers,
  losses, late answers, removals, keys, outcomes and saves and checks the
  state after every step. Third round: with `""` chosen and no group
  known there, a machine's Groups field said "1 of 1 groups"; it says how
  many are chosen until that machine's groups are known.
* **TUI threads.** `Workers::start` returned an error after its first
  thread without the shutdown, the only thing that ends the input
  thread; every such exit now goes through it, and the store's database
  connection is opened before any thread. A second SIGHUP during the
  quit exited at once and lost the saves of T1 (closing a terminal window
  can deliver two); a hang-up after a hang-up is ignored
  (`exits_at_once`), every other second signal still exits at once. A
  machine's preview thread serves only its newest request (V2). Third
  round and its check: an attach to a machine without its `ssh`
  directory, and an action whose machine lost its connection, showed the
  command line's text ("not connected to nugget; run `agent-swarm host
  connect nugget` (or this command at a terminal)"); they say "nugget is
  not connected", as the preview and a failed attach do
  (`remote_actions::words`; the last reading found the dry run of a
  recover still saying it the old way).
* **TUI drawing.** This machine's rename, move and group-rename titles
  are drawn as before (E4a had changed them for everybody). For other
  machines: a machine row's counts ended one cell right of every other
  row's; the picker that opened by itself hid its last group where its
  introduction wrapped; the new-child dialog cut " on nugget" off a long
  title. Four golden scenes of the machine level were added
  (`host_connected`, `host_lost`, `host_failed_details`, `host_picker`).
* **Tests and fixtures.** A command the fake ssh runs with a terminal
  asked for has its stderr on its stdout, as with a real ssh (an
  end-to-end test had asserted a message only the fake could produce;
  third round: the fake decided that by its own stdin, not by `-tt`).
  The terminal harness
  of the end-to-end tests waits for its TUI to end when it is dropped: a
  TUI that quits by itself after the test removed its directories wrote
  its cache there and created them again. Two size loops that could not
  fail assert what they are named for. Third round: the test of one
  client used from several threads names exactly the outcomes the code
  can give (a run ended by the guard while a new connection was open is
  one of them; a disconnect has none left but success); the end-to-end
  step "fails there" waits for the fetch that follows the stop before it
  removes a session behind the TUI's back (the row could go first and the
  key hit another session).
* **Documents (third round).** The lists of what changed for everybody
  lacked the second SIGHUP and, in the README, the new fields of
  `rm --json` and `session ack --json` and the two `[keys]` actions. The
  README said that a `recover --json` on another machine gets no terminal
  (it does unless `--yes` or `--dry-run` is given). Section 6 gave 30 s
  for the overlapping passes of a failed machine (about 40 s), and "every
  tmux call" passes `-u` (`tmux -V` does not).
* **Left as it is, on purpose.** A fetch killed by its time limit leaves
  the pass on the other machine to finish (section 6). Ctrl-C on a `-H`
  command ends this side; the command there may still finish (7.2).
  `host groups` and the TUI replace a machine's `groups` whole (README,
  known limitations). A connect already running when an attach begins
  runs to its end (H15). An answer of `launch` or `session fork` there
  with exit 1 and no `start_error` is shown as that command's error,
  without "may still have been carried out": no agent-swarm of this
  version gives such an answer (a test pins the text). `-g` before the
  subcommand is passed on with `-H` and refused there (the version there
  decides).

What changed for everybody (rule 8). These hold also without `[hosts]`;
the README lists them under "What changed for everybody":

* G2: a start that ends after the user moved on does not attach.
* T7: an action sent while another one runs says "queued behind
  <label>".
* D8: `v` while a recover runs says "a recover is already running".
* A second SIGHUP after a SIGHUP no longer exits at once; any other
  second signal does (the full review, TUI threads, above).
* `recover -g` repeats, and `-g ""` means the sessions without a group
  (it matched nothing before).
* X7: an argument shaped like a full id matches only ids and tmux names.
* `launch --json` and `session fork --json` print the session also when
  its start failed, with `start_error`; `rm --json` gained `title`,
  `session ack --json` gained `session` and `title`.
* Every call to the tmux server except `attach` passes `-u` (`tmux -V`
  asks no server and does not).
* H12: the file logger writes control characters escaped.
* K4: every config write takes the lock, a `flock` on
  `<data>/config.lock`: a new file in the data directory, created 0600
  and left there. Nothing is added next to the config file.
* `[keys]` knows two more actions (`connect`, `host_groups`); without
  machines they have no default key and are not listed.

Added after phase 4 (2026-12-08): `host setup` (`src/cli/host/setup.rs`),
a guided setup that chains `host add`, the connect, `host install`,
`host groups` and `host check`, and adds what came before them: a
direct login probe that may ask nothing (`Ssh::probe_login`), accepting
an unknown host key in one interactive login (ssh asks), and putting the
user's public key into `~/.ssh/authorized_keys` there in one interactive
login. It logs in only with a person at a terminal; without one it needs
`--yes` and stops at any step that would need a login. The fake `ssh`
gained `unknown-hostkey`, `refuse-key` and the `direct` log for it
(`tests/host_setup.rs`).

Then, from a security review of it (2026-12-08):

* Every call passes `ForwardAgent=no` and `ForwardX11=no` next to
  `ClearAllForwardings=yes` (which clears only port forwards).
* The probe pins `StrictHostKeyChecking=ask` (an `accept-new` or `no` in
  the user's config would take an unseen key; `no` logs in past a changed
  one, so a changed or revoked key is looked for before success too).
  The login that shows an unknown host key pins `BatchMode=no`,
  `StrictHostKeyChecking=ask` and `PreferredAuthentications=none`: the
  host key is checked in the key exchange, then nothing authenticates,
  so no password is typed there and no session gets the terminal. Its
  stdin and stdout are null, its stderr read (at most 64 KiB) and shown
  when the key stays unknown. The key copy pins
  `StrictHostKeyChecking=yes` (the password goes only to the host key
  checked before); its stdout is read up to 64 KiB.
* The key: a `.pub` counts only next to its private key; a lone `.pub`
  is offered after the rest, default no. `--key` must be a file (a FIFO
  would block) of at most 64 KiB. A new key is made in a 0700 directory
  of its own in `~/.ssh` and hard-linked into place (`EEXIST` never
  replaces a file that appeared meanwhile; the private half is taken
  back when the public half cannot be placed). `HOME` must be absolute.
* `authorized_keys` there: the key is compared word by word (tabs,
  several blanks; only blanks after the body, as sshd skips them) and
  written with one `printf`, so two copies at the same time do not mix.
* `install::Careful` (only `host setup` uses it): a file at `bin` that
  does not answer `version` as agent-swarm is not replaced (nothing is
  sent), and a new file that answers an older version than the one there
  is removed before the rename, unless the person answered yes against
  the default. `--from` a key file is refused for every install.
* A path found elsewhere is offered only when it is absolute or under
  `~/`, at most 4096 bytes, without blanks or invisible characters, and
  answers `version` as agent-swarm; `[hosts.<name>] bin` is at most 4096
  bytes. A connection open under the name of a machine without an entry
  is closed before the setup logs in. `connect` is written only into an
  entry that exists (`config::set_host_connect`).
* The fake `ssh` keeps the first `StrictHostKeyChecking` and
  `PreferredAuthentications` as ssh does, and refuses any call that
  would reach the real installation: a `PATH` without the directories
  under the real `HOME`, and exit 254 for a command line under
  `~/.local/` or `~/.cargo/` there.

## 12. The channel (`api serve`)

Section 2 left a faster path open ("a push channel is a later option if
this proves slow"). It proved slow: against a cluster login node, ping
0.6 ms, every call over the open shared connection took about 1.2 s
(`version` as long as `api snapshot`; the status pass there takes 4 ms),
`hosts.fetch` averaged 3.9 s and 48 calls ran into the 10 s limit. The
time goes into the new session and the login shell's startup files, once
per call.

**What it is.** A hidden command, `agent-swarm api serve`
(`src/core/serve.rs`), started once per viewing process and machine over
the open shared connection with the guard like every background call. It
writes a hello line, then reads one request per line (`{id, args,
stdin?}`) and runs its own binary with those arguments, without a shell,
and answers one line per request (`{id, code, stdout, stderr}`), each
line starting with `@agent-swarm-serve@ `. Requests run side by side, at
most 16; one more is answered `refused`. It ends when its stdin ends. It
is not the daemon section 1 rules out: no socket, no state, nothing that
outlives the ssh session it was started on.

**Where it sits.** Below everything else: `Ssh::try_run` (and `run`) of a
client made with `Ssh::with_channel` (`src/core/ssh/stream.rs`). The
snapshot API, previews, actions and their answers are unchanged; they get
the same `Output`. The machine watchers and the TUI's preview and action
threads use such a client and share one channel per machine (a registry
per process, keyed by control path). The command line (`-H`, `host ...`)
does not: a process that makes one call gains nothing.

**Rules.**

* Never slower or less sure than a call by itself. No channel (an
  agent-swarm there without `api serve`, another format, no hello,
  another call opening it right now, a refused request, text for stdin
  that is not UTF-8): the call runs by itself with what is left of its
  time limit, and nothing was run twice. A failed opening is tried again
  after 60 s (5 s after ssh's own exit 255).
* A call's time limit includes opening the channel when that call opens
  it. A limit reached while waiting for an answer is `Timeout` as before
  (the call may have run); the channel is dropped, calls already waiting
  on it still get their answers, and the next call opens a new one. A
  channel that never answered any call is instead not opened again for
  60 s.
* A channel closed while a call is opening it (`check`, `disconnect`,
  stop) is not kept: the opener drops what it opened, and no second one
  is started meanwhile.
* A client whose output ended without a hello gets 300 ms to exit and is
  then ended; the call does not wait for it.
* A channel that ends while a call waits: `NotConnected` when the
  connection is gone, else `Failed` with what the client printed; both
  count as "may have run". A channel that ended within 10 s of its hello
  is not opened again for 60 s.
* `Ssh::check` that does not say "open", and `Ssh::disconnect`, end this
  process's channel to that machine. `Hosts::stop` ends all of them; they
  also end with the process (their stdin closes).
* Each call there runs the program by the path the viewer names it
  (`api serve --self <bin>`, the same word as the program itself), so a
  link or a wrapper script stays in use. When the file at that path, or
  the serving program's own file (behind a wrapper), changes (another
  file, a link pointed elsewhere, a rewrite: device, inode, size, write
  and change time are compared before every request),
  `api serve` runs nothing more and refuses every request with
  `replaced`. The viewer then runs that call by itself, drops the channel
  and opens a new one with the next call. `api serve` never ends by
  itself, so no request is lost between the two.
* `api snapshot`, the call of every poll, is answered inside `api serve`
  (`SnapshotsInside` in `src/cli/mod.rs`): the same pass and the same
  line as the command, without a process start, a config read and a
  database open per poll (on a machine whose home directory is on network
  storage those were most of a poll: about 200 ms against a pass of
  4 ms). The context is kept between polls and made anew when the config
  file changes (device, inode, size, write and change time), when another
  file is at the store's path (device, inode), or a pass failed. A
  snapshot asked for while another is being made there goes to the
  command (nothing waits for another request, so a slow pass holds up
  nothing). A snapshot being made when the channel closes is finished
  first (at most 30 s).
  Whatever cannot be answered there (a config that cannot be read,
  arguments that are not a plain snapshot) goes to the command, which
  answers in its own words. Timings are written to the store once a
  minute and at the end. A wrapper script as `bin` therefore runs once
  for the channel and for every other call, not for each poll.
* Output of one command is kept up to 32 MiB per stream, as for a single
  call; more is read and dropped there and the call fails with
  `Protocol`.
* `[ssh] channel = false` turns it off.

**Tests.** `src/core/serve/tests.rs` (the answering side with scripts as
the binary), `tests/ssh_channel.rs` (the fake ssh: sharing, noise before
the hello, an old agent-swarm, another format, no hello, no answer, a
channel that ends, refusal, cancel, close), `tests/ssh_server.rs` (a real
sshd: one session, a killed connection, disconnect), `tests/hosts_fake.rs`
and `tests/tui_remote_actions_e2e.rs` (watchers and the TUI over it). The
fixtures' `[ssh]` sets `channel = false`: the tests that were there
before are about calls made one by one, which is also the fallback.

**Measured** (private sshd on localhost, `/bin/sh` as login shell, debug
build): median `api snapshot` 6.8 ms by itself, 3.0 ms over the channel.
The gain on a real machine is its session and shell startup time per
call.

## 13. The attach kept ready (`api standby`)

**Problem.** An attach to another machine's session is `ssh -tt` over
the shared connection: a new session, the login shell with its startup
files, `infocmp`, agent-swarm, tmux. Measured on a cluster login node:
1.2 s as a rule, 6 to 10 s now and then, all of it an empty main screen
after Enter. The channel (section 12) cannot carry it: an attach needs a
terminal there.

**What it is.** `tui::standby`. When a machine answers a poll and the TUI
has no standby for it, it starts the attach's client ahead of time: the
same guarded `ssh -tt` call, on a pty made here (raw, the real terminal's
size), running `agent-swarm api standby` there. That command loads config
and store, switches echo off, prints `@agent-swarm-standby@ ready` and
reads one line: the session's id. Enter on a session of that machine then
takes the ready standby, writes the id and joins the pty to the real
terminal (raw mode, both directions, the size followed) until the client
ends. `api standby` attaches as `session attach --no-start` does, with
the same exit statuses, so a failure is said in the same words.

**Rules.**
* Never needed. No ready standby (not yet, died, an agent-swarm there
  without `api standby`, `[ssh] channel = false`): the attach is made as
  before. The same when a standby taken turns out dead (nothing shown and
  a failure) or answers 75: another agent-swarm is at its path by now
  (`host update`), which may have changed the store, so that one attaches.
* Never logs in: `attach_command`, the guard of every background call.
* One per machine, one session of the connection's `MaxSessions` each
  while it waits. A new one is made at the first poll after a use. One
  that ended before it was ready is not tried again for 60 s, one that
  ended later (the connection went) for 5 s.
* What the login shell prints before the ready line is dropped; nothing
  after that line is read before the attach.
* It ends with the TUI (`Standbys::close_all` at the quit, after which
  none is made), with the connection, and when stdin there ends: no
  daemon. Its client has a terminal of its own, so a TUI that dies
  without ending it (SIGKILL) leaves it behind; for that `api standby`
  ends by itself after 10 minutes without a session (exit 75, and the TUI
  makes the next one at the following poll).
* While joined: input that ends (the real terminal is gone) ends the
  client; a client that exited ends the attach even while the shared
  connection still holds its side of the pty; a failure of this side
  after the id was sent is reported, never made good by a second attach.
* `api standby` sets the terminal there to lines, signals and newline
  translation (the pty starts raw), without echo while it waits, and
  reads the id unbuffered: keys typed right after Enter are tmux's.
* The context kept there is made anew at the attach when the config file
  or the store's file is another one by then.
* Perf: `ssh.standby_ready` (start to ready line), `tui.attach_standby`
  (Enter to the first output of the other side).

**Tests.** `src/tui/standby/tests.rs` (pty and join with `/bin/sh`),
`tests/standby.rs` (`api standby` at a pty against a real tmux),
`tests/tui_remote_actions_e2e.rs`
(`opening_a_session_there_uses_the_attach_kept_ready`, fake ssh).
