//! agent-swarm: a terminal session manager for AI coding agents.
//!
//! The crate is split into three layers:
//!
//! * [`core`] — everything that is not presentation: paths, config, the SQLite
//!   store, the tmux driver, the status engine, launch-command building, hooks,
//!   garbage collection, logging and perf counters. [`core::Context`] is the
//!   entry point; its methods (see `core/manager.rs`) are the public API that
//!   both the CLI and the TUI use.
//! * [`cli`] — the clap-based command line front end.
//! * [`tui`] — the interactive terminal UI (phase 2).
#![forbid(unsafe_code)]

pub mod cli;
pub mod core;
pub mod tui;

pub use crate::core::{Context, Error, Result};
