# agent-swarm

A terminal session manager for AI coding agents (Claude Code first, plus plain
shells and other CLI tools), in the spirit of
[agent-deck](https://github.com/asheshgoplani/agent-deck), rebuilt from scratch
for robustness and speed.

Every session is a tmux session on a **dedicated tmux server**
(`tmux -L agent-swarm`). agent-swarm keeps its state in SQLite, learns Claude's
status from **Claude Code hooks**, and checks liveness with **one tmux call per
status pass**.

> Status: core library, CLI, terminal UI (`agent-swarm` with no arguments,
> see [The TUI](#the-tui)), `import agent-deck`, archiving, parent
> notifications, [sounds and desktop notifications](#notifications-and-sounds), `send` between sessions, [forks](#forking), plus the robustness work that makes
> it a daily driver: [death records](#death-records) (why every session
> ended), [`recover`](#recovering-after-a-reboot-or-server-exit) after a
> reboot or server exit, a tmux server in
> [its own systemd scope](#protecting-the-tmux-server), and commands run
> on [other machines](#other-machines) over SSH (`-H <host>`; the TUI
> does not show them yet).
> Coming from agent-deck? See [Migrating from agent-deck](#migrating-from-agent-deck).

## Design principles

These come from problems seen in agent-deck:

1. **No respawn loops.** No `pipe-pane`, no reviver. A session whose tmux
   session is gone is marked `stopped` exactly once, and why it ended is
   recorded. Restarting is always an explicit command (`session start`,
   `recover`, or a key in the TUI); `recover` tries each session once and
   leaves alone a session that died within 15 s of starting twice in a row.
2. **One tmux call per status pass**, whatever the number of sessions:
   `tmux -L <socket> list-panes -a -F <format>` with unit-separator fields
   (session name, pane pid, dead flag, exit status, signal and time,
   foreground command, window activity, server start time, ...). Pane
   contents are captured only on demand (`session output`, a TUI preview),
   and once when a pane dies (its last lines go into the death record).
3. **Event-driven status.** Claude Code hooks run `agent-swarm hook <event>`,
   which writes the status into SQLite in one short transaction. Shell status
   comes from the list-panes pass (foreground command is a shell → `idle`,
   anything else → `running`). No scraping of pane text.
4. **Dedicated tmux server.** Sessions never share your default tmux server
   (`[tmux] socket_name`, default `agent-swarm`). Every tmux invocation passes
   `-L`.
5. **No leaked runtime files.** Everything generated for a session lives in
   `<data>/runtime/<session-id>/` and is deleted with the session. `gc`
   removes orphans; a cheap, rate-limited gc runs at startup of `list`,
   `status` and the TUI.
6. **Quiet, bounded logs.** Default level `info`; the log file is size-capped
   and rotated. Use `AGENT_SWARM_LOG=debug` or `[log] level` for more.
7. **Perf visibility by default.** Key operations (status pass, DB reads and
   writes, every tmux call, hooks) are timed in-process and merged into
   rolling aggregates in the database; `agent-swarm doctor` shows them.

Other robustness rules:

* Every tmux call has a hard timeout (`[tmux] command_timeout_ms`, default
  5 s). On timeout the child is killed and a typed error is returned, so a
  wedged tmux server cannot hang agent-swarm. If tmux fails during a status
  pass, no statuses are changed.
* "No server" means only that: tmux said `no server running`, or the
  socket file does not exist. Any other connect error (permission denied,
  resource limits, a server that is exiting) is a tmux error, and the pass
  changes nothing. A session missing from the answer whose launch's pane
  process is still alive under *another* tmux server (this process cannot
  reach the real server: a different `TMUX_TMPDIR`, a private `/tmp`) is not
  recorded as ended either; the pass reports the problem, and `start`,
  `restart` and `recover` refuse instead of starting a second server.
* SQLite runs in WAL mode with `busy_timeout=5s` and foreign keys on. Every
  write is a short `BEGIN IMMEDIATE` transaction, so the CLI, hooks and TUI
  can use the database at the same time.
* Status-pass writes are compare-and-set on a per-row revision, so a hook or
  user action that lands during a pass always wins.

## Build and install

Requires Rust 1.85+ (edition 2024) and a tmux recent enough to support
`remain-on-exit on`, the `pane_dead_status`/`pane_dead_signal`/`pane_dead_time`
formats, `new-session -P -F` and multi-argument `new-session` commands. It was
developed and tested against tmux 3.8 (built with systemd support) and
systemd 262 only. SQLite is bundled. `systemd-run`/`systemctl --user` are
optional (see [Protecting the tmux server](#protecting-the-tmux-server)).

```sh
cargo build --release
./target/release/agent-swarm --help
```

Copy `target/release/agent-swarm` somewhere on your `PATH` if you want it
there. Hook commands use the binary's absolute path, so after moving the
binary, restart running Claude sessions.

Shell completions: `agent-swarm completion bash|zsh|fish > <file>`.

### Static builds for other machines

A static (musl) build runs on any Linux of that machine type, whatever
its C library; a normal build needs the same glibc (or newer) as where it
was built. `host install --from` takes either.

Release tags build them for you: pushing a tag `v<version>` (the version
in `Cargo.toml`; the workflow refuses another) runs
`.github/workflows/release.yml`, which builds
`agent-swarm-x86_64-unknown-linux-musl` and
`agent-swarm-aarch64-unknown-linux-musl`, checks that each is static,
writes `SHA256SUMS` and attaches the three files to a GitHub release for
that tag. A release that exists already is never changed: when the
workflow runs again for that tag it fails and uploads nothing (delete the
release first, or release a new version), so files downloaded earlier
always match its `SHA256SUMS`. Running the workflow by hand (Actions →
release → Run workflow), also on a tag, builds the same files and keeps
them as a workflow artifact (`release`, 30 days); it never makes a
release. Download them into one directory and
check them with `sha256sum -c SHA256SUMS`; then `agent-swarm host update
--all --from <that directory>`.

By hand, on the machine type you build for (SQLite is compiled in, so it
needs a C compiler for musl: `musl-gcc` from `musl-tools` on Debian and
Ubuntu, `musl` on Arch):

```sh
rustup target add x86_64-unknown-linux-musl          # or aarch64-unknown-linux-musl on an arm64 machine
CC_x86_64_unknown_linux_musl=musl-gcc \
  cargo build --release --locked --target x86_64-unknown-linux-musl
file target/x86_64-unknown-linux-musl/release/agent-swarm   # "static-pie linked" (or "statically linked")
mkdir -p dist && cp target/x86_64-unknown-linux-musl/release/agent-swarm dist/agent-swarm-x86_64-unknown-linux-musl
agent-swarm host install nugget --from dist/
```

On arm64 with Ubuntu's gcc, add `CFLAGS_aarch64_unknown_linux_musl=-mno-outline-atomics`
(as the workflow does). Building for the other machine type needs a cross
compiler for musl (not covered here); build on such a machine or use the
release.

## Quick start

```sh
agent-swarm add ~/code/myproj -t api -g work           # register (claude by default)
agent-swarm session start api                           # start it
agent-swarm session attach api                          # attach (detach: Ctrl-q)
agent-swarm list                                        # status table
agent-swarm launch ~/code/myproj -t fix --message "fix the failing test"
agent-swarm session send api "run the test suite"
agent-swarm session output api --lines 80
agent-swarm session stop api
agent-swarm rm api
agent-swarm                                             # the TUI
agent-swarm recover --dry-run                           # after a reboot: what was running
```

## Files

| What | Default | Override |
|---|---|---|
| Config | `$XDG_CONFIG_HOME/agent-swarm/config.toml` (`~/.config/...`) | `AGENT_SWARM_CONFIG_DIR` |
| Database | `$XDG_DATA_HOME/agent-swarm/agent-swarm.db` (`~/.local/share/...`) | `AGENT_SWARM_DATA_DIR` |
| Per-session files | `<data>/runtime/<session-id>/` (`identity.md`, `claude-settings-<gen>.json`) | |
| Generated tmux config | `<data>/tmux.conf` | |
| Config lock (held while the config file is rewritten) | `<data>/config.lock` | |
| Log | `$XDG_CACHE_HOME/agent-swarm/logs/agent-swarm.log` (`~/.cache/...`) | `AGENT_SWARM_CACHE_DIR` |
| Runtime dir (SSH control sockets `ssh/<host>.sock`) | `$XDG_RUNTIME_DIR/agent-swarm`; without `XDG_RUNTIME_DIR`: `/tmp/agent-swarm-<uid>` | `AGENT_SWARM_RUNTIME_DIR` |

Other environment variables:

* `AGENT_SWARM_SOCKET`: overrides `[tmux] socket_name`. agent-swarm sets it
  inside every session, so `agent-swarm` run from inside a session talks to
  the same server.
* `AGENT_SWARM_LOG`: log level (`error`, `warn`, `info`, `debug`, `trace`).
* `AGENT_SWARM_SESSION_ID`, `AGENT_SWARM_BIN`: set inside every session.

A relative `AGENT_SWARM_*_DIR` is taken relative to the current directory
and made absolute (hooks and sessions run elsewhere). A directory variable
(`AGENT_SWARM_*_DIR`, `XDG_*_HOME`, `HOME`) that is not valid UTF-8 is an
error, never converted (that would silently use another directory). A
`XDG_RUNTIME_DIR` that is not valid UTF-8 is not used: the runtime dir is
then `/tmp/agent-swarm-<uid>`, as without it. An
invalid `AGENT_SWARM_SOCKET` (`default`, empty, odd characters) is ignored
with a warning in the log. The data directory
(when agent-swarm creates it), `runtime/` and the log directory are private
(0700); the database, runtime files, `tmux.conf`, `config.lock` and logs are 0600: they hold
pane output, inbox bodies and session paths. The runtime dir and its `ssh/`
are created 0700 only when an SSH connection is opened; one that already
exists must be owned by you and closed to others (0700), or everything
that would use a shared connection refuses it (not only a connect) and
says what to do; so is a symbolic link in its place that belongs to
someone else. A
control socket path must fit a Unix socket address with ssh's temporary
suffix (at most 90 bytes), and must not contain whitespace, `%`, `$`, quotes,
backslashes or control characters (ssh would misread it); set
`AGENT_SWARM_RUNTIME_DIR` to a shorter, plain directory if it does not.
Sessions inherit `AGENT_SWARM_RUNTIME_DIR` like the other directory
overrides, so an agent-swarm run in a session finds the same
connections.

## Configuration

Every key is optional. Unknown keys are errors, reported with the file, line
and column. `agent-swarm config init` writes a commented starter file;
`agent-swarm config show` prints the effective config.

```toml
default_tool = "claude"        # claude | shell | a [tools.<name>] entry
# default_account = "personal" # account for claude sessions without --account

[tmux]
socket_name = "agent-swarm"    # dedicated server; "default" is rejected
binary = "tmux"                # a leading ~ is expanded; `-V` must say "tmux ..."
history_limit = 50000
detach_key = "C-q"             # root-table key that detaches (no prefix)
command_timeout_ms = 5000      # hard timeout for every tmux call except attach
width = 200                    # initial size of new sessions
height = 50
send_enter_delay_ms = 100      # pause between pasting text and pressing Enter
load_user_config = true        # source ~/.tmux.conf / ~/.config/tmux/tmux.conf first
launch_as = "auto"             # auto | scope | direct: where the tmux server runs
protect_panes = false          # ask systemd-oomd to avoid each session's pane

[status]
interval_ms = 1000             # status pass interval for the TUI

[log]
level = "info"
max_size_mb = 10               # rotate at this size
max_files = 1                  # rotated files kept (disk use <= (max_files+1) * max_size_mb)

[inbox]
wake_parents = false           # type child events into idle parent Claude sessions

[notify]                       # see "Notifications and sounds"
desktop = false                # a desktop popup (notify-send)...
timeout_ms = 5000              # ...that closes after this
sound = ""                     # "" (none), a sound name or a sound file
# input_sound = "doorbell"     # needs input / errors; unset: same as `sound`
volume = 100                   # percent, as on a volume slider (1-100)
events = ["done", "input", "error"]
when_attached = false          # also for a session a terminal is attached to
player = []                    # e.g. ["mpv", "--really-quiet"]; []: first found

[tui]
theme = "agent-deck"           # agent-deck | terminal: the TUI's colours
# machine_name = "local"       # what this machine is called in the list beside other machines

[ssh]                          # how the machines of [hosts] are reached
binary = "ssh"                 # a leading ~ is expanded
args = []                      # before the destination: only -F, -o, -i, -p, -l, -4, -6, e.g. ["-F", "/path/ssh_config"]
command_timeout_ms = 10000     # hard timeout of every background call
connect_timeout_ms = 60000     # opening a connection (a key touch may be pending)
idle_exit_s = 60               # an unused connection closes after this (2-3600)
channel = true                 # the TUI talks to a machine through one long-lived process there (false: one ssh session per call)

[hosts.nugget]                 # another machine running its own agent-swarm
ssh = "nugget"                 # destination: an ssh alias or user@host (default: the name)
bin = "agent-swarm"            # agent-swarm there: a name on its PATH, or a path (~ allowed)
groups = ["herald", ""]        # its groups shown here ("" = its ungrouped sessions) or "all"
connect = "manual"             # manual | auto: the TUI connects when it starts
interval_ms = 2000             # poll interval while connected (min 500)

[accounts.personal]
claude_config_dir = "~/.claude"
[accounts.work]
claude_config_dir = "~/.claude-work"
env = { SOME_VAR = "1" }       # extra environment for sessions using this account

[tools.claude]
command = "claude"
args = []                      # extra args, e.g. ["--model", "opus"]

[tools.shell]
command = ""                   # empty: tmux's default shell

[tools.aider]                  # any other CLI tool
command = "aider"
args = ["--no-auto-commits"]
env = {}

[keys]                         # TUI keys, see "Keys" under The TUI
restart = "ctrl+r"             # a key...
down = ["j", "down"]           # ...or a list of keys
ack = ""                       # "" or [] unbinds: no key, no hint
```

Notes:

* A tool `command` without `args` is run as one word (`/bin/sh -c 'exec
  "$0"' <command>`): never split or expanded by a shell, whatever its path
  contains (spaces, `=`, `$`).
* The tmux options (`history_limit`, `detach_key`, ...) go into
  `<data>/tmux.conf`, which tmux reads when the dedicated server **starts**.
  It sources your own tmux config by its exact path (glob characters in
  `HOME` are escaped).
  To apply changes to a running server, stop all sessions (the server exits
  when its last session ends) or run
  `tmux -L agent-swarm source-file ~/.local/share/agent-swarm/tmux.conf`.
* The server keeps every pane whose program exited (`remain-on-exit on`)
  until the next status pass has recorded why it ended (exit status, signal,
  last 40 lines) and reaped it. A `pane-died` hook (at hook index 99, so your
  own `pane-died` hooks keep working) detaches clients from a session whose
  program exited cleanly, so typing `exit` in an attached shell returns you
  to where you came from as before; a failed pane stays on screen with
  `[agent-swarm] pane exited (status N)`. These settings are also sent with
  every `new-session`, so a server started by an older agent-swarm gets them.
* `launch_as`, `protect_panes`: see
  [Protecting the tmux server](#protecting-the-tmux-server).
* `CLAUDE_CONFIG_DIR` is exported only when an account's `claude_config_dir`
  is not the default `~/.claude`. Setting it to `~/.claude` would make Claude
  look for `.claude.json` inside that directory and appear logged out.
  Without a `HOME`, a `~/...` directory cannot be resolved and is not
  exported (a warning is logged).
* `[log] max_files`: any value works; rotation only renames the rotated
  files that exist.
* `[inbox] wake_parents`: see [Parent notifications](#parent-notifications).
* `[notify]`: see [Notifications and sounds](#notifications-and-sounds).
  `timeout_ms` is 500 to 120000. A sound that is not found is not an
  error: `doctor` warns about it.
* `[tui] theme`: see [Colours](#colours). A name that is no theme is not
  an error: `doctor` warns about it and the default (`agent-deck`) applies.
* `[ssh]`, `[hosts.<name>]`: other machines, each running its own
  agent-swarm, reached over SSH (OpenSSH). Without `[hosts]` nothing of
  this is used. One shared connection per machine (OpenSSH connection
  sharing, control socket `<runtime>/ssh/<name>.sock`); opening it may
  need a key touch, everything after that reuses it, and it closes by
  itself after `idle_exit_s` without use. Calls made without a person at a
  terminal only ever use an open connection: they never log in. Host names
  are letters, digits, `-` and `_`, at most 32 characters, not starting
  with `-` (on a command line it would be read as an option); `local` (in
  any case) is reserved for this machine. See [Other machines](#other-machines). A destination
  that starts with `-` or contains whitespace or control characters is an
  error, and so is a `bin` that starts with `-` (a file of that name is
  given as `./-x`). `groups` has three states: absent (nothing chosen yet: nothing is
  fetched), `"all"` (every group, also those created later), or a list of
  group names. `[ssh] args` may only hold `-F <file>`, `-o <option>`,
  `-i <file>`, `-p <port>`, `-l <user>`, `-4` and `-6` (a value attached
  or as the next word); anything else is an error that names the word.
  ssh's flags set options directly and would override agent-swarm's own
  (`-J`, `-S`, `-M`, `-O`, `-q`, `-tt`, ...): use `-o Option=value`
  instead (for a jump host `-o ProxyJump=...`) or your ssh config file.
  agent-swarm's own `-o` options come first and ssh keeps the first value
  of each option, so neither `[ssh] args` nor your ssh config can undo
  them; among them are `LogLevel=INFO` where it reads ssh's messages (a
  `LogLevel QUIET` in your config would hide them) and
  `RemoteCommand=none` (a `RemoteCommand` for the host would clash with
  every command). The other machine needs a POSIX-like login shell (sh,
  bash, zsh, dash) or fish: every word of the remote command is quoted
  in a way both read the same (single quotes, with `'` and `\` outside
  them), and a leading `~/` in `bin` becomes `"$HOME"/`.
* `[keys]`: see [Keys](#keys). Unlike the rest of the file, problems there
  (an unknown action, a key that does not parse, two actions on one key)
  are never errors: they are reported by `doctor` and in the TUI, which
  starts anyway.

## CLI reference

`--json` is a global flag. List-style and lookup commands print JSON with it.

Titles are unique **within a group** (exact match), like in agent-deck:
`work` and `play` can each have a `shell`. Ungrouped sessions count as one
group. The database enforces it with a unique index, so two concurrent
`add`s can never end up with the same title in one group: with an explicit
`-t` one of them fails with "already exists in group 'work'", with a
defaulted title the second gets `name-2`. Moving a session into a group
that already has its title (or out of its group, when an ungrouped session
has it) is refused, and so is `group rm` when one of the group's titles is
already used by an ungrouped session; rename one of the two first.

Sessions can be named by full id, a unique id prefix (at least 4
characters, so `rm -f 3` cannot hit whichever id starts with `3`), their
tmux session name, their title, or `group/title` (`/title` for an
ungrouped session). In that order: id or tmux name; then an exact title
or `group/title`; then an id prefix; then a title or `group/title`
case-insensitively. An argument that has the shape of a full id (a UUID)
is looked up only as an id or a tmux name, never as a title; a session
whose title is such a text is still reached as `group/title`. A bare
title works when exactly one session has it;
otherwise, like any ambiguous input, it is an error that lists the
candidates as `group/title` with their short ids, and nothing is done.
Titles and group names may contain `/`: every way of splitting the query
counts (`a/b/c` is title `c` in group `a/b`, title `b/c` in group `a`, or
the title `a/b/c`), and more than one match is ambiguous; the id always
works. `list --json` has `id`, `title` and `group` for scripts.

Running `agent-swarm` without a subcommand opens the [TUI](#the-tui);
`agent-swarm -g <group>` opens it scoped to one group.
`agent-swarm -H <host> <command> ...` runs the command on another machine
(see [Other machines](#other-machines)).

| Command | What it does |
|---|---|
| `add <path> [-t title] [-g group] [-c tool] [--account a] [--parent s \| --no-parent]` | Register a session (not started). The title defaults to the directory name (`name-2`, ... if taken in the group). The parent defaults to the current session (`$AGENT_SWARM_SESSION_ID`). |
| `launch <path> [add options] [-m msg \| --message-file f] [--wait-secs 30]` | add + start. With a message (it may start with `-`, e.g. a markdown list): waits until the session is ready (claude: first hook event), then sends it. If it is not ready in time, the message is **not** sent and the exit code is 1. When the session was added but its start failed, the exit code is 1 and the error is on stderr as before; with `--json` the session is printed all the same, with the error in `start_error`. |
| `list` / `ls [-a\|--all \| --archived] [-g group] [--no-refresh]` | Runs one status pass, then prints the sessions. Archived sessions are hidden unless `--all` (everything) or `--archived` (only archived). The REASON column says why a stopped/error session is down (`clean exit`, `exit 1, fast`, `SIGKILL`, `server exit`, `reboot`, `by user`, ...); `--json` adds `reason` and `last_death`. Titles are aligned by display width (CJK titles line up). |
| `status [--no-refresh]` | Counts by status (archived sessions excluded). |
| `rm <s> [-f]` | Kill the tmux session, delete runtime files, delete the row. A running session needs `-f`. |
| `rename <s> <title>` | Rename (refused if the session's group already has that title). |
| `session start <s>` | Start a stopped session. Claude resumes its conversation when one exists. The session is now meant to be running (`recover` brings it back after a server exit). |
| `session stop <s>` | Kill the tmux session and mark it `stopped`. It is no longer meant to be running. |
| `session restart <s>` | Stop if running, then start (claude: `--resume`). |
| `session fork <s> [-t title] [-g group] [--no-start]` | A new Claude session whose conversation starts as a copy of this one's; started unless `--no-start`. Prints `forked <group/title> as <group/title> (<id>)`; `--json` the new session. See [Forking](#forking). |
| `session attach <s> [--no-start]` | Attach this terminal; starts the session first unless `--no-start`. Inside a client of the same server it switches instead of nesting. After detaching, a finished turn is acknowledged. |
| `session send <s> "msg" [--message-file f\|-] [--no-enter] [--raw]` | Paste text (multi-line safe; it may start with `-`), then press Enter, into the pane the session was launched in (never into another pane you split off; a session started by an older agent-swarm that has several panes is refused until restarted). A pane in copy mode (you scrolled back) or another tmux mode is taken out of it before Enter, so the text is submitted. Sent from inside another agent-swarm session to a non-shell session, the text is prefixed with `[agent-swarm from:<sender id>] ` (`--raw` turns that off). |
| `session output <s> [-n 50] [--escapes]` | Last lines of the pane (lines, not screen rows: a long wrapped line counts once and is never cut). When the session is not running: the last lines recorded when it ended (with a note on stderr). |
| `session show <s>` | Details of one session, including whether it is meant to be running, the current launch (pane and server units) and how its last launches ended (newest first, with the last output of the newest). For a launch killed by SIGKILL, or whose tmux server vanished, it asks the user journal (`journalctl --user -u <unit>`, only here, never in a status pass) whether systemd-oomd or the kernel OOM killer did it. |
| `session current` | The session this shell runs in (exit 1 outside one). |
| `session children [s]` | Child sessions (default: of the current session). |
| `session ack <s>` | Mark a finished turn as seen (`waiting` → `idle`). |
| `session archive <s> [--stop]` / `session unarchive <s>` | Archive: hidden from `list`/`status`, skipped by status passes, never recovered, cannot be started until unarchived. A running session needs `--stop`. Archiving runs a status pass first, so an end that happened before is recorded (and its dead pane reaped); like `start`, it refuses when tmux cannot be asked. |
| `group list \| add <g> \| rm <g> \| rename <g> <new> \| move <s> [g]` | Groups. `rm` ungroups the group's sessions (refused if an ungrouped session already has one of their titles). `rename` (alias `mv`) keeps the group's sessions, order and folded state (refused if `<new>` is already a group; running agents see the new name in their `identity.md` from their next start); `rename "" <new>` moves all ungrouped sessions (archived ones too) into the new group `<new>`. `move` without a group ungroups; a move into a group that already has the title is refused. Names are trimmed everywhere (`add`, `rm`, `rename`, `move`, `list -g`, `recover -g`, the TUI's `-g`) and are at most 100 bytes. |
| `inbox drain [s]` / `inbox peek [s]` | Child→parent events (default: the current session's inbox). `drain` deletes them. |
| `recover [--dry-run] [-y\|--yes] [-g group]... [-n\|--limit n] [--spacing 2s]` | Restart the sessions that were meant to be running but are not (after a reboot, a server exit, a crash). See [Recovering](#recovering-after-a-reboot-or-server-exit). `-g` repeats: `-g work -g ""` is the group `work` and the ungrouped sessions (`""`, as everywhere); without `-g`, every group. `-g ""` used to match nothing; now it means the sessions without a group, so a script that passes an empty variable (`-g "$GROUP"`) now restarts those. Without `--yes` it shows the list and asks (and refuses when stdin is not a terminal). Exit 1 if a restart failed or died again. |
| `gc [--dry-run]` | Remove orphaned runtime dirs, orphaned `as-*` tmux sessions on our socket, leftover paste buffers, and old event-log rows. A `<data>/runtime` that is a symlink is left alone. |
| `doctor [--reset-perf]` | tmux and version, server, claude binary, config validity, problems in `[keys]` (warnings), DB integrity, orphans, how a new tmux server would be started (`launch_as`), which cgroup the running server is in and its `ManagedOOMPreference` (and the `user.oomd_*` xattr when `getfattr` is installed), panes sharing the server's cgroup, one timed **dry** status pass (reports pending changes, writes nothing), sessions waiting to be recovered, deaths in the last 24 h and 7 days grouped by cause, with `[hosts]` configured: the ssh program and its version (`ssh -V`), the runtime directory (exists or can be created, private) and for each machine whether its control socket path fits, its connection (open, not connected, a dead socket file) and, over an open connection, the agent-swarm version there (never a login; problems here are warnings), timing aggregates. Read-only: it opens the database read-only (an older schema is read as is, not migrated; an empty file reads as an empty store), never creates it, leaves no `-wal`/`-shm` files next to a cleanly closed store (its read-only connection cannot delete them; afterwards it opens the store once more, reads its header and closes it, which removes them the way SQLite's last connection does, unless another process has the store open) and never persists its own timings (only `--reset-perf` writes). A `[tmux] binary` that does not answer `-V` with `tmux <version>` (in time) fails the tmux check. Exit 1 if a check fails. |
| `import agent-deck [--from dir\|state.db] [--profile default] [--deck-config f] [--dry-run] [--include-archived] [--accounts-only] [--busy-timeout-ms 3000]` | Import agent-deck sessions. See [Migrating from agent-deck](#migrating-from-agent-deck). |
| `config path \| show \| init [--force]` | Config helpers. |
| `notify sounds` | The sound names `[notify] sound` takes: the bundled ones and your own files (`--json`). |
| `notify play [sound]` | Play a sound (a name or a file; default: `[notify] sound`). |
| `notify test [--event done\|input\|error]` | Show a notification as `[notify]` is set up (whatever `events` and `when_attached` say). Exit 1 if the sound or popup could not start. |
| `-H <host> <command> ...` | Run any command (but `host`, `completion`, `hook`, `api`) on another machine, with its exit status; `-H` comes before the subcommand. See [Other machines](#other-machines). |
| `host add <name> [--ssh dest] [--bin path] [--group g]... [--all-groups] [--connect auto\|manual]` | Add `[hosts.<name>]` to the config (no network). Refused when the name is taken, is `local` (reserved for this machine), is not letters, digits, `-` and `_` (at most 32) or starts with `-`, for a destination that starts with `-` or contains whitespace, and for a `bin` that starts with `-`. |
| `host setup [name] [--ssh dest] [--bin path] [--from file\|dir] [--key file] [--group g]... [--all-groups] [--connect auto\|manual] [--yes]` | Set up a machine from start to end, asking at each step (see [Setting up a machine](#setting-up-a-machine-host-setup)). Exit 1 when something is still missing at the end. No `--json`. |
| `host rm <name>` | Close its connection, remove its entry and its cached snapshot (`<cache>/hosts/<name>.json`). When the connection cannot be closed, the entry is kept (exit 1; without it no agent-swarm command could close that connection): try again, or, when the message says that the runtime dir or its `ssh/` is not private, fix that first. When the runtime dir cannot hold its control socket at all (the path is too long, or has a character ssh would misread), or is not private and holds no socket file of that machine, no connection can be open and the entry is removed. |
| `host rename <old> <new>` | Give a machine another name here: `[hosts.<old>]` becomes `[hosts.<new>]` (its settings and comments stay, and its place in the file), and its cached snapshot and the TUI's folds of it go to the new name. The new name is checked as `host add` checks one. Its connection is closed first, as `host rm` does (it is found by the name); when it cannot be closed nothing is renamed (exit 1). That machine's sessions and groups do not change: they are kept there, not under the name. A TUI that is running shows the new name within a second or two (see [Other machines in the TUI](#other-machines-in-the-tui)). With `local` (or what this machine is called) as `<old>` it names this machine's row in the TUI instead (`[tui] machine_name`; `local` as `<new>` is the default again): no machine of `[hosts]` may have that name. |
| `host list` | The machines: destination, connected or not (asks the local control socket only), `connect`, the groups shown here. Over a connection that is already open it also asks that machine's agent-swarm for its version (normally at most 2 s; a connection that breaks during that call adds one more check of the connection; quiet when it does not answer) and says when it differs from this one (`--json`: `version`, present when it answered; `connected` is `null` when the local check failed). When the local check itself fails (`unknown`, `null`), the reason is said on stderr, each different reason once with the machines it holds for (a runtime directory that is not private: one line for all of them, with what to do); the table, the JSON and the exit status (0) stay the same. |
| `host check [name]...` | Reach the machines (all without a name): round trip, agent-swarm version and snapshot format there, its clock when it differs by more than 2 s, its groups with counts (`*`: shown here), a chosen group it does not have, and what is wrong with a hint (no agent-swarm at `bin`: where it found one instead). Exit 1 if a check fails. `--json`. Text from the other machine is printed with control characters written out (`\u{1b}`), never acted on. |
| `host connect <name>... \| --all [--no-hold]` | Open the shared connection(s), one at a time (each may ask for a key touch), print that they are open, and keep them in use until Ctrl-C (or SIGTERM, SIGHUP); then close the ones opened here and leave those that were open before. `--no-hold` returns at once; the connections then close by themselves after `[ssh] idle_exit_s` without use. A signal while it is still connecting leaves the machines not tried yet untried: they are named on stderr ("not tried") and listed as `skipped` in the `--json` object (`connected`, `failed`, `skipped`, `holding`). Exit 1 if one could not be opened, was not tried, a held one was lost (also when Ctrl-C ends it afterwards), or one opened here could not be closed at the end (said on stderr: `closing <name>: ...`), 0 otherwise. |
| `host disconnect <name>... \| --all` | Close the connection(s) now; one that was not open is said so. Exit 1 if one could not be closed (the others are still tried). |
| `host groups <name> [--group g]... [--all-groups] [--add g]... [--remove g]...` | Without options: that machine's groups with counts, which are shown here (`*`) and a chosen one it does not have (exit 1 when it cannot be asked; the selection is still printed). With options: change `[hosts.<name>] groups` (no network): `--group` and `--all-groups` replace it, `--add` and `--remove` change it (`--remove` from `"all"` is refused: list the groups with `--group`). `""` is its ungrouped sessions. |
| `host install <name> [--from file\|dir]` | Put agent-swarm on that machine over its shared connection (see [Installing and updating](#installing-and-updating-agent-swarm-there)). One line with what happened; `--json`. Exit 1 if it failed. |
| `host update <name>... \| --all [--from file\|dir]` | The same, one machine after the other, only where agent-swarm is installed; the others are skipped (and say `host install`). A machine that cannot be reached fails on its own; the others still run. Exit 1 if one failed. |
| `version`, `completion <shell>` | |
| `hook <event>` (hidden) | Claude Code hook entry point. See below. |

## Forking

A fork is a **new** session whose Claude conversation starts as a copy of
another session's; from there the two diverge (agent-deck's `f`/`F`). It
is a peer of its source, not a child: it has no parent, so nothing it does
reaches the source's inbox.

```sh
agent-swarm session fork api                        # work/api-fork, started
agent-swarm session fork api -t spike -g lab --no-start
```

* **Defaults:** the source's path, account and group; the title
  `<title>-fork`, or `-fork-2`, `-fork-3`, ... when the group has it (an
  explicit `--title` must be free in the group). `--group ""` makes it
  ungrouped.
* **How:** the fork's first start runs `claude --resume <source
  conversation> --fork-session` (Claude copies the conversation into a new
  one and leaves the source's transcript untouched). Its first hook
  (`SessionStart`, source `fork`) reports the new conversation id, which
  becomes the fork's own: every later start is an ordinary `--resume` of
  it. Until then (`session show` says `fork of <id>`), every start forks
  again: a fork whose first launch failed, or was stopped before its id
  was known, never resumes the source's conversation as its own.
* **What can be forked:** a Claude session whose conversation has content
  (it can be resumed), also while it runs (forking only reads its
  transcript), also an archived one (the fork is not archived), also an
  imported one. Not a shell or other tool, not a Claude session that has
  not talked yet, and not a fork that has not learned its own conversation
  yet. Its account must still be configured and its directory exist.
* **The conversation guard:** a process running `--resume <id>
  --fork-session` does not hold `<id>`, so neither the fork's start nor a
  restart of its source is refused because of the other. The fork's own
  conversation is guarded like any other once its id is known. (During
  its first launch the fork's process does not name its new id on its
  command line, so the command-line scan cannot see that it holds it.)
* **TUI:** `f` forks the selected session with the defaults and starts the
  fork in the background (the selection moves to it); `F` opens a dialog
  like the new-session dialog, with the name and group prefilled and a
  Start choice. Both are offered only for a session that can be forked.

## Other machines

agent-swarm runs its commands on other machines over SSH (OpenSSH). Each
machine runs **its own agent-swarm**, with its own database, tmux server
and hooks, exactly as on one machine; this one only asks it, over **one
shared SSH connection per machine**. Nothing about other machines is
stored in this machine's database. The CLI reaches them with `-H` and
the `host` commands; the TUI shows them and acts on their sessions as
well (see [Other machines in the TUI](#other-machines-in-the-tui)).

**Each machine keeps its own groups and sessions.** They are stored on
that machine, in its own database, and only shown here: two machines can
each have a group `home` with a session `shell`, and nothing is merged.
The TUI lists each machine's under that machine's row, and a fold, a
dialog or an action applies to that machine's alone. A machine's name
(`[hosts.<name>]`) is only what this machine calls it: `host rename`
changes it without touching anything there.

What the other machine needs: agent-swarm itself (`agent-swarm host
install <name>` puts it there, see below; or built there, a name on its
`PATH` or a path in `bin`), `sh`, and a POSIX-like login shell (sh, bash,
zsh, dash) or fish. No daemon, nothing listening.

```sh
agent-swarm host setup nugget                       # guided: login, key, install, groups, check (below)
agent-swarm host add nugget                         # ssh destination "nugget": an alias from ~/.ssh/config
agent-swarm host add uplink --ssh me@uplink --bin '~/.local/bin/agent-swarm'
agent-swarm host check nugget                       # reachable? agent-swarm there? its groups
agent-swarm host connect nugget                     # open the connection, keep it open until Ctrl-C
# in another terminal:
agent-swarm -H nugget list
agent-swarm -H nugget launch '~/code/api' -t fix -m "fix the failing test"
agent-swarm -H nugget session send herald/getaway "run the tests"
agent-swarm -H nugget session attach getaway        # detach with that machine's detach key
agent-swarm host groups nugget --group herald       # which of its groups are shown here
```

**Coming from a version without this.** Unknown keys are errors in the
config, so an agent-swarm from before this feature cannot read a config
that has `[hosts]` or `[ssh]`: every command of it fails (`unknown field`).
Its hooks go on recording what the sessions do (they do not read the
config), but its notifications stop. Install this version on this machine
first, then add machines; before going back to an older one, remove both
tables. A config file that another machine reads too (synced, or a link
into a shared checkout) needs this version there as well. `config init`
writes both tables commented out, so a fresh config still reads in an
older version. The other machines' own configs do not change.

**What changed for everybody**, also without another machine:

* In the TUI, a start that finishes after you moved on no longer takes
  the terminal, an action sent while another one runs says that it is
  queued, and `v` while a recover runs says so instead of asking again
  (see [Behaviour](#behaviour)).
* A second SIGHUP after a first one no longer ends the TUI at once (a
  terminal window that closes can send two): the quit the first one
  started finishes. Any other second signal still exits at once.
* `recover -g ""` restarts the sessions without a group (it matched
  nothing before), and `-g` repeats.
* An argument that has the shape of a full id (a UUID) is looked up only
  as an id or a tmux name, never as a title.
* `launch --json` and `session fork --json` print the session also when
  its start failed, with `start_error` (the exit status is still 1).
* `rm --json` prints the session's `title` next to `removed`, and
  `session ack --json` its `session` (the id) and `title` next to
  `acknowledged`.
* `[keys]` knows two more actions, `connect` and `host_groups`. Without
  `[hosts]` they have no key and are not listed.
* Every call to the tmux server except the attach passes `-u` (`tmux -V`
  asks no server and does not). Without a UTF-8 locale
  (a cron job, an ssh login without `LANG`) tmux replaced the separators
  agent-swarm asks for with `_`, and every session looked as if it were
  not running.
* A log line is always one line: control characters in a message (text
  from a pane, or from another machine) are written escaped.
* Saving a setting (`[keys]` from the keys screen, the notify settings)
  takes a lock first, a `flock` on `<data>/config.lock` (a new file in
  the data directory, created 0600 and left there; nothing is added next
  to the config file); it waits at most 2 s for another agent-swarm that
  is writing.

### Setting up a machine: `host setup`

```sh
agent-swarm host setup uplink --ssh me@login1.example.org
```

One command takes a fresh machine to usable, in eight steps. Each step
looks first and only changes what is missing, and asks before it does,
so running it again finishes or repairs a setup:

1. **The machine**: its name here and SSH destination (asked when not
   given; the destination defaults to the name). An existing
   `[hosts.<name>]` is set up further; one with another destination is
   refused.
2. **Logging in**: a direct login that may ask nothing (`BatchMode=yes`)
   and takes only a host key known already (`StrictHostKeyChecking=ask`,
   whatever your ssh settings say: their `accept-new` or `no` would take
   a key nobody saw). A host key not known yet: one login that only
   checks it. ssh shows its fingerprint and asks you (compare it with the
   one the machine's admins publish; if ssh also says that keys of
   another type are known for that host, answer no), and nothing is
   authenticated (`PreferredAuthentications=none`): no password is typed
   there and no session opens. Declined there, or when ssh cannot save
   the key (`UserKnownHostsFile /dev/null`, a `known_hosts` it cannot
   write), the setup stops and shows what ssh said. A changed or revoked
   host key stops it too, also when your settings would log in past it
   (`StrictHostKeyChecking no`), and so does an unreachable machine. No
   key login: it offers to put your public key into
   `~/.ssh/authorized_keys` there, in one login that asks for the
   password and takes only the host key checked before
   (`StrictHostKeyChecking=yes`). The key is `--key` (a file of at most
   64 KiB), else the `.pub` of the first key pair of `~/.ssh/id_ed25519`,
   `id_ed25519_sk`, `id_ecdsa`, `id_ecdsa_sk`, `id_rsa`, else the public
   half of the first of those private keys that has no `.pub`
   (`ssh-keygen -y`, which asks for its passphrase if it has one; nothing
   is written), else a `.pub` without its private key, only when you say
   so (the default is no: the key may be in an agent or on a security
   key, or deleted and not meant to let anybody in any more), else one
   made now with `ssh-keygen -t ed25519` (`~/.ssh` is made first, 0700;
   the key is made in a directory of its own there and then linked into
   place, so never over a file, also not one that appeared while
   ssh-keygen asked). Only a file that looks like one public key is sent,
   and the error about one that does not quotes nothing of it. There, a
   key that is already in the file (also behind options such as
   `from="…"`, after tabs or several blanks, with another comment or a CR
   after it; not a line commented out with `#`) is not added again, and a
   last line without a newline gets one first; the key is written in one
   go, so two setups at the same time do not mix their lines. Declined,
   every connect asks for the password instead. None of these logins
   forwards your ssh-agent or X11 (no agent-swarm connection does).
3. **The entry** `[hosts.<name>]` is saved, or a new `bin` of one that
   exists: only now (nothing is saved when the login step stops).
4. **The shared connection** is opened.
5. **tmux and Claude Code there**: the system, `tmux -V` and `claude` on
   the `PATH` that commands over ssh get. No tmux is a problem; no claude
   is a note (shell sessions work without it; install Claude Code there
   and log in once).
6. **agent-swarm there**: found elsewhere than `bin`
   (`~/.local/bin`, …): `bin` is set to it, when it is a plain path
   (absolute or under `~/`, no blanks or invisible characters) and the
   program there answers `version` as agent-swarm. Missing or too old:
   installed or replaced as `host install` does (`--from` as there).
   Another version is replaced only when it is older (the default answer;
   with `--from`, whose version is known only once it answered there, the
   default is yes and the question names the file); a newer one is kept
   unless you answer yes. Two things the setup never does on a default
   answer, `--yes` included: replace a file that does not answer
   `version` as agent-swarm (nothing is sent), or put an older version
   over a newer one (it is sent and asked its version, then removed
   again; the old file stays). `host install` does both when you want
   them. What was installed is checked once more and never installed
   again, also when it is another version than this one (`--from` a
   release of its own).
7. **What is shown here**: its groups are listed and you choose `all`
   (also later ones; the default) or names separated by commas (`-` is
   the ungrouped sessions), unless `--group`/`--all-groups` was given or
   a choice was made before. Then whether the TUI connects at start
   (`--connect`; default no).
8. **The check**: `host check`'s report, then what to run next. Exit 1
   and a list of what is still missing when something is.

Logins only happen with a person at a terminal (stdin and stderr). Without
one it needs `--yes` and then takes the default answer to every question;
a step that would need a login (a host key to accept, a password) stops
it instead. `--yes` at a terminal also takes the defaults, but ssh's own
questions (the host key, the password) are still yours to answer.

### Running a command there: `-H`

`-H <name>` (`--host`) comes **before** the subcommand, like `-g`.
Everything from the subcommand on goes to that machine's agent-swarm
unchanged, so every command works there and reports its own errors (its
version decides which options exist). `--json`, `-g`, `--help` and
`--version` given before the subcommand are passed along in front of it.
After the subcommand, `-H` is an ordinary (unknown) argument: `agent-swarm
list -H nugget` is a usage error here.

* **Paths belong to the other machine.** Your shell expands an unquoted
  `~` before agent-swarm sees it, so write `'~/code/api'` (quoted); the
  agent-swarm there expands it with its own home.
* **`--message-file <file>`** of `launch` and `session send` names a file
  **here**: it is read here (a file that cannot be read is an error here,
  before anything is sent) and sent on stdin as `--message-file -`.
  `--message-file -` passes this command's stdin through.
* **stdin** goes to the other machine only when the command there reads
  it: `--message-file -` (and a terminal, see below). ssh reads its stdin
  whether or not the remote command does, so otherwise ssh gets none, and
  `... | while read s; do agent-swarm -H nugget session stop "$s"; done`
  handles every line. A command line this version does not understand (a
  newer agent-swarm there) gets stdin when a word is `-` or ends in `=-`.
* **A terminal** (`ssh -tt`) is given to `session attach` and to a
  `recover` that will ask (no `--yes`, no `--dry-run`), when stdin and
  stdout here are terminals. Everything else runs without one, so its
  output stays clean and binary-safe (`-H nugget list --json | jq`).
* **`TERM`**: an attach falls back to `TERM=xterm-256color` there when
  that machine has no terminfo entry for yours (Ghostty's
  `xterm-ghostty`, say) or no `infocmp`.
* A text sent with `session send` arrives without the
  `[agent-swarm from:<id>]` prefix (the command does not run inside a
  session there).
* **Ctrl-C** ends only the ssh here. A command that runs there without a
  terminal (`recover` with `--yes` or `--dry-run`, every other command
  with `--json`, `launch` waiting for a session) gets no signal: it runs
  on until it next writes, and a `recover --yes --json`, which writes
  only at its end, restarts every session it was going to. To stop it,
  stop it there (`-H <name> session stop ...` for what it started). With
  a terminal Ctrl-C reaches the command there: `session attach`, and a
  `recover` without `--yes` and `--dry-run` (it asks, also with `--json`)
  while both input and output here are a terminal.
* Refused here (exit 2): `host`, `completion`, `hook`, `api`, and no
  subcommand at all (the TUI).
* The remote command runs as `sh -c '"$@"; exit $?' agent-swarm <bin>
  <arguments...>` (an attach first checks `TERM`), every word quoted.

Exit status:

| Status | Meaning |
|---|---|
| the remote command's | it ran; stdout and stderr are its own |
| 128 + N | the remote command was ended by signal N (as a shell reports it) |
| 255 | the machine could not be reached: no open connection and no terminal, or ssh's own failure (login refused, unknown host key, network) |
| 2 | refused here (see above), or this machine's own usage error before `-H` was found |
| 1 | an error here: no such host, the config does not load, the message file cannot be read |

### The channel

The TUI does not start a new ssh session for every poll, preview and
action on another machine. The first call to a machine starts one
`agent-swarm api serve` there, over the open shared connection, and every
call after it is one line each way on that process's stdin and stdout.
A call then costs a network round trip and a process start there, instead
of a new session and a login shell (on a machine whose shell startup is
slow that is the difference between a second and a few milliseconds).

* A poll is answered by that process itself, with its config and
  database kept open; previews and actions each start agent-swarm there
  (no shell). A changed config there is read again at the next poll.
* It is not a daemon and opens no port: it serves only the ssh session it
  was started on and ends with it (the TUI quit, `host disconnect`, a
  lost connection). It never logs in.
* It uses one of the connection's sessions (sshd's `MaxSessions`, 10 by
  default) for as long as the TUI runs.
* Opening a session there does not wait for a login shell either: while
  the machine is connected the TUI keeps one attach ready (`agent-swarm
  api standby` there, on a second session of the connection), and Enter
  only names the session to it. Without one that is ready the attach is
  made the usual way.
* Where there is no channel, every call runs by itself as before, with no
  error: an agent-swarm there that is too old to know `api serve`
  (`host update` brings it), a channel that could not be opened (tried
  again after a minute), or `[ssh] channel = false`.
* A channel that ends, or a call on it that runs into
  `command_timeout_ms`, fails only the calls waiting on it; the next call
  opens a new one. After `host update` the process there runs nothing
  more; the TUI notices at its next call and starts the new version,
  without a failed call.
* Commands typed at a terminal (`-H`, `host check`, ...) run by
  themselves.

`doctor` shows both under the timings: `ssh.channel_call` (a call over
the channel), `ssh.channel_open`, and `ssh.call` (every ssh process
started).

### The shared connection

One connection per machine (OpenSSH connection sharing), its control
socket `<runtime>/ssh/<name>.sock` (see [Files](#files)). Opening it may
ask for a password or a key touch; everything after that reuses it
without asking. A connection nothing uses closes by itself after
`[ssh] idle_exit_s` (60 s).

* `host connect` opens it and, unless `--no-hold`, keeps it in use (a
  cheap `ssh -O check` at least every third of `idle_exit_s`, at most
  every 5 s) until Ctrl-C, SIGTERM or SIGHUP. It then closes the
  connections it opened (first, before it prints anything: a closed
  terminal or a gone reader of its output cannot keep one open) and
  leaves those that were open before. A connection lost meanwhile is
  reported (and makes the exit status 1); when none is left it exits 1.
  A check that fails without saying the connection is gone (it was
  killed, it timed out) is reported once, and the connection is still
  held and closed at the end. A check killed by a signal (Ctrl-C at the
  terminal reaches it too) is run once more.
* At a terminal (stdin and stderr are terminals), `host check` and
  `host groups` open the connection themselves when it is not open (one
  key touch for everything the command does) and leave it open: it
  closes by itself after `idle_exit_s` without use, like one after
  `host connect --no-hold`. They say so on stderr (not with `--json`):
  `opened the connection to nugget; it closes by itself after 60 s
  without use (close it now with `agent-swarm host disconnect nugget`)`.
  (Closing it at once would cut off whatever started using it meanwhile,
  an attach in another terminal, say.) A `-H` command logs in directly
  for that one command (no sharing: the next one asks again). Not at a terminal (scripts, cron,
  agents), nothing ever logs in: these commands use an open connection
  or fail with "not connected" (exit 255 for `-H`, 1 for `host check`
  and `host groups`).
* **Who can use an open connection:** every program running as you on
  this machine, including the agents in your sessions, can run commands
  as you on that machine without logging in for as long as it is open.
  Other users cannot: the runtime directory and its `ssh/` are yours and
  closed to others (0700), and a directory that is not is refused. Close
  it with `host disconnect` when you are done, or use `--no-hold` and let
  it expire.
* `[ssh] args` (e.g. `["-F", "/path/ssh_config"]`) are passed to every
  ssh call; agent-swarm's own options that keep background calls from
  logging in come first and cannot be overridden by them (only `-F`,
  `-o`, `-i`, `-p`, `-l`, `-4` and `-6` are allowed there, and no `-o`
  that changes how a call runs: `ForkAfterAuthentication`, `StdinNull`,
  `SessionType`, `LocalForward`, `RemoteForward`, `DynamicForward`).
  Write a `-o` option plainly, `Name=value` or `Name value`: a name of
  letters and digits, with nothing but spaces or tabs before it (so
  `"-o User=me"` as one word is fine); other forms are refused.
* **Your ssh config's forwards** are not set up by agent-swarm's
  connections, which pass `-o ClearAllForwardings=yes -o ForwardAgent=no
  -o ForwardX11=no` first: no port forward (`LocalForward`,
  `RemoteForward`, `DynamicForward`; the shared connection never takes a
  forwarded port from your own `ssh nugget`), and neither your ssh-agent
  nor your X display reaches the other machine, whose sessions (started
  over these connections) could otherwise use your keys while it is
  connected. Your own ssh sessions still set them up; a session there
  that needs a key for `git push` needs a key of its own there (or a
  credential helper).
* **No escape character** in a terminal (attach, a `recover` that asks):
  a line that starts with `~` reaches the session there (ssh's default
  would end the attach at `~.` after Enter). Detach with that machine's
  detach key.
* Two connects of one machine at the same time (two terminals, the TUI
  and a script) open one connection: a lock on
  `<runtime>/ssh/<name>.lock` (a kernel lock, released when its holder
  ends, however it ends) makes the second wait and then use the first's.
  Only one login runs at a time for all your agent-swarm processes
  (`<runtime>/connect.lock`); `host connect` says when it waits for
  another one (a key touch in another terminal or in the TUI), and Ctrl-C
  ends that wait. `host disconnect` returns when the connection is
  closed.
* A remote command's output is kept up to 32 MiB per stream; more stops
  the call with an error.
* A connect at a terminal that reaches `[ssh] connect_timeout_ms` (a
  password or passphrase prompt left unanswered) asks ssh to end first
  (SIGTERM; it turns the terminal's echo back on) and kills it a second
  later.
* An error of the local check of the connection (no ssh program, a check
  that timed out) is reported as it is: not as "not connected", and at a
  terminal it does not start a second login next to an open connection.

### Which groups are shown here

`[hosts.<name>] groups` picks which of that machine's groups this machine
shows: absent (not chosen yet), `"all"` (also groups created later), or a
list (`""` is its ungrouped sessions). `host check` and `host groups`
show it; the TUI shows only those groups.

### Other machines in the TUI

Every machine of `[hosts]` gets its own row in the list, under this
machine's sessions (this machine's row is `local`). Without `[hosts]`, or
with `-g <group>`, the TUI looks as before, and works as before apart from
four changes that came with this work and hold for everybody (see
[Behaviour](#behaviour)): a start that finishes after you moved on does
not attach by itself, an action sent while another runs says that it
waits, `v` while a recover runs says so, and a second SIGHUP after a
first one does not cut the quit short.

A running TUI follows `[hosts]`: when a machine is added, removed, renamed
or changed in the config file (by `agent-swarm host add`, `host setup`,
`host rm`, `host rename` or by hand), the TUI starts over in place within
a second or two and says so in the status line. The screen stays, the
selected session and the filters are kept, and open connections stay
open. It waits while a dialog, the filter or another screen is open or an
action still runs, and reloads when that is done. A file that is not valid
is left alone until it changes again. A changed `[tui] machine_name` is
followed the same way. Two things are not followed: a
change of only a machine's `groups` (the TUI writes those itself; see
below), and anything with `-g <group>`, which shows no machines. The other
tables of the config file are read again at such a reload, not otherwise.

The row says how the machine is:

| Row text | Meaning |
| --- | --- |
| `not connected · ⏎ connects` | No connection; nothing is opened by itself (unless `connect = "auto"`). |
| `waiting to connect` | Another machine's connect goes first. |
| `connecting… touch your key` | The connection is being opened; a security key may ask for a touch. |
| `connected · 12 ms` | Open; the round trip of the last answer. |
| `⚠ connection lost · ⏎ reconnects` | It was open and went away. Nothing logs in again by itself. |
| `⚠ unreachable`, `⚠ login failed`, `⚠ unknown host key`, `⚠ agent-swarm not found`, `⚠ needs update`, `⚠ timed out`, `⚠ ssh not found`, `⚠ no free session`, `⚠ error` | Opening or using the connection failed; the preview has the full reason. `· ⏎ retries` follows when no connection is open. |
| `⚠ not watched` | The thread that watches it stopped; restart agent-swarm. |

Keys (rebindable in `[keys]`, listed on `?` while machines are configured):

* `⏎` on a machine row connects it when it has no connection; otherwise it
  folds the row.
* `C` (`connect`) connects or disconnects the machine of the selected row.
* `R` (`rename`, the key that renames a session or a group) on a machine's
  row renames the machine: letters, digits, `-` and `_`, and no two
  machines with one name. Another machine's `[hosts.<name>]` entry, its
  cached sessions and its folds go to the new name, as with `agent-swarm
  host rename`; nothing changes on that machine. It needs no connection.
  One that is open is closed for it (it is found by the name) and opened
  again under the new name right away, so the machine's groups and
  sessions are back after a moment. On this machine's row it sets `[tui]
  machine_name`, the name of that row (`local` by default; it is only a
  label). The TUI starts over in place for a rename, as for a changed
  `[hosts]` (below); while an action still runs it asks you to try again.
* `p` (`host_groups`) chooses which groups of that machine are shown here.
  `Space` ticks a group (or "all groups, also new ones"), `⏎` saves to
  `[hosts.<name>] groups` what you ticked or unticked (with nothing
  changed it only closes, as `Esc` does), `Esc` cancels. The picker opens
  by itself after the first connect of a machine whose groups were never
  chosen; closed without a change, that machine stays "not chosen" (none
  of its sessions are shown) and the picker does not open by itself again
  before the next start: `p` opens it.
* `⏎` on a running session of another machine attaches to it over the
  shared connection (detach as usual to come back); the other keys act on
  its sessions too (see below).

Connecting from the TUI never asks you to type: a key touch works, but a
password, a passphrase or a new host key does not. When the preview of a
machine row says so, run `agent-swarm host connect <name>` in a terminal
once; the TUI uses the connection from then on.

Until a machine is connected and has answered, the TUI shows what it knew
before (from the last answer, or the cache of the last run) dimmed, with
its age (`as of 4m ago`). Those rows are not counted in the header. The
preview of a session there shows the last captured output, refreshed at
most once a second while its rows are live. Times of a machine whose
clock is off by more than two seconds are shown by its own clock.

Folding a machine row or one of its groups is remembered across starts
(in this machine's database), separately from this machine's groups of the
same name. Quitting the TUI leaves open connections open; they close by
themselves after `[ssh] idle_exit_s`.

### Acting on another machine's sessions

While a machine's rows are live (it is connected and has answered since),
they offer the same keys as this machine's: start (`s`), stop (`x`),
restart (`r`), acknowledge (`a`), rename (`R`), move (`m`), delete (`d`),
fork (`f`, `F`), new session (`n`) and new child (`c`), and on its group
rows rename and delete group. Each runs the matching `agent-swarm` command
on that machine over the shared connection; nothing logs in. A failure
shows that machine's own message. After every action the TUI asks that
machine afresh, so the list shows what is true there. A failure that says
the action may still have been carried out there (the connection lost
during the call, for example) closes the dialog of a new session or a
fork, so that Enter does not make a second one, and says it on the status
line; the groups shown follow as far as that hides nothing (see below: a
rename keeps both names; a delete keeps the group's name and, if the group
had sessions, also shows that machine's ungrouped sessions).

While they are not live (the machine is not connected, is connecting, its
connection was lost or failed, or it has not answered yet), they offer
only connect (`C`), its groups (`p`) and folding. A key pressed anyway
says why and sends nothing. The same holds for a dialog that is open when
the connection goes (the question whether to disconnect included):
confirming it says so and sends nothing.

`⏎` on a stopped session of a machine whose rows are live asks to start it
there and then attaches to it, as for this machine's sessions. If by the
time it has started you are typing in a dialog or the filter, or have
selected another row, it does not attach but says `'<name>' on nugget
started; Enter attaches`; if the machine's rows are no longer live by
then, it says why instead of `Enter attaches`. Confirmations and dialogs
about another machine's session or group name the machine (`Delete
'getaway' on nugget? ...`). An archived session there still has to be
unarchived on that machine (`agent-swarm -H <name> session unarchive
<id>`).

Actions on one machine never wait for another: each machine has its own
action worker, so a machine that hangs holds up nothing else. Actions on
the same machine run one after the other: one sent while another runs
there says `queued on nugget behind <that action>`. Disconnecting (`C`)
while an action on that machine runs asks first (default no): closing
the connection cuts the action off, and it may or may not have been
carried out there. Quitting does not wait for a hanging action beyond a
few seconds.

#### New sessions

With other machines configured the new-session dialog (`n`) has a
Machine field first: `local (this machine)` or a machine whose rows are
live (`←`/`→` changes it). It starts on the machine of the selected row. A
child (`c`) is always made on its parent's machine (the field shows
`<name> (the parent's)` and cannot change). The tools and accounts offered
are that machine's own (as configured there; `claude` and `shell` when it
did not say). The path is a path on that machine, typed as text: it is
neither completed nor checked here, and `~` is left for that machine to
expand. Changing the machine replaces the proposed path and group with
the new machine's, unless you edited them.

Without other machines the dialog is unchanged.

#### The groups shown follow

Only the groups chosen with `p` are shown of another machine. So that
what you just did does not vanish from the list:

* a new session, a fork or a move into a group that is not shown adds
  that group to the machine's groups;
* renaming a shown group renames it there too;
* deleting a shown group removes its name; its sessions become
  ungrouped, so the ungrouped sessions are shown from then on if the
  group had any;
* with "all groups, also new ones" nothing changes.

The change is saved to `[hosts.<name>] groups` like a choice made with
`p`, and a choice made with `p` keeps such a change made while the picker
was open (it saves only what you ticked and unticked there). If saving
fails the TUI says so; the action itself is done. Quitting while such an
action still runs or waits its turn saves the group it adds (for a
rename, both names; for a delete of a group with sessions, also the
ungrouped sessions), so that its result is shown at the next start; if
it was never carried out, the name stays selected and the machine's
details show it as missing. A running TUI does not take over a change of
a machine's `groups` made elsewhere: its next save of a machine's groups (with `p`, after such an
action, or at quit) replaces the whole list and drops a change made
meanwhile elsewhere (with `agent-swarm host groups` or in another TUI).

#### Recover

The recover banner counts the sessions to recover on this machine and on
every machine whose rows are live, and says where: `⚠ 5 sessions to
recover (3 here, 2 on nugget) — press v to recover`. `v` recovers on each
machine that has some and no recover running yet (when all have one: `a
recover is already running`), exactly those the confirmation listed; on
another machine only within its groups shown here. A machine listed whose
rows are no longer live when you confirm is left out, and the status line
says so. Progress and results name the machine (`recover here: ...`,
`recover on nugget: ...`). Without other machines the banner and `v` are
as before, except that `v` while a recover runs says `a recover is
already running` instead of asking again.

### Installing and updating agent-swarm there

```sh
agent-swarm host install nugget                    # this program, when nugget is the same kind of machine
agent-swarm host install falcon --from ~/Downloads/agent-swarm-v0.2.0/   # the release files
agent-swarm host update --all --from ~/Downloads/agent-swarm-v0.2.0/
```

```
nugget: installed agent-swarm 0.2.0 at ~/.local/bin/agent-swarm (was 0.1.0)
falcon: already the same file at ~/.local/bin/agent-swarm (agent-swarm 0.2.0); nothing sent
uplink: skipped: agent-swarm is not installed there (nothing at ~/.local/bin/agent-swarm); install it with `agent-swarm host install uplink`
```

`host install` uses the connection like `host check`: an open one; at a
terminal without one it opens it (one key touch) and leaves it open; in a
script without one it fails with "not connected" and never logs in.

* **Which file.** `--from <file>` sends that file. `--from <directory>`
  sends the file in it named for that machine,
  `agent-swarm-x86_64-unknown-linux-musl` or
  `agent-swarm-aarch64-unknown-linux-musl` (what a release has), so one
  directory serves machines of both kinds. Without `--from` it sends this
  program, but only when that machine has the same kernel and machine
  type (`uname -s`, `uname -m`); otherwise the error names the file it
  needs. A program for another machine type (by its ELF header) is
  refused before anything is sent when that machine is Linux on x86_64 or
  aarch64; for any other kind of machine the run check there decides,
  after the file was sent (a file that does not run is removed again). A
  key file (`-----BEGIN …`, PuTTY's) given by mistake is never sent.
* **Where it goes.** `[hosts.<name>] bin` with a `/`: that path (`~/` is
  the home there; the directory must exist). A bare name: where that
  machine's shell finds it, else `~/.local/bin/<bin>` there (the directory
  is created).
* **A link or a wrapper there is refused.** A symbolic link at that place
  (into a build directory, a Nix store) or a script (a file that starts
  with `#!`, such as a wrapper that sets `AGENT_SWARM_*` and then runs the
  real binary) is not replaced: nothing is changed, and the error names
  it and says what it is (for a link, where it points). Point `bin` at the
  binary itself, or replace the file by hand. With `host update --all` that
  machine counts as failed; the others still run.
* **The same file** (POSIX `cksum`: checksum and size) is not sent again,
  but the rest still happens: a file that is not executable is made
  executable (the line says "made it executable"), and the check through
  `bin` below runs as after an install (a bare `bin` is still set). So
  running the command again after an install that was interrupted, or
  whose setting of `bin` failed, finishes it.
* **How.** The file is written next to the target under a name of this
  run's own, `<target>.agent-swarm-new.<pid>-<random>` (up to ten minutes
  for the transfer), so two installs to one machine at the same time
  never write or rename each other's file; a file or link that has that
  name already is never written through. Its checksum there is compared
  with this one's, and only then is it made executable and run with
  `version --json`. Only when it answers as agent-swarm is it renamed
  over the target (atomically). Leftovers of earlier runs for that target
  older than a day are removed first (only in that directory).
* **When it fails** (a cut-off transfer, a lost connection, a build that
  does not run there, a rename that fails), the new file is removed again
  and the old one stays; the error says that the old file is unchanged
  and whether a new file was removed, is left (and where), was never
  there, or that nothing was sent (the connection was gone before the
  transfer began). When the call that renames fails (a time limit, a lost
  connection), it looks afterwards: a target that is the new file counts
  as installed (a new file of this run still lying there is removed); a
  new file still there is removed, and the old one counts as unchanged
  only when that removal itself took the file away; when it found
  nothing or the file went from under it (the rename there finished
  after the look, also between the removal's own look and its `rm`), or
  it cannot look, the error says that it is not known whether the target
  was replaced. It points to
  a static build with `--from` only when the file is not a program for
  that machine (an exec format error, a missing loader such as a glibc
  build on a musl machine, an answer that is not agent-swarm's). A file
  that may not be executed there (exit 126, "Permission denied" in
  capitals or not: a `noexec` file system, permissions) says so (the
  check runs the file
  through `sh` in the C locale, so this works whatever the login shell
  and language there); a check that could not be
  made (a time limit, a lost connection) says that and why.
* **The version it replaces** is asked from the file there in a step of
  its own: the program is killed after 2 s, and the call ends after at
  most 4 s; a file that does not answer just means "not known" and never
  stops the install. The line then says what is known of the file it
  replaced: "replaced a file that was not executable; its version was not
  asked", "replaced a file that gave no version" (nothing in time) or
  "replaced a file that did not answer as agent-swarm" (it printed
  something else); `--json` has `previous_version: null` for all of them.
  (A program that leaves a child behind holding its
  output makes that step take the full 4 s, and the child keeps running
  there until it ends.)
* **Afterwards** agent-swarm must answer through `bin`, the way `-H` runs
  it. When `bin` is a bare name and that machine's shell does not find it
  (its `PATH` for commands over ssh lacks `~/.local/bin`, as many login
  setups do), `bin` is set to the path it was installed at
  (`~/.local/bin/agent-swarm`), and the command says so.
* Running sessions there are not touched: they keep the program they were
  started with. Restart them (`agent-swarm -H <name> session restart <s>`)
  to use the new one; a TUI running there keeps the old one until it is
  restarted.
* `--json` prints one object per machine: `host`, `outcome` (`installed`,
  `same`, `skipped`, `failed`), `path`, `placed` (`configured`, `found`,
  `default`), `platform`, `source`, `bytes`, `version`, `replaced`,
  `previous_version`, `made_executable`, `bin_set`, `error`, `ok`.

`host list`, `host check` and `doctor` say "it runs agent-swarm X, this
machine Y" when the versions differ.

### Not there yet

Agents do not talk across machines: parent and child sessions are always
on one machine, and only you run commands on other machines. A session
is not moved or forked to another machine. The other machines are asked
every `interval_ms`; they never report by themselves (no push channel),
and nothing there calls back into this machine. Sessions of other
machines make no sounds or popups here.

## How status works

Statuses: `starting`, `running`, `waiting` (needs you), `idle`, `stopped`,
`error`.

### Status pass

1. Read all session rows (one query).
2. One `tmux list-panes -a` call. Reading the DB first means the snapshot is
   never older than the rows it is compared with.
3. `reconcile(rows, snapshot, now)`, a pure function. The end of every
   launch is recorded exactly once (see [Death records](#death-records)):
   * tmux session missing → `stopped` ("tmux session gone", "tmux server
     exited" or "host rebooted"). A `starting` row gets a grace period
     (the longer of 5 s and two tmux timeouts plus 1 s): a start writes the database
     before tmux creates the session. Only until the start has recorded the
     pane tmux created: a session that existed and vanished is ended at
     once. A start still in its grace does not count as "another session
     that vanished at the same time";
   * pane dead (kept by `remain-on-exit on`) → exit status 0: `stopped`
     ("process exited cleanly"); otherwise `error` ("process exited with
     status N", "killed by SIGKILL ...");
   * pane alive:
     * **shell**: the foreground command is a shell → `idle`, otherwise
       `running`;
     * **custom tool**: window activity in the last 3 s → `running`, otherwise
       `idle`;
     * **claude**: hooks decide. Two fallbacks: still `starting` 15 s after
       launch with no hook (for example, the workspace-trust dialog holds hooks
       back) → `waiting`; `running` with no pane output for 30 s → `idle` (an
       interrupted turn fires no Stop hook). Not a turn that ended with
       background work in flight (`running`, detail `background: ...`, see
       below): a background shell prints nothing, so silence is expected.
       Once it has been quiet for 30 s, the pass captures that pane (one more
       tmux call per pass, for all such panes) and reads Claude's footer below
       the prompt box (`⏵⏵ auto mode on · 1 shell · ↓ to manage`): while it
       counts shells, agents, workflows or teammates the row stays `running`;
       otherwise the work was stopped from Claude's task list, which fires no
       hook, and the row becomes `waiting` / `turn-complete` (what `Stop`
       would have set without the work). Should a Claude Code release word
       that footer differently, such rows become `waiting` after 30 s quiet,
       which is how every turn ended before this state existed;
   * a `stopped` row whose tmux session is alive (for example after a crash
     between creating the tmux session and updating the DB) is adopted after
     5 s. Not a Claude that reported its own end (`SessionEnd`) and whose
     process is still exiting (MCP servers shutting down, a wrapper script):
     it stays `stopped` until its pane dies and that end is recorded, instead
     of flapping `stopped` → `idle` → `stopped`;
   * timestamps more than 1 s "in the future" (the clock was stepped back
     since they were written) are outside every grace and activity window:
     a vanished `starting` session is ended without waiting for the clock to
     catch up, future window activity is not fresh output (and is not
     stored), and a death whose time lies before its start has an unknown
     uptime (never "fast"). Live panes are never ended or adopted because of
     such a time.
4. Write only the rows that changed, in one transaction, each as a
   compare-and-set on `status_rev`; a death record is written in the same
   compare-and-set as its status change, so two concurrent passes never
   record a death twice. No changes means no write. A child that stops or
   errors posts an item to its parent's inbox.
5. Only when panes died: one tmux call captures their last lines (before the
   write) and one reaps them (after it, by pane id, so a session restarted
   meanwhile under the same name is never hit).

Archived sessions are not reconciled (they keep their stored status) but are
still part of the pass report.

The CLI runs a pass for `list`, `status`, `recover` and before `session
start/stop/restart` (so the end of the previous launch is recorded before a
new one starts). The TUI runs one every `[status] interval_ms`. `doctor` runs
a dry pass that only reports what a pass would change.

Timings: see [Performance](#performance)
(`cargo test --release --test bench_status -- --ignored --nocapture`).

### Claude Code integration

Sessions with the `claude` tool are launched like this:

```
claude [args] --session-id <uuid>  --settings <runtime>/claude-settings-<gen>.json \
              --append-system-prompt-file <runtime>/identity.md
claude [args] --resume <uuid>  ...                      # on start/restart once the conversation has content
claude [args] --resume <source uuid> --fork-session ... # a fork's start until it knows its own id
```

with `AGENT_SWARM_SESSION_ID`, `AGENT_SWARM_SOCKET`, `AGENT_SWARM_BIN` (and
`CLAUDE_CONFIG_DIR` for non-default accounts) in the environment.

* **Hooks without touching your settings.json.** The `--settings` file
  contains only a `hooks` section. Claude Code merges hook entries across
  settings levels, so your own hooks keep working. Each hook runs
  `'/abs/path/agent-swarm' hook <Event> --session <id> --gen <n> --data-dir <dir>`.
* **Mapping:**

  | Hook event | Status |
  |---|---|
  | `SessionStart` | `idle` |
  | `UserPromptSubmit`, `PreToolUse`, `PostToolUse` | `running` |
  | `PreToolUse`, `PostToolUse` inside a subagent (`agent_id` set) | `running`, except that a `running` row keeps its detail and a `waiting` / `turn-complete` row stays as it is |
  | `PermissionRequest` | `waiting` (permission prompt) |
  | `Notification` with `permission_prompt`, `elicitation_dialog`, `elicitation_url_dialog`, `agent_needs_input` | `waiting` |
  | `Notification` with anything else (`idle_prompt`, ...) | no change |
  | `Stop` | `waiting` with detail `turn-complete`, until acknowledged (attach or `session ack`) → `idle` |
  | `Stop` with background work in flight | `running` with detail `background: 2 agents, 1 shell` (see below) |
  | `StopFailure` (API error) | `error`, and an inbox item for the parent |
  | `SessionEnd` | `stopped` (except reasons `clear`/`resume`, which keep the process) |

* **Background work.** Claude often ends its turn while work it started
  runs on: background subagents (the Agent tool), Workflow runs, Bash
  commands run with `run_in_background`, teammates. When that work
  finishes, Claude Code starts a new turn with a task notification (a
  `UserPromptSubmit`, then a `Stop` as usual). The `Stop` hook's
  `background_tasks` lists what is still in flight; when it holds tasks of
  type `subagent`, `workflow`, `teammate` or `shell` (whose status is not a
  finished one), the session stays `running` with a count as its detail,
  for example `background: 2 agents, 1 shell` (shown after the title in the
  TUI). Monitors, MCP tasks and cloud sessions are not counted: they can run
  as long as the session. Done and `NEED:` items reach the parent as for any
  `Stop`. Claude is at its prompt meanwhile, so such a parent is woken
  like an idle one (see [Parent notifications](#parent-notifications)). A
  background subagent's own tool calls leave the row alone. The state ends
  with the next `Stop` (the turn the task notification starts), a new prompt
  of yours, or, when the work is stopped from Claude's task list (no hook
  fires), the footer check of the status pass above. No new hook event is
  involved: sessions started before this version get it at once, since every
  hook runs the installed binary (a TUI started before the upgrade keeps its
  old status pass, which turns quiet rows `idle`, until it is restarted).

* **The hook handler is small and safe.** It opens the DB, does one
  transaction (read the row, update only if something changed, merge perf
  counters), prints nothing and always exits 0, even on bad input, unknown
  sessions, a panic or a missing database. It never creates or migrates a
  database (a store of another schema version is left alone until the next
  agent-swarm command migrates it), and waits at most 1 s for a lock (that
  update is then dropped; the status pass's fallbacks cover it), so a busy
  database cannot stall Claude. The payload is read leniently: a field of an
  unexpected type is ignored on its own (the others are kept), and a lone
  UTF-16 surrogate escape (a message cut inside an emoji) becomes U+FFFD
  instead of losing the whole payload (done sentinel and conversation id
  included). Measured with a
  release build: about 0.3 ms of work and about 1.6 ms wall time per call,
  process start included. For comparison, a full status pass over 30 sessions
  took about 2.3 ms, one tmux call.
* **Stale hooks are ignored.** Each launch increments `launch_gen` and writes
  a new settings file for that generation. A late hook from the previous
  process, such as a `SessionEnd` fired by SIGHUP during `restart`, carries the
  old generation and is dropped, and so is a late hook of a launch whose end
  is already recorded (a `SessionStart` of a process that just died would
  otherwise make it look alive). Once tmux or the user has declared a
  session stopped, only a `SessionStart` of its current launch can change
  it again.
* **Identity.** `identity.md` tells the agent its session id, title, group
  and parent, the commands for messaging other sessions, and the completion
  protocol: a delegated task ends with the line
  `===AGENT_SWARM_DONE=== status=<ok|fail> summary=<...>`. The `Stop` hook
  reads `last_assistant_message`; when it contains the sentinel, a `done`
  item goes to the parent's inbox (`agent-swarm inbox drain`). Child
  `stopped`/`error` transitions are posted there too. It also explains the
  `NEED:` convention and the `[agent-swarm from:<id>]` prefix (see
  [Parent notifications](#parent-notifications)).

Claude Code holds back hooks in folders whose workspace-trust dialog has not
been accepted yet. Until you accept it, the session shows as `starting`, then
`waiting`.

**One conversation, one process.** Before `claude --resume <uuid>`, agent-swarm
looks for another process that has the same conversation open (a
`--resume`/`--session-id <uuid>` argument in `/proc/*/cmdline`; Linux only;
with `--fork-session` the resumed `<uuid>` is only read, so it does not count).
tmux servers and clients are ignored (a tmux server keeps, for its whole
life, the command line of the client that started it), and a conversation
only mentioned inside a shell wrapper's command string (`sh -c "claude
--resume <uuid>; ..."`) counts only while that wrapper still runs a child.
If a holder exists, `session start` fails and names the pid: two processes
appending to one transcript corrupt it. This session's own previous process
(a restart racing its exit) is waited for 5 s; if it is still there, the
start fails too.

This scan cannot see a process that ran `/clear`: it keeps its *old*
conversation id in its command line while it writes the new one. So a
second check refuses to resume a conversation whose transcript
(`<claude config dir>/projects/*/<uuid>.jsonl`) was modified in the last
2 minutes by someone other than this session's own last launch. Both checks
are best effort: a conversation open elsewhere but idle for longer is not
detected. This matters most while agent-deck still runs the same
conversation after an import: stop it there before `session start`.

### Parent notifications

Children report to their parent's inbox (`agent-swarm inbox drain`):

| Inbox kind | When |
|---|---|
| `done` | The child's final message contains the completion sentinel line (`===AGENT_SWARM_DONE=== status=ok summary=...`). |
| `urgent` | The child's final message has a line starting with `NEED:`, or (without a sentinel) ends with `?`. |
| `error` | API error (`StopFailure`), or the child's process died with a failure. |
| `stopped` | The child's tmux session went away / the process exited cleanly. |

The `Stop` hook only parses the message and writes the item in the same short
transaction as the status update, so it stays fast. The child's text in an
item (a done summary, a `NEED:` line or question, an API error) is capped at
500 characters.

With `[inbox] wake_parents = true`, the next status pass (TUI, `list`,
`status`) also **types** each new item into its parent as one line, for
example

```
[agent-swarm from:<child id>] done status=ok summary=all tests green
```

exactly once per item, and only items posted while waking is on: turning
`wake_parents` on after status passes ran with it off starts a new epoch
(stored in the database), so a backlog of older items is never typed into
parents all at once (they stay in the inbox). Each item is claimed with a
compare-and-set before
typing, so concurrent passes (TUI plus a CLI `list`) never deliver it twice; a
failed send releases the claim for a later pass (a process killed between
claim and send loses that one wake; the item stays in the inbox). Only Claude parents are
woken, and only while they sit at their prompt (`idle`, `waiting` after a
finished turn, or `running` with only background work in flight after its
turn ended) *as reported by Claude's hooks or by you* (`session ack`):
never on a status the status pass only guessed ("no output for a while", an
adopted session). The line goes into the pane the parent was launched in
(not into a pane you split off), and only while Claude, not a shell, is that
pane's foreground program: a `[tools.claude] command` wrapper script must
`exec` Claude. Never during a permission or input dialog, never into a
shell session (the line would run as a command), never into archived
sessions, never while the tmux view is unreliable (see above). Several items for one parent are joined into one line. Waking does
not drain the inbox. Without the TUI, wakes happen only when something runs a
status pass (`agent-swarm status` in a loop works).

`session send` between sessions carries the sender too: run from inside an
agent-swarm session (`$AGENT_SWARM_SESSION_ID` set), the text is prefixed with
`[agent-swarm from:<sender id>] `, so the receiving agent knows whom to answer
(`agent-swarm session send <sender id> ...`). Shell targets get the text
unchanged.

### Notifications and sounds

agent-swarm can play a sound and/or show a desktop notification when a
Claude session

| Event | When | The popup says |
|---|---|---|
| `done` | finishes its turn (`Stop`). A turn that ends while background work it started is still in flight is not done yet: `done` comes with the `Stop` of the turn the finished work starts (work that never finishes, a dev server, never gives one) | `work/api finished` and the completion summary, or the first line of the final message |
| `input` | needs you: a permission prompt or another input dialog, or a final message that asks (a `NEED:` line, a closing question; also with background work in flight) | `work/api needs input` and the question (`permission to use Bash`, ...) |
| `error` | fails (`StopFailure`, an API error) | `work/api failed` and the error |

Everything is off until you turn it on. The easiest way is the TUI's
notification screen (`N`):

```
 SOUND ─────────────────────────────────────────────
▶ Sound when done               ◂ chime ▸
  Sound for input / errors        doorbell
  Volume                          60%
 POPUP ─────────────────────────────────────────────
  Desktop popup                   on
  Popup closes after              5 s
 NOTIFY FOR ────────────────────────────────────────
  A turn finished                 on
  Input needed                    on
  An error                        on
  Attached session too            off
```

`↑`/`↓` (`k`/`j`) move, `←`/`→` (`h`/`l`) change the value (a new sound is
played right away, cutting off the one still playing; stepping to `none`
stops it), `Enter`/`Space` plays
the selected sound, flips an on/off setting or steps the timeout, `t` shows
a test notification for the selected row's event, `Esc` (or `q`, or `N`)
closes. Every change is saved to `[notify]` in
`config.toml` at once (only the changed entries; comments and everything
else stay as they were) and applies to every session immediately: hooks
read the file each time.

* **Sounds**: agent-swarm comes with 48. Twelve are its own, synthesized
  for it: `chime`, `ding`, `glass`, `marimba`, `harp`, `success`,
  `sparkle`, `bubble`, `pop`, `knock`, `doorbell`, `error`. The other 36
  are Aarni Koskela's notification tones from
  [akx/Notifications](https://github.com/akx/Notifications) (CC0), at the
  same level as the synthesized ones: `polite`, `chord`, `calm`, `cloud`,
  `koto`, `sonar`, `woodblock`, ... (`agent-swarm notify sounds` lists
  them all; akx's `Doorbell` and `Glass` are `doorbell2` and `glass2`
  here; see `assets/sounds/CREDITS`). Some of them are long (`reverie`
  11 s, `jinja` 6 s). They are built into the binary and written to
  `<data dir>/sounds/<name>.oga` when played. Your own `.oga`, `.ogg`,
  `.wav`, `.flac`, `.opus` or `.mp3` files go into `<config dir>/sounds/`
  and are named after their files (one named like a bundled sound replaces
  it); they show up in the TUI too. `agent-swarm notify sounds` lists them
  all. `sound` may also be a file: a path (`~/sounds/ding.wav`,
  `/usr/share/sounds/...`) or a file name with a sound extension
  (`ding.wav`); a relative one is taken from the config dir (a hook runs in
  the session's directory, not yours). `input_sound` (input and errors)
  follows `sound` unless set; `""` is silence. The synthesized sounds are
  made by `assets/sounds/generate.py` (`assets/sounds/build.sh` regenerates
  their `.oga` files); `assets/sounds/akx.sh` re-imports the akx ones.
* **The player** is the first of `pw-play`, `paplay`, `canberra-gtk-play`,
  `ffplay`, `mpv`, `aplay` in `PATH`, or `[notify] player` (the file is
  appended to its arguments).
* **Volume** (`volume`, 1-100, default 100) is a percent on the scale of
  your desktop's volume slider (cubic: 50 is an eighth of the amplitude,
  about -18 dB), handed to the player in its own terms: `pw-play
  --volume`, `paplay --volume`, `canberra-gtk-play --volume` (dB), `mpv
  --volume`, `ffplay -volume`, right after the program (also for those
  named in `[notify] player`). `aplay` and other players have no volume
  option agent-swarm knows: they play at full volume, and `doctor` says
  so. In the TUI, `←`/`→` on the Volume row steps it by 10 (never round
  from 10 to 100) and plays the done sound at the new level (the input
  sound when there is no done sound); `Enter` plays it again.
* **The popup** is `notify-send` (libnotify) with `--expire-time` from
  `timeout_ms`, so any notification daemon (mako, dunst, swaync, GNOME,
  KDE) shows it. Its icon is agent-swarm's logo (the header's `● ● ○`,
  `assets/icon.svg`), written to `<data dir>/icon.png`. A daemon may be
  configured to ignore the timeout. Popups of the same session replace
  each other where the daemon supports it.
* **Not for the session you are looking at.** A session a terminal is
  attached to (`tmux` says `session_attached`) is skipped, unless
  `when_attached = true`.
* **Once per event.** Claude reports one permission prompt with two hooks
  (`PermissionRequest`, then a `Notification` of type `permission_prompt`):
  one notification, also when a tool call finishes in between (a parallel
  call, a subagent's) and sets the session `running` again. Once a
  session's Claude has reported a prompt with `PermissionRequest` (its
  `status:waiting` event), that `Notification` never notifies on its own; a
  Claude without the `PermissionRequest` hook notifies through it. A
  second `Stop` for a turn that is already finished: none.
* **It never slows Claude down.** The hook decides inside its transaction
  whether the change is worth a notification; only then, after the commit,
  does it read the config and, when `[notify]` wants that event, start
  `agent-swarm notify deliver` detached (its own process group, stdio
  closed) and exit. The deliverer checks whether the session is attached,
  starts the sound and the popup and waits for them (at most 30 s);
  problems go to the log. The deliverer is the binary the hook runs (not
  `$AGENT_SWARM_BIN`). `doctor` reports what `[notify]` does and what
  keeps it from working (no `notify-send`, no player, a sound that is not
  found), looked up in *its* environment: hooks run in the environment of
  the tmux server (its `PATH`, `DBUS_SESSION_BUS_ADDRESS`, ...), so a
  server started from somewhere else (a systemd unit) may find less.
  `agent-swarm notify test` run inside a session tries that environment.
* Only Claude sessions notify, and only on changes their hooks report.
  What the status pass decides is never notified: the workspace-trust
  dialog of a new session (`starting` → `waiting` after 15 s), a turn whose
  background work was stopped from Claude's task list, a turn that went
  quiet (`running` → `idle`). Turns that were running when agent-swarm was
  upgraded notify from their next hook on, since every hook runs the
  installed binary.

## The TUI

`agent-swarm` without a subcommand opens a full-screen terminal UI
(ratatui). `agent-swarm -g <group>` shows only that group (new sessions
default to it, `recover` is limited to it).

```
 ● ● ○ agent-swarm  ◉ 1 waiting · ● 2 running · ○ 3 idle  pass 2.3ms · tmux ✓ · v0.1.0
  All 6   ◉ 1   ● 2   ○ 3   ✕ 0   ■ 0   /api   Esc clears
 SESSIONS 6 ───────────────────────┬─ PREVIEW ─────────────────────────────────────────
 ▾ work (3)                ◉ 1 ● 1 │ api  ● running                      claude   work
▶├─ ● api                   claude │
 │  └─ ◉ api-tests          claude │ Status        ● running · 2m ago
 └─ ○ docs                   shell │ Path          ~/code/api
 ▾ personal (3)                    │ …
                                   │ Output ─────────────────────────────────── live ─
                                   │ (the captured pane, with its colours)
───────────────────────────────────┴─────────────────────────────────────────────────
  ⏎  attach   x  stop   n  new  │   /  filter   ⇥  status        │   ?  keys   q  quit
```

* **Header.** agent-deck's logo, `● ● ○` (a fixed mark: its dots a cell
  apart and always green, orange and grey, not status glyphs; the counts
  next to it say which statuses are present), the app name (and the `-g`
  group), the sessions per status, and on the right the
  time of the last status pass, the health of tmux (`tmux ✓`, `tmux: no
  server`, `tmux ✗ <error>`) and the database, and the version. `⚠ [keys]`
  marks problems in the [`[keys]`](#keys) table until they are fixed. On a
  narrow terminal the least useful parts go first, the logo first; health
  always stays.
* **Status filter chips** (second line): `All` and one chip per status with
  its count; the active one is filled (reverse video in the `terminal`
  theme). The text filter (`/api`), the key that clears the filters and
  `+archived` follow, and the recover banner sits at the right (below 16
  rows there is no chips line: the header shows the active filter, the
  footer the banner).
* **Sessions** (left): groups with their counts and status badges (`▾`
  expanded, `▸` collapsed, remembered in the database), sessions hanging off
  them as a tree (`├─`, `└─`, children under their parent). A row shows the
  status glyph (agent-deck's: `⟳` starting, `●` running, `◉` waiting, `○`
  idle, `■` stopped, `✕` error), the title (bold when the session works or
  waits, underlined after an error, as agent-deck draws it), why it waits
  or how it died (or, for a Claude whose turn ended while background work
  runs, that work: `background: 2 agents, 1 shell`), and the tool at the
  row's end
  (narrow rows shorten the title first; the times are in the preview). The
  waiting glyph differs from agent-deck's half-filled circle (U+25D0)
  because common terminal fonts lack that character, and one drawn from a
  fallback font comes out oversized, over the next cell. The selection is
  a bar (reverse video in the `terminal` theme) with a `▶` in the gutter;
  archived sessions are italic. The title says how many
  sessions are listed (`3/9` while filtering) and how many rows are
  scrolled off (`↑2 ↓5`).
* **Preview** (right, from 72 columns): the selected session's title, status
  and chips for its tool and group, then labelled fields (Status, Last exit,
  Path, Group, Tool, Account, Session, Conversation, Activity, Family; fewer
  on short terminals), then the `Output` rule and the live pane with its
  colours. An ended session shows how its last launch ended and the last
  lines recorded when it ended, or why it is not running. A selected group
  lists its members. The preview only informs: the keys are in the footer.
* **Footer** (below a rule that the divider ends on): the one place for
  key chips, in three groups. First what the selection offers, labelled
  for it and only what it takes: on a group `fold` (or `expand`), `new
  session here`, `rename group`, `delete group`; on a session `attach` (`start+attach` when
  it is not running), `start` or `stop` and `restart` as its state allows,
  `ack` only for a finished turn, `new`, `child`, `fork` and `fork…` only
  for a session that can be [forked](#forking), `rename`, `move`,
  `delete` (an action in flight hides what would be refused); with nothing
  selected just `new`. Then the list's (`filter`, `status`, `waiting` while
  a session waits, `archived`), then `keys` and `quit` at the right edge.
  On a narrow terminal the least important chips go first, whole, each
  group keeping its order; `keys` and `quit` go last. Messages (`started
  api`, errors, recover progress) replace the chips for a few seconds; the
  filter input replaces them while typing a filter.
* **Popups** (the new-session dialog, rename, move, questions, the
  keybinding screen) dim everything behind them and have a thick frame in
  their colour. Fields are filled across their width, the focused one
  marked (`▌`, its label in the accent, its own fill); an empty field shows
  what it means (`optional: defaults to the directory name`).
* Smaller terminals drop the preview (below 72 columns), the chips line
  (below 16 rows), the rule above the footer (below 10 rows), the footer
  (below 8 rows) and the header (below 4 rows).

### Keys

Every key does one *action*, and every key a hint shows (footer chips, the
recover banner, "Press n to create one.")
comes from the same table, so a rebound key shows up everywhere and an
unbound action disappears everywhere. The defaults:

| Action | Default keys | What it does |
|---|---|---|
| `down` / `up` | `j` `down` `ctrl+n` / `k` `up` `ctrl+p` | move |
| `top` / `bottom` | `g` `home` / `G` `end` | first / last row |
| `page_down` / `page_up` | `pagedown` / `pageup` | a page |
| `half_page_down` / `half_page_up` | `ctrl+d` / `ctrl+u` | half a page |
| `collapse` / `expand` / `toggle_group` | `h` `left` / `l` `right` / `space` | fold groups (remembered in the database) |
| `attach` | `enter` | attach (detach with `[tmux] detach_key`, default `C-q`); on a stopped session it offers to start it first; on a group it folds |
| `new` | `n` | new session (dialog: name, path, group, tool, account, start now; the name is optional and defaults to the directory's; with other machines a Machine field comes first, see [New sessions](#new-sessions)) |
| `new_child` | `c` | new session as a **child** of the selected one |
| `fork` | `f` | [fork](#forking) the selected session with the defaults and start the fork |
| `fork_options` | `F` | fork with options (dialog: name, group, start now) |
| `start` / `stop` / `restart` | `s` / `x` / `r` | |
| `delete` | `d` `delete` | delete the session or the (empty or not) group, asks first |
| `rename` | `R` | rename the session, or the selected group; on the ungrouped header it moves them all into a new group; on a machine's row it renames the machine (see [Other machines in the TUI](#other-machines-in-the-tui)) |
| `move` | `m` | move to a group (`Tab` completes names; empty = ungrouped) |
| `copy_name` | `y` | copy the selected session's tmux session name (`as-…`, which every command takes in place of the id or title) to the clipboard (`wl-copy`, `xclip`, `xsel` or `pbcopy`; without one, through the terminal with OSC 52, which also works over SSH; inside tmux that needs `set -g set-clipboard on`) |
| `ack` | `a` | acknowledge a finished turn (`waiting` → `idle`) |
| `next_waiting` | `w` | jump to the next waiting session (expands its group) |
| `recover` | `v` | restart the sessions that were running before the last server exit (asks first) |
| `toggle_archived` | `A` | show / hide archived sessions (shown dimmed in their groups) |
| `filter` | `/` | incremental filter on title, group, path, tool (substring; fuzzy on titles when nothing matches) |
| `next_status` / `prev_status` | `tab` / `shift+tab` | cycle the status filter |
| `clear_filters` | `esc` | clear the filters |
| `keys` | `?` | the keybinding screen (below) |
| `connect` | `C` | connect or disconnect the machine of the selected row (only while `[hosts]` has machines; see [Other machines in the TUI](#other-machines-in-the-tui)) |
| `host_groups` | `p` | choose which groups of that machine are shown here (only while `[hosts]` has machines) |
| `notify` | `N` | the notification screen: sounds and the desktop popup (see [Notifications and sounds](#notifications-and-sounds)) |
| `quit` | `q` | quit |
| `filter_down` / `filter_up` | `down` `tab` `ctrl+n` / `up` `shift+tab` `ctrl+p` | while typing a filter: move |
| `filter_keep` / `filter_clear` | `enter` / `esc` | while typing a filter: keep it / clear it |
| `quit_anywhere` | `ctrl+c` | quit from every screen, dialog and text field |

`quit_anywhere` is the one action that works on every screen: its key is
taken before the screen sees it, so it takes only keys with `ctrl+` or
`alt+` and function keys, and a key it has is no other action's. Set
`quit_anywhere = ""` and `ctrl+c` does nothing (and can be bound to another
action); `quit` (`q`) still quits from the main screen. With both unbound
no key quits: end the TUI with a signal then (`kill <pid>`).
Dialogs, text fields and the keybinding screen have fixed keys (`Enter`,
`Esc`, `Tab`, arrows, `y`/`n`), so they always work. Every question (start
and attach, recover, delete session, delete group) takes `y` for yes and
`n`, `q` or `Esc` for no; `Enter` takes the default, which its bottom row
shows in capitals. Yes is the default for all of them (`[Y]es   [n]o`),
deletes included, except the question before disconnecting a machine
while an action runs there (`[y]es   [N]o`). Other keys leave it open.

**Rebinding in the config.** A `[keys]` table in `config.toml` sets keys by
action name, `action = "key"` or `action = ["key1", "key2"]`:

```toml
[keys]
restart = "ctrl+r"
new = ["n", "N"]
down = ["j", "down", "ctrl+j"]
ack = ""            # unbound
```

* **Key syntax:** a single character, case-sensitive (`"j"`, `"G"`, `"?"`,
  `"+"`), or a key name, any case: `enter`, `esc`, `tab`, `backspace`,
  `delete`, `insert`, `home`, `end`, `pageup`, `pagedown`, `up`, `down`,
  `left`, `right`, `space`, `f1` … `f24`. Modifiers go in front: `ctrl+r`,
  `alt+x`, `ctrl+alt+f5`, `shift+tab`. `shift+` only combines with letters
  (`shift+g` is `G`) and key names (`shift+up`); write other shifted
  characters as themselves (`"!"`, not `"shift+1"`). Terminals cannot tell
  `ctrl+r` from `ctrl+shift+r`, so ctrl with a letter ignores its case.
* **Unbinding:** `""` or `[]`. The action has no key, does nothing from the
  keyboard, and its hints are gone (no gap is left in the footer). It is
  still listed on the keybinding screen, where it can be bound again.
* Actions not in the table keep their defaults.
* **Problems are not fatal.** An unknown action name (with a suggestion for
  a typo), a key that does not parse, a plain character for a
  `filter_*` action (it would be typed into the filter), or a key without
  `ctrl+` or `alt+` that is no function key for `quit_anywhere` is reported by
  `agent-swarm doctor` (a warning), in the TUI's status line at start, by
  `⚠ [keys]` in its header and on the keybinding screen. An entry without a
  single usable key keeps the action's defaults: a typo never hides an
  action.
* **Conflicts** (one key for two actions of the same screen; the main
  screen and the filter input are separate, and `quit_anywhere` shares its
  keys with neither) are resolved the same way every
  time, and reported: `keys` and `filter_clear` always keep their keys, then
  an action set in `[keys]` beats one using its defaults, then the action
  listed first in the table above wins. The loser only loses that key.
* `keys` (the keybinding screen) and `filter_clear` (leaving the filter
  input) can be rebound but never unbound: an empty entry keeps their
  defaults. So the keybinding screen and a way out of the filter are always
  there.

**The keybinding screen** (`?`) lists every action of the main screen, of
the filter input and of every screen (`quit_anywhere`) with its keys (`unbound` when it has none, `*` next to
the name when it differs from the default), and the problems with
`[keys]`. Its own keys are fixed, and none of them is a plain character,
so every letter, digit and symbol can be bound:

| Key | On the keybinding screen |
|---|---|
| `↑` `↓` `ctrl+p` `ctrl+n`, `PgUp` `PgDn`, `Home` `End` | select an action |
| any other key | bind it to the selected action, instead of its keys |
| `Enter`, then a key | the same (needed only for a key the screen uses itself, e.g. `?`, `Tab`, `Delete`) |
| `Tab`, then a key | add that key to the action's keys |
| `Backspace` | unbind the action |
| `Delete` | reset the action to its default keys (refused while one of them belongs to another action) |
| `ctrl+r` | reset every action (asks first) |
| `Esc`, or the `keys` key | close the screen |

* Select Rename and press `r`, and `r` becomes Rename's key. A key another
  action has asks first: `Enter`/`y` moves it (the other action keeps the
  rest of its keys, or is unbound when it had no other), `Esc`/`n` keeps it
  there. A key that cannot be used is refused with the reason (a plain
  character for the filter input, a key without ctrl or alt that is no
  function key for `quit_anywhere`, the only key of `keys` or
  `filter_clear`). The `quit_anywhere` key (`ctrl+c`) quits from this
  screen too; to give that key to another action, press `Enter` first.
* The `keys` key (`?`) closes the screen when pressed there; to bind it to
  something else, press `Enter` first.
* While waiting for a key after `Enter` or `Tab`, `Esc` cancels (so `Esc`
  itself can only be bound in the file, or by resetting an action whose
  default it is).

Changes apply at once (the footer behind the screen shows them) and are
saved to the `[keys]` table of `config.toml` right away: only the entries
that changed are written (a reset removes the entry), the rest of the file
(comments, order, spacing, `[accounts.*]`, …) stays exactly as it was. The
file is written atomically (temp file + rename) with its permissions kept;
a symlinked `config.toml` stays a symlink (its target is written). A
missing file or `[keys]` table is created. If saving fails, the change
still applies until the TUI exits and the error is shown.

### Behaviour

* **Never blocks.** tmux and the database are only used by worker threads:
  a status pass every `[status] interval_ms`, preview captures (debounced
  100 ms after the selection settles, refreshed every 500 ms while the pane
  produces output), and actions (start, stop, recover, ...) run one at a
  time on each machine. The screen is redrawn only when something visible changed. (Saving
  `[keys]` is the one small file write the UI thread does.)
* **Recover banner.** When sessions that were meant to be running are down,
  the chips line (or the footer) shows "⚠ N sessions were running before
  the last server exit — press v to recover" (or "... meant to be running
  but died ..." when no server exit was involved), and the preview of such
  a session says "was running (v recovers)". With sessions to recover on
  other machines it says where: "⚠ 5 sessions to recover (3 here, 2 on
  nugget) — press v to recover" (see [Recover](#recover)). Nothing restarts until you
  press `v` and confirm. Opening the TUI never starts anything by itself.
* **A start that finishes late does not take the terminal.** `⏎` on a
  stopped session asks, starts it and attaches. If by the time it has
  started you are typing in a dialog or the filter, or have selected
  another row, it does not attach but says `'<name>' started; Enter
  attaches`: keys typed meanwhile would otherwise go to the agent.
* **Actions wait their turn.** An action sent while another one runs says
  `queued behind <that action>` and runs after it.
* **One recover at a time.** `v` while a recover runs says `a recover is
  already running` and asks nothing.
* **Signals.** SIGTERM, SIGHUP and SIGINT quit the TUI cleanly: raw mode
  off, main screen back, cursor shown; the exit status is 128 + the signal.
  A second signal restores the terminal and exits at once, except a
  SIGHUP after a SIGHUP: closing a terminal window can deliver two within
  a few milliseconds, and the quit the first one started still saves what
  it must (the groups that actions still in flight on other machines
  would show) before the program ends.
* **Colours:** agent-deck's by default, see [Colours](#colours).
* A panic restores the terminal before the message is printed; a crashed
  worker thread is reported in the UI instead of killing it.

### Colours

`[tui] theme` in `config.toml` picks the TUI's colours:

* **`agent-deck`** (the default): agent-deck's dark theme, Tokyo Night in
  24-bit colour, with agent-deck's roles. The TUI paints its own
  background (`#1a1b26`; popups on `#24283b`): accent blue (`#7aa2f7`) for
  the app name, section titles, the preview's title, key chips, the active
  filter chip and the selection bar (dark text on it, the selected title
  bold); cyan group names; the logo's dots green, orange (`#ff9e64`) and
  grey; status colours on the glyphs and status words (green running,
  yellow waiting and starting, red error, grey idle and stopped); a
  counted status in one colour, glyph, count and word ("● 2 running" in
  the header, "● 2" on the filter chips
  and after a group's name; idle in the text colour); session titles bold
  while the session works or waits and underlined after an error; filter chips with sessions
  on the surface colour, the active one filled in its status colour; tool
  names orange for Claude; in the preview the status after the title dim
  for idle and stopped, the Status row's status in its colour and bold
  (unless stopped or archived), labels and values in the text colour,
  secondary notes (times, the pane's size) dim, hints and stand-ins ("none
  yet", "capturing…") in italics; the footer's labels in the text colour,
  `keys` and `quit` dim; purple tool and cyan group chips
  in the preview; purple frames for prompts and the keybinding screen,
  green for new sessions, yellow for questions, red for deleting; rules
  and separators in `#414868`. Behind a popup the screen is drawn in
  `#787c99` on `#16161e`; its fields are filled with `#16161e`, the focused
  one with `#2e3c64`. Text is drawn with a WCAG contrast of at least 4.5 on
  what it is on, so where agent-deck writes in its dim greys (versions,
  hints, stopped) agent-swarm uses `#a9b1d6` (only the inactive backdrop is
  dimmer).
* **`terminal`**: only the terminal's own palette (no RGB, no 256-colour
  indices) and its own background, so the UI follows the terminal theme;
  only colours that read on dark and light backgrounds; the selection and
  chips in reverse video, the logo's dots green, yellow (ANSI has no
  orange) and in the default colour. Counted
  statuses have their glyph and count in the status colour, their words
  in the default colour; titles, notes and hints have the same weights,
  underlines and italics as in `agent-deck`, dim where it uses its dim
  grey. Behind a popup the screen is dim; fields are
  underlined, the focused one in reverse video.

The TUI falls back to `terminal` when **`NO_COLOR`** is set (and non-empty)
or the terminal does not advertise 24-bit colour (`COLORTERM` is not
`truecolor` or `24bit`; inside tmux, make sure `COLORTERM` reaches the
pane). `agent-swarm doctor` shows the theme in use, and why it is not the
configured one. `NO_COLOR` then draws without any colour, previews
included; the selection (reverse video) and the status glyphs remain.

Pane previews keep the colours of the captured pane; in `agent-deck` its
default colours are the theme's text and background. In every theme
nothing relies on colour alone: one glyph per status, bold titles for
sessions that work or wait and underlined ones after an error, the `▶`
marker on the selection.

## Death records

Every time a launch of a session ends, agent-swarm records why, once, in the
`session_deaths` table (the last 20 per session are kept):

| Field | |
|---|---|
| cause | `clean_exit` (status 0), `exit_code` (non-zero), `signal`, `session_gone` (the tmux session vanished while the server ran on, or it was the server's only session), `server_gone` (several sessions vanished with their server), `host_rebooted` (the boot id changed since the launch), `launch_failed` |
| exit status / signal | from tmux (`pane_dead_status`, `pane_dead_signal`) |
| died at, uptime | `pane_dead_time` (1 s resolution) minus the launch time |
| fast | it ended less than 15 s after it started (for a vanished session: noticed less than 15 s after the start) |
| tail | the last 40 lines of the pane (lines, not screen rows: long wrapped lines are kept whole) |
| units | the pane's systemd scope and the server's, for journal lookups |

How it works: the server keeps every exited pane (`remain-on-exit on`), the
status pass sees the dead pane in its one `list-panes` call, captures its
last lines, records the death in the same compare-and-set as the status
change, then kills the dead pane. A missing tmux session is classified by
comparing the boot id and the tmux server start time stored at launch with
the current ones, and by whether other sessions of the same server vanished
at the same time.

Consequences:

* A shell (or Claude) that exits with status 0 is `stopped`, not `error`, and
  is no longer meant to be running. A **shell** session whose shell exits by
  itself with any status (`exit` or Ctrl-D after a failed command) was closed
  by you too: it is `error` with its exit status recorded, but no longer
  meant to be running, and an attached client is detached as for status 0.
  Anything else (a tool or Claude failing, a signal, a lost server, a
  reboot) keeps the session "meant to be running" so `recover` can bring it
  back.
* `session stop` and `session restart` are not deaths: the launch is closed
  without a record (and `stop` clears "meant to be running"), in the
  database *before* the tmux session is killed, so a status pass running at
  the same time never records the kill as a death. Of two concurrent starts
  of one session exactly one launches; the other fails ("being started by
  another process").
* A recorded death of a child is posted to its parent's inbox, also when a
  Claude hook (`SessionEnd`) had already marked the child `stopped`.
* Storage: schema v6, migrated in place by the first command after the
  upgrade (v3: new columns on `sessions`, a new `session_deaths` table; no
  row or value is changed, sessions that were live become "meant to be
  running"; v4: the launch's pane id, pid and start time, unknown for
  sessions launched before; v5: titles unique per group instead of
  globally, an index swap in one transaction that changes no row; v6:
  `fork_from`, the conversation a [fork](#forking) forks until it knows its
  own, empty for every existing session). All steps run in one
  transaction: a failure leaves the store as it was.
  `doctor` reads a v2 to v5 database without migrating it. Sessions
  launched before the upgrade have no launch facts (start time, boot id,
  server start), so their end is classified with less detail (no reboot
  detection, no uptime).
* `list` shows a REASON column, `session show` the records and the last
  output, `session output` the recorded lines of a session that is not
  running, the TUI the cause in the preview header, and `doctor` the deaths
  of the last 24 h / 7 days grouped by cause and how many were fast.
* OOM kills: a pane killed by systemd-oomd or the kernel OOM killer dies by
  SIGKILL; `session show` then asks the user journal about the pane's scope
  (`systemd-oomd killed N process(es) in this unit`, `The kernel OOM killer
  killed some processes in this unit`). This lookup never runs in a status
  pass.

## Recovering after a reboot or server exit

Each session has `desired_running`: set by `session start` (and the TUI's
start), cleared by `session stop`, archiving and a clean exit. After a
reboot, a tmux server crash or kill, or a crash of the program itself, these
sessions are `stopped`/`error` but still meant to be running.

```sh
agent-swarm recover --dry-run          # what would be restarted, and how each one ended
agent-swarm recover                    # shows the list, asks, restarts them
agent-swarm recover --yes -g work -g "" --limit 5 --spacing 3s   # the group work and the ungrouped sessions
```

* Sequential, one attempt per session per invocation, `--spacing` (default
  2 s) between starts so two dozen Claude processes do not start at once.
* Claude sessions resume their conversation (`--resume`). The usual guard
  applies: a conversation open in another process (agent-deck?) is not
  resumed, the session is reported as failed.
* Each start is verified: Claude until its first hook event (up to 10 s;
  "started, unconfirmed" if none came, e.g. a trust dialog), other tools
  until the pane has stayed alive for 1.5 s. A start that dies during
  verification is reported.
* **No loops:** a session whose last two launches each died within 15 s of
  starting is left stopped and reported ("died within 15 s of starting twice
  in a row"). `session start` still works if you want to try again.
* Nothing ever runs this automatically: plain `agent-swarm` (TUI) only shows
  the banner. In the TUI, `v` recovers on this machine and on every other
  machine shown with sessions to recover, there within its groups shown
  here (see [Recover](#recover)).

Optional, not installed by agent-swarm: a user unit that recovers on login.
It runs `recover` once per login; with the rules above it cannot loop.

```ini
# ~/.config/systemd/user/agent-swarm-recover.service  (create it yourself)
[Unit]
Description=Restart agent-swarm sessions that were running before the last reboot
After=default.target

[Service]
Type=oneshot
ExecStart=%h/.local/bin/agent-swarm recover --yes --spacing 5s

[Install]
WantedBy=default.target
```

Then `systemctl --user daemon-reload && systemctl --user enable agent-swarm-recover.service`.
Think about whether you want that: every session that was running before
the reboot comes back, Claude sessions included. It needs `launch_as` =
`auto` or `scope` (the default): with `direct`, the tmux server would be
started inside this service's cgroup and killed when the oneshot service
finishes. This unit is a suggestion and was not tested as an installed unit.

## Protecting the tmux server

tmux 3.8 (built with systemd support) moves every pane into its own
transient scope, `tmux-spawn-<uuid>.scope` under `app.slice`, but the
**server** stays in the cgroup of whatever started it. Started from a
terminal, the server lives in the terminal's scope; started from a tmux pane
(an agent launching sessions), it lives in that pane's scope. If that scope
is stopped or OOM-killed, the server and **every** session die with it.

With `[tmux] launch_as = "auto"` (default) or `"scope"`, the command that
starts the server runs as

```
systemd-run --user --scope --quiet --collect --unit=agent-swarm-tmux-<socket>.scope \
  --property=ManagedOOMPreference=avoid -- tmux -L <socket> ... new-session ...
```

Only the first `new-session` (when no server is running) does this; later
sessions are created normally. Verified on systemd 262 / tmux 3.8:

* the server runs in `app.slice/agent-swarm-tmux-<socket>.scope` and keeps
  running when the terminal, TUI or pane that started it goes away, and when
  that launcher's scope is stopped;
* panes still get their own `tmux-spawn-*.scope` (asynchronously: for a few
  hundred ms after `new-session` a new pane can still be in the server's
  scope); `doctor` reports panes that share the server's cgroup;
* the user manager sets the `user.oomd_avoid` xattr on the server's cgroup.
  systemd-oomd honours it when it picks a victim for **memory pressure**
  under `app.slice` (same owner): the server is only chosen if nothing else
  can be. It is **not** honoured for **swap**-based kills (systemd only
  honours it there for root-owned cgroups), and it does nothing against the
  kernel OOM killer;
* the scope disappears with the server (`--collect`). If the unit name is
  still taken (a server that is just exiting), it retries once with a unique
  name; in `auto` mode a failing `systemd-run` (no user manager, no
  `XDG_RUNTIME_DIR`) falls back to starting tmux directly, which `doctor`
  reports. `launch_as = "scope"` makes that an error instead, `"direct"`
  never uses systemd-run.

What this does **not** protect: the panes. A pane (your Claude session or a
shell running a heavy job) is still an ordinary oomd candidate and can still
be killed; that is a death with cause `signal` (SIGKILL), recorded and
recoverable. The server's own memory (scrollback of every pane,
`history-limit`) counts against the server scope.

`[tmux] protect_panes = true` (off by default) also asks oomd to avoid each
session's pane scope: after the start agent-swarm waits for tmux to move the
pane into its `tmux-spawn-*.scope`, then runs `systemctl --user set-property
--runtime <scope> ManagedOOMPreference=avoid MemoryAccounting=yes`.
(`ManagedOOMPreference` alone updates the property but not the xattr oomd
reads; re-realizing the cgroup via `MemoryAccounting=yes` does. The drop-ins
are runtime-only and vanish with the scope.) Verified: the property and the
`user.oomd_avoid` xattr are set. Is it wise? `avoid` only reorders victims:
other processes in `app.slice` (browsers, other terminals, jobs not started
by agent-swarm) are killed first. If your memory-hungry jobs run *inside*
agent-swarm shell sessions, protecting every pane gains nothing, and a
runaway agent would be killed last. Hence off by default.

## Why sessions die, and what agent-swarm does about it

Investigated on the machine agent-swarm was written for (agent-deck before):

| What happened | What agent-swarm does |
|---|---|
| Reboots (11 in 10 weeks) kill the tmux server; nothing brought sessions back. | The death is recorded as `host_rebooted` (boot id changed). The sessions stay meant to be running; the TUI shows the recover banner, `agent-swarm recover` restarts them (Claude resumes its conversation). Optional user unit above for recover-on-login. |
| systemd-oomd killed a pane's `tmux-spawn-*.scope` under memory pressure (policy: pressure > 50 % for 20 s on `app.slice`, swap > 90 %). | Recorded as `signal` (SIGKILL) with the pane's scope; `session show` confirms oomd/kernel OOM from the user journal. Recoverable. `protect_panes` can deprioritize panes (see above for the trade-off). |
| The whole tmux server lived in the scope of the first session ever launched, so killing that scope killed every session. | The server starts in its own scope `agent-swarm-tmux-<socket>.scope`, deprioritized for oomd memory-pressure kills; `doctor` warns when the running server lives in a pane's scope. |
| 3.7 % of spawns died within 3–13 s with no exit code or reason. | Every exited pane is kept until its exit status/signal, exit time and last 40 lines are recorded; deaths under 15 s are flagged "fast" (and counted by `doctor`); `recover` never restarts a session that died fast twice in a row. |
| Shell sessions that simply exited were labelled `error` with no explanation. | Exit status 0 is `stopped` ("process exited cleanly") and the session is no longer meant to be running; anything else says what happened. |

## Migrating from agent-deck

agent-swarm can run next to agent-deck and take its sessions over one at a
time.

### Side by side

* **Separate tmux servers.** agent-deck runs its sessions on your default tmux
  server; agent-swarm only ever talks to its own (`tmux -L agent-swarm`, never
  `default`). Neither sees the other's tmux sessions, and agent-swarm's `gc`
  only touches `as-*` sessions on its own socket.
* **Separate state.** agent-swarm never writes agent-deck's files. The import
  opens `state.db` read-only (`SQLITE_OPEN_READ_ONLY` plus `query_only`; a
  read-only connection never checkpoints the WAL), so it is safe while
  agent-deck is running. A cleanly closed WAL-mode `state.db` (no `-wal`
  file: nobody has it open) is opened `immutable`, so no `-wal`/`-shm`
  files appear next to it.
* **Separate hooks.** agent-swarm passes its hooks with `--settings` per
  session and does not edit `~/.claude/settings.json`, so agent-deck's own
  hooks keep working.

### Importing

```sh
agent-swarm import agent-deck --dry-run          # what would happen; writes nothing
agent-swarm import agent-deck --accounts-only    # [accounts.*] TOML from agent-deck's profiles
# add the printed [accounts.<name>] sections to agent-swarm's config.toml
agent-swarm import agent-deck                    # import
agent-swarm import agent-deck --include-archived # also the archived ones (they stay archived)
```

Defaults: `--from ~/.local/share/agent-deck` (or `$XDG_DATA_HOME/agent-deck`;
a `state.db` path works too), `--profile default`
(`profiles/<profile>/state.db`), `--deck-config ~/.config/agent-deck/config.toml`.

What is imported, per agent-deck session:

| agent-deck | agent-swarm |
|---|---|
| title | title; only duplicates within a group are renamed (below) |
| `project_path` | path (must still exist, otherwise skipped) |
| group (`groups.path`/`name`) | group with the display name, nested groups as `Parent/Child`; created in agent-deck's order, collapsed ones stay collapsed |
| tool `claude` / `shell` | `claude` / `shell`; another tool only if a `[tools.<name>]` entry with that name exists, otherwise skipped with the reason |
| `account` | the agent-swarm account of the same name if configured; otherwise none, with a warning (see below) |
| `parent_session_id` | parent, re-mapped to the new id (no parent if the parent was not imported) |
| `created_at`, last access / activity | `created_at`, `last_activity_at` |
| `tool_data.claude_session_id` (or `session_links`) | the conversation id; `session start` runs `claude --resume <id>` |
| `archived_at` | skipped, or archived with `--include-archived` |

Imported sessions are created **stopped** and the import never starts
anything. agent-deck's tmux sessions, wrappers and custom commands are not
carried over (the report notes custom commands). The report lists every
session as imported / updated / unchanged / skipped with the reason, then
warnings and a summary; `--json` gives the same as JSON. A row without an
id, or whose id several rows share, is skipped (the id is what makes a
second import idempotent); optional tables (`session_links`, `metadata`)
whose columns differ from what agent-swarm knows are ignored instead of
failing the import. A profile name that cannot be an agent-swarm account
is printed quoted in a comment by `--accounts-only`, so the suggestion
stays valid TOML.

**Titles.** Sessions keep their agent-deck titles: titles only need to be
unique within a group, as in agent-deck, so a `shell` in every group stays
`shell` (address one with `group/title`, e.g. `session start Work/shell`).
Only when the title is already taken in the same group (by an agent-swarm
session, or by an older agent-deck session of that group: the oldest gets
it) does a session get `-<first 4 characters of its agent-deck id>`
(`shell-1a2b`; 8 characters, then `-2`, `-3`, ... if that is taken too). The
names are deterministic and traceable to the source row, and an empty title
becomes the directory name.

Earlier versions kept titles globally unique and suffixed every duplicate.
Running the import again renames such a session back: an imported session
whose title is exactly `<agent-deck title>-<first 4 (or 8) characters of
its agent-deck id>` (lowercase, the id's letters and digits only) gets the
agent-deck title back, if no other session in its current group has it
(started or archived sessions too). A session you renamed to anything else
keeps your title; a `-2`-style name is never touched. The report lists the
renames (`renamed_from` and `summary.renamed` in `--json`).

**Running it again** never duplicates: every imported row records its source
(`imported_from = agent-deck:<id>`, shown by `session show`). Rows that were
never started in agent-swarm are refreshed (conversation id, newly
configured account, activity time); rows you have started since are left
alone (apart from the title rename above). Re-running right before the
switch picks up conversations agent-deck started in the meantime (for
example after `/clear`).

**Accounts and resuming.** Claude stores a conversation under the config dir
of the account that ran it (`<config dir>/projects/<project>/<id>.jsonl`). The
import checks that this transcript exists in the directory agent-swarm will
use; if not, the session is imported with the id but **not** resumable, and
`session start` begins a new conversation. The usual cause is an account that
exists in agent-deck (`[profiles.<name>.claude] config_dir`) but not in
agent-swarm: add the suggested `[accounts.<name>]` section and run the import
again.

**Start imported sessions after their account is configured.** A Claude
session imported while its account is missing is not resumable; started
like that, it begins a new conversation, and a later import leaves a
started session alone, so the agent-deck conversation id is no longer
carried over. Add the `[accounts.*]` sections and re-run the import first.

**A busy database.** If agent-deck holds a lock longer than
`--busy-timeout-ms` (for example while migrating), the import stops with an
error and nothing is imported; run it again.

### What `--resume` implies

An imported Claude session continues *the same conversation* agent-deck was
running. The same conversation must never be open in agent-deck and
agent-swarm at once: both processes would append to one transcript. The
import warns about conversations that are open right now, and `session start`
refuses to resume a conversation another process holds (it names the pid).

### Cutover

1. `agent-swarm import agent-deck --dry-run`; add missing accounts; import.
2. Per session (or all at once): stop or close it in agent-deck, then
   `agent-swarm session start <title>` (or `attach`; `<group>/<title>` when
   several groups have that title). Check it resumed
   (`agent-swarm session show <title>`: status detail `resume`).
3. Re-run `agent-swarm import agent-deck` whenever agent-deck may have started
   new conversations; it only refreshes sessions you have not started yet.
4. When everything runs in agent-swarm, stop agent-deck. Its data stays where
   it was; remove it once you no longer want to go back.
5. Optional: `[inbox] wake_parents = true` for agent-deck-style parent
   notifications; `session archive` replaces agent-deck's archive.

## Known limitations

* A permission or input dialog dismissed with Esc fires no hook: the
  session stays `waiting` (`permission_prompt`) until Claude reports again.
* After a suspend/resume, the "running with no output for 30 s → idle"
  fallback can briefly show a working Claude as `idle` until its next hook.
* Background work: when the main agent waits at a permission prompt while
  a background subagent works, the subagent's next tool call turns the row
  `running` (agent-swarm cannot tell that prompt from one of the subagent's
  own that was just answered). And while the pane of a quiet `background:
  ...` row shows something other than Claude's prompt box (a full-screen
  dialog), the footer check finds no count and the row becomes `waiting` /
  `turn-complete` until the next hook.
* A TUI from before schema v4 that stays open while a newer agent-swarm
  migrates the database keeps writing with the old semantics; close the
  TUI before upgrading. (From v4 on, a status pass notices a schema migrated
  under it and stops with "restart this one".)
* The import opens a cleanly closed WAL-mode agent-deck `state.db`
  `immutable` (so no `-wal`/`-shm` files appear next to it). If agent-deck
  starts during those milliseconds, it writes to its own new `-wal` and the
  read stays consistent, unless it also checkpoints into the main file
  within that time (1000 pages of changes, or its close): then the import
  could read a torn page and fail. Run it again.
* tmux reports the server's start time in whole seconds: a server killed
  and replaced within the same second as the launch is taken for the same
  server (the vanished session is then classified as "tmux session gone",
  not "tmux server exited").
* A start that crashed after it marked the session `starting` but before
  tmux created the session is ended only after the starting grace (the
  longer of 5 s and two tmux timeouts plus 1 s); `recover` run within that
  time skips it
  (it still looks like a start in progress). Run `recover` again.
* `[inbox] wake_parents` epochs: a TUI started with `wake_parents = true`
  and a CLI run after the setting was turned off (or the reverse) disagree;
  each pass of the other one starts a new epoch, so items posted in between
  may not be typed (they stay in the inbox). Restart the TUI after changing
  the setting.
* A program that gives its shell a pseudo-terminal (some agent tools do)
  counts as a person at a terminal: a `-H` command, `host check`, `host
  groups`, `host install` or `host update` run from it without an open
  connection starts a login, and a hardware key then asks for a touch. Nothing logs in without that
  touch (or whatever else your login asks for).
* Every attach (and every other command) through a shared connection
  holds one session of it, and the ssh server there allows only so many
  at a time (`MaxSessions`, 10 unless changed in its `sshd_config`).
  When they are used up, a further command is refused ("refused another
  session on the shared connection"; `host check` reports the machine
  reachable, with that problem): end an attach to it, or raise
  `MaxSessions` there.
* A host that your own ssh config sets up for tunnels only
  (`SessionType none`, `StdinNull yes` or `ForkAfterAuthentication yes`
  for it) cannot be used as a machine: commands then do not run there,
  get no stdin, or go to the background. agent-swarm does not override
  these on the command line, because ssh older than 8.7 does not know
  them and would refuse every call. Use another `Host` alias for it.
* `host add`, `host setup`, `host rm`, `host rename`, `host groups`,
  `host install` (when it sets `bin`) and the TUI rewrite the config file (only what changed,
  atomically) under a lock (a `flock` on `<data>/config.lock`, a file of
  its own in the data directory, created 0600 and never through a
  symbolic link; it waits at most 2 s, then writes anyway; a lock file
  that cannot be created or opened means no lock), so changes to
  different settings are not lost. The lock belongs to the data
  directory: two agent-swarm that write one config file with different
  `AGENT_SWARM_DATA_DIR` are not ordered. A machine's `groups` are replaced
  whole: a running TUI does not take over a change of them made
  elsewhere, so its next
  save of a machine's groups (`p`, groups following an action, or at
  quit) drops a change made meanwhile with `host groups` or in another
  TUI. Two `host groups --add` at the same moment can likewise lose one.
* `host install` / `host update` remove their new file
  (`<target>.agent-swarm-new.<pid>-<random>`) on every failure they see;
  a run killed at the wrong moment can leave it there, and so can a
  connection lost before the removal (the error then says where). What
  is left is then the whole new file, never a part of it: a transfer cut
  off on either side removes its file there (the checksum is compared
  there before anything is answered). It is
  never run by anything; the next install to that target removes such
  files once they are older than a day.
* The release workflow builds the aarch64 file on GitHub's
  `ubuntu-24.04-arm` runner; where that runner is not available to the
  repository, that job waits for a runner and the release is not made.
* An attach with `-H` runs tmux there under that machine's locale for
  your SSH login. Without a UTF-8 `LANG` there (OpenSSH sends yours only
  with `SendEnv LANG` and the server's `AcceptEnv`), tmux draws non-ASCII
  characters as `_`.
* Death tails and `session output` of long wrapped lines: when the last
  lines span more rows than asked for, the pane is captured a second time
  with enough rows (estimated, at most the whole history); a pane whose
  wrapped lines are longer still keeps its last lines from that second
  capture (whose first line may then start mid-line).

## Development

```sh
cargo test                                   # unit and integration tests
cargo clippy --all-targets -- -D warnings
cargo fmt
```

The `tests/x_*.rs` files are sceptical tests by independent test agents:
`x_tmux_launch.rs` (the tmux driver, launch building, runtime files,
`launch_as`, gc), `x_db_config_import.rs` (the store, config, paths, the
agent-deck importer and hooks), `x_status_death_recover.rs` (property tests
of `reconcile`, death classification, clock jumps, recover, wakes) and
`x_cli_tui.rs` (the CLI surface, the TUI and long scenarios). A test that
documents a defect not fixed yet is `#[ignore = "BUG: ..."]`.

The integration tests (`tests/cli.rs`, `tests/import.rs`, `tests/parity.rs`,
`tests/lifecycle.rs`, `tests/fork.rs`, `tests/tui_e2e.rs`,
`tests/review_findings.rs`) drive
the real binary (`tests/fork.rs`: forks, their first launch, retries and the
conversation guard); `tests/review_findings.rs` holds the regression tests of an
independent review (unreachable servers, split panes, conversation guards,
restart/stop races, concurrent starts, tmux argument rewriting, reaping,
hook bounds, file modes, broken pipes).
`tests/lifecycle.rs` covers death records, `recover` (including a server
killed under its sessions and the fast-death rule), a v2 database upgraded
through the binary, two same-titled sessions in two groups running side by
side, `launch_as` scope/direct and `protect_panes`; the
systemd tests skip themselves when `systemd-run --user` (or `getfattr`) is
not available, and their transient scopes belong to the private test socket
and disappear with its server. `tests/tui_e2e.rs` runs the TUI inside a tmux
pane on a second private socket (keys via `send-keys`, assertions on
`capture-pane`), including signals, the recover banner, keys from
`[keys]` and the keybinding screen saving them. `tests/import.rs` builds a synthetic agent-deck
database with agent-deck's schema (duplicate titles within and across
groups, parent links, archived rows, unknown tools, locked database, a
re-import over titles an older importer suffixed); no real agent-deck data is used. Each test uses
private config, data and cache dirs, a private `HOME`, and its own tmux socket
(`agent-swarm-test-<pid>-<n>`), which is killed when the test ends. They never
launch the real `claude`: a fake script plays Claude and runs the hook
commands from the `--settings` file the way Claude does, and a guard `claude`
placed first on `PATH` fails loudly if anything tries to run the real one.

Other machines are tested without a network and without your SSH setup.
`tests/ssh_fake.rs` (the SSH layer and the snapshot API) and
`tests/host_fake.rs` (the `host` commands and `-H` end to end) use a fake
`ssh` (`[ssh] binary`): a script that takes ssh's argument forms, keeps
"connection open" as a file, and runs the remote command in a second
private installation that plays the other machine. `tests/ssh_server.rs`
and `tests/host_server.rs` run a private OpenSSH server (`sshd -i` as the
test user, started for each connection by the client's `ProxyCommand`
and served over its pipe: no daemon, no port, no TCP; its own host key,
user key and `authorized_keys`) with a private client config passed with
`-F` (so `~/.ssh` is never read): connection sharing, idle expiry, stale
sockets, the guard against logins from background calls, concurrent
connects, real error texts, a held `host connect` and an attach through
a real terminal with `-tt` and an unknown `TERM`. They skip themselves
(with a line on stderr) when `sshd`, `ssh` or `ssh-keygen` is missing or
`sshd` rejects the configuration, and end every connection (both ends)
when they end. A test process that is killed cannot do that: a watcher
then ends the server side and the shared connection ends too, but a
command still running there without a terminal ends by itself, or when it
next writes. The one test that makes ssh connect over TCP (to a closed
loopback port, `ssh_server::a_closed_port_is_unreachable`) is ignored by
default; run it by hand with `--ignored`. Set
`AGENT_SWARM_TEST_REQUIRE_SSHD=1` to make such a skip a failure (so that
a run that must cover them cannot pass without them):

```sh
AGENT_SWARM_TEST_REQUIRE_SSHD=1 cargo test
```

The server runs with `PermitUserRC no` and a `HOME` of its own; its
sessions still start in your real home directory and run your login
shell. The fixtures are
in `tests/common/ssh.rs`; their runtime directories are short, directly
under `/tmp` (control socket paths must fit a socket address).

The rest of the other-machine tests, in the same way (the fake `ssh` and
a second private installation, or the private server):
`tests/hosts_fake.rs` (the machine watchers over the fake; no call
outside a connect may log in), `tests/hosts_server.rs` (the watchers
against the private OpenSSH server: keep-alives, a connection killed
hard), `tests/hosts_cancel_log.rs` (a call that stopping the watchers
cancels is not logged as a failure; a binary of its own for its logger),
`tests/remote_actions.rs` (TUI actions carried out on another machine,
checked against that installation's own `list --json`),
`tests/host_upkeep.rs` (`host install` / `host update`, the versions
shown, `doctor`'s section on machines; the installed agent-swarm of
this machine must survive them), `tests/tui_hosts_e2e.rs` (the TUI with
another machine, in a private tmux server) and
`tests/tui_remote_actions_e2e.rs` (actions on another machine's
sessions from the TUI; every ssh call is checked: one login, every other
call guarded). The golden screens (`src/tui/view/tests/golden.rs`) draw
every scene and compare it cell for cell with its dump in
`src/tui/view/golden/`; with only this machine, every cell stays as it
was before the TUI's state became one world per machine. For an intended
change, rewrite them and review the diff:
`AGENT_SWARM_UPDATE_GOLDEN=1 cargo test --lib golden`.

## Layout

```
src/main.rs          thin entry point
src/lib.rs           crate root
src/core/            library: paths, config, db, model, tmux, status, launch,
                     identity, hook, gc, log, perf, manager (the public API),
                     death (why sessions ended), recover, systemd (scopes,
                     OOM preferences, journal), text (display widths),
                     agent_deck (import), procscan (open conversations),
                     ssh (the SSH driver: shared connections, the guard,
                     timeouts), api (the snapshot another machine reads),
                     hosts (watching other machines: one worker thread per
                     machine, independent of any user interface)
src/cli/             clap front end (args, output, doctor, host: the host
                     commands, host/install: host install and host update
                     and the version there, remote: -H)
src/tui/             terminal UI: app (pure reducer; app/hosts: the other
                     machines' events, connecting, the group picker, their
                     fold state; app/remote: actions on other machines,
                     the groups following them, recover across machines),
                     world (one world per machine: what the TUI knows of
                     its sessions), remote_actions (a TUI action carried
                     out on another machine), keys (the action table,
                     key syntax, [keys]), view (bars, preview, the
                     keybinding screen; golden: the golden screens),
                     theme, rows, layout, runtime (terminal, threads,
                     signals), ansi, input, text
tests/               integration tests (+ an ignored status-pass benchmark)
```

## Performance

Status pass over 30 live shell sessions, release build, 300 passes after a
warm-up (`tests/bench_status.rs`):

| | mean | median | p95 |
|---|---|---|---|
| status pass, before death records (previous release) | 2.56–2.63 ms | 2.54–2.63 ms | 2.95 ms |
| status pass, now | 2.61–2.63 ms | 2.61–2.64 ms | 2.87–2.94 ms |
| TUI pass now (plus groups, last deaths, recover summary) | 2.55–2.58 ms | 2.55–2.58 ms | 2.86–2.92 ms |

Still one tmux call per pass in the steady state; the recorded-death
machinery costs nothing until a pane actually dies (then: one capture call,
one write, one reap call). The Claude hook is unchanged: about 0.32 ms of
work and 1.6 ms wall time per call, process start included (300 calls,
release build, same machine).
