# agent-swarm

A terminal session manager for AI coding agents (Claude Code first, plus plain
shells and other CLI tools), in the spirit of
[agent-deck](https://github.com/asheshgoplani/agent-deck), rebuilt from scratch
for robustness and speed.

Every session is a tmux session on a **dedicated tmux server**
(`tmux -L agent-swarm`). agent-swarm keeps its state in SQLite, learns Claude's
status from **Claude Code hooks**, and checks liveness with **one tmux call per
status pass**.

> Status: phase 1 — core library, CLI and tests, plus the pieces needed to
> replace agent-deck: `import agent-deck`, archiving, urgent child events,
> waking idle parents and `send` between sessions. The TUI (`agent-swarm` with
> no arguments) is a stub that prints a notice; it arrives in phase 2.
> Coming from agent-deck? See [Migrating from agent-deck](#migrating-from-agent-deck).

## Design principles

These come from problems seen in agent-deck:

1. **No respawn loops.** No `pipe-pane`, no reviver. A session whose tmux
   session is gone is marked `stopped` exactly once. Restarting is always an
   explicit command.
2. **One tmux call per status pass**, whatever the number of sessions:
   `tmux -L <socket> list-panes -a -F <format>` with unit-separator fields
   (session name, pane pid, dead flag and exit status, foreground command,
   window activity, ...). Pane contents are captured only on demand
   (`session output`, or a TUI preview).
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
* SQLite runs in WAL mode with `busy_timeout=5s` and foreign keys on. Every
  write is a short `BEGIN IMMEDIATE` transaction, so the CLI, hooks and TUI
  can use the database at the same time.
* Status-pass writes are compare-and-set on a per-row revision, so a hook or
  user action that lands during a pass always wins.

## Build and install

Requires Rust 1.85+ (edition 2024) and a tmux 3.x recent enough to support
`remain-on-exit failed` and multi-argument `new-session` commands. It was
developed and tested against tmux 3.8 only. SQLite is bundled.

```sh
cargo build --release
./target/release/agent-swarm --help
```

Copy `target/release/agent-swarm` somewhere on your `PATH` if you want it
there. Hook commands use the binary's absolute path, so after moving the
binary, restart running Claude sessions.

Shell completions: `agent-swarm completion bash|zsh|fish > <file>`.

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
```

## Files

| What | Default | Override |
|---|---|---|
| Config | `$XDG_CONFIG_HOME/agent-swarm/config.toml` (`~/.config/...`) | `AGENT_SWARM_CONFIG_DIR` |
| Database | `$XDG_DATA_HOME/agent-swarm/agent-swarm.db` (`~/.local/share/...`) | `AGENT_SWARM_DATA_DIR` |
| Per-session files | `<data>/runtime/<session-id>/` (`identity.md`, `claude-settings-<gen>.json`) | |
| Generated tmux config | `<data>/tmux.conf` | |
| Log | `$XDG_CACHE_HOME/agent-swarm/logs/agent-swarm.log` (`~/.cache/...`) | `AGENT_SWARM_CACHE_DIR` |

Other environment variables:

* `AGENT_SWARM_SOCKET`: overrides `[tmux] socket_name`. agent-swarm sets it
  inside every session, so `agent-swarm` run from inside a session talks to
  the same server.
* `AGENT_SWARM_LOG`: log level (`error`, `warn`, `info`, `debug`, `trace`).
* `AGENT_SWARM_SESSION_ID`, `AGENT_SWARM_BIN`: set inside every session.

## Configuration

Every key is optional. Unknown keys are errors, reported with the file, line
and column. `agent-swarm config init` writes a commented starter file;
`agent-swarm config show` prints the effective config.

```toml
default_tool = "claude"        # claude | shell | a [tools.<name>] entry
# default_account = "personal" # account for claude sessions without --account

[tmux]
socket_name = "agent-swarm"    # dedicated server; "default" is rejected
binary = "tmux"
history_limit = 50000
detach_key = "C-q"             # root-table key that detaches (no prefix)
command_timeout_ms = 5000      # hard timeout for every tmux call except attach
width = 200                    # initial size of new sessions
height = 50
send_enter_delay_ms = 100      # pause between pasting text and pressing Enter
load_user_config = true        # source ~/.tmux.conf / ~/.config/tmux/tmux.conf first

[status]
interval_ms = 1000             # status pass interval for the TUI

[log]
level = "info"
max_size_mb = 10               # rotate at this size
max_files = 1                  # rotated files kept (disk use <= (max_files+1) * max_size_mb)

[inbox]
wake_parents = false           # type child events into idle parent Claude sessions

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
```

Notes:

* The tmux options (`history_limit`, `detach_key`, ...) go into
  `<data>/tmux.conf`, which tmux reads when the dedicated server **starts**.
  To apply changes to a running server, stop all sessions (the server exits
  when its last session ends) or run
  `tmux -L agent-swarm source-file ~/.local/share/agent-swarm/tmux.conf`.
* The server keeps failed panes (`remain-on-exit failed`), so a crashed tool
  shows up as `error` with its exit status, and `session output` still shows
  what it printed.
* `CLAUDE_CONFIG_DIR` is exported only when an account's `claude_config_dir`
  is not the default `~/.claude`. Setting it to `~/.claude` would make Claude
  look for `.claude.json` inside that directory and appear logged out.
* `[inbox] wake_parents`: see [Parent notifications](#parent-notifications).

## CLI reference

`--json` is a global flag. List-style and lookup commands print JSON with it.

Sessions can be named by full id, a unique id prefix, their tmux session
name, or their title (exact match first, then case-insensitive). Ambiguous
input is an error that lists the candidates.

Titles are unique (exact match). The database enforces it with a unique
index, so two concurrent `add`s can never end up with the same title: with
an explicit `-t` one of them fails with "already exists", with a defaulted
title the second gets `name-2`.

| Command | What it does |
|---|---|
| `add <path> [-t title] [-g group] [-c tool] [--account a] [--parent s \| --no-parent]` | Register a session (not started). The title defaults to the directory name (`name-2`, ... if taken). The parent defaults to the current session (`$AGENT_SWARM_SESSION_ID`). |
| `launch <path> [add options] [-m msg \| --message-file f] [--wait-secs 30]` | add + start. With a message: waits until the session is ready (claude: first hook event), then sends it. If it is not ready in time, the message is **not** sent and the exit code is 1. |
| `list` / `ls [-a\|--all \| --archived] [-g group] [--no-refresh]` | Runs one status pass, then prints the sessions. Archived sessions are hidden unless `--all` (everything) or `--archived` (only archived). |
| `status [--no-refresh]` | Counts by status (archived sessions excluded). |
| `rm <s> [-f]` | Kill the tmux session, delete runtime files, delete the row. A running session needs `-f`. |
| `rename <s> <title>` | Rename. |
| `session start <s>` | Start a stopped session. Claude resumes its conversation when one exists. |
| `session stop <s>` | Kill the tmux session and mark it `stopped`. |
| `session restart <s>` | Stop if running, then start (claude: `--resume`). |
| `session attach <s> [--no-start]` | Attach this terminal; starts the session first unless `--no-start`. Inside a client of the same server it switches instead of nesting. After detaching, a finished turn is acknowledged. |
| `session send <s> "msg" [--message-file f\|-] [--no-enter] [--raw]` | Paste text (multi-line safe), then press Enter. Sent from inside another agent-swarm session to a non-shell session, the text is prefixed with `[agent-swarm from:<sender id>] ` (`--raw` turns that off). |
| `session output <s> [-n 50] [--escapes]` | Last lines of the pane. |
| `session show <s>` | Details of one session. |
| `session current` | The session this shell runs in (exit 1 outside one). |
| `session children [s]` | Child sessions (default: of the current session). |
| `session ack <s>` | Mark a finished turn as seen (`waiting` → `idle`). |
| `session archive <s> [--stop]` / `session unarchive <s>` | Archive: hidden from `list`/`status`, skipped by status passes, cannot be started until unarchived. A running session needs `--stop`. |
| `group list \| add <g> \| rm <g> \| move <s> [g]` | Groups. `rm` ungroups the group's sessions. `move` without a group ungroups. |
| `inbox drain [s]` / `inbox peek [s]` | Child→parent events (default: the current session's inbox). `drain` deletes them. |
| `gc [--dry-run]` | Remove orphaned runtime dirs, orphaned `as-*` tmux sessions on our socket, leftover paste buffers, and old event-log rows. |
| `doctor [--reset-perf]` | tmux and version, server, claude binary, config validity, DB integrity, orphans, one timed **dry** status pass (reports pending changes, writes nothing), timing aggregates. Read-only: it opens the database read-only, never creates it and never persists its own timings (only `--reset-perf` writes). Exit 1 if a check fails. |
| `import agent-deck [--from dir\|state.db] [--profile default] [--deck-config f] [--dry-run] [--include-archived] [--accounts-only] [--busy-timeout-ms 3000]` | Import agent-deck sessions. See [Migrating from agent-deck](#migrating-from-agent-deck). |
| `config path \| show \| init [--force]` | Config helpers. |
| `version`, `completion <shell>` | |
| `hook <event>` (hidden) | Claude Code hook entry point. See below. |

## How status works

Statuses: `starting`, `running`, `waiting` (needs you), `idle`, `stopped`,
`error`.

### Status pass

1. Read all session rows (one query).
2. One `tmux list-panes -a` call. Reading the DB first means the snapshot is
   never older than the rows it is compared with.
3. `reconcile(rows, snapshot, now)`, a pure function:
   * tmux session missing → `stopped` (once; a `starting` row gets a 5 s grace
     period);
   * pane dead (kept by `remain-on-exit failed`) → `error` with
     "process exited with status N";
   * pane alive:
     * **shell**: the foreground command is a shell → `idle`, otherwise
       `running`;
     * **custom tool**: window activity in the last 3 s → `running`, otherwise
       `idle`;
     * **claude**: hooks decide. Two fallbacks: still `starting` 15 s after
       launch with no hook (for example, the workspace-trust dialog holds hooks
       back) → `waiting`; `running` with no pane output for 30 s → `idle` (an
       interrupted turn fires no Stop hook);
   * a `stopped` row whose tmux session is alive (for example after a crash
     between creating the tmux session and updating the DB) is adopted after
     5 s.
4. Write only the rows that changed, in one transaction, each as a
   compare-and-set on `status_rev`. No changes means no write. A child that
   stops or errors posts an item to its parent's inbox.

Archived sessions are not reconciled (they keep their stored status) but are
still part of the pass report.

The CLI runs a pass for `list` and `status`. The TUI runs one every
`[status] interval_ms`. `doctor` runs a dry pass that only reports what a
pass would change.

### Claude Code integration

Sessions with the `claude` tool are launched like this:

```
claude [args] --session-id <uuid>  --settings <runtime>/claude-settings-<gen>.json \
              --append-system-prompt-file <runtime>/identity.md
claude [args] --resume <uuid>  ...                      # on start/restart once the conversation has content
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
  | `PermissionRequest` | `waiting` (permission prompt) |
  | `Notification` with `permission_prompt`, `elicitation_dialog`, `elicitation_url_dialog`, `agent_needs_input` | `waiting` |
  | `Notification` with anything else (`idle_prompt`, ...) | no change |
  | `Stop` | `waiting` with detail `turn-complete`, until acknowledged (attach or `session ack`) → `idle` |
  | `StopFailure` (API error) | `error`, and an inbox item for the parent |
  | `SessionEnd` | `stopped` (except reasons `clear`/`resume`, which keep the process) |

* **The hook handler is small and safe.** It opens the DB, does one
  transaction (read the row, update only if something changed, merge perf
  counters), prints nothing and always exits 0, even on bad input, unknown
  sessions or a missing database (it never creates one). Measured with a
  release build: about 0.3 ms of work and about 1.6 ms wall time per call,
  process start included. For comparison, a full status pass over 30 sessions
  took about 2.3 ms, one tmux call.
* **Stale hooks are ignored.** Each launch increments `launch_gen` and writes
  a new settings file for that generation. A late hook from the previous
  process, such as a `SessionEnd` fired by SIGHUP during `restart`, carries the
  old generation and is dropped. Once tmux or the user has declared a session
  stopped, only a `SessionStart` can change it again.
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
`--resume`/`--session-id <uuid>` argument in `/proc/*/cmdline`; Linux only).
If one exists and it is not this session's own previous process, `session
start` fails and names the pid: two processes appending to one transcript
corrupt it. This matters most while agent-deck still runs the same
conversation after an import.

### Parent notifications

Children report to their parent's inbox (`agent-swarm inbox drain`):

| Inbox kind | When |
|---|---|
| `done` | The child's final message contains the completion sentinel line (`===AGENT_SWARM_DONE=== status=ok summary=...`). |
| `urgent` | The child's final message has a line starting with `NEED:`, or (without a sentinel) ends with `?`. |
| `error` | API error (`StopFailure`), or the child's process died with a failure. |
| `stopped` | The child's tmux session went away / the process exited cleanly. |

The `Stop` hook only parses the message and writes the item in the same short
transaction as the status update, so it stays fast.

With `[inbox] wake_parents = true`, the next status pass (TUI, `list`,
`status`) also **types** each new item into its parent as one line, for
example

```
[agent-swarm from:<child id>] done status=ok summary=all tests green
```

exactly once per item: each item is claimed with a compare-and-set before
typing, so concurrent passes (TUI plus a CLI `list`) never deliver it twice; a
failed send releases the claim for a later pass (a process killed between
claim and send loses that one wake; the item stays in the inbox). Only Claude parents are
woken, and only while they sit at their prompt (`idle`, or `waiting` after a
finished turn) with a live pane. Never during a permission or input dialog,
never into a shell (the line would run as a command), never into archived
sessions. Several items for one parent are joined into one line. Waking does
not drain the inbox. Without the TUI, wakes happen only when something runs a
status pass (`agent-swarm status` in a loop works).

`session send` between sessions carries the sender too: run from inside an
agent-swarm session (`$AGENT_SWARM_SESSION_ID` set), the text is prefixed with
`[agent-swarm from:<sender id>] `, so the receiving agent knows whom to answer
(`agent-swarm session send <sender id> ...`). Shell targets get the text
unchanged.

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
  agent-deck is running.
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
| title | title; duplicates are renamed (below) |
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
warnings and a summary; `--json` gives the same as JSON.

**Titles.** agent-swarm titles stay globally unique, because they are the
handles for `session send <title>` and for agents talking to each other.
agent-deck allows duplicates (several `shell`s), so the oldest session keeps
the title and later ones get `-<first 4 characters of their agent-deck id>`
(`shell-1a2b`; 8 characters, then `-2`, `-3`, ... if that is taken too). The
names are deterministic and traceable to the source row, and an empty title
becomes the directory name.

**Running it again** never duplicates: every imported row records its source
(`imported_from = agent-deck:<id>`, shown by `session show`). Rows that were
never started in agent-swarm are refreshed (conversation id, newly
configured account, activity time); rows you have started since are left
alone. Re-running right before the switch picks up conversations agent-deck
started in the meantime (for example after `/clear`).

**Accounts and resuming.** Claude stores a conversation under the config dir
of the account that ran it (`<config dir>/projects/<project>/<id>.jsonl`). The
import checks that this transcript exists in the directory agent-swarm will
use; if not, the session is imported with the id but **not** resumable, and
`session start` begins a new conversation. The usual cause is an account that
exists in agent-deck (`[profiles.<name>.claude] config_dir`) but not in
agent-swarm: add the suggested `[accounts.<name>]` section and run the import
again.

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
   `agent-swarm session start <title>` (or `attach`). Check it resumed
   (`agent-swarm session show <title>`: status detail `resume`).
3. Re-run `agent-swarm import agent-deck` whenever agent-deck may have started
   new conversations; it only refreshes sessions you have not started yet.
4. When everything runs in agent-swarm, stop agent-deck. Its data stays where
   it was; remove it once you no longer want to go back.
5. Optional: `[inbox] wake_parents = true` for agent-deck-style parent
   notifications; `session archive` replaces agent-deck's archive.

## Development

```sh
cargo test                                   # unit and integration tests
cargo clippy --all-targets -- -D warnings
cargo fmt
```

The integration tests (`tests/cli.rs`, `tests/import.rs`, `tests/parity.rs`)
drive the real binary. `tests/import.rs` builds a synthetic agent-deck
database with agent-deck's schema (duplicate titles, parent links, archived
rows, unknown tools, locked database); no real agent-deck data is used. Each test uses
private config, data and cache dirs, a private `HOME`, and its own tmux socket
(`agent-swarm-test-<pid>-<n>`), which is killed when the test ends. They never
launch the real `claude`: a fake script plays Claude and runs the hook
commands from the `--settings` file the way Claude does, and a guard `claude`
placed first on `PATH` fails loudly if anything tries to run the real one.

## Layout

```
src/main.rs          thin entry point
src/lib.rs           crate root
src/core/            library: paths, config, db, model, tmux, status, launch,
                     identity, hook, gc, log, perf, manager (the public API),
                     agent_deck (import), procscan (open conversations)
src/cli/             clap front end (args, output, doctor)
src/tui/             phase 2 (stub)
tests/               integration tests
```
