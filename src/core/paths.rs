//! Filesystem locations (XDG base directories with env overrides).
//!
//! | what            | override env              | default                              |
//! |-----------------|---------------------------|--------------------------------------|
//! | config dir      | `AGENT_SWARM_CONFIG_DIR`  | `$XDG_CONFIG_HOME/agent-swarm`       |
//! | data dir        | `AGENT_SWARM_DATA_DIR`    | `$XDG_DATA_HOME/agent-swarm`         |
//! | cache dir       | `AGENT_SWARM_CACHE_DIR`   | `$XDG_CACHE_HOME/agent-swarm`        |
//!
//! Layout:
//! * `<config>/config.toml`
//! * `<data>/agent-swarm.db` (+ `-wal`, `-shm`)
//! * `<data>/runtime/<session-id>/` per-session generated files
//!   (identity.md, claude-settings.json) — removed with the session
//! * `<data>/tmux.conf` generated tmux server config
//! * `<cache>/logs/agent-swarm.log` (size-capped, rotated)

use std::path::{Path, PathBuf};

use crate::core::error::{Error, IoContext, Result};

pub const ENV_CONFIG_DIR: &str = "AGENT_SWARM_CONFIG_DIR";
pub const ENV_DATA_DIR: &str = "AGENT_SWARM_DATA_DIR";
pub const ENV_CACHE_DIR: &str = "AGENT_SWARM_CACHE_DIR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
}

impl Paths {
    /// Resolve all directories from the process environment. A relative
    /// `AGENT_SWARM_*_DIR` is made absolute against the current directory:
    /// the paths are handed to hooks and sessions running elsewhere.
    ///
    /// A variable that is not valid UTF-8 is refused (never converted
    /// lossily, which would silently use another directory): the
    /// directories are handed to hooks (in a JSON settings file) and
    /// sessions as text.
    pub fn from_env() -> Result<Paths> {
        for k in [
            ENV_CONFIG_DIR,
            ENV_DATA_DIR,
            ENV_CACHE_DIR,
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "HOME",
        ] {
            if let Some(v) = std::env::var_os(k).filter(|v| v.to_str().is_none()) {
                return Err(Error::Invalid(format!(
                    "${k} is not valid UTF-8 ({}); agent-swarm needs UTF-8 directory names \
                     (they are passed to hooks and sessions as text)",
                    v.to_string_lossy()
                )));
            }
        }
        let p = Paths::resolve(|k| std::env::var(k).ok())?;
        Ok(Paths {
            config_dir: absolute(p.config_dir),
            data_dir: absolute(p.data_dir),
            cache_dir: absolute(p.cache_dir),
        })
    }

    /// Resolve with an injectable env lookup (for tests).
    pub fn resolve(env: impl Fn(&str) -> Option<String>) -> Result<Paths> {
        let get = |k: &str| env(k).filter(|v| !v.is_empty());
        let home = get("HOME").map(PathBuf::from);
        let base = |xdg: &str, fallback: &str, what: &'static str| -> Result<PathBuf> {
            if let Some(v) = get(xdg) {
                let p = PathBuf::from(v);
                if p.is_absolute() {
                    return Ok(p.join("agent-swarm"));
                }
            }
            home.as_ref()
                .map(|h| h.join(fallback).join("agent-swarm"))
                .ok_or(Error::NoHome(what))
        };
        let config_dir = match get(ENV_CONFIG_DIR) {
            Some(v) => PathBuf::from(v),
            None => base("XDG_CONFIG_HOME", ".config", "the config directory")?,
        };
        let data_dir = match get(ENV_DATA_DIR) {
            Some(v) => PathBuf::from(v),
            None => base("XDG_DATA_HOME", ".local/share", "the data directory")?,
        };
        let cache_dir = match get(ENV_CACHE_DIR) {
            Some(v) => PathBuf::from(v),
            None => base("XDG_CACHE_HOME", ".cache", "the cache directory")?,
        };
        Ok(Paths {
            config_dir,
            data_dir,
            cache_dir,
        })
    }

    /// All three directories rooted under one base directory (tests).
    pub fn under(root: &Path) -> Paths {
        Paths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    pub fn db_file(&self) -> PathBuf {
        self.data_dir.join("agent-swarm.db")
    }

    pub fn runtime_root(&self) -> PathBuf {
        self.data_dir.join("runtime")
    }

    /// Per-session runtime directory, keyed by session id.
    pub fn session_runtime_dir(&self, session_id: &str) -> PathBuf {
        self.runtime_root().join(session_id)
    }

    pub fn tmux_conf(&self) -> PathBuf {
        self.data_dir.join("tmux.conf")
    }

    pub fn log_dir(&self) -> PathBuf {
        self.cache_dir.join("logs")
    }

    pub fn log_file(&self) -> PathBuf {
        self.log_dir().join("agent-swarm.log")
    }

    /// Create the data, runtime and log directories (config dir is only
    /// created when a config file is written). They hold pane output, inbox
    /// bodies and logs: the runtime and log directories are made private
    /// (0700), and so is the data directory when it is created here.
    pub fn ensure_dirs(&self) -> Result<()> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let mut b = std::fs::DirBuilder::new();
        b.recursive(true).mode(0o700);
        for d in [self.data_dir.clone(), self.runtime_root(), self.log_dir()] {
            b.create(&d).ctx(|| format!("creating {}", d.display()))?;
        }
        for d in [self.runtime_root(), self.log_dir()] {
            let private = std::fs::metadata(&d).is_ok_and(|m| m.permissions().mode() & 0o077 == 0);
            if !private {
                std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o700))
                    .ctx(|| format!("restricting {}", d.display()))?;
            }
        }
        Ok(())
    }
}

/// `p` made absolute against the current directory (unchanged if that
/// fails or it already is).
pub fn absolute(p: PathBuf) -> PathBuf {
    if p.is_absolute() {
        return p;
    }
    std::path::absolute(&p).unwrap_or(p)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| m.get(k).cloned()
    }

    #[test]
    fn defaults_from_home() {
        let p = Paths::resolve(env(&[("HOME", "/h")])).unwrap();
        assert_eq!(p.config_dir, PathBuf::from("/h/.config/agent-swarm"));
        assert_eq!(p.data_dir, PathBuf::from("/h/.local/share/agent-swarm"));
        assert_eq!(p.cache_dir, PathBuf::from("/h/.cache/agent-swarm"));
        assert_eq!(
            p.db_file(),
            PathBuf::from("/h/.local/share/agent-swarm/agent-swarm.db")
        );
    }

    #[test]
    fn xdg_and_overrides() {
        let p = Paths::resolve(env(&[
            ("HOME", "/h"),
            ("XDG_CONFIG_HOME", "/xc"),
            ("XDG_DATA_HOME", "relative-ignored"),
            ("AGENT_SWARM_CACHE_DIR", "/override/cache"),
        ]))
        .unwrap();
        assert_eq!(p.config_dir, PathBuf::from("/xc/agent-swarm"));
        assert_eq!(p.data_dir, PathBuf::from("/h/.local/share/agent-swarm"));
        assert_eq!(p.cache_dir, PathBuf::from("/override/cache"));
    }

    #[test]
    fn no_home_without_overrides_is_error() {
        assert!(Paths::resolve(env(&[])).is_err());
        let p = Paths::resolve(env(&[
            ("AGENT_SWARM_CONFIG_DIR", "/c"),
            ("AGENT_SWARM_DATA_DIR", "/d"),
            ("AGENT_SWARM_CACHE_DIR", "/k"),
        ]))
        .unwrap();
        assert_eq!(
            p.session_runtime_dir("abc"),
            PathBuf::from("/d/runtime/abc")
        );
        assert_eq!(p.log_file(), PathBuf::from("/k/logs/agent-swarm.log"));
    }
}
