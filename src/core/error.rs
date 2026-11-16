//! Typed errors for the core library.

use std::path::PathBuf;

use crate::core::tmux::TmuxError;

/// Result alias used throughout the core.
pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("config error in {path}: {message}")]
    Config { path: PathBuf, message: String },

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error(
        "database at {path} has schema version {found}, but this agent-swarm only knows up to {supported}; upgrade agent-swarm"
    )]
    SchemaTooNew {
        path: PathBuf,
        found: i64,
        supported: i64,
    },

    #[error(transparent)]
    Tmux(#[from] TmuxError),

    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },

    #[error("no session matches '{0}'")]
    SessionNotFound(String),

    #[error("'{query}' is ambiguous; candidates:\n{}", format_candidates(.candidates))]
    Ambiguous {
        query: String,
        candidates: Vec<(String, String)>,
    },

    #[error("no group named '{0}'")]
    GroupNotFound(String),

    #[error("session '{0}' is already running")]
    AlreadyRunning(String),

    #[error("session '{0}' is not running")]
    NotRunning(String),

    #[error("{0}")]
    Invalid(String),

    #[error("could not determine {0}; set $HOME or the AGENT_SWARM_* directory overrides")]
    NoHome(&'static str),

    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

fn format_candidates(c: &[(String, String)]) -> String {
    c.iter()
        .map(|(id, title)| format!("  {}  {}", crate::core::util::short_id(id), title))
        .collect::<Vec<_>>()
        .join("\n")
}

impl Error {
    /// Wrap an io error with a human readable context.
    pub fn io(context: impl Into<String>, source: std::io::Error) -> Error {
        Error::Io {
            context: context.into(),
            source,
        }
    }
}

/// Extension to attach context to io results.
pub trait IoContext<T> {
    fn ctx(self, context: impl FnOnce() -> String) -> Result<T>;
}

impl<T> IoContext<T> for std::result::Result<T, std::io::Error> {
    fn ctx(self, context: impl FnOnce() -> String) -> Result<T> {
        self.map_err(|e| Error::io(context(), e))
    }
}
