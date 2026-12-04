//! Why a session ended: classification of a launch's end into a cause, and
//! the record kept for it (`session_deaths`).
//!
//! Everything here is pure. The status pass gathers the facts (the dead
//! pane's exit status / signal / time from the one `list-panes` call, or the
//! fact that the tmux session or the whole server is gone), [`classify`]
//! turns them into a [`Verdict`], and the pass stores it in the same
//! compare-and-set transaction that changes the session's status.
//!
//! Causes:
//!
//! | cause | when | status |
//! |---|---|---|
//! | `clean_exit` | the program exited with status 0 | `stopped` |
//! | `exit_code` | the program exited with a non-zero status | `error` |
//! | `signal` | the program was killed by a signal (SIGKILL: OOM killer, systemd-oomd or `kill -9`) | `error` |
//! | `session_gone` | the tmux session vanished while its server kept running (`kill-session`, closed window) | `stopped` |
//! | `server_gone` | the tmux server the session ran on exited or was killed | `stopped` |
//! | `host_rebooted` | the host rebooted since the launch (boot id changed) | `stopped` |
//! | `launch_failed` | creating the tmux session failed | `error` |

use serde::Serialize;

use crate::core::model::Status;
use crate::core::util::{format_duration_ms, signal_name};

/// A launch that ends this soon after it started "died fast".
pub const FAST_DEATH_MS: i64 = 15_000;

/// Death records kept per session (oldest are pruned).
pub const KEEP_PER_SESSION: i64 = 20;

/// Lines of pane output kept with a death.
pub const TAIL_LINES: usize = 40;

/// How far a death time may lie before the launch's start and still be
/// rounding (tmux's `pane_dead_time` has 1 s resolution), not a clock that
/// was stepped back.
const ROUNDING_MS: i64 = 1_000;

/// Why a launch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Cause {
    CleanExit,
    ExitCode,
    Signal,
    SessionGone,
    ServerGone,
    HostRebooted,
    LaunchFailed,
}

impl Cause {
    pub const ALL: [Cause; 7] = [
        Cause::CleanExit,
        Cause::ExitCode,
        Cause::Signal,
        Cause::SessionGone,
        Cause::ServerGone,
        Cause::HostRebooted,
        Cause::LaunchFailed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Cause::CleanExit => "clean_exit",
            Cause::ExitCode => "exit_code",
            Cause::Signal => "signal",
            Cause::SessionGone => "session_gone",
            Cause::ServerGone => "server_gone",
            Cause::HostRebooted => "host_rebooted",
            Cause::LaunchFailed => "launch_failed",
        }
    }

    pub fn parse(s: &str) -> Option<Cause> {
        Cause::ALL.iter().copied().find(|c| c.as_str() == s)
    }

    /// Human label used in `doctor`.
    pub fn label(self) -> &'static str {
        match self {
            Cause::CleanExit => "clean exit",
            Cause::ExitCode => "non-zero exit",
            Cause::Signal => "killed by a signal",
            Cause::SessionGone => "tmux session gone",
            Cause::ServerGone => "tmux server exited",
            Cause::HostRebooted => "host rebooted",
            Cause::LaunchFailed => "launch failed",
        }
    }

    /// Whether this end was intended (the session should not be revived).
    pub fn is_clean(self) -> bool {
        self == Cause::CleanExit
    }
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for Cause {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for Cause {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Cause::parse(&s).ok_or_else(|| serde::de::Error::custom(format!("unknown cause '{s}'")))
    }
}

/// How the launch's tmux pane ended, as observed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneEnd {
    /// The program exited and tmux kept the dead pane (`remain-on-exit`).
    Exited {
        status: Option<i32>,
        signal: Option<i32>,
        /// `pane_dead_time`, unix seconds.
        dead_time_s: Option<i64>,
    },
    /// The tmux session is gone.
    Missing {
        server_running: bool,
        /// `start_time` of the server running now, unix seconds.
        server_start_s: Option<i64>,
        /// Other sessions of the same server vanished in the same pass
        /// ("all sessions vanished at once"). When the server is gone but
        /// this was its only session, the session most likely ended and
        /// the server exited with it (tmux `exit-empty`).
        with_others: bool,
    },
    /// Creating the tmux session failed.
    LaunchFailed { error: String },
}

/// What was recorded about the launch when it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LaunchFacts<'a> {
    /// ms
    pub started_at: Option<i64>,
    pub boot_id: Option<&'a str>,
    /// tmux `start_time` of the server the launch ran on, unix seconds.
    pub server_start_s: Option<i64>,
}

/// The classified end of a launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    pub cause: Cause,
    pub exit_status: Option<i32>,
    pub exit_signal: Option<i32>,
    /// When it died (ms), when known exactly.
    pub died_at: Option<i64>,
    /// How long it ran, when known exactly.
    pub uptime_ms: Option<i64>,
    /// It ended less than [`FAST_DEATH_MS`] after it started.
    pub fast: bool,
    /// The session status this end leads to.
    pub status: Status,
    /// `status_detail` for the session row (short, stable wording).
    pub detail: String,
    /// One line for humans: detail plus how long it ran.
    pub summary: String,
    /// The session stays meant to be running (`recover` brings it back).
    /// False for a clean exit; the status pass also clears it for a shell
    /// that exited on its own (see [`Verdict::ended_by_user`]).
    pub keep_desired: bool,
}

impl Verdict {
    /// Whether `desired_running` survives this end: a clean exit (or an exit
    /// the user asked for, [`Verdict::ended_by_user`]) clears it; every
    /// other end keeps it so `recover` can bring the session back.
    pub fn keeps_desired_running(&self) -> bool {
        self.keep_desired
    }

    /// A shell that exits by itself was closed by its user (`exit`, Ctrl-D),
    /// whatever its status (the status of the last command): not meant to be
    /// running any more. A signal is not that.
    pub fn ended_by_user(mut self) -> Verdict {
        if self.cause == Cause::ExitCode && self.exit_status.is_some() {
            self.keep_desired = false;
        }
        self
    }
}

fn signal_detail(sig: i32) -> String {
    let name = signal_name(sig);
    if sig == 9 {
        format!("killed by {name} (OOM killer, systemd-oomd or kill -9)")
    } else {
        format!("killed by {name}")
    }
}

/// Classify how a launch ended. `current_boot` is this boot's id; `now` ms.
pub fn classify(
    end: &PaneEnd,
    launch: &LaunchFacts<'_>,
    current_boot: Option<&str>,
    now: i64,
) -> Verdict {
    let started = launch.started_at;
    let mut note: Option<&str> = None;
    let (cause, exit_status, exit_signal, died_at, detail) = match end {
        PaneEnd::Exited {
            status,
            signal,
            dead_time_s,
        } => {
            let died = dead_time_s.map(|s| s * 1000).unwrap_or(now);
            match (signal, status) {
                (Some(sig), _) => (
                    Cause::Signal,
                    None,
                    Some(*sig),
                    Some(died),
                    signal_detail(*sig),
                ),
                (None, Some(0)) => (
                    Cause::CleanExit,
                    Some(0),
                    None,
                    Some(died),
                    "process exited cleanly".to_string(),
                ),
                (None, Some(code)) => (
                    Cause::ExitCode,
                    Some(*code),
                    None,
                    Some(died),
                    format!("process exited with status {code}"),
                ),
                (None, None) => (
                    Cause::ExitCode,
                    None,
                    None,
                    Some(died),
                    "process exited (no exit status)".to_string(),
                ),
            }
        }
        PaneEnd::Missing {
            server_running,
            server_start_s,
            with_others,
        } => {
            let rebooted = matches!((launch.boot_id, current_boot), (Some(a), Some(b)) if a != b);
            let server_replaced = match launch.server_start_s {
                Some(a) => !server_running || *server_start_s != Some(a),
                // Older rows: a server that started after the launch is
                // not the one the session ran on.
                None => {
                    !server_running
                        || matches!((server_start_s, started), (Some(s), Some(t)) if s * 1000 > t + 1_000)
                }
            };
            if rebooted {
                (
                    Cause::HostRebooted,
                    None,
                    None,
                    None,
                    "host rebooted".to_string(),
                )
            } else if server_replaced && *with_others {
                (
                    Cause::ServerGone,
                    None,
                    None,
                    None,
                    "tmux server exited".to_string(),
                )
            } else {
                if server_replaced {
                    note = Some(" (it was the server's only session; the server exited too)");
                }
                (
                    Cause::SessionGone,
                    None,
                    None,
                    None,
                    "tmux session gone".to_string(),
                )
            }
        }
        PaneEnd::LaunchFailed { error } => (
            Cause::LaunchFailed,
            None,
            None,
            Some(now),
            format!("launch failed: {error}"),
        ),
    };
    // tmux reports the exit time in whole seconds, so a death up to 1 s
    // "before" the start is rounding. Anything earlier means the clock was
    // stepped back between the launch and now: the uptime is unknown (never
    // 0, never "fast").
    let elapsed = |from: i64, to: i64| -> Option<i64> {
        let d = to - from;
        (d >= -ROUNDING_MS).then_some(d.max(0))
    };
    let uptime_ms = match (cause, started, died_at) {
        (Cause::LaunchFailed, _, _) => Some(0),
        (_, Some(s), Some(d)) => elapsed(s, d),
        _ => None,
    };
    // Without an exact death time, the time since the launch bounds the
    // uptime from above: still "fast" when that bound is short.
    let bound = match (uptime_ms, died_at) {
        (Some(u), _) => Some(u),
        // a death time long before the start: nothing is known
        (None, Some(_)) => None,
        (None, None) => started.and_then(|s| elapsed(s, now)),
    };
    let fast = cause == Cause::LaunchFailed || bound.is_some_and(|u| u < FAST_DEATH_MS);
    let status = match cause {
        Cause::ExitCode | Cause::Signal | Cause::LaunchFailed => Status::Error,
        Cause::CleanExit | Cause::SessionGone | Cause::ServerGone | Cause::HostRebooted => {
            Status::Stopped
        }
    };
    let mut summary = detail.clone();
    if let Some(n) = note {
        summary.push_str(n);
    }
    match (uptime_ms, bound) {
        (Some(u), _) if cause != Cause::LaunchFailed => {
            // tmux reports the exit time in whole seconds
            if u < 1_000 {
                summary.push_str(" within a second");
            } else {
                summary.push_str(&format!(" after {}", format_duration_ms(u)));
            }
        }
        (None, Some(b)) if fast => {
            summary.push_str(&format!(" within {} of the start", format_duration_ms(b)));
        }
        _ => {}
    }
    if fast {
        summary.push_str(" (fast)");
    }
    Verdict {
        cause,
        exit_status,
        exit_signal,
        died_at,
        uptime_ms,
        fast,
        status,
        detail,
        summary,
        keep_desired: !cause.is_clean(),
    }
}

/// One stored death (a row of `session_deaths`).
#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct DeathRecord {
    #[serde(default)]
    pub id: i64,
    pub session_id: String,
    #[serde(default)]
    pub launch_gen: i64,
    pub cause: Cause,
    pub exit_status: Option<i32>,
    pub exit_signal: Option<i32>,
    pub started_at: Option<i64>,
    pub died_at: Option<i64>,
    #[serde(default)]
    pub detected_at: i64,
    pub uptime_ms: Option<i64>,
    #[serde(default)]
    pub fast: bool,
    #[serde(default)]
    pub summary: String,
    /// Last lines of the pane (None when not captured, e.g. server gone).
    pub tail: Option<String>,
    /// The pane's systemd unit, when known.
    pub unit: Option<String>,
    /// The tmux server's systemd unit, when known.
    pub server_unit: Option<String>,
}

impl DeathRecord {
    /// When it happened: the exact death time, or when it was noticed.
    pub fn at(&self) -> i64 {
        self.died_at.unwrap_or(self.detected_at)
    }

    /// A few words for the `list` REASON column.
    pub fn short_label(&self) -> String {
        let base = match self.cause {
            Cause::CleanExit => "clean exit".to_string(),
            Cause::ExitCode => match self.exit_status {
                Some(c) => format!("exit {c}"),
                None => "exited".to_string(),
            },
            Cause::Signal => self
                .exit_signal
                .map(signal_name)
                .unwrap_or_else(|| "signal".to_string()),
            Cause::SessionGone => "session gone".to_string(),
            Cause::ServerGone => "server exit".to_string(),
            Cause::HostRebooted => "reboot".to_string(),
            Cause::LaunchFailed => "launch failed".to_string(),
        };
        if self.fast && self.cause != Cause::LaunchFailed {
            format!("{base}, fast")
        } else {
            base
        }
    }
}

/// Number of consecutive fast deaths at the end of `deaths` (newest first),
/// counting only deaths of consecutive launches: a launch that ended
/// another way (stopped by the user, restarted) breaks the chain.
pub fn consecutive_fast_deaths(deaths: &[DeathRecord], current_gen: i64) -> usize {
    let mut expected = current_gen;
    let mut n = 0;
    for d in deaths {
        if d.launch_gen != expected || !d.fast {
            break;
        }
        n += 1;
        expected -= 1;
    }
    n
}

/// Clean a captured pane tail: drop the trailing "pane exited" banner tmux
/// draws into dead panes and trailing blank lines; keep the last `max` lines.
pub fn clean_tail(text: &str, max: usize) -> String {
    let mut lines: Vec<&str> = text.lines().collect();
    while lines.last().is_some_and(|l| {
        let t = l.trim();
        t.is_empty()
            || t.starts_with("Pane is dead")
            || t.starts_with(crate::core::tmux::DEAD_BANNER)
    }) {
        lines.pop();
    }
    let skip = lines.len().saturating_sub(max);
    lines[skip..].join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000_000;

    fn launch(started_ago_ms: i64) -> LaunchFacts<'static> {
        LaunchFacts {
            started_at: Some(NOW - started_ago_ms),
            boot_id: Some("boot-a"),
            server_start_s: Some((NOW - 3_600_000) / 1000),
        }
    }

    fn exited(status: Option<i32>, signal: Option<i32>, ago_ms: i64) -> PaneEnd {
        PaneEnd::Exited {
            status,
            signal,
            dead_time_s: Some((NOW - ago_ms) / 1000),
        }
    }

    /// tmux's death time has 1 s resolution: a death "before" the start by
    /// less than a second is rounding (fast, uptime 0); by more, the clock
    /// was stepped back (unknown uptime, never fast).
    #[test]
    fn rounding_versus_a_clock_stepped_back() {
        let started = NOW - 300; // 0.3 s into the second NOW / 1000
        let facts = LaunchFacts {
            started_at: Some(started),
            ..LaunchFacts::default()
        };
        let same_second = PaneEnd::Exited {
            status: Some(1),
            signal: None,
            dead_time_s: Some(started / 1000),
        };
        let v = classify(&same_second, &facts, None, NOW);
        assert_eq!(v.uptime_ms, Some(0));
        assert!(v.fast);
        let long_before = PaneEnd::Exited {
            status: Some(1),
            signal: None,
            dead_time_s: Some((started - 60_000) / 1000),
        };
        let v = classify(&long_before, &facts, None, NOW - 60_000);
        assert_eq!(v.uptime_ms, None);
        assert!(!v.fast, "{v:?}");
        assert!(!v.summary.contains("fast"), "{}", v.summary);
        // a vanished session noticed "before" its start
        let missing = PaneEnd::Missing {
            server_running: true,
            server_start_s: None,
            with_others: false,
        };
        assert!(!classify(&missing, &facts, None, started - 60_000).fast);
        assert!(classify(&missing, &facts, None, started + 2_000).fast);
    }

    #[test]
    fn exits_and_signals() {
        let v = classify(
            &exited(Some(0), None, 0),
            &launch(7_200_000),
            Some("boot-a"),
            NOW,
        );
        assert_eq!(v.cause, Cause::CleanExit);
        assert_eq!(v.status, Status::Stopped);
        assert!(!v.fast);
        assert!(!v.keeps_desired_running());
        assert_eq!(v.summary, "process exited cleanly after 2h 00m");

        let v = classify(
            &exited(Some(3), None, 0),
            &launch(4_000),
            Some("boot-a"),
            NOW,
        );
        assert_eq!(v.cause, Cause::ExitCode);
        assert_eq!(v.status, Status::Error);
        assert_eq!(v.detail, "process exited with status 3");
        assert_eq!(v.exit_status, Some(3));
        assert!(v.fast);
        assert!(v.keeps_desired_running());
        assert_eq!(v.summary, "process exited with status 3 after 4s (fast)");

        let v = classify(
            &exited(None, Some(9), 0),
            &launch(60_000),
            Some("boot-a"),
            NOW,
        );
        assert_eq!(v.cause, Cause::Signal);
        assert_eq!(v.exit_signal, Some(9));
        assert_eq!(v.status, Status::Error);
        assert!(v.detail.contains("SIGKILL"), "{}", v.detail);
        assert!(v.detail.contains("OOM"), "{}", v.detail);
        assert!(!v.fast);
        assert_eq!(v.uptime_ms, Some(60_000));

        let v = classify(&exited(None, Some(15), 0), &launch(60_000), None, NOW);
        assert_eq!(v.detail, "killed by SIGTERM");
    }

    #[test]
    fn fast_threshold_is_exclusive() {
        let v = classify(&exited(Some(1), None, 0), &launch(FAST_DEATH_MS), None, NOW);
        assert!(!v.fast);
        let v = classify(
            &exited(Some(1), None, 0),
            &launch(FAST_DEATH_MS - 1_000),
            None,
            NOW,
        );
        assert!(v.fast);
        // unknown start: never fast
        let v = classify(
            &exited(Some(1), None, 0),
            &LaunchFacts::default(),
            None,
            NOW,
        );
        assert!(!v.fast);
        assert_eq!(v.uptime_ms, None);
    }

    #[test]
    fn missing_sessions() {
        let l = launch(600_000);
        let same_server = PaneEnd::Missing {
            server_running: true,
            server_start_s: l.server_start_s,
            with_others: false,
        };
        let v = classify(&same_server, &l, Some("boot-a"), NOW);
        assert_eq!(v.cause, Cause::SessionGone);
        assert_eq!(v.detail, "tmux session gone");
        assert_eq!(v.status, Status::Stopped);
        assert!(v.keeps_desired_running());
        assert_eq!(v.died_at, None);

        let no_server = PaneEnd::Missing {
            server_running: false,
            server_start_s: None,
            with_others: true,
        };
        assert_eq!(
            classify(&no_server, &l, Some("boot-a"), NOW).cause,
            Cause::ServerGone
        );
        // the server's only session: the session ended, the server with it
        let alone = PaneEnd::Missing {
            server_running: false,
            server_start_s: None,
            with_others: false,
        };
        let v = classify(&alone, &l, Some("boot-a"), NOW);
        assert_eq!(v.cause, Cause::SessionGone);
        assert!(v.summary.contains("only session"), "{}", v.summary);
        // a different server is running now
        let new_server = PaneEnd::Missing {
            server_running: true,
            server_start_s: Some(NOW / 1000 - 5),
            with_others: true,
        };
        let v = classify(&new_server, &l, Some("boot-a"), NOW);
        assert_eq!(v.cause, Cause::ServerGone);
        assert_eq!(v.detail, "tmux server exited");
        // the boot id changed: a reboot, whatever the server says
        let v = classify(&new_server, &l, Some("boot-b"), NOW);
        assert_eq!(v.cause, Cause::HostRebooted);
        assert_eq!(v.detail, "host rebooted");
        // legacy rows without server facts
        let legacy = LaunchFacts {
            started_at: Some(NOW - 600_000),
            boot_id: None,
            server_start_s: None,
        };
        assert_eq!(
            classify(&new_server, &legacy, Some("x"), NOW).cause,
            Cause::ServerGone
        );
        assert_eq!(
            classify(&same_server, &legacy, Some("x"), NOW).cause,
            Cause::SessionGone
        );
        assert_eq!(
            classify(&same_server, &LaunchFacts::default(), None, NOW).cause,
            Cause::SessionGone
        );
    }

    #[test]
    fn a_session_gone_soon_after_its_start_is_fast() {
        let l = launch(3_000);
        let v = classify(
            &PaneEnd::Missing {
                server_running: true,
                server_start_s: l.server_start_s,
                with_others: false,
            },
            &l,
            Some("boot-a"),
            NOW,
        );
        assert!(v.fast);
        assert_eq!(v.uptime_ms, None);
        assert_eq!(v.summary, "tmux session gone within 3s of the start (fast)");
    }

    #[test]
    fn launch_failures_count_as_fast() {
        let v = classify(
            &PaneEnd::LaunchFailed {
                error: "boom".into(),
            },
            &launch(0),
            None,
            NOW,
        );
        assert_eq!(v.cause, Cause::LaunchFailed);
        assert_eq!(v.status, Status::Error);
        assert!(v.fast);
        assert_eq!(v.detail, "launch failed: boom");
        assert_eq!(v.summary, "launch failed: boom (fast)");
    }

    fn rec(g: i64, fast: bool) -> DeathRecord {
        DeathRecord {
            id: g,
            session_id: "s".into(),
            launch_gen: g,
            cause: Cause::ExitCode,
            exit_status: Some(1),
            exit_signal: None,
            started_at: None,
            died_at: None,
            detected_at: 0,
            uptime_ms: None,
            fast,
            summary: String::new(),
            tail: None,
            unit: None,
            server_unit: None,
        }
    }

    #[test]
    fn fast_death_chains_need_consecutive_launches() {
        assert_eq!(consecutive_fast_deaths(&[], 3), 0);
        assert_eq!(consecutive_fast_deaths(&[rec(3, true), rec(2, true)], 3), 2);
        assert_eq!(
            consecutive_fast_deaths(&[rec(3, true), rec(2, false)], 3),
            1
        );
        // gen 2 was stopped by the user (no record): the chain breaks
        assert_eq!(consecutive_fast_deaths(&[rec(3, true), rec(1, true)], 3), 1);
        // the newest record is for an older launch (current one still open)
        assert_eq!(consecutive_fast_deaths(&[rec(2, true), rec(1, true)], 3), 0);
        assert_eq!(rec(3, true).short_label(), "exit 1, fast");
    }

    #[test]
    fn tails_lose_the_dead_banner() {
        let t = "a\nb\n\n[agent-swarm] pane exited (status 0)\n\n";
        assert_eq!(clean_tail(t, 40), "a\nb");
        let t = "x\nPane is dead (status 3, Mon)\n";
        assert_eq!(clean_tail(t, 40), "x");
        let many: String = (0..100).map(|i| format!("l{i}\n")).collect();
        let t = clean_tail(&many, 40);
        assert_eq!(t.lines().count(), 40);
        assert!(t.starts_with("l60"));
    }

    #[test]
    fn causes_round_trip() {
        for c in Cause::ALL {
            assert_eq!(Cause::parse(c.as_str()), Some(c));
        }
        assert_eq!(Cause::parse("nope"), None);
    }

    /// The snapshot API reads a death record back as written; only the
    /// session and the cause are needed, the rest defaults; an unknown
    /// cause word is an error (read strictly, see `api::PROTO`).
    #[test]
    fn a_death_record_round_trips_and_needs_only_its_session_and_cause() {
        let full = DeathRecord {
            id: 1,
            session_id: "s".into(),
            launch_gen: 2,
            cause: Cause::Signal,
            exit_status: Some(3),
            exit_signal: Some(9),
            started_at: Some(4),
            died_at: Some(5),
            detected_at: 6,
            uptime_ms: Some(7),
            fast: true,
            summary: "killed".into(),
            tail: Some("a\nb".into()),
            unit: Some("u.scope".into()),
            server_unit: Some("s.scope".into()),
        };
        let v = serde_json::to_value(&full).unwrap();
        assert_eq!(serde_json::from_value::<DeathRecord>(v).unwrap(), full);
        for c in Cause::ALL {
            let v = serde_json::json!({"session_id": "s", "cause": c.as_str(), "new": 1});
            let d: DeathRecord = serde_json::from_value(v).unwrap();
            assert_eq!(d.cause, c);
            assert_eq!(
                (d.id, d.launch_gen, d.detected_at, d.fast),
                (0, 0, 0, false)
            );
            assert_eq!(
                (d.summary.as_str(), d.tail, d.exit_status),
                ("", None, None)
            );
        }
        for v in [
            serde_json::json!({"session_id": "s"}),
            serde_json::json!({"cause": "signal"}),
            serde_json::json!({"session_id": "s", "cause": "oom"}),
            serde_json::json!({"session_id": "s", "cause": "Signal"}),
            serde_json::json!({"session_id": "s", "cause": 1}),
        ] {
            assert!(
                serde_json::from_value::<DeathRecord>(v.clone()).is_err(),
                "{v}"
            );
        }
    }
}
