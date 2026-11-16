//! Interactive terminal UI (ratatui + crossterm).
//!
//! Architecture: pure state and IO are strictly separated.
//!
//! * [`app`] — the [`app::App`] state and its reducer
//!   `update(msg, now) -> Vec<Effect>`. No IO; time is injected.
//! * [`view`] — `render(&App, &mut Frame)`, a pure function of the state.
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
pub mod layout;
pub mod rows;
pub mod runtime;
pub mod text;
pub mod view;

use crate::core::Context;

/// Run the TUI (blocks until the user quits). Needs a terminal.
pub fn run(ctx: Context) -> anyhow::Result<()> {
    runtime::run(ctx)
}
