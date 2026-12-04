//! Typed errors for the core library.

use std::path::PathBuf;

use crate::core::tmux::TmuxError;

/// Result alias used throughout the core.
pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("config error in {path}: {message}")]
    Config { path: PathBuf, message: String },

    /// No `#[source]`: the message already is the whole story (rusqlite's
    /// own source would repeat it in an error chain).
    #[error("database error: {}", db_message(.0))]
    Db(rusqlite::Error),

    /// An error opening (or initialising) the database file `path`.
    #[error("database {}: {}", .path.display(), db_message(.error))]
    DbFile {
        path: PathBuf,
        error: rusqlite::Error,
    },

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

    #[error(transparent)]
    Ssh(#[from] crate::core::ssh::SshError),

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

impl From<rusqlite::Error> for Error {
    fn from(e: rusqlite::Error) -> Error {
        Error::Db(e)
    }
}

/// One line for a SQLite error, without rusqlite's repetitions ("file is
/// not a database: Error code 26: file is not a database").
fn db_message(e: &rusqlite::Error) -> String {
    match e {
        rusqlite::Error::SqliteFailure(f, Some(msg)) => {
            let code = f.to_string();
            let desc = code.split_once(": ").map_or(code.as_str(), |(_, d)| d);
            if msg == desc {
                msg.clone()
            } else {
                format!("{msg} ({desc})")
            }
        }
        rusqlite::Error::SqliteFailure(f, None) => {
            let code = f.to_string();
            code.split_once(": ")
                .map_or(code.clone(), |(_, d)| d.to_string())
        }
        other => other.to_string(),
    }
}

impl Error {
    /// Name the database file in an error from opening it.
    pub fn at_db(self, path: &std::path::Path) -> Error {
        match self {
            Error::Db(error) => Error::DbFile {
                path: path.to_path_buf(),
                error,
            },
            other => other,
        }
    }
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
