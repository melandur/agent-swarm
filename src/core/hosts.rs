//! Watching other machines (`docs/multi-machine.md` section 8.1, step 2B),
//! independent of any user interface.
//!
//! [`Hosts::start`] starts one worker thread per `[hosts.<name>]`
//! (`agent-swarm-host-<name>`). Each worker is a small state machine
//! ([`HostState`]): not connected, waiting its turn to connect, connecting,
//! connected, failed (with a reason), connection lost. All SSH calls happen
//! on the workers; the consumer only sends commands ([`HostCmd`], through
//! [`Hosts::send`]) and receives [`HostEvent`]s through the callback it gave
//! to [`Hosts::start`]. It never blocks on ssh.
//!
//! The rules the workers keep:
//!
//! * **Never a login by itself.** A connection is opened only on
//!   [`HostCmd::Connect`], or at start for `connect = "auto"` machines.
//!   Connects take turns across machines (each may need a key touch). A
//!   connection that is already open at start is used as it is.
//! * **Connected**: `api snapshot` of the chosen groups every
//!   `interval_ms`; at least every [`SLOW_POLL`] while the consumer says the
//!   machine's row is folded or no group is chosen (not yet, or an empty
//!   list); only a keep-alive `-O check` while the consumer is suspended (an
//!   attach). Each result comes with the round trip and the clock offset
//!   ([`Fetched`]).
//! * **Suspended** (an attach has the terminal): a connect turn granted
//!   meanwhile is given back and asked for again afterwards; a connect
//!   already running (or started in that same instant) runs to its end.
//! * **Lost or absent connection**: reported, never reconnected. Once per
//!   interval a worker looks whether a connection has appeared (`-O check`:
//!   only a file lookup when there is none) and then uses it.
//! * **Failures that do not go away by themselves** ([`Problem`]) are
//!   reported with a short label and the full text, and retried slowly
//!   ([`RETRY_SLOW`]). A single failed fetch over an open connection does
//!   not end "connected"; [`SOFT_FAILURE_LIMIT`] in a row do.
//! * **Lost or absent connection with a stale socket file** (its connection
//!   was killed hard): the file is removed (under the machine's connect
//!   lock), so that the look once per interval is a file lookup again.
//! * **Cache**: the last good snapshot per machine in
//!   `<cache>/hosts/<name>.json` (0600, atomic, at most every
//!   [`CACHE_MIN_GAP`]: when it changed, or when the file is older than
//!   [`CACHE_REFRESH_MS`]; the newest one at stop), read at start and
//!   delivered as [`HostEventKind::Cached`] with its age, which is the age
//!   of the last contact.
//! * **Stop** ([`Hosts::stop`]) cancels every ssh call in progress (a
//!   connect too, also one that waits for a lock) and waits at most
//!   [`STOP_LIMIT`] for the workers.
//!
//! The decisions live in pure types ([`Machine`], [`Turns`],
//! [`CacheWriter`], [`ClockOffset`], [`fetch_period`]) that the unit tests
//! drive without threads or ssh; the threaded shell around them is thin.
//!
//! [`session_output`] is the preview helper: a remote session's last lines
//! over the open connection.

use std::collections::VecDeque;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::core::api::{self, GroupSelection, Snapshot};
use crate::core::config::{Config, ConnectMode, HostConfig};
use crate::core::paths::Paths;
use crate::core::ssh::{self, Check, Output, Remote, Ssh, SshError};
use crate::core::{perf, util};

/// Poll period while the machine's row is folded or no group is chosen
/// (not yet, or an empty list), unless `interval_ms` is longer.
pub const SLOW_POLL: Duration = Duration::from_secs(10);

/// Retry period of a machine whose connection is open but whose
/// agent-swarm cannot answer (missing, too old, another format, or
/// [`SOFT_FAILURE_LIMIT`] failed fetches in a row).
pub const RETRY_SLOW: Duration = Duration::from_secs(30);

/// Failed fetches in a row over an open connection before the machine
/// counts as failed (fewer are reported as [`HostEventKind::FetchFailed`]
/// and it stays connected).
pub const SOFT_FAILURE_LIMIT: u32 = 3;

/// Shortest time between two warnings "fetch failed" of one machine: one
/// that fails now and then is logged once, not at every failure.
pub const FAIL_LOG_GAP: Duration = Duration::from_secs(300);

/// Shortest time between two writes of one machine's cache file (the file
/// is only read at start; activity times change on nearly every pass).
pub const CACHE_MIN_GAP: Duration = Duration::from_secs(60);

/// The shortest gap [`CacheWriter::with_gap`] takes: a write that keeps
/// failing is tried again at most this often, not in a tight loop.
pub const CACHE_GAP_FLOOR: Duration = Duration::from_millis(100);

/// An unchanged snapshot rewrites the cache file once the file's own time
/// is this old (ms), so that its age stays the age of the last contact.
pub const CACHE_REFRESH_MS: i64 = 5 * 60_000;

/// A snapshot whose cache file would be larger than this is not cached.
pub const MAX_CACHE_BYTES: usize = 8 << 20;

/// How long [`Hosts::stop`] waits for the workers; one still running then
/// (blocked in the consumer's callback) is left behind.
pub const STOP_LIMIT: Duration = Duration::from_secs(3);

/// Temporary files of interrupted cache writes older than this are removed
/// at start (a younger one may belong to another running agent-swarm).
const TEMP_FILE_MAX_AGE: Duration = Duration::from_secs(600);

/// A clock offset is applied only when it exceeds this (ms).
pub const CLOCK_APPLY_MS: i64 = 2_000;

/// Format of the cache file (independent of [`api::PROTO`], which it also
/// records).
pub const CACHE_FORMAT: u32 = 1;

/// Thread name prefix of the workers.
pub const THREAD_PREFIX: &str = "agent-swarm-host-";

/// Shortest poll interval a worker accepts (the config allows 500 ms).
const MIN_INTERVAL: Duration = Duration::from_millis(100);

/// How often [`Hosts::stop`] looks whether the workers have ended.
const STOP_POLL: Duration = Duration::from_millis(10);

// ----- what the consumer sees ------------------------------------------------

/// Why a machine is not usable, in a form a host row shows in a few words
/// ([`Problem::label`]); [`Failure::detail`] keeps the full text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    /// The network said no (name, refused, timed out, no route).
    Unreachable,
    /// Permission denied.
    LoginFailed,
    /// The host key is not known or has changed.
    UnknownHostKey,
    /// No agent-swarm at `bin` there (exit 127).
    AgentSwarmMissing,
    /// Too old (no `api`) or another snapshot format.
    NeedsUpdate,
    /// A connect (key touch not given) or a call ran into its timeout.
    TimedOut,
    /// No local `ssh` binary.
    SshMissing,
    /// The connection is open, but the machine gives out no further
    /// session on it (its sshd's `MaxSessions` is used up; every attach
    /// through the connection holds one).
    SessionsFull,
    /// Anything else (no usable answer, a local runtime dir problem, ...).
    Error,
}

impl Problem {
    /// The problem an error stands for.
    pub fn of(e: &SshError) -> Problem {
        match e {
            SshError::AuthFailed { .. } => Problem::LoginFailed,
            SshError::HostKey { .. } => Problem::UnknownHostKey,
            SshError::Unreachable { .. } => Problem::Unreachable,
            SshError::RemoteMissing { .. } => Problem::AgentSwarmMissing,
            SshError::RemoteTooOld { .. } | SshError::OtherProto { .. } => Problem::NeedsUpdate,
            SshError::Timeout { .. } | SshError::OtherLogin { .. } => Problem::TimedOut,
            SshError::NotFound(_) => Problem::SshMissing,
            SshError::SessionRefused { .. } => Problem::SessionsFull,
            SshError::NotConnected(_)
            | SshError::Protocol { .. }
            | SshError::Failed { .. }
            | SshError::Runtime(_)
            | SshError::Spawn(_)
            | SshError::Cancelled { .. }
            | SshError::NotRunning { .. } => Problem::Error,
        }
    }

    /// The host row's words (section 8.1).
    pub fn label(self) -> &'static str {
        match self {
            Problem::Unreachable => "⚠ unreachable",
            Problem::LoginFailed => "⚠ login failed",
            Problem::UnknownHostKey => "⚠ unknown host key",
            Problem::AgentSwarmMissing => "⚠ agent-swarm not found",
            Problem::NeedsUpdate => "⚠ needs update",
            Problem::TimedOut => "⚠ timed out",
            Problem::SshMissing => "⚠ ssh not found",
            Problem::SessionsFull => "⚠ no free session",
            Problem::Error => "⚠ error",
        }
    }
}

/// A failure with its reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub problem: Problem,
    /// The full error text, for the preview (already free of control
    /// characters: see [`ssh::remote_text`]).
    pub detail: String,
    /// Whether the connection is still open (the other machine's
    /// agent-swarm is the problem) or not (opening it failed).
    pub connection_open: bool,
}

impl Failure {
    pub fn new(e: &SshError, connection_open: bool) -> Failure {
        Failure {
            problem: Problem::of(e),
            detail: e.to_string(),
            connection_open,
        }
    }
}

/// The state of one machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostState {
    /// No connection, nobody asked for one (or it was closed here).
    NotConnected,
    /// A connect was asked for; another machine's connect goes first.
    Waiting,
    /// Opening the connection (a key touch may be pending).
    Connecting,
    /// Open and answering.
    Connected,
    Failed(Failure),
    /// It was open and has gone. Not reopened by itself.
    Lost,
}

impl HostState {
    /// Short words for a host row (section 8.1; the row adds hints such as
    /// `· ⏎ connects`).
    pub fn label(&self) -> &'static str {
        match self {
            HostState::NotConnected => "not connected",
            HostState::Waiting => "waiting to connect",
            HostState::Connecting => "connecting…",
            HostState::Connected => "connected",
            HostState::Failed(f) => f.problem.label(),
            HostState::Lost => "⚠ connection lost",
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self, HostState::Connected)
    }

    /// Whether the worker uses an open connection (fetches, keep-alives).
    fn open(&self) -> bool {
        match self {
            HostState::Connected => true,
            HostState::Failed(f) => f.connection_open,
            _ => false,
        }
    }

    /// Whether the worker only watches for a connection to appear.
    fn closed(&self) -> bool {
        match self {
            HostState::NotConnected | HostState::Lost => true,
            HostState::Failed(f) => !f.connection_open,
            _ => false,
        }
    }
}

/// The estimated difference between the other machine's clock and this
/// one's: its `now_ms` minus the moment it took it, estimated as the middle
/// of the round trip plus half the other machine's pass (it takes `now_ms`
/// when its pass ends; see [`ClockOffset::estimate_with_pass`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockOffset {
    /// Remote minus local, ms (positive: the other clock is ahead).
    pub offset_ms: i64,
    /// The same in whole seconds (rounded half away from zero).
    pub seconds: i64,
    /// Whether it counts: only beyond [`CLOCK_APPLY_MS`].
    pub applied: bool,
}

impl ClockOffset {
    /// From a call sent at `sent_ms` and answered at `received_ms` (this
    /// machine's clock) whose answer says `remote_now_ms`. `None` when the
    /// answer carries no clock (0 or less).
    pub fn estimate(sent_ms: i64, received_ms: i64, remote_now_ms: i64) -> Option<ClockOffset> {
        if remote_now_ms <= 0 {
            return None;
        }
        let mid = (i128::from(sent_ms) + i128::from(received_ms)).div_euclid(2);
        Some(ClockOffset::from_ms(clamp_i64(
            i128::from(remote_now_ms) - mid,
        )))
    }

    /// [`ClockOffset::estimate`] for an answer whose `now_ms` was taken at
    /// the end of a pass of `pass_ms` (the snapshot's own `pass_ms`): the
    /// pass sits in the middle of the round trip, so its end is `pass_ms /
    /// 2` after the middle. `pass_ms` is taken between 0 and the round trip
    /// (anything else, not a number too, as the nearest of the two; not a
    /// number as 0).
    pub fn estimate_with_pass(
        sent_ms: i64,
        received_ms: i64,
        remote_now_ms: i64,
        pass_ms: f64,
    ) -> Option<ClockOffset> {
        if remote_now_ms <= 0 {
            return None;
        }
        let (sent, received) = (i128::from(sent_ms), i128::from(received_ms));
        let mid = (sent + received).div_euclid(2);
        let round_trip = (received - sent).abs();
        // (`as` saturates; `max` takes NaN to 0)
        let pass = (pass_ms.max(0.0).round() as i128).clamp(0, round_trip);
        Some(ClockOffset::from_ms(clamp_i64(
            i128::from(remote_now_ms) - mid - pass / 2,
        )))
    }

    /// From an offset in ms.
    pub fn from_ms(offset_ms: i64) -> ClockOffset {
        let o = i128::from(offset_ms);
        let rounded = if o >= 0 {
            (o + 500) / 1000
        } else {
            (o - 500) / 1000
        };
        ClockOffset {
            offset_ms,
            seconds: clamp_i64(rounded),
            applied: offset_ms.unsigned_abs() > CLOCK_APPLY_MS.unsigned_abs(),
        }
    }

    /// The seconds to add to this machine's clock to get the other one's:
    /// [`ClockOffset::seconds`] when applied, else 0.
    pub fn applied_s(&self) -> i64 {
        if self.applied { self.seconds } else { 0 }
    }
}

fn clamp_i64(v: i128) -> i64 {
    i64::try_from(v).unwrap_or(if v < 0 { i64::MIN } else { i64::MAX })
}

/// One answer of `api snapshot`.
#[derive(Debug, Clone, PartialEq)]
pub struct Fetched {
    pub snapshot: Snapshot,
    /// The groups it was fetched for (a change of groups may cross it).
    pub groups: GroupSelection,
    /// The whole ssh call.
    pub call: Duration,
    /// The call without the other machine's status pass (`pass_ms`): the
    /// round trip a host row shows.
    pub rtt: Duration,
    pub clock: Option<ClockOffset>,
    /// When it arrived (this machine's clock, ms since the epoch).
    pub received_ms: i64,
}

/// The cached snapshot of a machine, read at start.
#[derive(Debug, Clone, PartialEq)]
pub struct Cached {
    pub snapshot: Snapshot,
    /// When it was received (this machine's clock).
    pub saved_ms: i64,
    /// How old it is now (`as of 4m ago`).
    pub age: Duration,
    /// The clock offset measured with it.
    pub clock: Option<ClockOffset>,
}

/// What a worker reports.
#[derive(Debug, Clone, PartialEq)]
pub struct HostEvent {
    /// The `[hosts.<name>]` name.
    pub host: String,
    pub kind: HostEventKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum HostEventKind {
    /// The state changed (also once at start).
    State(HostState),
    /// A fresh snapshot.
    Snapshot(Box<Fetched>),
    /// The cached snapshot (at start, before the first state).
    Cached(Box<Cached>),
    /// A fetch failed while the connection stays open; `consecutive`
    /// counts them (the machine fails at [`SOFT_FAILURE_LIMIT`]).
    FetchFailed { error: String, consecutive: u32 },
    /// A disconnect asked for failed; the connection is still open.
    DisconnectFailed(String),
    /// The worker panicked; the machine is no longer watched.
    WorkerDied(String),
}

/// A command for one machine's worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCmd {
    /// Open the connection (a key touch may be needed); connects of all
    /// machines take turns.
    Connect,
    /// Close the connection now.
    Disconnect,
    /// The chosen groups changed (the picker saved them): fetch at once.
    SetGroups(GroupSelection),
    /// The machine's row is folded (poll slowly) or not (fetch at once).
    Folded(bool),
    /// The consumer is suspended (an attach: keep-alives only, and a
    /// connect turn granted from now on is given back) or back (fetch at
    /// once, ask again for a turn given back). A connect already running
    /// runs to its end, also one whose turn reached the worker just before
    /// this command (see [`Machine::turn`]).
    Suspended(bool),
    /// Fetch now (connected), or look for a connection now.
    Refresh,
}

// ----- the state machine (pure) -----------------------------------------------

/// What [`Machine`] asks of its shell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    /// Tell the consumer.
    Report(HostState),
    /// Queue for the connect turn; when granted, call [`Machine::turn`].
    RequestTurn,
    /// Give the turn up (or leave the queue).
    ReleaseTurn,
    /// Open the connection (`Ssh::connect`, not interactive), then call
    /// [`Machine::connected`].
    Connect,
    /// Close it (`Ssh::disconnect`), then call [`Machine::disconnected`].
    Disconnect,
    /// Tell the consumer about a fetch that failed softly; `log`: also log
    /// it at warn level (see [`FAIL_LOG_GAP`]).
    FetchFailed {
        error: String,
        consecutive: u32,
        log: bool,
    },
    /// Tell the consumer the disconnect failed.
    DisconnectFailed(String),
    /// Remove a stale socket file (`Ssh::remove_stale`), then call
    /// [`Machine::stale_removed`].
    RemoveStale,
}

/// Timed work [`Machine::due`] asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    /// `api snapshot`, then [`Machine::fetched`].
    Fetch,
    /// `Ssh::check` (keep-alive, or a look for an appeared connection),
    /// then [`Machine::checked`].
    Check,
}

/// How often a machine in `state` is fetched. A selection that shows no
/// session (nothing chosen yet, or every group unticked) only fetches the
/// list of groups: slowly, like a folded row.
pub fn fetch_period(
    state: &HostState,
    sel: &GroupSelection,
    folded: bool,
    interval: Duration,
) -> Duration {
    if matches!(state, HostState::Failed(_)) {
        RETRY_SLOW.max(interval)
    } else if folded || sel.shows_nothing() {
        SLOW_POLL.max(interval)
    } else {
        interval
    }
}

/// How often a connection is checked: an open one at `keepalive` (often
/// enough that it never idles out, and a lost one is noticed), else once
/// per `interval` (has one appeared?).
pub fn check_period(state: &HostState, interval: Duration, keepalive: Duration) -> Duration {
    if state.open() { keepalive } else { interval }
}

/// The keep-alive period for `[ssh] idle_exit_s`: a third of it, at least
/// 200 ms and at most 5 s apart (like `host connect`'s hold).
pub fn keepalive_period(idle_exit_s: u64) -> Duration {
    Duration::from_millis(idle_exit_s.saturating_mul(1000) / 3)
        .clamp(Duration::from_millis(200), Duration::from_secs(5))
}

/// Errors after which fetching again soon cannot help (the connection is
/// fine; the other machine's agent-swarm is not).
fn permanent(e: &SshError) -> bool {
    matches!(
        e,
        SshError::RemoteMissing { .. }
            | SshError::RemoteTooOld { .. }
            | SshError::OtherProto { .. }
    )
}

/// One machine's decisions. Every method takes the time (`now`) and
/// returns the effects for the shell; [`Machine::due`] and
/// [`Machine::deadline`] say when timed work is next.
#[derive(Debug, Clone)]
pub struct Machine {
    state: HostState,
    sel: GroupSelection,
    folded: bool,
    suspended: bool,
    interval: Duration,
    keepalive: Duration,
    next_fetch: Option<Instant>,
    next_check: Option<Instant>,
    soft_failures: u32,
    /// When a failed fetch was last logged at warn level ([`FAIL_LOG_GAP`]).
    fail_logged: Option<Instant>,
    /// The connect turn came while suspended and was given back: asked
    /// for again when the consumer is back.
    turn_deferred: bool,
}

impl Machine {
    pub fn new(sel: GroupSelection, interval: Duration, keepalive: Duration) -> Machine {
        Machine {
            state: HostState::NotConnected,
            sel,
            folded: false,
            suspended: false,
            interval: interval.max(MIN_INTERVAL),
            keepalive: keepalive.max(MIN_INTERVAL),
            next_fetch: None,
            next_check: None,
            soft_failures: 0,
            fail_logged: None,
            turn_deferred: false,
        }
    }

    pub fn state(&self) -> &HostState {
        &self.state
    }

    pub fn groups(&self) -> &GroupSelection {
        &self.sel
    }

    fn set(&mut self, s: HostState, fx: &mut Vec<Effect>) {
        if self.state != s {
            self.state = s.clone();
            fx.push(Effect::Report(s));
        }
    }

    /// Fetch at once, keep alive from now.
    fn use_open(&mut self, now: Instant) {
        self.next_fetch = Some(now);
        self.next_check = Some(now + self.keepalive);
    }

    /// Look for a connection once per interval.
    fn watch(&mut self, now: Instant) {
        self.next_fetch = None;
        self.next_check = Some(now + self.interval);
    }

    fn idle(&mut self) {
        self.next_fetch = None;
        self.next_check = None;
    }

    /// At start, with what `Ssh::check` said: an open connection is used;
    /// an `auto` machine queues for its connect; the others wait. The
    /// first effect always reports the state.
    pub fn start(
        &mut self,
        check: Result<Check, &SshError>,
        auto: bool,
        now: Instant,
    ) -> Vec<Effect> {
        let mut fx = Vec::new();
        self.state = match check {
            Ok(Check::Open) => {
                self.use_open(now);
                HostState::Connected
            }
            _ if auto => {
                self.idle();
                fx.push(Effect::RequestTurn);
                HostState::Waiting
            }
            Ok(c) => {
                self.watch(now);
                if c == Check::Stale {
                    fx.push(Effect::RemoveStale);
                }
                HostState::NotConnected
            }
            Err(e) => {
                self.watch(now);
                HostState::Failed(Failure::new(e, false))
            }
        };
        fx.insert(0, Effect::Report(self.state.clone()));
        fx
    }

    /// A command from the consumer.
    pub fn command(&mut self, cmd: HostCmd, now: Instant) -> Vec<Effect> {
        let mut fx = Vec::new();
        match cmd {
            HostCmd::Connect => {
                if self.state.closed() {
                    self.idle();
                    self.set(HostState::Waiting, &mut fx);
                    fx.push(Effect::RequestTurn);
                } else if self.state.open() && !self.state.is_connected() {
                    // Failed with the connection open: try again now.
                    self.next_fetch = Some(now);
                }
            }
            HostCmd::Disconnect => {
                if self.state.open() {
                    fx.push(Effect::Disconnect);
                } else if self.state == HostState::Waiting {
                    fx.push(Effect::ReleaseTurn);
                    self.watch(now);
                    self.set(HostState::NotConnected, &mut fx);
                } else if self.state.closed() {
                    if self.next_check.is_none() {
                        self.watch(now);
                    }
                    self.set(HostState::NotConnected, &mut fx);
                }
            }
            HostCmd::SetGroups(sel) => {
                self.sel = sel;
                if self.state.open() {
                    self.next_fetch = Some(now);
                }
            }
            HostCmd::Folded(f) => {
                if f != self.folded {
                    self.folded = f;
                    if self.state.open() {
                        self.next_fetch = Some(if f {
                            now + fetch_period(&self.state, &self.sel, true, self.interval)
                        } else {
                            now
                        });
                    }
                }
            }
            HostCmd::Suspended(s) => {
                if s != self.suspended {
                    self.suspended = s;
                    if !s && self.state.open() {
                        self.next_fetch = Some(now);
                    }
                    if !s && self.turn_deferred {
                        self.turn_deferred = false;
                        if self.state == HostState::Waiting {
                            fx.push(Effect::RequestTurn);
                        }
                    }
                }
            }
            HostCmd::Refresh => {
                if self.state.open() {
                    self.next_fetch = Some(now);
                } else if self.state.closed() {
                    self.next_check = Some(now);
                }
            }
        }
        fx
    }

    /// The connect turn was granted. While the consumer is suspended (an
    /// attach has the terminal, nobody would see a key-touch request) the
    /// turn is given back and asked for again when it is back.
    ///
    /// Only turns granted after the suspension are given back. A connect
    /// that is already running when it begins runs to its end (up to
    /// `connect_timeout_ms`, waiting for a key touch nobody may see):
    /// cancelling it would cost a second key touch later. A turn that
    /// reached the worker just before [`HostCmd::Suspended`] starts its
    /// connect in the instant the attach begins: for the user the same
    /// case.
    pub fn turn(&mut self, _now: Instant) -> Vec<Effect> {
        let mut fx = Vec::new();
        if self.state == HostState::Waiting && self.suspended {
            self.turn_deferred = true;
            fx.push(Effect::ReleaseTurn);
        } else if self.state == HostState::Waiting {
            self.set(HostState::Connecting, &mut fx);
            fx.push(Effect::Connect);
        } else {
            fx.push(Effect::ReleaseTurn);
        }
        fx
    }

    /// The connect ended. A failure is reported and the machine waits for
    /// the consumer (never a second login by itself).
    pub fn connected(&mut self, r: Result<(), &SshError>, now: Instant) -> Vec<Effect> {
        let mut fx = vec![Effect::ReleaseTurn];
        match r {
            Ok(()) => {
                self.soft_failures = 0;
                self.use_open(now);
                self.set(HostState::Connected, &mut fx);
            }
            Err(e) => {
                self.watch(now);
                self.set(HostState::Failed(Failure::new(e, false)), &mut fx);
            }
        }
        fx
    }

    /// The disconnect ended.
    pub fn disconnected(&mut self, r: Result<(), &SshError>, now: Instant) -> Vec<Effect> {
        let mut fx = Vec::new();
        match r {
            Ok(()) => {
                self.watch(now);
                self.set(HostState::NotConnected, &mut fx);
            }
            Err(e) => fx.push(Effect::DisconnectFailed(e.to_string())),
        }
        fx
    }

    /// A fetch ended (the snapshot itself is the shell's to deliver).
    pub fn fetched(&mut self, r: Result<(), &SshError>, now: Instant) -> Vec<Effect> {
        let mut fx = Vec::new();
        if !self.state.open() {
            return fx;
        }
        self.next_check = Some(now + self.keepalive);
        match r {
            Ok(()) => {
                self.soft_failures = 0;
                self.set(HostState::Connected, &mut fx);
            }
            Err(SshError::NotConnected(_)) => {
                self.watch(now);
                self.set(HostState::Lost, &mut fx);
                return fx;
            }
            Err(e) if permanent(e) => {
                self.soft_failures = 0;
                self.set(HostState::Failed(Failure::new(e, true)), &mut fx);
            }
            Err(e) => {
                self.soft_failures = self.soft_failures.saturating_add(1);
                // Only the first of a row, and not again within the gap: a
                // machine whose fetches fail now and then would otherwise
                // log a line at every other poll (log a change once).
                let log = self.soft_failures == 1
                    && self
                        .fail_logged
                        .is_none_or(|t| now.saturating_duration_since(t) >= FAIL_LOG_GAP);
                if log {
                    self.fail_logged = Some(now);
                }
                fx.push(Effect::FetchFailed {
                    error: e.to_string(),
                    consecutive: self.soft_failures,
                    log,
                });
                if self.soft_failures >= SOFT_FAILURE_LIMIT
                    || matches!(self.state, HostState::Failed(_))
                {
                    self.set(HostState::Failed(Failure::new(e, true)), &mut fx);
                }
            }
        }
        self.next_fetch =
            Some(now + fetch_period(&self.state, &self.sel, self.folded, self.interval));
        fx
    }

    /// A check ended: a keep-alive (open) or a look for a connection
    /// (closed). A check that failed says nothing about the connection.
    pub fn checked(&mut self, r: Result<Check, &SshError>, now: Instant) -> Vec<Effect> {
        let mut fx = Vec::new();
        if self.state.open() {
            self.next_check = Some(now + self.keepalive);
            if matches!(r, Ok(Check::Closed | Check::Stale)) {
                self.watch(now);
                self.set(HostState::Lost, &mut fx);
            }
        } else if self.state.closed() {
            self.next_check = Some(now + self.interval);
            match r {
                Ok(Check::Open) => {
                    self.soft_failures = 0;
                    self.use_open(now);
                    self.set(HostState::Connected, &mut fx);
                }
                // left by a connection killed hard: removed, so that the
                // next look is a file lookup again (not ssh every interval)
                Ok(Check::Stale) => fx.push(Effect::RemoveStale),
                _ => {}
            }
        }
        fx
    }

    /// A stale socket file was removed (`Closed`), a connection has
    /// appeared (`Open`), or the removal did not happen. `Stale`: a connect
    /// of another process holds the machine's lock and removes the file
    /// itself (it may be opening the connection now): the next look after
    /// one interval, as after a removal. An error (a file that cannot be
    /// removed): the next look after [`RETRY_SLOW`], so that such a file is
    /// not checked and tried every interval.
    pub fn stale_removed(&mut self, r: Result<Check, &SshError>, now: Instant) -> Vec<Effect> {
        let mut fx = Vec::new();
        if !self.state.closed() {
            return fx;
        }
        match r {
            Ok(Check::Open) => {
                self.soft_failures = 0;
                self.use_open(now);
                self.set(HostState::Connected, &mut fx);
            }
            Ok(Check::Closed | Check::Stale) => self.next_check = Some(now + self.interval),
            Err(_) => {
                self.next_check = Some(now + RETRY_SLOW.max(self.interval));
            }
        }
        fx
    }

    /// The timed work due at `now`, if any (a fetch before a check).
    pub fn due(&self, now: Instant) -> Option<Work> {
        let at = |t: Option<Instant>| t.is_some_and(|t| t <= now);
        if self.state.open() {
            if !self.suspended && at(self.next_fetch) {
                return Some(Work::Fetch);
            }
            if at(self.next_check) {
                return Some(Work::Check);
            }
        } else if self.state.closed() && at(self.next_check) {
            return Some(Work::Check);
        }
        None
    }

    /// When timed work is next due (`None`: only a command or a turn can
    /// move this machine).
    pub fn deadline(&self) -> Option<Instant> {
        if self.state.open() {
            let fetch = if self.suspended {
                None
            } else {
                self.next_fetch
            };
            [fetch, self.next_check].into_iter().flatten().min()
        } else if self.state.closed() {
            self.next_check
        } else {
            None
        }
    }
}

// ----- connect turns (pure) ----------------------------------------------------

/// Who may connect now: one machine at a time, the others in the order
/// they asked.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Turns {
    holder: Option<usize>,
    queue: VecDeque<usize>,
}

impl Turns {
    /// Ask for the turn: `true` when `who` has it now, else it is queued
    /// (once).
    pub fn request(&mut self, who: usize) -> bool {
        if self.holder == Some(who) {
            return true;
        }
        if self.holder.is_none() && self.queue.is_empty() {
            self.holder = Some(who);
            return true;
        }
        if !self.queue.contains(&who) {
            self.queue.push_back(who);
        }
        false
    }

    /// `who` gives up the turn or leaves the queue. Returns the machine
    /// that has the turn now and must be told.
    pub fn release(&mut self, who: usize) -> Option<usize> {
        if self.holder != Some(who) {
            self.queue.retain(|w| *w != who);
            return None;
        }
        self.holder = self.queue.pop_front();
        self.holder
    }

    pub fn holder(&self) -> Option<usize> {
        self.holder
    }

    pub fn waiting(&self) -> Vec<usize> {
        self.queue.iter().copied().collect()
    }
}

// ----- cache (pure parts) ------------------------------------------------------

/// The chosen groups as the cache file records them (sorted, no
/// duplicates: the same choice in another order is the same).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CacheGroups {
    Nothing,
    All,
    Groups(Vec<String>),
}

impl CacheGroups {
    pub fn of(sel: &GroupSelection) -> CacheGroups {
        match sel {
            GroupSelection::Nothing => CacheGroups::Nothing,
            GroupSelection::All => CacheGroups::All,
            GroupSelection::Groups(l) => {
                let mut l = l.clone();
                l.sort();
                l.dedup();
                CacheGroups::Groups(l)
            }
        }
    }
}

/// One machine's cache file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CacheRecord {
    pub format: u32,
    pub proto: u32,
    pub groups: CacheGroups,
    /// When the snapshot arrived (this machine's clock).
    pub saved_ms: i64,
    /// The clock offset measured with it (ms).
    pub clock_ms: Option<i64>,
    pub snapshot: Snapshot,
}

impl CacheRecord {
    pub fn new(sel: &GroupSelection, fetched: &Fetched) -> CacheRecord {
        CacheRecord {
            format: CACHE_FORMAT,
            proto: api::PROTO,
            groups: CacheGroups::of(sel),
            saved_ms: fetched.received_ms,
            clock_ms: fetched.clock.map(|c| c.offset_ms),
            snapshot: fetched.snapshot.clone(),
        }
    }

    /// The file's bytes.
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// The file's bytes, unless there are more than [`MAX_CACHE_BYTES`]
    /// (then their number).
    pub fn encode_limited(&self) -> Result<Vec<u8>, usize> {
        let b = self.encode();
        if b.len() > MAX_CACHE_BYTES {
            Err(b.len())
        } else {
            Ok(b)
        }
    }

    /// A cache file's record when it is usable for `sel`: this cache
    /// format and snapshot format, the same groups, a snapshot that reads.
    /// Anything else is `None`, never an error.
    pub fn decode(bytes: &[u8], sel: &GroupSelection) -> Option<CacheRecord> {
        let v: serde_json::Value = serde_json::from_slice(bytes).ok()?;
        let num = |v: &serde_json::Value| v.as_u64();
        if v.get("format").and_then(num) != Some(u64::from(CACHE_FORMAT))
            || v.get("proto").and_then(num) != Some(u64::from(api::PROTO))
            || v.pointer("/snapshot/proto").and_then(num) != Some(u64::from(api::PROTO))
        {
            return None;
        }
        let rec: CacheRecord = serde_json::from_value(v).ok()?;
        (rec.groups == CacheGroups::of(sel)).then_some(rec)
    }

    /// What the consumer is given at `now_ms`.
    pub fn cached(self, now_ms: i64) -> Cached {
        let age_ms = u64::try_from(now_ms.saturating_sub(self.saved_ms)).unwrap_or(0);
        Cached {
            snapshot: self.snapshot,
            saved_ms: self.saved_ms,
            age: Duration::from_millis(age_ms),
            clock: self.clock_ms.map(ClockOffset::from_ms),
        }
    }
}

/// A snapshot without what changes on every pass (its clock, how long the
/// pass took, when tmux was asked): what "changed" compares.
pub fn comparable(s: &Snapshot) -> Snapshot {
    let mut s = s.clone();
    s.host.now_ms = 0;
    s.pass_ms = 0.0;
    if let Some(p) = s.panes.as_mut() {
        p.taken_at_ms = 0;
    }
    s
}

/// When a machine's cache file is written: only a good snapshot (no pass
/// error), at most once every gap ([`CACHE_MIN_GAP`] unless set), when it
/// differs from what the file holds or when the file is older than
/// [`CACHE_REFRESH_MS`] (its time is that of the last contact, not of the
/// last change). A record due inside the gap is written when the gap ends,
/// as the newest one by then. At stop ([`CacheWriter::flush`]) the newest
/// record is written when it is newer than the file, also when its content
/// is the same. A write that failed stays due and is tried again after the
/// gap.
#[derive(Debug, Clone)]
pub struct CacheWriter {
    gap: Duration,
    /// The content of the file (comparable), when known.
    on_disk: Option<Snapshot>,
    /// The time of the file's record (`saved_ms`), when known.
    on_disk_ms: Option<i64>,
    /// The last write tried (written or not).
    last_write: Option<Instant>,
    /// The newest good record (for the chosen groups).
    newest: Option<CacheRecord>,
    /// Whether the newest record is to be written once the gap ends.
    due: bool,
}

impl Default for CacheWriter {
    fn default() -> CacheWriter {
        CacheWriter {
            gap: CACHE_MIN_GAP,
            on_disk: None,
            on_disk_ms: None,
            last_write: None,
            newest: None,
            due: false,
        }
    }
}

impl CacheWriter {
    /// `on_disk`: the snapshot the file holds now (its time unknown: at
    /// stop the newest record is written).
    pub fn new(on_disk: Option<&Snapshot>) -> CacheWriter {
        CacheWriter {
            on_disk: on_disk.map(comparable),
            ..CacheWriter::default()
        }
    }

    /// The shortest time between two writes (default [`CACHE_MIN_GAP`], at
    /// least [`CACHE_GAP_FLOOR`]).
    pub fn with_gap(mut self, gap: Duration) -> CacheWriter {
        self.gap = gap.max(CACHE_GAP_FLOOR);
        self
    }

    /// The file holds `rec` (read at start).
    pub fn loaded(&mut self, rec: &CacheRecord) {
        self.on_disk = Some(comparable(&rec.snapshot));
        self.on_disk_ms = Some(rec.saved_ms);
    }

    /// A new snapshot: the record to write now, if any.
    pub fn offer(&mut self, rec: CacheRecord, now: Instant) -> Option<CacheRecord> {
        if rec.snapshot.error.is_some() {
            return None;
        }
        let same = self.on_disk.as_ref() == Some(&comparable(&rec.snapshot));
        let old = self
            .on_disk_ms
            .is_some_and(|t| rec.saved_ms.saturating_sub(t) >= CACHE_REFRESH_MS);
        self.newest = Some(rec.clone());
        if same && !old {
            self.due = false;
            return None;
        }
        if self.last_write.is_some_and(|t| now < t + self.gap) {
            self.due = true;
            return None;
        }
        self.due = false;
        Some(rec)
    }

    /// `rec` was written.
    pub fn written(&mut self, rec: &CacheRecord, now: Instant) {
        self.on_disk = Some(comparable(&rec.snapshot));
        self.on_disk_ms = Some(rec.saved_ms);
        self.last_write = Some(now);
    }

    /// Writing `rec` failed: due again once the gap has ended (as the newest
    /// record by then).
    pub fn failed(&mut self, rec: &CacheRecord, now: Instant) {
        self.last_write = Some(now);
        if self.newest.is_none() {
            self.newest = Some(rec.clone());
        }
        self.due = true;
    }

    /// `rec` is not written at all (too large): nothing due, the next try
    /// not before the gap has ended.
    pub fn skipped(&mut self, now: Instant) {
        self.last_write = Some(now);
        self.due = false;
    }

    /// The record due once its gap has ended.
    pub fn due(&mut self, now: Instant) -> Option<CacheRecord> {
        match self.deadline() {
            Some(t) if t <= now => {
                self.due = false;
                self.newest.clone()
            }
            _ => None,
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        if !self.due {
            return None;
        }
        self.newest.as_ref()?;
        Some(self.last_write.map_or_else(Instant::now, |t| t + self.gap))
    }

    /// When the worker stops, whatever the gap: the newest record, when it
    /// differs from the file or is newer than it.
    pub fn flush(&mut self) -> Option<CacheRecord> {
        let rec = self.newest.take()?;
        self.due = false;
        let differs = self.on_disk.as_ref() != Some(&comparable(&rec.snapshot));
        let newer = self.on_disk_ms.is_none_or(|t| rec.saved_ms > t);
        (differs || newer).then_some(rec)
    }

    /// The chosen groups changed: the file is for other groups now.
    pub fn groups_changed(&mut self) {
        self.on_disk = None;
        self.on_disk_ms = None;
        self.newest = None;
        self.due = false;
    }
}

// ----- the preview helper ------------------------------------------------------

/// The last `lines` lines of remote session `id` with their escape
/// sequences (`session output -n <lines> --escapes -- <id>`, with `--json`
/// so that a chatty login shell cannot mix into the text, and `--` so that
/// an id or title starting with `-` stays a target), over the open
/// connection. Never logs in. The caller limits how often it runs.
pub fn session_output(
    ssh: &Ssh,
    host: &Remote,
    id: &str,
    lines: usize,
) -> Result<String, SshError> {
    let args: Vec<String> = [
        "--json",
        "session",
        "output",
        "-n",
        &lines.to_string(),
        "--escapes",
        "--",
        id,
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let out = ssh.run(host, &args, None, None)?;
    parse_output(host, &out)
}

/// The text of `session output --json`'s answer: the last object that
/// starts on a line of its own and has `lines`; without one, the exit
/// status and stderr say what went wrong.
pub fn parse_output(host: &Remote, out: &Output) -> Result<String, SshError> {
    let text = out.stdout.as_str();
    let starts = text
        .match_indices('{')
        .map(|(i, _)| i)
        .filter(|&i| i == 0 || text.as_bytes()[i - 1] == b'\n');
    let found = starts.rev().find_map(|i| {
        let v: serde_json::Value = serde_json::Deserializer::from_str(&text[i..])
            .into_iter()
            .next()?
            .ok()?;
        let lines = v.get("lines")?.as_array()?;
        Some(
            lines
                .iter()
                .map(|l| l.as_str().unwrap_or_default())
                .collect::<Vec<_>>()
                .join("\n"),
        )
    });
    if let Some(t) = found {
        return Ok(t);
    }
    if out.code == Some(127) {
        return Err(SshError::RemoteMissing {
            host: host.name.clone(),
            bin: host.bin.clone(),
        });
    }
    if let Some(e) = ssh::classify(host, out) {
        return Err(e);
    }
    if !out.success() {
        if let Some(session) = not_running(&out.stderr) {
            return Err(SshError::NotRunning {
                host: host.name.clone(),
                session: ssh::remote_text(session),
            });
        }
        return Err(SshError::failed(&host.name, out.code, &out.stderr));
    }
    Err(SshError::protocol(
        &host.name,
        "no session output in the answer",
    ))
}

/// The session title in the other side's "not running" answer: the last
/// non-empty stderr line is `agent-swarm: session '<title>' is not
/// running` (whatever a login shell printed before it).
fn not_running(stderr: &str) -> Option<&str> {
    let last = stderr.lines().map(str::trim).rfind(|l| !l.is_empty())?;
    last.strip_prefix("agent-swarm: session '")?
        .strip_suffix("' is not running")
}

// ----- the threaded shell ------------------------------------------------------

/// One configured machine as a worker sees it.
#[derive(Debug, Clone)]
pub struct HostSpec {
    pub remote: Remote,
    pub groups: GroupSelection,
    pub connect: ConnectMode,
    pub interval: Duration,
    /// `<cache>/hosts/<name>.json`, or none (no cache).
    pub cache_file: Option<PathBuf>,
}

impl HostSpec {
    pub fn new(name: &str, host: &HostConfig, paths: Option<&Paths>) -> HostSpec {
        HostSpec {
            remote: Remote::new(name, host),
            groups: GroupSelection::from_config(host.groups.as_ref()),
            connect: host.connect,
            interval: Duration::from_millis(host.interval_ms),
            cache_file: paths.map(|p| p.host_cache_file(name)),
        }
    }
}

/// Settings of the workers that the config does not hold (tests set them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostsOptions {
    /// Shortest time between two writes of a machine's cache file
    /// (default [`CACHE_MIN_GAP`], at least [`CACHE_GAP_FLOOR`]).
    pub cache_gap: Duration,
}

impl Default for HostsOptions {
    fn default() -> HostsOptions {
        HostsOptions {
            cache_gap: CACHE_MIN_GAP,
        }
    }
}

/// Remove the temporary files that interrupted writes of `cache_file` left
/// (`.<file name>.tmp-*` next to it, see `util::write_atomic`) when they
/// are older than 10 minutes at `now`: a younger one may belong to a write
/// of another running agent-swarm. Only plain files; errors are ignored.
pub fn remove_old_temp_files(cache_file: &Path, now: SystemTime) {
    let (Some(dir), Some(name)) = (cache_file.parent(), cache_file.file_name()) else {
        return;
    };
    let prefix = format!(".{}.tmp-", name.to_string_lossy());
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let old = meta
            .modified()
            .ok()
            .and_then(|m| now.duration_since(m).ok())
            .is_some_and(|age| age > TEMP_FILE_MAX_AGE);
        if meta.is_file() && old {
            match std::fs::remove_file(&path) {
                Ok(()) => log::info!("hosts: removed the leftover {}", path.display()),
                Err(e) => log::debug!("hosts: removing {} failed: {e}", path.display()),
            }
        }
    }
}

type Sink = Arc<dyn Fn(HostEvent) + Send + Sync>;

enum Msg {
    /// A command and when it was sent.
    Cmd(HostCmd, Instant),
    Turn,
    Stop,
}

struct Shared {
    turns: Mutex<Turns>,
    wake: Vec<Sender<Msg>>,
    /// Set by [`Hosts::stop`]; also the workers' ssh cancel flag.
    stop: Arc<AtomicBool>,
}

impl Shared {
    fn turns(&self) -> std::sync::MutexGuard<'_, Turns> {
        self.turns.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `who` lets go of the turn; the next one is told.
    fn release(&self, who: usize) {
        let next = self.turns().release(who);
        if let Some(n) = next {
            if let Some(tx) = self.wake.get(n) {
                let _ = tx.send(Msg::Turn);
            }
        }
    }

    fn stopping(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }
}

/// The running workers. Dropping it stops them ([`Hosts::stop`]).
pub struct Hosts {
    names: Vec<String>,
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<()>>,
    /// The workers' client: its channels are ended at stop.
    ssh: Ssh,
}

impl std::fmt::Debug for Hosts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Hosts").field("names", &self.names).finish()
    }
}

impl Hosts {
    /// Start one worker per `[hosts.<name>]` of `config` (none: no thread),
    /// with the client of `[ssh]` (sockets under `paths.runtime_dir`) and
    /// the cache under `paths.cache_dir`.
    ///
    /// `sink` receives every event, on the workers' threads. It must not
    /// block (hand the event on, e.g. to an unbounded channel or with
    /// `try_send`) and must not call into this `Hosts` (`send`, `stop`):
    /// a worker inside it is stuck, and [`Hosts::stop`] leaves such a
    /// worker behind after [`STOP_LIMIT`].
    pub fn start(
        config: &Config,
        paths: &Paths,
        sink: impl Fn(HostEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Hosts> {
        Hosts::start_with_options(config, paths, HostsOptions::default(), sink)
    }

    /// [`Hosts::start`] with [`HostsOptions`].
    pub fn start_with_options(
        config: &Config,
        paths: &Paths,
        options: HostsOptions,
        sink: impl Fn(HostEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Hosts> {
        let ssh = Ssh::new(&config.ssh, &paths.runtime_dir);
        let specs = config
            .hosts
            .iter()
            .map(|(name, h)| HostSpec::new(name, h, Some(paths)))
            .collect();
        Hosts::spawn(
            ssh,
            specs,
            keepalive_period(config.ssh.idle_exit_s),
            options,
            Arc::new(sink),
        )
    }

    /// [`Hosts::start`] with explicit parts (the same contract for `sink`).
    /// The workers use `ssh` with a cancel flag of their own (see
    /// [`Ssh::with_cancel`]), which [`Hosts::stop`] sets.
    pub fn start_with(
        ssh: Ssh,
        specs: Vec<HostSpec>,
        keepalive: Duration,
        sink: impl Fn(HostEvent) + Send + Sync + 'static,
    ) -> std::io::Result<Hosts> {
        Hosts::spawn(
            ssh,
            specs,
            keepalive,
            HostsOptions::default(),
            Arc::new(sink),
        )
    }

    fn spawn(
        ssh: Ssh,
        specs: Vec<HostSpec>,
        keepalive: Duration,
        options: HostsOptions,
        sink: Sink,
    ) -> std::io::Result<Hosts> {
        let (senders, receivers): (Vec<_>, Vec<_>) = specs.iter().map(|_| mpsc::channel()).unzip();
        let stop = Arc::new(AtomicBool::new(false));
        let ssh = ssh.with_cancel(Arc::clone(&stop)).with_channel();
        let closer = ssh.clone();
        let shared = Arc::new(Shared {
            turns: Mutex::new(Turns::default()),
            wake: senders,
            stop,
        });
        let mut hosts = Hosts {
            names: specs.iter().map(|s| s.remote.name.clone()).collect(),
            shared: Arc::clone(&shared),
            handles: Vec::new(),
            ssh: closer,
        };
        for (idx, (spec, rx)) in specs.into_iter().zip(receivers).enumerate() {
            let name = spec.remote.name.clone();
            let mut worker = Worker::new(
                idx,
                spec,
                ssh.clone(),
                Arc::clone(&shared),
                Arc::clone(&sink),
                rx,
                keepalive,
            );
            worker.cache = CacheWriter::default().with_gap(options.cache_gap);
            let died = Arc::clone(&sink);
            let died_shared = Arc::clone(&shared);
            let spawned = std::thread::Builder::new()
                .name(format!("{THREAD_PREFIX}{name}"))
                .spawn(move || {
                    let r = panic::catch_unwind(AssertUnwindSafe(move || worker.run()));
                    if let Err(p) = r {
                        let why = p
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| p.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "panic".into());
                        log::error!("hosts: the worker of {name} died: {why}");
                        if !died_shared.stopping() {
                            let _ = panic::catch_unwind(AssertUnwindSafe(|| {
                                died(HostEvent {
                                    host: name.clone(),
                                    kind: HostEventKind::WorkerDied(why),
                                })
                            }));
                        }
                    }
                });
            match spawned {
                Ok(h) => hosts.handles.push(h),
                Err(e) => {
                    hosts.stop_all();
                    return Err(e);
                }
            }
        }
        Ok(hosts)
    }

    /// The machines watched, in config order.
    pub fn names(&self) -> &[String] {
        &self.names
    }

    /// Send `cmd` to `host`'s worker. `false`: no such machine, or its
    /// worker has ended.
    pub fn send(&self, host: &str, cmd: HostCmd) -> bool {
        let Some(i) = self.names.iter().position(|n| n == host) else {
            return false;
        };
        self.shared
            .wake
            .get(i)
            .is_some_and(|tx| tx.send(Msg::Cmd(cmd, Instant::now())).is_ok())
    }

    /// Send `cmd` to every worker (e.g. [`HostCmd::Suspended`]).
    pub fn send_all(&self, cmd: HostCmd) {
        for tx in &self.shared.wake {
            let _ = tx.send(Msg::Cmd(cmd.clone(), Instant::now()));
        }
    }

    /// Stop every worker and wait for them, at most [`STOP_LIMIT`]. Every
    /// ssh call in progress is cancelled at once (its child is ended): a
    /// connect too (a pending key touch is given up), also one that waits
    /// for another process's connect lock, and a fetch. Open connections
    /// stay open (they close by themselves after `idle_exit_s` without
    /// use). A due cache write is done first. A worker still running after
    /// the limit (blocked in the callback, against the contract of
    /// [`Hosts::start`]) is left behind and logged. No event is delivered
    /// after this returns (one whose delivery had begun before may still be
    /// inside the callback).
    ///
    /// Such a worker may still write its machine's newest cache record
    /// after this returns, once the callback lets it go (in a fetch, at a
    /// due write, or in its last flush). Accepted: the write is atomic
    /// (temporary file, sync, rename) and carries the record that would
    /// have been written in time, nothing starts a second `Hosts` on the
    /// same files in one process, and closing the window would need a lock
    /// held over every write that this would have to wait for.
    pub fn stop(mut self) {
        self.stop_all();
    }

    fn stop_all(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for tx in &self.shared.wake {
            let _ = tx.send(Msg::Stop);
        }
        let until = Instant::now() + STOP_LIMIT;
        while self.handles.iter().any(|h| !h.is_finished()) && Instant::now() < until {
            std::thread::sleep(STOP_POLL);
        }
        let mut left = Vec::new();
        for h in self.handles.drain(..) {
            if h.is_finished() {
                let _ = h.join();
            } else {
                left.push(h.thread().name().unwrap_or("?").to_string());
            }
        }
        if !left.is_empty() {
            // (They may still write their newest cache record later: see
            // `stop`.)
            log::warn!(
                "hosts: stopping: {} still running after {} s (blocked in the event callback?); left behind",
                left.join(", "),
                STOP_LIMIT.as_secs()
            );
        }
        // The channels of this process (the `api serve` on each machine
        // sees its stdin end and exits).
        self.ssh.close_channels();
    }
}

impl Drop for Hosts {
    fn drop(&mut self) {
        if !self.handles.is_empty() {
            self.stop_all();
        }
    }
}

struct Worker {
    idx: usize,
    spec: HostSpec,
    machine: Machine,
    ssh: Ssh,
    shared: Arc<Shared>,
    sink: Sink,
    rx: Receiver<Msg>,
    cache: CacheWriter,
    /// When the last connect attempt ended: a connect command sent before
    /// then was meant for that attempt (it waited in the channel while the
    /// worker was inside the connect) and starts no other login.
    connect_ended: Option<Instant>,
    /// The cache file could not be written (logged once until it works).
    cache_failing: bool,
    /// A snapshot too large to cache was logged (once per run).
    cache_too_big_logged: bool,
    /// Removing a stale socket file failed (logged once until it works).
    stale_failing: bool,
}

/// Gives the connect turn back however the worker ends (a panic too).
struct TurnGuard<'a> {
    shared: &'a Shared,
    idx: usize,
}

impl Drop for TurnGuard<'_> {
    fn drop(&mut self) {
        self.shared.release(self.idx);
    }
}

impl Worker {
    fn new(
        idx: usize,
        spec: HostSpec,
        ssh: Ssh,
        shared: Arc<Shared>,
        sink: Sink,
        rx: Receiver<Msg>,
        keepalive: Duration,
    ) -> Worker {
        Worker {
            idx,
            machine: Machine::new(spec.groups.clone(), spec.interval, keepalive),
            spec,
            ssh,
            shared,
            sink,
            rx,
            cache: CacheWriter::default(),
            connect_ended: None,
            cache_failing: false,
            cache_too_big_logged: false,
            stale_failing: false,
        }
    }

    fn stopping(&self) -> bool {
        self.shared.stopping()
    }

    /// Whether `e` is a cancel. Only [`Hosts::stop`] cancels: the worker is
    /// ending and the call did not fail, so it is logged at debug level
    /// only, and the caller returns without changing the machine or the
    /// cache (the connect turn is given back by the worker's guard).
    fn given_up(&self, e: &SshError) -> bool {
        if !matches!(e, SshError::Cancelled { .. }) {
            return false;
        }
        log::debug!("hosts: {}: {e}", self.spec.remote.name);
        true
    }

    /// Tell the consumer; nothing once a stop has begun (a connect the
    /// stop ended is not news).
    fn emit(&self, kind: HostEventKind) {
        if self.stopping() {
            return;
        }
        (self.sink)(HostEvent {
            host: self.spec.remote.name.clone(),
            kind,
        });
    }

    fn run(mut self) {
        let shared = Arc::clone(&self.shared);
        let _turn = TurnGuard {
            shared: &shared,
            idx: self.idx,
        };
        if let Some(file) = &self.spec.cache_file {
            remove_old_temp_files(file, SystemTime::now());
        }
        self.load_cache();
        let check = self.ssh.check(&self.spec.remote);
        // A stop during this first look is not a failure of the machine
        // (W3): nothing to report, nothing to flush.
        if check.as_ref().err().is_some_and(|e| self.given_up(e)) {
            return;
        }
        let auto = self.spec.connect == ConnectMode::Auto;
        let fx = self
            .machine
            .start(check.as_ref().copied(), auto, Instant::now());
        self.apply(fx);
        while !self.stopping() {
            while let Some(work) = self.machine.due(Instant::now()) {
                if self.stopping() {
                    break;
                }
                match work {
                    Work::Fetch => self.fetch(),
                    Work::Check => self.check(),
                }
            }
            if let Some(rec) = self.cache.due(Instant::now()) {
                self.write_cache(&rec);
            }
            let deadline = [self.machine.deadline(), self.cache.deadline()]
                .into_iter()
                .flatten()
                .min();
            let msg = match deadline {
                Some(t) => self
                    .rx
                    .recv_timeout(t.saturating_duration_since(Instant::now())),
                None => self.rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
            };
            match msg {
                Err(RecvTimeoutError::Timeout) => continue,
                Ok(Msg::Stop) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(m) => self.handle(m),
            }
        }
        if let Some(rec) = self.cache.flush() {
            self.write_cache(&rec);
        }
    }

    /// A message from the consumer or from the connect turns.
    fn handle(&mut self, msg: Msg) {
        let now = Instant::now();
        let fx = match msg {
            Msg::Stop => return,
            // Only while this worker holds the turn: a turn message can
            // wait in the channel while the turn was given up and passed
            // on (a disconnect handled before it).
            Msg::Turn => {
                if self.shared.turns().holder() != Some(self.idx) {
                    log::debug!(
                        "hosts: {}: a turn message for a turn no longer held",
                        self.spec.remote.name
                    );
                    return;
                }
                self.machine.turn(now)
            }
            Msg::Cmd(HostCmd::Connect, sent) if self.connect_ended.is_some_and(|t| sent < t) => {
                log::debug!(
                    "hosts: {}: a connect sent during the last attempt; dropped",
                    self.spec.remote.name
                );
                return;
            }
            Msg::Cmd(cmd, _) => {
                if let HostCmd::SetGroups(sel) = &cmd {
                    if CacheGroups::of(sel) != CacheGroups::of(self.machine.groups()) {
                        self.cache.groups_changed();
                    }
                }
                self.machine.command(cmd, now)
            }
        };
        self.apply(fx);
    }

    /// Carry out effects (a connect or disconnect blocks here; their
    /// results feed the machine at once).
    fn apply(&mut self, fx: Vec<Effect>) {
        let mut queue: VecDeque<Effect> = fx.into();
        while let Some(e) = queue.pop_front() {
            match e {
                Effect::Report(s) => {
                    log::info!("hosts: {}: {}", self.spec.remote.name, describe(&s));
                    self.emit(HostEventKind::State(s));
                }
                Effect::RequestTurn => {
                    let granted = self.shared.turns().request(self.idx);
                    if granted {
                        queue.extend(self.machine.turn(Instant::now()));
                    }
                }
                Effect::ReleaseTurn => self.shared.release(self.idx),
                Effect::Connect => {
                    if self.stopping() {
                        return;
                    }
                    let r = self.ssh.connect(&self.spec.remote, false).map(|_| ());
                    if r.as_ref().err().is_some_and(|e| self.given_up(e)) {
                        return;
                    }
                    let now = Instant::now();
                    self.connect_ended = Some(now);
                    queue.extend(self.machine.connected(r.as_ref().copied(), now));
                }
                Effect::Disconnect => {
                    let r = self.ssh.disconnect(&self.spec.remote).map(|_| ());
                    if r.as_ref().err().is_some_and(|e| self.given_up(e)) {
                        return;
                    }
                    queue.extend(
                        self.machine
                            .disconnected(r.as_ref().copied(), Instant::now()),
                    );
                }
                Effect::RemoveStale => {
                    let r = self.ssh.remove_stale(&self.spec.remote);
                    if r.as_ref().err().is_some_and(|e| self.given_up(e)) {
                        return;
                    }
                    let name = &self.spec.remote.name;
                    match &r {
                        Ok(Check::Closed) => {
                            log::info!("hosts: {name}: removed a stale control socket");
                            self.stale_failing = false;
                        }
                        Ok(Check::Stale) => {
                            log::debug!("hosts: {name}: stale control socket left to a connect");
                        }
                        Ok(Check::Open) => self.stale_failing = false,
                        Err(e) => {
                            if !self.stale_failing {
                                log::warn!(
                                    "hosts: {name}: removing a stale control socket failed: {e}"
                                );
                            }
                            self.stale_failing = true;
                        }
                    }
                    queue.extend(
                        self.machine
                            .stale_removed(r.as_ref().copied(), Instant::now()),
                    );
                }
                Effect::FetchFailed {
                    error,
                    consecutive,
                    log: loud,
                } => {
                    let name = &self.spec.remote.name;
                    if loud {
                        log::warn!("hosts: {name}: fetch failed: {error}");
                    } else {
                        log::debug!(
                            "hosts: {name}: fetch failed ({consecutive} in a row): {error}"
                        );
                    }
                    self.emit(HostEventKind::FetchFailed { error, consecutive });
                }
                Effect::DisconnectFailed(e) => {
                    log::warn!("hosts: {}: disconnect failed: {e}", self.spec.remote.name);
                    self.emit(HostEventKind::DisconnectFailed(e));
                }
            }
        }
    }

    fn fetch(&mut self) {
        let sel = self.machine.groups().clone();
        let start = Instant::now();
        let sent_ms = util::now_ms();
        let r = api::fetch(&self.ssh, &self.spec.remote, &sel);
        let call = start.elapsed();
        let received_ms = util::now_ms();
        perf::record("hosts.fetch", call);
        let now = Instant::now();
        match r {
            Ok(snapshot) => {
                let fx = self.machine.fetched(Ok(()), now);
                self.apply(fx);
                let pass =
                    Duration::try_from_secs_f64(snapshot.pass_ms / 1000.0).unwrap_or_default();
                let fetched = Fetched {
                    clock: ClockOffset::estimate_with_pass(
                        sent_ms,
                        received_ms,
                        snapshot.host.now_ms,
                        snapshot.pass_ms,
                    ),
                    rtt: call.saturating_sub(pass),
                    call,
                    received_ms,
                    groups: sel.clone(),
                    snapshot,
                };
                if self.spec.cache_file.is_some() {
                    if let Some(rec) = self.cache.offer(CacheRecord::new(&sel, &fetched), now) {
                        self.write_cache(&rec);
                    }
                }
                self.emit(HostEventKind::Snapshot(Box::new(fetched)));
            }
            Err(e) => {
                if self.given_up(&e) {
                    return;
                }
                let fx = self.machine.fetched(Err(&e), now);
                self.apply(fx);
            }
        }
    }

    fn check(&mut self) {
        let r = self.ssh.check(&self.spec.remote);
        let fx = self.machine.checked(r.as_ref().copied(), Instant::now());
        self.apply(fx);
    }

    /// Deliver the cache file's snapshot, when it is usable.
    fn load_cache(&mut self) {
        let Some(path) = &self.spec.cache_file else {
            return;
        };
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let Some(rec) = CacheRecord::decode(&bytes, &self.spec.groups) else {
            log::debug!("hosts: ignoring the cache file {}", path.display());
            return;
        };
        self.cache.loaded(&rec);
        let cached = rec.cached(util::now_ms());
        self.emit(HostEventKind::Cached(Box::new(cached)));
    }

    /// Write `rec` to the cache file. A failure is logged once (until a
    /// write works again) and the record stays due; a record too large is
    /// not written (logged once per run).
    fn write_cache(&mut self, rec: &CacheRecord) {
        let Some(path) = &self.spec.cache_file else {
            return;
        };
        let now = Instant::now();
        let bytes = match rec.encode_limited() {
            Ok(b) => b,
            Err(n) => {
                if !self.cache_too_big_logged {
                    log::warn!(
                        "hosts: {}: the snapshot is {n} bytes, more than {} MiB; not cached",
                        self.spec.remote.name,
                        MAX_CACHE_BYTES >> 20
                    );
                    self.cache_too_big_logged = true;
                }
                self.cache.skipped(now);
                return;
            }
        };
        match util::write_atomic(path, &bytes) {
            Ok(()) => {
                if self.cache_failing {
                    log::info!("hosts: {} written again", path.display());
                    self.cache_failing = false;
                }
                self.cache.written(rec, now);
            }
            Err(e) => {
                if !self.cache_failing {
                    log::warn!("hosts: writing {} failed: {e}", path.display());
                    self.cache_failing = true;
                }
                self.cache.failed(rec, now);
            }
        }
    }
}

fn describe(s: &HostState) -> String {
    match s {
        HostState::Failed(f) => format!("{} ({})", f.problem.label(), f.detail),
        s => s.label().to_string(),
    }
}

#[cfg(test)]
mod tests;
