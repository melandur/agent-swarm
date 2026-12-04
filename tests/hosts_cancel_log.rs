//! W3: an ssh call that [`Hosts::stop`] cancels is not logged as a failure
//! (a cancel can only come from `stop`); and a machine whose fetches fail
//! now and then logs that once. A test binary of its own: it installs a
//! capturing `log` logger, of which a process has one.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use agent_swarm::core::Paths;
use agent_swarm::core::config::{Config, ConnectMode, HostConfig, HostGroups};
use agent_swarm::core::hosts::{HostCmd, HostEvent, HostEventKind, HostState, Hosts, HostsOptions};
use agent_swarm::core::ssh::{Remote, Ssh};
use common::Env;
use ssh_fixture::{FakeSsh, ShortDir, q, write_script};

const WAIT: Duration = Duration::from_secs(20);

/// Every log record of this process: its level and text.
static RECORDS: Mutex<Vec<(log::Level, String)>> = Mutex::new(Vec::new());

struct Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        RECORDS
            .lock()
            .unwrap()
            .push((record.level(), record.args().to_string()));
    }

    fn flush(&self) {}
}

static CAPTURE: Capture = Capture;

/// Install the capturing logger (once per process: the tests share it).
fn capture() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        log::set_logger(&CAPTURE).unwrap();
        log::set_max_level(log::LevelFilter::Trace);
    });
}

fn host(connect: ConnectMode, interval_ms: u64) -> HostConfig {
    HostConfig {
        ssh: None,
        bin: "~/bin/agent-swarm".into(),
        groups: Some(HostGroups::List(vec!["herald".into()])),
        connect,
        interval_ms,
    }
}

struct Rig {
    _remote: Env,
    fake: FakeSsh,
    rt: ShortDir,
    cache: tempfile::TempDir,
}

impl Rig {
    fn config(&self, binary: Option<&str>, h: HostConfig) -> Config {
        let mut config = Config {
            ssh: self.fake.ssh_config(10_000),
            ..Config::default()
        };
        config.ssh.connect_timeout_ms = 30_000;
        if let Some(b) = binary {
            config.ssh.binary = b.to_string();
        }
        config.hosts = BTreeMap::from([("nugget".to_string(), h)]);
        config
    }

    fn paths(&self) -> Paths {
        let c = self.cache.path();
        Paths {
            config_dir: c.join("config"),
            data_dir: c.join("data"),
            cache_dir: c.join("cache"),
            runtime_dir: self.rt.path().to_path_buf(),
        }
    }

    fn start(&self, config: &Config) -> (Hosts, Receiver<HostEvent>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let h =
            Hosts::start_with_options(config, &self.paths(), HostsOptions::default(), move |e| {
                let _ = tx.lock().unwrap().send(e);
            })
            .unwrap();
        (h, rx)
    }

    /// [`Rig::start`] with a cache gap of `gap`.
    fn start_with_gap(&self, config: &Config, gap: Duration) -> (Hosts, Receiver<HostEvent>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let options = HostsOptions { cache_gap: gap };
        let h = Hosts::start_with_options(config, &self.paths(), options, move |e| {
            let _ = tx.lock().unwrap().send(e);
        })
        .unwrap();
        (h, rx)
    }

    fn ssh(&self, config: &Config) -> (Ssh, Remote) {
        (
            Ssh::new(&config.ssh, self.rt.path()),
            Remote::from_config(config, "nugget").unwrap(),
        )
    }

    fn calls_with(&self, needle: &str) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| c.contains(needle))
            .count()
    }

    /// How many commands were run there so far (the control commands
    /// `-O check` and `-O exit` carry the guard too and are not counted).
    fn command_calls(&self) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| c.contains("ProxyCommand=false") && !c.contains(" -O "))
            .count()
    }
}

fn wait_for(rx: &Receiver<HostEvent>, what: &str, f: impl Fn(&HostEvent) -> bool) {
    let deadline = std::time::Instant::now() + WAIT;
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match rx.recv_timeout(left) {
            Ok(e) if f(&e) => return,
            Ok(_) => {}
            Err(_) => panic!("never got {what}"),
        }
    }
}

fn state(rx: &Receiver<HostEvent>, want: HostState) {
    wait_for(rx, &format!("{want:?}"), |e| {
        e.kind == HostEventKind::State(want.clone())
    });
}

fn snapshot(rx: &Receiver<HostEvent>) {
    wait_for(rx, "a snapshot", |e| {
        matches!(e.kind, HostEventKind::Snapshot(_))
    });
}

fn rig() -> Rig {
    let remote = Env::new();
    Rig {
        fake: FakeSsh::new(&remote),
        _remote: remote,
        rt: ShortDir::new(),
        cache: tempfile::tempdir().unwrap(),
    }
}

/// `rig`'s config for one machine named `name` that uses `binary`.
fn config_named(rig: &Rig, name: &str, binary: Option<&str>, h: HostConfig) -> Config {
    let mut config = rig.config(binary, h);
    let h = config.hosts.remove("nugget").unwrap();
    config.hosts.insert(name.into(), h);
    config
}

/// The log records at `level` that start with `prefix` and hold `needle`.
fn count(level: log::Level, prefix: &str, needle: &str) -> usize {
    RECORDS
        .lock()
        .unwrap()
        .iter()
        .filter(|(l, m)| *l == level && m.starts_with(prefix) && m.contains(needle))
        .count()
}

/// Close `name`'s connection (the fake's socket file), so that nothing of
/// the test stays open.
fn close(rig: &Rig, config: &Config, name: &str) {
    let ssh = Ssh::new(&config.ssh, rig.rt.path());
    let _ = ssh.disconnect(&Remote::from_config(config, name).unwrap());
}

/// A connect, a fetch, a disconnect and the removal of a stale socket file,
/// each hanging in ssh when `stop` comes: none of them is logged at info
/// level or above as something that failed or was cancelled.
#[test]
fn calls_cancelled_by_stop_are_not_logged_as_failures() {
    capture();
    let remote = Env::new();
    let rig = Rig {
        fake: FakeSsh::new(&remote),
        _remote: remote,
        rt: ShortDir::new(),
        cache: tempfile::tempdir().unwrap(),
    };

    // a connect (its opener hangs)
    let config = rig.config(None, host(ConnectMode::Manual, 500));
    rig.fake.set("hang", true);
    let (hosts, rx) = rig.start(&config);
    state(&rx, HostState::NotConnected);
    hosts.send("nugget", HostCmd::Connect);
    state(&rx, HostState::Connecting);
    common::wait_until("the opener", WAIT, || {
        rig.calls_with("ControlMaster=yes") == 1
    });
    hosts.stop();
    rig.fake.set("hang", false);

    // a fetch (the next one hangs)
    let config = rig.config(None, host(ConnectMode::Auto, 500));
    let (hosts, rx) = rig.start(&config);
    state(&rx, HostState::Connected);
    snapshot(&rx);
    let runs = rig.command_calls();
    rig.fake.set("hang", true);
    common::wait_until("a hanging fetch", WAIT, || rig.command_calls() > runs);
    hosts.stop();
    rig.fake.set("hang", false);

    // a disconnect (its check hangs); no fetch or keep-alive is due
    let config = rig.config(None, host(ConnectMode::Auto, 60_000));
    let (hosts, rx) = rig.start(&config);
    state(&rx, HostState::Connected);
    snapshot(&rx);
    let checks = rig.calls_with("-O check");
    rig.fake.set("hang", true);
    hosts.send("nugget", HostCmd::Disconnect);
    common::wait_until("a hanging disconnect", WAIT, || {
        rig.calls_with("-O check") > checks
    });
    hosts.stop();
    rig.fake.set("hang", false);
    let (ssh, r) = rig.ssh(&config);
    ssh.disconnect(&r).unwrap();

    // the removal of a stale socket file (the check under the lock hangs:
    // the second check of the run; the first one is the look at start)
    let wrapper = rig.fake.dir.path().join("wrapper");
    let n = rig.fake.dir.path().join("checks");
    write_script(
        &wrapper,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             case \"$*\" in *'-O check'*)\n\
             n=$(cat {n} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {n}\n\
             if [ $n -eq 2 ]; then i=0; while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; exit 255; fi ;;\n\
             esac\nexec {fake} \"$@\"\n",
            n = q(&n.to_string_lossy()),
            fake = q(&rig.fake.binary.to_string_lossy()),
        ),
    );
    let config = rig.config(
        Some(&wrapper.to_string_lossy()),
        host(ConnectMode::Manual, 500),
    );
    let (ssh, r) = rig.ssh(&config);
    agent_swarm::core::ssh::ensure_private_dir(&ssh.socket_dir()).unwrap();
    let cp = ssh.control_path(&r).unwrap();
    std::fs::write(&cp, "stale").unwrap();
    let (hosts, rx) = rig.start(&config);
    state(&rx, HostState::NotConnected);
    common::wait_until("the check under the lock", WAIT, || {
        std::fs::read_to_string(&n).unwrap_or_default().trim() == "2"
    });
    std::thread::sleep(Duration::from_millis(100));
    hosts.stop();
    assert!(cp.exists(), "the stale file was removed after all");

    // the worker's first check (the file at the control path makes it run
    // ssh, which hangs); no state event comes before the stop, so the
    // wrapper's counter says when the check runs
    let before = RECORDS.lock().unwrap().len();
    let first = rig.fake.dir.path().join("first-check");
    let n1 = rig.fake.dir.path().join("first-checks");
    write_script(
        &first,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             case \"$*\" in *'-O check'*)\n\
             n=$(cat {n} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {n}\n\
             if [ $n -eq 1 ]; then i=0; while [ $i -lt 600 ]; do sleep 0.1; i=$((i+1)); done; exit 255; fi ;;\n\
             esac\nexec {fake} \"$@\"\n",
            n = q(&n1.to_string_lossy()),
            fake = q(&rig.fake.binary.to_string_lossy()),
        ),
    );
    let config = rig.config(
        Some(&first.to_string_lossy()),
        host(ConnectMode::Manual, 500),
    );
    assert!(cp.exists());
    let (hosts, rx) = rig.start(&config);
    common::wait_until("the first check", WAIT, || {
        std::fs::read_to_string(&n1).unwrap_or_default().trim() == "1"
    });
    std::thread::sleep(Duration::from_millis(100));
    hosts.stop();
    assert!(
        rx.try_iter()
            .all(|e| !matches!(e.kind, HostEventKind::State(_))),
        "a state event during the stop"
    );
    let fifth = RECORDS.lock().unwrap()[before..].to_vec();
    assert!(
        fifth.iter().any(|(l, m)| *l == log::Level::Debug
            && m.starts_with("hosts: nugget: ")
            && m.contains("cancelled")),
        "the cancel of the first check was not logged at debug: {fifth:#?}"
    );

    let records = RECORDS.lock().unwrap().clone();
    let loud: Vec<&(log::Level, String)> = records
        .iter()
        .filter(|(l, m)| *l <= log::Level::Info && m.to_lowercase().contains("cancel"))
        .collect();
    assert!(
        loud.is_empty(),
        "cancelled calls logged at info level or above: {loud:#?}"
    );
    // (the cancels themselves were seen: at debug level)
    assert!(
        records
            .iter()
            .any(|(l, m)| *l == log::Level::Debug && m.contains("cancelled")),
        "{records:#?}"
    );
    let left = ssh_fixture::processes_with(&format!("{}/", rig.fake.dir.path().display()));
    assert!(left.is_empty(), "left running: {left:?}");
}

/// A machine whose fetches fail and succeed in turn: the worker warns about
/// the first failure only (the others at debug level). Its own machine name,
/// so that the records of the other test (the logger is shared) do not
/// count here.
#[test]
fn a_machine_failing_now_and_then_warns_once() {
    capture();
    let rig = rig();
    // every other `api snapshot` fails (exit 1, not a lost connection)
    let wrapper = rig.fake.dir.path().join("flaky");
    let n = rig.fake.dir.path().join("fetches");
    write_script(
        &wrapper,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             case \"$*\" in *'api snapshot'*)\n\
             n=$(cat {n} 2>/dev/null || echo 0); n=$((n+1)); echo $n > {n}\n\
             if [ $((n % 2)) -eq 0 ]; then echo 'flaky: try again' >&2; exit 1; fi ;;\n\
             esac\nexec {fake} \"$@\"\n",
            n = q(&n.to_string_lossy()),
            fake = q(&rig.fake.binary.to_string_lossy()),
        ),
    );
    let config = config_named(
        &rig,
        "flicker",
        Some(&wrapper.to_string_lossy()),
        host(ConnectMode::Auto, 500),
    );
    let (hosts, rx) = rig.start(&config);
    state(&rx, HostState::Connected);
    // five failures, each after a good fetch
    let failed = std::cell::Cell::new(0);
    wait_for(&rx, "five failed fetches", |e| {
        if let HostEventKind::FetchFailed { consecutive, .. } = e.kind {
            assert_eq!(consecutive, 1, "two failures in a row");
            failed.set(failed.get() + 1);
        }
        failed.get() == 5
    });
    hosts.stop();
    close(&rig, &config, "flicker");
    let mine = |level| count(level, "hosts: flicker: fetch failed", "");
    assert_eq!(mine(log::Level::Warn), 1);
    assert!(mine(log::Level::Debug) >= 4);
}

/// A snapshot whose cache record is over the size limit is not cached and
/// said once (not at every fetch); a later one of a fitting size is
/// written when the gap has passed.
#[test]
fn a_snapshot_too_large_to_cache_is_logged_once_and_never_written() {
    capture();
    let rig = rig();
    let big = rig.fake.dir.path().join("big.line");
    let snap = agent_swarm::core::api::Snapshot {
        all_groups: vec![agent_swarm::core::api::GroupCount {
            name: "x".repeat(agent_swarm::core::hosts::MAX_CACHE_BYTES),
            sessions: 0,
            archived: 0,
        }],
        ..Default::default()
    };
    std::fs::write(&big, format!("{}\n", snap.to_line())).unwrap();
    let on = rig.fake.dir.path().join("big");
    std::fs::write(&on, "").unwrap();
    let wrapper = rig.fake.dir.path().join("big-ssh");
    write_script(
        &wrapper,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             case \"$*\" in *'api snapshot'*) [ -e {on} ] && {{ cat {big}; exit 0; }} ;; esac\n\
             exec {fake} \"$@\"\n",
            on = q(&on.to_string_lossy()),
            big = q(&big.to_string_lossy()),
            fake = q(&rig.fake.binary.to_string_lossy()),
        ),
    );
    let config = config_named(
        &rig,
        "big",
        Some(&wrapper.to_string_lossy()),
        host(ConnectMode::Auto, 300),
    );
    let file = rig.paths().host_cache_file("big");
    let (hosts, rx) = rig.start_with_gap(&config, Duration::from_millis(200));
    state(&rx, HostState::Connected);
    let seen = std::cell::Cell::new(0);
    wait_for(&rx, "three large snapshots", |e| {
        if let HostEventKind::Snapshot(f) = &e.kind {
            if f.snapshot.all_groups.len() == 1 {
                seen.set(seen.get() + 1);
            }
        }
        seen.get() == 3
    });
    assert!(!file.exists(), "a record over the limit was written");
    // a fitting one again: written after the gap
    std::fs::remove_file(&on).unwrap();
    common::wait_until("the cache file", WAIT, || file.exists());
    let len = std::fs::metadata(&file).unwrap().len();
    hosts.stop();
    close(&rig, &config, "big");
    assert!(
        len < 1 << 20,
        "the large record was written after all ({len} bytes)"
    );
    assert_eq!(count(log::Level::Warn, "hosts: big: ", "not cached"), 1);
}

/// A cache file that cannot be written is warned about once, however
/// often the write is tried again, and said once more when it works again.
#[test]
fn a_cache_file_that_cannot_be_written_is_logged_once() {
    capture();
    let rig = rig();
    let config = config_named(&rig, "unwritable", None, host(ConnectMode::Auto, 300));
    let file = rig.paths().host_cache_file("unwritable");
    // its directory is a plain file: every write fails
    let dir = file.parent().unwrap().to_path_buf();
    std::fs::create_dir_all(dir.parent().unwrap()).unwrap();
    std::fs::write(&dir, "in the way").unwrap();
    let (hosts, rx) = rig.start_with_gap(&config, Duration::from_millis(200));
    state(&rx, HostState::Connected);
    let tries = || count(log::Level::Warn, "hosts: writing ", "unwritable.json");
    common::wait_until("a failed write", WAIT, || tries() >= 1);
    // several more snapshots, each a write due again after the gap
    let seen = std::cell::Cell::new(0);
    wait_for(&rx, "four more snapshots", |e| {
        if matches!(e.kind, HostEventKind::Snapshot(_)) {
            seen.set(seen.get() + 1);
        }
        seen.get() == 4
    });
    assert!(!file.exists());
    std::fs::remove_file(&dir).unwrap();
    common::wait_until("the cache file", WAIT, || file.exists());
    common::wait_until("the line that it works again", WAIT, || {
        count(log::Level::Info, "hosts: ", "unwritable.json written again") == 1
    });
    hosts.stop();
    close(&rig, &config, "unwritable");
    assert_eq!(tries(), 1);
}
