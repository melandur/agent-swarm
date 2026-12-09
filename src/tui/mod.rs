//! Interactive terminal UI (ratatui + crossterm).
//!
//! Architecture: pure state and IO are strictly separated.
//!
//! * [`app`] — the [`app::App`] state and its reducer
//!   `update(msg, now) -> Vec<Effect>`. No IO; time is injected.
//! * [`keys`] — the action table (every key and every key hint comes from
//!   it), the key syntax and the effective keymap from `[keys]`.
//! * [`view`] — `render(&App, &mut Frame)`, a pure function of the state,
//!   drawn with the [`theme`] styles only (ANSI palette and modifiers, so
//!   the UI follows the terminal theme).
//! * [`world`] — one "world" per machine ([`world::HostId`]): its last
//!   status pass and its fold state. Sessions are keyed by machine and id
//!   ([`world::SessionKey`]).
//! * [`rows`] — machines, grouping, filtering and parent/child nesting of
//!   the list.
//! * [`layout`] — the screen layout shared by reducer and view.
//! * [`runtime`] — terminal setup/teardown, the event loop and the worker
//!   threads (input, status passes, preview captures, mutating actions).
//!   The UI thread never calls tmux or the database; it redraws only when
//!   the state changed.
//! * [`remote_actions`] — an action carried out on another machine (its
//!   agent-swarm's command with `--json` over the shared connection).
//! * [`ansi`], [`input`], [`text`], [`clipboard`] — SGR parsing for
//!   previews, a line editor, display-width helpers, copying to the
//!   clipboard.

pub mod ansi;
pub mod app;
pub mod clipboard;
pub mod input;
pub mod keys;
pub mod layout;
pub mod remote_actions;
pub mod rows;
pub mod runtime;
pub mod standby;
pub mod text;
pub mod theme;
pub mod view;
pub mod world;

use crate::core::Context;

/// Options of the TUI (`agent-swarm [-g <group>]`).
#[derive(Debug, Clone, Default)]
pub struct TuiOptions {
    /// Show only this group; new sessions default to it.
    pub group: Option<String>,
}

/// Run the TUI (blocks until the user quits). Needs a terminal. Returns
/// the signal that ended it, if one did.
pub fn run(ctx: Context, opts: TuiOptions) -> anyhow::Result<Option<i32>> {
    runtime::run(ctx, opts)
}
