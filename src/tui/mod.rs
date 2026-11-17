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
//! * [`rows`] — grouping, filtering and parent/child nesting of the list.
//! * [`layout`] — the screen layout shared by reducer and view.
//! * [`runtime`] — terminal setup/teardown, the event loop and the worker
//!   threads (input, status passes, preview captures, mutating actions).
//!   The UI thread never calls tmux or the database; it redraws only when
//!   the state changed.
//! * [`ansi`], [`input`], [`text`] — SGR parsing for previews, a line
//!   editor, display-width helpers.

pub mod ansi;
pub mod app;
pub mod input;
pub mod keys;
pub mod layout;
pub mod rows;
pub mod runtime;
pub mod text;
pub mod theme;
pub mod view;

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
