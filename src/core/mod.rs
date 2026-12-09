//! Core library: no terminal UI code lives here.
//!
//! The public surface phase-2 code should use:
//!
//! * [`Context`] — owns [`Paths`], [`Config`], [`Db`] and [`Tmux`]. Build one
//!   with [`Context::load`]. Session operations are methods on it (see
//!   [`manager`]): `list_sessions`, `resolve`, `add_session`, `fork_session`, `start_session`,
//!   `stop_session`, `restart_session`, `remove_session`, `rename_session`,
//!   `send_text`, `capture_output`, `attach`, `acknowledge`, groups and inbox.
//! * [`StatusEngine`] — `Context::status_pass()` runs one status pass
//!   (exactly one tmux call) and returns a [`PassReport`]. With
//!   `[inbox] wake_parents` it also types pending child notices into idle
//!   parents ([`status::wake_parents`]); a front end that drives
//!   [`StatusEngine`] itself should call that after each pass.
//!   `Context::status_pass_dry()` computes the same changes without writing.
//!   `Context::status_pass_with()` also returns groups and last deaths.
//! * [`death`] — why sessions ended (death records); [`recover`] — restart
//!   sessions that were running before a server exit or reboot.
//! * [`systemd`] — the tmux server's own scope, pane OOM preferences.
//! * [`text`] — display-width-aware truncation (CLI tables and TUI).
//! * [`agent_deck`] — `agent-swarm import agent-deck`.
//! * [`ssh`] — other machines over SSH (one shared connection each;
//!   background calls never log in); [`api`] — the snapshot one machine's
//!   agent-swarm gives another (`api snapshot`, [`api::fetch`]);
//!   [`hosts`] — the workers that watch the other machines (one thread per
//!   machine: connection state, snapshots, cache; no UI code).
//! * [`model`] — [`Session`], [`Status`], [`Tool`], [`StatusSource`], [`Group`],
//!   [`InboxItem`].

pub mod agent_deck;
pub mod api;
pub mod config;
pub mod db;
pub mod death;
pub mod error;
pub mod gc;
pub mod hook;
pub mod hosts;
pub mod identity;
pub mod launch;
pub mod log;
pub mod manager;
pub mod model;
pub mod notify;
pub mod paths;
pub mod perf;
pub mod procscan;
pub mod recover;
pub mod serve;
pub mod ssh;
pub mod status;
pub mod systemd;
pub mod text;
pub mod tmux;
pub mod util;

use std::path::PathBuf;

pub use config::Config;
pub use db::Db;
pub use death::{Cause, DeathRecord};
pub use error::{Error, Result};
pub use manager::{ForkOptions, ListFilter, NewSession, SessionUpdate};
pub use model::{Group, InboxItem, Session, Status, StatusSource, Tool};
pub use paths::Paths;
pub use status::{Change, PassExtras, PassReport, StatusEngine};
pub use tmux::{PaneInfo, Tmux, TmuxError, TmuxSnapshot};

/// Everything a front end needs: resolved paths, parsed config, an open
/// database connection and a tmux driver bound to the dedicated socket.
///
/// A `Context` holds one SQLite connection; it is `Send` but not `Sync`. A
/// TUI that wants a background status thread should create a second
/// `Context` (or a second [`Db`]) for that thread — connections are cheap and
/// the database is safe for concurrent use from many connections/processes.
#[derive(Debug)]
pub struct Context {
    pub paths: Paths,
    pub config: Config,
    pub db: Db,
    pub tmux: Tmux,
    /// Absolute path of the agent-swarm executable; used for hook commands
    /// and in identity files.
    pub exe: PathBuf,
}

impl Context {
    /// Resolve paths from the environment, load config, open the database
    /// (running migrations) and bind tmux to the configured socket.
    pub fn load() -> Result<Context> {
        let paths = Paths::from_env()?;
        let config = Config::load(&paths.config_file())?;
        Context::from_parts(paths, config)
    }

    /// Build a context from explicit paths and config (used by tests).
    pub fn from_parts(paths: Paths, config: Config) -> Result<Context> {
        paths.ensure_dirs()?;
        let db = Db::open(&paths.db_file())?;
        let tmux = tmux_client(&config);
        let exe = current_exe();
        Ok(Context {
            paths,
            config,
            db,
            tmux,
            exe,
        })
    }

    /// A context that cannot write: the database is opened read-only (an
    /// empty in-memory store stands in when it does not exist yet) and no
    /// directory is created. Used by `doctor` and `import --dry-run`.
    pub fn open_read_only(paths: Paths, config: Config) -> Result<Context> {
        let file = paths.db_file();
        let db = if file.exists() {
            Db::open_read_only(&file)?
        } else {
            Db::open_in_memory()?
        };
        let tmux = tmux_client(&config);
        Ok(Context {
            paths,
            config,
            db,
            tmux,
            exe: current_exe(),
        })
    }

    /// Open an additional database connection to the same store (for a
    /// background thread).
    pub fn open_db(&self) -> Result<Db> {
        Db::open(&self.paths.db_file())
    }

    /// A second context on the same store and the same tmux socket (its own
    /// database connection), e.g. for a worker thread. Unlike
    /// [`Context::from_parts`] it keeps this context's tmux client (socket
    /// resolved once, `AGENT_SWARM_SOCKET` included) and executable path.
    pub fn sibling(&self) -> Result<Context> {
        let mut c = Context::from_parts(self.paths.clone(), self.config.clone())?;
        c.tmux = self.tmux.clone();
        c.exe = self.exe.clone();
        Ok(c)
    }

    /// The SSH client for `[ssh]`, its sockets under the runtime dir.
    pub fn ssh(&self) -> ssh::Ssh {
        ssh::Ssh::new(&self.config.ssh, &self.paths.runtime_dir)
    }

    /// The status engine bound to this context.
    pub fn status_engine(&self) -> StatusEngine<'_> {
        StatusEngine::new(&self.db, &self.tmux, self.reconcile_options())
    }

    /// Reconcile options for this context. A start writes `starting` before
    /// it creates the tmux session (one tmux call, plus a systemd-run
    /// retry): the grace before a missing session counts as ended covers
    /// two full tmux timeouts, so a slow `new-session` is not recorded as a
    /// death while it is still running.
    pub fn reconcile_options(&self) -> status::ReconcileOptions {
        let d = status::ReconcileOptions::default();
        let timeout = i64::try_from(self.tmux.timeout().as_millis()).unwrap_or(i64::MAX);
        status::ReconcileOptions {
            starting_grace_ms: d
                .starting_grace_ms
                .max(timeout.saturating_mul(2).saturating_add(1_000)),
            ..d
        }
    }

    /// Run one status pass: one `tmux list-panes -a`, one DB read, and writes
    /// only for rows whose status changed (launch ends are recorded as death
    /// records, dead panes captured and reaped). Archived sessions are
    /// skipped. With `[inbox] wake_parents`, pending child notices are then
    /// typed into idle parents (failures are logged, never returned).
    pub fn status_pass(&self) -> Result<PassReport> {
        self.status_pass_with(status::PassExtras::default())
    }

    /// [`Context::status_pass`] that also returns the groups and/or the last
    /// death of every session (what the TUI shows), read in the same pass.
    pub fn status_pass_with(&self, extras: status::PassExtras) -> Result<PassReport> {
        let report = self.status_engine().pass_with(extras)?;
        if self.config.inbox.wake_parents {
            let delay = std::time::Duration::from_millis(self.config.tmux.send_enter_delay_ms);
            if let Err(e) = status::wake_parents(&self.db, &self.tmux, &report, delay) {
                ::log::warn!("waking parents failed: {e}");
            }
        } else if let Err(e) = status::wakes_disabled(&self.db) {
            ::log::warn!("{e}");
        }
        Ok(report)
    }

    /// A status pass that writes nothing (no status changes, no inbox items,
    /// no wakes); `changes` lists what a real pass would change.
    pub fn status_pass_dry(&self) -> Result<PassReport> {
        self.status_engine().dry_pass()
    }

    /// Persist in-process perf counters into the metrics table. Call this
    /// before exiting (the CLI does) or periodically (a TUI should).
    pub fn flush_perf(&self) {
        perf::flush(&self.db);
    }
}

/// The tmux client for `config`: the configured binary (a leading `~`
/// expanded, like tool commands) on the effective socket.
fn tmux_client(config: &Config) -> Tmux {
    let binary = util::expand_tilde(config.tmux.binary.trim(), util::home_dir().as_deref());
    Tmux::new(
        &binary.to_string_lossy(),
        &config.effective_socket_name(),
        std::time::Duration::from_millis(config.tmux.command_timeout_ms),
    )
}

/// The absolute path of the running binary. Falls back to the bare name
/// (resolved through `PATH`) if the OS cannot tell us.
pub fn current_exe() -> PathBuf {
    if let Ok(p) = std::env::var("AGENT_SWARM_BIN") {
        if !p.is_empty() {
            return PathBuf::from(p);
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.canonicalize().ok())
        .unwrap_or_else(|| PathBuf::from("agent-swarm"))
}
