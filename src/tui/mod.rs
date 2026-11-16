//! Interactive terminal UI (phase 2).
//!
//! Phase 2 builds this with ratatui + crossterm. Suggested shape:
//!
//! * own the [`Context`] passed in; spawn a background thread with its own
//!   [`Context::open_db`] connection (or a second `Context::load()`) that runs
//!   [`Context::status_pass`] every `config.status.interval_ms` and sends the
//!   resulting [`crate::core::PassReport`] (sessions + snapshot) over a channel;
//! * render from the latest report; preview one session on demand with
//!   [`Context::capture_output`];
//! * attach with [`Context::attach`] after leaving the alternate screen;
//! * call [`Context::flush_perf`] periodically and on exit.

use crate::core::Context;

/// Run the TUI. Phase 1 stub.
pub fn run(ctx: Context) -> anyhow::Result<()> {
    let _ = ctx;
    println!("agent-swarm: the TUI is not built yet (phase 2). Try `agent-swarm --help`.");
    Ok(())
}
