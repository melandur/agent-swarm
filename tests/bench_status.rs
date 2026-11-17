//! Status-pass timing over N live shell sessions on a private tmux socket.
//! Run: cargo test --release --test bench_status -- --ignored --nocapture
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use agent_swarm::core::config::Config;
use agent_swarm::core::paths::Paths;
use agent_swarm::core::{Context, NewSession};

#[test]
#[ignore]
fn bench_status_pass() {
    let n: usize = std::env::var("BENCH_SESSIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let mut config = Config::default();
    // the scope (default "auto") is not what is measured here
    config.tmux.launch_as = agent_swarm::core::config::LaunchAs::Direct;
    config.tmux.socket_name = format!("agent-swarm-bench-{}", std::process::id());
    config.tmux.load_user_config = false;
    config.default_tool = "shell".into();
    config.tools.insert(
        "shell".into(),
        agent_swarm::core::config::ToolConfig {
            command: "/bin/sh".into(),
            ..Default::default()
        },
    );
    let socket = config.tmux.socket_name.clone();
    let mut ctx = Context::from_parts(Paths::under(dir.path()), config).unwrap();
    // from_parts honours $AGENT_SWARM_SOCKET (set inside every session):
    // unpinned, the bench would start its shells on, and finally kill, the
    // user's real server.
    ctx.tmux = agent_swarm::core::Tmux::new("tmux", &socket, ctx.tmux.timeout());
    for i in 0..n {
        let s = ctx
            .add_session(NewSession {
                path: work.clone(),
                title: Some(format!("s{i}")),
                no_parent: true,
                ..NewSession::default()
            })
            .unwrap();
        ctx.start_session(&s.id).unwrap();
    }
    std::thread::sleep(Duration::from_millis(500));
    for _ in 0..30 {
        ctx.status_pass().unwrap();
    }
    let mut times: Vec<Duration> = Vec::new();
    for _ in 0..300 {
        let t = Instant::now();
        let r = ctx.status_pass().unwrap();
        times.push(t.elapsed());
        assert!(r.tmux_error.is_none());
    }
    times.sort();
    let mean = times.iter().sum::<Duration>() / times.len() as u32;
    println!(
        "BENCH sessions={n} passes={} mean={:.3}ms median={:.3}ms p95={:.3}ms min={:.3}ms",
        times.len(),
        mean.as_secs_f64() * 1e3,
        times[times.len() / 2].as_secs_f64() * 1e3,
        times[times.len() * 95 / 100].as_secs_f64() * 1e3,
        times[0].as_secs_f64() * 1e3,
    );
    // What the TUI runs every interval: the pass plus groups, the last
    // death of each session and the recover summary.
    let extras = agent_swarm::core::PassExtras {
        groups: true,
        last_deaths: true,
    };
    let mut tui: Vec<Duration> = Vec::new();
    for _ in 0..300 {
        let t = Instant::now();
        let r = ctx.status_pass_with(extras).unwrap();
        let _ = agent_swarm::core::recover::summary(&ctx, &r, None).unwrap();
        tui.push(t.elapsed());
    }
    tui.sort();
    let tmean = tui.iter().sum::<Duration>() / tui.len() as u32;
    println!(
        "BENCH-TUI sessions={n} passes={} mean={:.3}ms median={:.3}ms p95={:.3}ms",
        tui.len(),
        tmean.as_secs_f64() * 1e3,
        tui[tui.len() / 2].as_secs_f64() * 1e3,
        tui[tui.len() * 95 / 100].as_secs_f64() * 1e3,
    );
    let _ = ctx.tmux.kill_server();
    let _ = std::fs::remove_file(ctx.tmux.socket_path());
}
