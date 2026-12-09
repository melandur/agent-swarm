//! The machine watchers (`core::hosts`) end to end over the fake `ssh` (no
//! network): a second private installation plays the remote machine. Every
//! test checks the fake's log: no call outside a connect may log in (each
//! is a `-O check`/`-O exit` or carries the guard), and only the connects
//! the test asked for happened.
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::collections::BTreeMap;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use agent_swarm::core::api::GroupSelection;
use agent_swarm::core::config::{Config, ConnectMode, HostConfig, HostGroups};
use agent_swarm::core::hosts::{
    self, HostCmd, HostEvent, HostEventKind, HostState, Hosts, HostsOptions, Problem,
};
use agent_swarm::core::ssh::{Remote, Ssh, SshError};
use agent_swarm::core::{Paths, Session};
use common::Env;
use ssh_fixture::{FakeSsh, ShortDir, processes_with};

const WAIT: Duration = Duration::from_secs(20);

/// A remote with sessions in `herald` (2), `other` (1) and one ungrouped.
fn remote_env() -> Env {
    let r = Env::new();
    let w = r.work.to_string_lossy().into_owned();
    r.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    r.run(&["add", &w, "-t", "shell", "-g", "herald"]);
    r.run(&["add", &w, "-t", "else", "-g", "other"]);
    r.run(&["add", &w, "-t", "loose"]);
    r
}

fn groups(g: &[&str]) -> Option<HostGroups> {
    Some(HostGroups::List(g.iter().map(|s| s.to_string()).collect()))
}

fn host(g: &[&str], connect: ConnectMode) -> HostConfig {
    HostConfig {
        ssh: None,
        bin: "~/bin/agent-swarm".into(),
        groups: groups(g),
        connect,
        interval_ms: 500,
    }
}

/// A viewer: the fake's `[ssh]`, the hosts, a cache dir and a short
/// runtime dir.
struct Rig {
    remote: Env,
    fake: FakeSsh,
    rt: ShortDir,
    cache: tempfile::TempDir,
    config: Config,
}

impl Rig {
    fn new(hosts: &[(&str, HostConfig)]) -> Rig {
        Rig::with_remote(remote_env(), hosts)
    }

    fn with_remote(remote: Env, hosts: &[(&str, HostConfig)]) -> Rig {
        let fake = FakeSsh::new(&remote);
        let mut config = Config {
            ssh: fake.ssh_config(10_000),
            ..Config::default()
        };
        config.hosts = hosts
            .iter()
            .map(|(n, h)| (n.to_string(), h.clone()))
            .collect::<BTreeMap<_, _>>();
        Rig {
            remote,
            fake,
            rt: ShortDir::new(),
            cache: tempfile::tempdir().unwrap(),
            config,
        }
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

    /// The same client the workers use (what another terminal's `host
    /// connect` would do).
    fn ssh(&self) -> Ssh {
        Ssh::new(&self.config.ssh, self.rt.path())
    }

    fn remote(&self, name: &str) -> Remote {
        Remote::from_config(&self.config, name).unwrap()
    }

    fn start(&self) -> (Hosts, Events) {
        self.start_with(HostsOptions::default())
    }

    fn start_with(&self, options: HostsOptions) -> (Hosts, Events) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let h = Hosts::start_with_options(&self.config, &self.paths(), options, move |e| {
            let _ = tx.lock().unwrap().send(e);
        })
        .unwrap();
        (h, Events::new(rx))
    }

    /// No call logged in by itself: each is a control command, a guarded
    /// call or one of `opens` connects.
    fn assert_guarded(&self, opens: usize) {
        let calls = self.fake.calls();
        let mut n = 0;
        for c in &calls {
            if c.contains(" -O check -- ") || c.contains(" -O exit -- ") {
                continue;
            }
            if c.contains("-o ControlMaster=no -o ProxyCommand=false -o BatchMode=yes ") {
                continue;
            }
            if c.contains("-o ControlMaster=yes ") && c.contains("-o BatchMode=yes ") {
                n += 1;
                continue;
            }
            panic!("a call without the guard: {c}");
        }
        assert_eq!(n, opens, "connects: {calls:#?}");
    }

    fn count_calls(&self, needle: &str) -> usize {
        self.fake
            .calls()
            .iter()
            .filter(|c| c.contains(needle))
            .count()
    }

    /// Nothing of the fake still runs.
    fn assert_no_children(&self) {
        let pattern = format!("{}/", self.fake.dir.path().display());
        let left = processes_with(&pattern);
        assert!(left.is_empty(), "left running: {left:?}");
    }
}

/// The events of one `Hosts`, kept as they arrive.
struct Events {
    rx: Receiver<HostEvent>,
    seen: Vec<HostEvent>,
}

impl Events {
    fn new(rx: Receiver<HostEvent>) -> Events {
        Events {
            rx,
            seen: Vec::new(),
        }
    }

    /// The next event (from now on) that `f` accepts.
    fn wait(&mut self, what: &str, f: impl Fn(&HostEvent) -> bool) -> HostEvent {
        let deadline = Instant::now() + WAIT;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.rx.recv_timeout(left) {
                Ok(e) => {
                    self.seen.push(e.clone());
                    if f(&e) {
                        return e;
                    }
                }
                Err(_) => panic!("never got {what}; events: {:#?}", self.seen),
            }
        }
    }

    fn state(&mut self, host: &str, want: &HostState) {
        self.wait(&format!("{host} {want:?}"), |e| {
            e.host == host && e.kind == HostEventKind::State(want.clone())
        });
    }

    fn snapshot(&mut self, host: &str) -> hosts::Fetched {
        let e = self.wait(&format!("a snapshot of {host}"), |e| {
            e.host == host && matches!(e.kind, HostEventKind::Snapshot(_))
        });
        match e.kind {
            HostEventKind::Snapshot(f) => *f,
            _ => unreachable!(),
        }
    }

    /// The first event so far, or from now on, that `f` accepts.
    fn seen_or_wait(&mut self, what: &str, f: impl Fn(&HostEvent) -> bool) -> HostEvent {
        match self.seen.iter().find(|e| f(e)) {
            Some(e) => e.clone(),
            None => self.wait(what, f),
        }
    }

    /// The events of the next `d` (none must match `f`).
    fn none_for(&mut self, d: Duration, what: &str, f: impl Fn(&HostEvent) -> bool) {
        let deadline = Instant::now() + d;
        while let Ok(e) = self
            .rx
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            self.seen.push(e.clone());
            assert!(!f(&e), "unexpected {what}: {e:?}");
        }
    }

    /// Everything that arrived so far, of `host`.
    fn states_of(&self, host: &str) -> Vec<HostState> {
        self.seen
            .iter()
            .filter(|e| e.host == host)
            .filter_map(|e| match &e.kind {
                HostEventKind::State(s) => Some(s.clone()),
                _ => None,
            })
            .collect()
    }
}

fn titles(sessions: &[Session]) -> Vec<String> {
    let mut t: Vec<String> = sessions.iter().map(|s| s.title.clone()).collect();
    t.sort();
    t
}

#[test]
fn an_open_connection_is_used_at_start_and_snapshots_arrive() {
    let rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Manual))]);
    let ssh = rig.ssh();
    ssh.connect(&rig.remote("nugget"), false).unwrap();
    let (hosts, mut ev) = rig.start();
    assert_eq!(hosts.names(), ["nugget"]);
    ev.state("nugget", &HostState::Connected);
    let f = ev.snapshot("nugget");
    assert_eq!(titles(&f.snapshot.sessions), ["getaway", "shell"]);
    assert_eq!(f.groups, GroupSelection::Groups(vec!["herald".into()]));
    assert!(f.snapshot.error.is_none(), "{:?}", f.snapshot.error);
    assert!(f.call >= f.rtt && f.call > Duration::ZERO);
    // the same clock on both ends
    let c = f.clock.unwrap();
    assert!(c.offset_ms.abs() < 2000 && !c.applied, "{c:?}");
    // and again after an interval
    let g = ev.snapshot("nugget");
    assert!(g.received_ms > f.received_ms);
    hosts.stop();
    // the first state was "connected": never "not connected" on the way
    assert_eq!(ev.states_of("nugget")[0], HostState::Connected);
    rig.assert_guarded(1);
    rig.assert_no_children();
    // left open
    assert!(ssh.connected(&rig.remote("nugget")));
    ssh.disconnect(&rig.remote("nugget")).unwrap();
}

#[test]
fn a_connect_command_opens_the_connection() {
    let rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Manual))]);
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::NotConnected);
    // a manual machine waits: looks for a connection, never opens one
    ev.none_for(Duration::from_millis(1500), "a change", |e| {
        e.host == "nugget" && matches!(e.kind, HostEventKind::State(_) | HostEventKind::Snapshot(_))
    });
    rig.assert_guarded(0);
    assert!(hosts.send("nugget", HostCmd::Connect));
    assert!(!hosts.send("nobody", HostCmd::Connect));
    ev.state("nugget", &HostState::Connecting);
    ev.state("nugget", &HostState::Connected);
    let f = ev.snapshot("nugget");
    assert_eq!(titles(&f.snapshot.sessions), ["getaway", "shell"]);
    // a second connect while connected does nothing
    hosts.send("nugget", HostCmd::Connect);
    ev.snapshot("nugget");
    // disconnect: closed, and not reopened
    hosts.send("nugget", HostCmd::Disconnect);
    ev.state("nugget", &HostState::NotConnected);
    assert!(!rig.ssh().connected(&rig.remote("nugget")));
    ev.none_for(Duration::from_millis(1500), "a change", |e| {
        matches!(e.kind, HostEventKind::State(_) | HostEventKind::Snapshot(_))
    });
    hosts.stop();
    assert_eq!(
        ev.states_of("nugget"),
        [
            HostState::NotConnected,
            HostState::Waiting,
            HostState::Connecting,
            HostState::Connected,
            HostState::NotConnected
        ]
    );
    rig.assert_guarded(1);
    rig.assert_no_children();
}

#[test]
fn auto_machines_connect_one_at_a_time() {
    let auto = host(&["herald"], ConnectMode::Auto);
    let rig = Rig::new(&[
        ("a1", auto.clone()),
        ("a2", auto.clone()),
        ("a3", auto),
        ("manual", host(&["herald"], ConnectMode::Manual)),
    ]);
    rig.fake.slow_connect(3);
    let (hosts, mut ev) = rig.start();
    // in whatever order they got their turns
    for h in ["a1", "a2", "a3"] {
        ev.seen_or_wait(&format!("{h} connected"), |e| {
            e.host == h && e.kind == HostEventKind::State(HostState::Connected)
        });
    }
    for h in ["a1", "a2", "a3"] {
        ev.snapshot(h);
    }
    // never two at once: begin, end, begin, end, ...
    let log = rig.fake.connects();
    assert_eq!(log.len(), 6, "{log:?}");
    for pair in log.chunks(2) {
        let dest = pair[0].strip_prefix("begin ").unwrap();
        assert_eq!(pair[1], format!("end {dest}"), "{log:?}");
    }
    let mut dests: Vec<&str> = log.iter().step_by(2).map(|l| &l[6..]).collect();
    dests.sort();
    assert_eq!(dests, ["a1", "a2", "a3"]);
    // the waiting was reported
    let waited = ["a1", "a2", "a3"]
        .iter()
        .filter(|h| ev.states_of(h).contains(&HostState::Waiting))
        .count();
    assert_eq!(waited, 3);
    hosts.stop();
    assert_eq!(ev.states_of("manual"), [HostState::NotConnected]);
    rig.assert_guarded(3);
    rig.assert_no_children();
    let ssh = rig.ssh();
    for h in ["a1", "a2", "a3"] {
        ssh.disconnect(&rig.remote(h)).unwrap();
    }
}

#[test]
fn a_lost_connection_is_reported_and_never_reopened() {
    let rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    let ssh = rig.ssh();
    let remote = rig.remote("nugget");
    let cp = ssh.control_path(&remote).unwrap();
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::Connected);
    ev.snapshot("nugget");

    // the connection goes away
    std::fs::remove_file(&cp).unwrap();
    ev.state("nugget", &HostState::Lost);
    ev.none_for(Duration::from_millis(2000), "a change", |e| {
        matches!(e.kind, HostEventKind::State(_) | HostEventKind::Snapshot(_))
    });
    rig.assert_guarded(1);

    // one appears (another terminal's `host connect`): used
    ssh.connect(&remote, false).unwrap();
    ev.state("nugget", &HostState::Connected);
    ev.snapshot("nugget");

    // spoiled: a socket nothing listens on
    std::fs::write(&cp, "stale").unwrap();
    ev.state("nugget", &HostState::Lost);
    // the stale socket file is removed; from then on a look once per
    // interval is a file lookup: no ssh is started for it (four
    // intervals), and nothing logs in
    common::wait_until("the stale socket file removed", WAIT, || !cp.exists());
    let calls = rig.fake.calls().len();
    ev.none_for(Duration::from_millis(2000), "a change", |e| {
        matches!(e.kind, HostEventKind::State(_) | HostEventKind::Snapshot(_))
    });
    assert_eq!(
        rig.fake.calls().len(),
        calls,
        "ssh started while nothing was connected: {:#?}",
        &rig.fake.calls()[calls..]
    );
    rig.assert_guarded(2);

    // the user reconnects
    hosts.send("nugget", HostCmd::Connect);
    ev.state("nugget", &HostState::Connected);
    hosts.stop();
    rig.assert_guarded(3);
    rig.assert_no_children();
    ssh.disconnect(&remote).unwrap();
}

#[test]
fn a_hanging_ssh_is_killed_by_the_timeout_and_the_worker_goes_on() {
    let mut rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    rig.config.ssh.command_timeout_ms = 700;
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::Connected);
    ev.snapshot("nugget");
    rig.fake.set("hang", true);
    let start = Instant::now();
    let e = ev.wait("a failed fetch", |e| {
        matches!(e.kind, HostEventKind::FetchFailed { .. })
    });
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    match e.kind {
        HostEventKind::FetchFailed { error, consecutive } => {
            assert_eq!(consecutive, 1);
            assert!(error.contains("timed out after 700 ms"), "{error}");
        }
        _ => unreachable!(),
    }
    // one slow fetch does not end "connected"; several in a row do
    assert_eq!(ev.states_of("nugget").last(), Some(&HostState::Connected));
    let e = ev.wait("failed", |e| matches!(e.kind, HostEventKind::State(_)));
    match e.kind {
        HostEventKind::State(HostState::Failed(f)) => {
            assert_eq!(f.problem, Problem::TimedOut);
            assert!(f.connection_open);
        }
        k => panic!("{k:?}"),
    }
    // it answers again: a refresh brings it back at once
    rig.fake.set("hang", false);
    hosts.send("nugget", HostCmd::Refresh);
    ev.state("nugget", &HostState::Connected);
    ev.snapshot("nugget");
    hosts.stop();
    rig.assert_guarded(1);
    rig.assert_no_children();
    rig.ssh().disconnect(&rig.remote("nugget")).unwrap();
}

#[test]
fn changing_the_groups_changes_the_next_snapshot() {
    let rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    let (hosts, mut ev) = rig.start();
    let f = ev.snapshot("nugget");
    assert_eq!(titles(&f.snapshot.sessions), ["getaway", "shell"]);
    let other = GroupSelection::Groups(vec!["other".into(), "".into()]);
    hosts.send("nugget", HostCmd::SetGroups(other.clone()));
    let f = ev.wait(
        "the new groups",
        |e| matches!(&e.kind, HostEventKind::Snapshot(f) if f.groups == other),
    );
    let HostEventKind::Snapshot(f) = f.kind else {
        unreachable!()
    };
    assert_eq!(titles(&f.snapshot.sessions), ["else", "loose"]);
    // nothing chosen: only the list of groups (what the picker needs)
    hosts.send("nugget", HostCmd::SetGroups(GroupSelection::Nothing));
    let f = ev.wait(
        "no groups",
        |e| matches!(&e.kind, HostEventKind::Snapshot(f) if f.groups == GroupSelection::Nothing),
    );
    let HostEventKind::Snapshot(f) = f.kind else {
        unreachable!()
    };
    assert!(f.snapshot.sessions.is_empty());
    assert_eq!(f.snapshot.all_groups.len(), 3);
    hosts.stop();
    rig.assert_guarded(1);
    rig.ssh().disconnect(&rig.remote("nugget")).unwrap();
}

#[test]
fn folded_and_suspended_poll_less() {
    let mut rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    rig.config.ssh.idle_exit_s = 2; // keep-alive every 666 ms
    let (hosts, mut ev) = rig.start();
    ev.snapshot("nugget");
    ev.snapshot("nugget");
    // folded: the next fetch after 10 s
    hosts.send("nugget", HostCmd::Folded(true));
    let snap = |e: &HostEvent| matches!(e.kind, HostEventKind::Snapshot(_));
    // (a fetch already running may still arrive)
    std::thread::sleep(Duration::from_millis(300));
    while ev.rx.try_recv().is_ok() {}
    ev.none_for(Duration::from_millis(2500), "a snapshot while folded", snap);
    hosts.send("nugget", HostCmd::Folded(false));
    ev.snapshot("nugget");
    // suspended: keep-alive checks only
    hosts.send_all(HostCmd::Suspended(true));
    std::thread::sleep(Duration::from_millis(300));
    while ev.rx.try_recv().is_ok() {}
    let checks = rig.count_calls(" -O check ");
    let fetches = rig.count_calls("api snapshot");
    ev.none_for(
        Duration::from_millis(2500),
        "a snapshot while suspended",
        snap,
    );
    assert_eq!(rig.count_calls("api snapshot"), fetches);
    assert!(
        rig.count_calls(" -O check ") >= checks + 2,
        "keep-alives: {} -> {}",
        checks,
        rig.count_calls(" -O check ")
    );
    hosts.send_all(HostCmd::Suspended(false));
    ev.snapshot("nugget");
    hosts.stop();
    rig.assert_guarded(1);
    rig.ssh().disconnect(&rig.remote("nugget")).unwrap();
}

#[test]
fn the_cache_is_written_and_read_back_by_a_second_start() {
    use std::os::unix::fs::PermissionsExt;
    let mut rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    let file = rig.paths().host_cache_file("nugget");
    // a short gap between two writes, so that the snapshots looked at below
    // arrive after it: what is not written then is not written because it
    // did not change
    let gap = Duration::from_millis(300);
    let (hosts, mut ev) = rig.start_with(HostsOptions { cache_gap: gap });
    ev.state("nugget", &HostState::Connected);
    ev.snapshot("nugget");
    common::wait_until("the cache file", WAIT, || file.exists());
    let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // not written again while nothing changes
    let written = std::fs::metadata(&file).unwrap().modified().unwrap();
    let bytes = std::fs::read(&file).unwrap();
    let first = ev.snapshot("nugget");
    let mut last = first.clone();
    while last.received_ms < first.received_ms + 4 * i64::try_from(gap.as_millis()).unwrap() {
        last = ev.snapshot("nugget");
    }
    assert_eq!(
        std::fs::metadata(&file).unwrap().modified().unwrap(),
        written
    );
    assert_eq!(std::fs::read(&file).unwrap(), bytes);
    hosts.stop();
    // at stop the newest answer is written, also when nothing changed:
    // the cache's time is the last contact
    let saved_ms = |file: &std::path::Path| {
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
        v["saved_ms"].as_i64().unwrap()
    };
    assert!(
        saved_ms(&file) >= last.received_ms,
        "{} < {}",
        saved_ms(&file),
        last.received_ms
    );
    // a change is written within the gap and an interval
    let (hosts, mut ev) = rig.start_with(HostsOptions { cache_gap: gap });
    ev.snapshot("nugget");
    let w = rig.remote.work.to_string_lossy().into_owned();
    rig.remote.run(&["add", &w, "-t", "fresh", "-g", "herald"]);
    common::wait_until("the change in the cache file", WAIT, || {
        std::fs::read_to_string(&file).is_ok_and(|t| t.contains("\"fresh\""))
    });
    hosts.stop();
    rig.ssh().disconnect(&rig.remote("nugget")).unwrap();

    // a second start, not connected (manual): the cached rows first
    rig.config.hosts.get_mut("nugget").unwrap().connect = ConnectMode::Manual;
    let (hosts, mut ev) = rig.start();
    let e = ev.wait("the cache", |_| true);
    let HostEventKind::Cached(c) = e.kind else {
        panic!("{e:?}")
    };
    assert_eq!(titles(&c.snapshot.sessions), ["fresh", "getaway", "shell"]);
    assert!(c.age < Duration::from_secs(60), "{:?}", c.age);
    assert!(c.clock.is_some());
    ev.state("nugget", &HostState::NotConnected);
    hosts.stop();

    // other groups: the cache is not for them
    rig.config.hosts.get_mut("nugget").unwrap().groups = groups(&["other"]);
    let (hosts, mut ev) = rig.start();
    let e = ev.wait("the first event", |_| true);
    assert_eq!(e.kind, HostEventKind::State(HostState::NotConnected));
    hosts.stop();

    // a broken cache file: ignored, never an error
    rig.config.hosts.get_mut("nugget").unwrap().groups = groups(&["herald"]);
    std::fs::write(&file, b"{ not json").unwrap();
    let (hosts, mut ev) = rig.start();
    let e = ev.wait("the first event", |_| true);
    assert_eq!(e.kind, HostEventKind::State(HostState::NotConnected));
    hosts.stop();
    rig.assert_guarded(1);
}

#[test]
fn stop_ends_every_thread_and_leaves_no_child() {
    let rig = Rig::new(&[
        ("held", host(&["herald"], ConnectMode::Manual)),
        ("slow", host(&["herald"], ConnectMode::Auto)),
        ("idle", host(&["herald"], ConnectMode::Manual)),
    ]);
    let ssh = rig.ssh();
    ssh.connect(&rig.remote("held"), false).unwrap();
    // a connect that waits a minute for a key touch
    rig.fake.slow_connect(600);
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let sink_alive = Arc::new(());
    let witness = Arc::clone(&sink_alive);
    let hosts = Hosts::start(&rig.config, &rig.paths(), move |e| {
        let _w = &witness;
        let _ = tx.lock().unwrap().send(e);
    })
    .unwrap();
    let mut ev = Events::new(rx);
    ev.state("slow", &HostState::Connecting);
    ev.snapshot("held");
    common::wait_until("the opener", WAIT, || rig.fake.connects().len() == 1);
    // a call to "held" in progress at the stop (it hangs until killed; the
    // command timeout is 10 s): stop ends it, however long it would take
    let before = rig.count_calls(" -- held");
    rig.fake.set_to("hang", "held");
    common::wait_until("a call to held in progress", WAIT, || {
        rig.count_calls(" -- held") > before
    });
    std::thread::sleep(Duration::from_millis(100));
    let start = Instant::now();
    hosts.stop();
    rig.fake.set("hang", false);
    // not the connect's own timeout (5 s here) nor the call's: both ended
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "{:?}",
        start.elapsed()
    );
    // every worker has ended (each held a clone of the sink)
    assert_eq!(Arc::strong_count(&sink_alive), 1);
    rig.assert_no_children();
    assert_eq!(rig.fake.connects(), ["begin slow"]);
    assert!(!ssh.connected(&rig.remote("slow")));
    // the open connection stays open
    assert!(ssh.connected(&rig.remote("held")));
    rig.assert_guarded(2);
    ssh.disconnect(&rig.remote("held")).unwrap();
    // nothing arrives after the stop (a connect it killed is not reported
    // as failed), and every sender is gone
    let after: Vec<HostEvent> = ev.rx.try_iter().collect();
    assert!(
        !after
            .iter()
            .any(|e| matches!(e.kind, HostEventKind::State(HostState::Failed(_)))),
        "{after:?}"
    );
    assert!(matches!(
        ev.rx.try_recv(),
        Err(mpsc::TryRecvError::Disconnected)
    ));
}

#[test]
fn several_machines_at_once() {
    let mut missing = host(&["herald"], ConnectMode::Manual);
    missing.bin = "/nonexistent/agent-swarm".into();
    let rig = Rig::new(&[
        ("a", host(&["herald"], ConnectMode::Manual)),
        ("b", host(&["other"], ConnectMode::Manual)),
        ("c", missing),
        ("d", host(&[""], ConnectMode::Auto)),
    ]);
    let ssh = rig.ssh();
    for h in ["a", "b", "c"] {
        ssh.connect(&rig.remote(h), false).unwrap();
    }
    let (hosts, mut ev) = rig.start();
    let fa = ev.snapshot("a");
    let fb = ev.snapshot("b");
    let fd = ev.snapshot("d");
    assert_eq!(titles(&fa.snapshot.sessions), ["getaway", "shell"]);
    assert_eq!(titles(&fb.snapshot.sessions), ["else"]);
    assert_eq!(titles(&fd.snapshot.sessions), ["loose"]);
    let e = ev.seen_or_wait("c failed", |e| {
        e.host == "c" && matches!(e.kind, HostEventKind::State(HostState::Failed(_)))
    });
    let HostEventKind::State(HostState::Failed(f)) = e.kind else {
        unreachable!()
    };
    assert_eq!(f.problem, Problem::AgentSwarmMissing);
    assert!(f.connection_open);
    assert!(
        f.detail.contains("/nonexistent/agent-swarm"),
        "{}",
        f.detail
    );
    // the others go on while c fails
    ev.snapshot("a");
    ev.snapshot("b");
    hosts.stop();
    rig.assert_guarded(4);
    rig.assert_no_children();
    for h in ["a", "b", "c", "d"] {
        ssh.disconnect(&rig.remote(h)).unwrap();
    }
}

#[test]
fn a_failed_login_is_reported_and_not_retried() {
    let rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    rig.fake.set("refuse", true);
    let (hosts, mut ev) = rig.start();
    let e = ev.wait("failed", |e| {
        matches!(e.kind, HostEventKind::State(HostState::Failed(_)))
    });
    let HostEventKind::State(HostState::Failed(f)) = e.kind else {
        unreachable!()
    };
    assert_eq!(f.problem, Problem::LoginFailed);
    assert!(!f.connection_open);
    ev.none_for(Duration::from_millis(2000), "a change", |e| {
        matches!(e.kind, HostEventKind::State(_))
    });
    rig.assert_guarded(1);
    // the user tries again
    rig.fake.set("refuse", false);
    hosts.send("nugget", HostCmd::Connect);
    ev.state("nugget", &HostState::Connected);
    hosts.stop();
    rig.assert_guarded(2);
    rig.ssh().disconnect(&rig.remote("nugget")).unwrap();
}

#[test]
fn preview_output_of_a_remote_session() {
    let remote = remote_env();
    remote.run(&["session", "start", "getaway"]);
    remote.run(&["session", "send", "getaway", "echo preview-$((40+2))"]);
    remote.wait_output("getaway", "preview-42", WAIT);
    let rig = Rig::with_remote(
        remote,
        &[("nugget", host(&["herald"], ConnectMode::Manual))],
    );
    let ssh = rig.ssh();
    let r = rig.remote("nugget");
    let id = rig.remote.show("getaway")["id"]
        .as_str()
        .unwrap()
        .to_string();
    // not connected: refused, nothing logs in
    let e = hosts::session_output(&ssh, &r, &id, 20).unwrap_err();
    assert!(matches!(e, SshError::NotConnected(_)), "{e:?}");
    ssh.connect(&r, false).unwrap();
    let text = hosts::session_output(&ssh, &r, &id, 20).unwrap();
    assert!(text.contains("preview-42"), "{text}");
    // a chatty login shell does not get into it
    rig.fake.set("noise", true);
    let noisy = hosts::session_output(&ssh, &r, &id, 20).unwrap();
    assert!(!noisy.contains("Welcome"), "{noisy}");
    assert!(noisy.contains("preview-42"));
    rig.fake.set("noise", false);
    // a target that looks like an option is still a target
    let e = hosts::session_output(&ssh, &r, "-n", 20).unwrap_err();
    assert!(
        matches!(&e, SshError::Failed { stderr, .. } if stderr.contains("-n")),
        "{e:?}"
    );
    // an unknown session: the remote's own message
    let e = hosts::session_output(&ssh, &r, "no-such-session", 20).unwrap_err();
    assert!(
        matches!(&e, SshError::Failed { stderr, .. } if !stderr.is_empty()),
        "{e:?}"
    );
    rig.assert_guarded(1);
    ssh.disconnect(&r).unwrap();
}

/// H2: connects sent while a connect is in progress are dropped when it
/// fails: one login, not three. (The first connect waits for the
/// machine's lock, held here, while the others are sent: no race with the
/// machine's load.)
#[test]
fn connects_sent_during_a_connect_cause_no_further_login() {
    let mut rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Manual))]);
    rig.config.ssh.connect_timeout_ms = 10_000;
    rig.fake.set("refuse", true);
    let lock = hold_connect_lock(&rig, "nugget");
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::NotConnected);
    hosts.send("nugget", HostCmd::Connect);
    ev.state("nugget", &HostState::Connecting);
    hosts.send("nugget", HostCmd::Connect);
    hosts.send("nugget", HostCmd::Connect);
    drop(lock);
    ev.wait("failed", |e| {
        matches!(e.kind, HostEventKind::State(HostState::Failed(_)))
    });
    // (time for the dropped ones to have started a login, were they not)
    std::thread::sleep(Duration::from_secs(2));
    let opens = rig.count_calls("ControlMaster=yes");
    hosts.stop();
    assert_eq!(opens, 1, "states: {:?}", ev.states_of("nugget"));
    // a connect sent after the failure is a new request
    rig.fake.set("refuse", false);
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::NotConnected);
    hosts.send("nugget", HostCmd::Connect);
    ev.state("nugget", &HostState::Connected);
    hosts.stop();
    rig.assert_guarded(2);
    rig.assert_no_children();
    rig.ssh().disconnect(&rig.remote("nugget")).unwrap();
}

/// Hold `name`'s connect lock as `Ssh::connect` does (another process's
/// connect waiting for a key touch).
fn hold_connect_lock(rig: &Rig, name: &str) -> std::fs::File {
    use std::os::unix::fs::DirBuilderExt;
    let dir = rig.rt.path().join("ssh");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)
        .unwrap();
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{name}.lock")))
        .unwrap();
    rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    f
}

/// H3: `stop` does not wait while a worker waits for the connect lock that
/// another process holds.
#[test]
fn stop_does_not_wait_for_another_process_connect_lock() {
    let mut rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    rig.config.ssh.connect_timeout_ms = 10_000;
    let lock = hold_connect_lock(&rig, "nugget");
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::Connecting);
    std::thread::sleep(Duration::from_millis(300));
    let start = Instant::now();
    hosts.stop();
    let took = start.elapsed();
    drop(lock);
    assert!(took < Duration::from_secs(1), "{took:?}");
    rig.assert_guarded(0);
    rig.assert_no_children();
}

/// The pids of the processes whose command line holds `marker`.
fn pids_with(marker: &str) -> Vec<i32> {
    processes_with(marker)
        .iter()
        .filter_map(|l| l.split_whitespace().next()?.parse().ok())
        .collect()
}

/// H4: a wrapper script as `[ssh] binary` that runs its program as a child
/// (not through `exec`): stopping ends the child too.
#[test]
fn stop_ends_the_children_of_a_wrapper_script() {
    let mut rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    rig.config.ssh.connect_timeout_ms = 10_000;
    let marker = format!(
        "as-h4-marker-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let wrapper = rig.fake.dir.path().join("wrapper");
    ssh_fixture::write_script(
        &wrapper,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             /bin/sh -c 'while :; do sleep 0.2; done' {marker}\nexit 255\n"
        ),
    );
    rig.config.ssh.binary = wrapper.to_string_lossy().into_owned();
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::Connecting);
    common::wait_until("the wrapper's child", WAIT, || {
        !pids_with(&marker).is_empty()
    });
    hosts.stop();
    let deadline = Instant::now() + Duration::from_millis(1500);
    while !pids_with(&marker).is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let left = processes_with(&marker);
    for pid in pids_with(&marker) {
        if let Some(p) = rustix::process::Pid::from_raw(pid) {
            let _ = rustix::process::kill_process(p, rustix::process::Signal::KILL);
        }
    }
    assert!(left.is_empty(), "left running after stop: {left:?}");
}

/// H11: a stale socket file of a machine nobody asked to connect is
/// removed, not checked with ssh once per interval for ever.
#[test]
fn a_stale_socket_is_removed_and_not_checked_every_interval() {
    let rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Manual))]);
    let ssh = rig.ssh();
    let cp = ssh.control_path(&rig.remote("nugget")).unwrap();
    agent_swarm::core::ssh::ensure_private_dir(&ssh.socket_dir()).unwrap();
    std::fs::write(&cp, "stale").unwrap();
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::NotConnected);
    // three intervals (500 ms each)
    std::thread::sleep(Duration::from_millis(1800));
    let checks = rig.count_calls(" -O check ");
    let gone = !cp.exists();
    hosts.stop();
    // the check at start, and the one under the lock before the removal
    assert!(checks <= 2, "{checks} checks: {:#?}", rig.fake.calls());
    assert!(gone, "the stale socket file is still there");
    rig.assert_guarded(0);
    rig.assert_no_children();
}

/// Answers of the other machine that do not read, through a worker: an
/// empty one and one cut off are single failed fetches (still connected);
/// one of a newer format makes the machine need an update, over the open
/// connection, until a connect command tries again.
#[test]
fn odd_answers_of_the_other_machine() {
    let rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    // the remote program answers with the file `answer` while it exists
    let real = rig.fake.remote_bin.with_file_name("agent-swarm.real");
    ssh_fixture::remote_wrapper(&rig.remote, &real);
    let answer = rig.fake.dir.path().join("answer");
    ssh_fixture::write_script(
        &rig.fake.remote_bin,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             [ -e {a} ] && {{ cat {a}; exit 0; }}\nexec {real} \"$@\"\n",
            a = ssh_fixture::q(&answer.to_string_lossy()),
            real = ssh_fixture::q(&real.to_string_lossy()),
        ),
    );
    let set_answer = |text: Option<&str>| {
        let tmp = rig.fake.dir.path().join("answer.tmp");
        match text {
            Some(t) => {
                std::fs::write(&tmp, t).unwrap();
                std::fs::rename(&tmp, &answer).unwrap();
            }
            None => {
                let _ = std::fs::remove_file(&answer);
            }
        }
    };
    let good = agent_swarm::core::api::Snapshot::default().to_line();
    set_answer(Some(""));
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::Connected);
    let failed = |ev: &mut Events, what: &str| -> String {
        let e = ev.wait(what, |e| {
            matches!(e.kind, HostEventKind::FetchFailed { .. })
        });
        match e.kind {
            HostEventKind::FetchFailed { error, .. } => error,
            _ => unreachable!(),
        }
    };
    let error = failed(&mut ev, "an empty answer");
    assert!(error.contains("no output"), "{error}");
    set_answer(None);
    assert_eq!(
        titles(&ev.snapshot("nugget").snapshot.sessions),
        ["getaway", "shell"]
    );
    // cut off in the middle of its line
    set_answer(Some(&format!("motd\n{}\n", &good[..good.len() / 2])));
    let error = failed(&mut ev, "a cut answer");
    assert!(error.contains("bad JSON"), "{error}");
    set_answer(None);
    ev.snapshot("nugget");
    // a newer agent-swarm there: needs an update, the connection stays
    let newer = format!(
        "{}{{\"proto\":{}}}\n",
        agent_swarm::core::api::MARKER,
        agent_swarm::core::api::PROTO + 1
    );
    set_answer(Some(&newer));
    let e = ev.wait("needs update", |e| {
        matches!(e.kind, HostEventKind::State(HostState::Failed(_)))
    });
    let HostEventKind::State(HostState::Failed(f)) = e.kind else {
        unreachable!()
    };
    assert_eq!(f.problem, Problem::NeedsUpdate);
    assert!(f.connection_open, "{f:?}");
    // updated there: a connect command fetches again at once
    set_answer(None);
    hosts.send("nugget", HostCmd::Connect);
    ev.state("nugget", &HostState::Connected);
    ev.snapshot("nugget");
    hosts.stop();
    assert!(!ev.states_of("nugget").contains(&HostState::Lost));
    rig.assert_guarded(1);
    rig.assert_no_children();
    rig.ssh().disconnect(&rig.remote("nugget")).unwrap();
}

/// With `[ssh] channel` (the default outside these fixtures) the watcher's
/// fetches go through one long-lived `api serve` there: one ssh call for
/// all of them, the same snapshots, and nothing left at stop.
#[test]
fn with_the_channel_fetches_share_one_call_and_stop_ends_it() {
    let mut rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    rig.config.ssh.channel = true;
    let ssh = rig.ssh();
    let remote = rig.remote("nugget");
    let cp = ssh.control_path(&remote).unwrap();
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::Connected);
    for _ in 0..4 {
        let f = ev.snapshot("nugget");
        assert_eq!(titles(&f.snapshot.sessions), ["getaway", "shell"]);
        assert!(f.snapshot.error.is_none(), "{:?}", f.snapshot);
    }
    assert_eq!(rig.count_calls("api serve"), 1, "{:#?}", rig.fake.calls());
    assert_eq!(
        rig.count_calls("api snapshot"),
        0,
        "{:#?}",
        rig.fake.calls()
    );
    rig.assert_guarded(1);

    // the connection goes away: reported as lost, as without the channel
    std::fs::remove_file(&cp).unwrap();
    ev.state("nugget", &HostState::Lost);
    // one appears again: used, and fetched from
    ssh.connect(&remote, false).unwrap();
    ev.state("nugget", &HostState::Connected);
    ev.snapshot("nugget");
    ev.snapshot("nugget");

    hosts.stop();
    common::wait_until("everything of the fake to end", WAIT, || {
        processes_with(&format!("{}/", rig.fake.dir.path().display())).is_empty()
    });
    rig.assert_guarded(2);
    ssh.disconnect(&remote).unwrap();
}

/// A machine whose agent-swarm does not answer on the channel in time is
/// fetched from by single calls, and the watcher never leaves "connected".
#[test]
fn with_the_channel_a_machine_that_cannot_serve_is_fetched_as_before() {
    let mut rig = Rig::new(&[("nugget", host(&["herald"], ConnectMode::Auto))]);
    rig.config.ssh.channel = true;
    // `api serve` there is unknown (an older agent-swarm)
    let old = rig.fake.remote_bin.with_file_name("old");
    ssh_fixture::write_script(
        &old,
        &format!(
            "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n\
             if [ \"$1 $2\" = \"api serve\" ]; then echo \"error: unrecognized subcommand 'serve'\" >&2; exit 2; fi\n\
             exec {} \"$@\"\n",
            ssh_fixture::q(&rig.fake.remote_bin.to_string_lossy())
        ),
    );
    rig.config.hosts.get_mut("nugget").unwrap().bin = "~/bin/old".into();
    let (hosts, mut ev) = rig.start();
    ev.state("nugget", &HostState::Connected);
    for _ in 0..3 {
        let f = ev.snapshot("nugget");
        assert_eq!(titles(&f.snapshot.sessions), ["getaway", "shell"]);
    }
    hosts.stop();
    assert_eq!(ev.states_of("nugget").last(), Some(&HostState::Connected));
    assert!(
        !ev.seen
            .iter()
            .any(|e| matches!(e.kind, HostEventKind::FetchFailed { .. })),
        "{:#?}",
        ev.seen
    );
    assert_eq!(rig.count_calls("api serve"), 1);
    assert!(rig.count_calls("api snapshot") >= 3);
    rig.assert_no_children();
    rig.ssh().disconnect(&rig.remote("nugget")).unwrap();
}
