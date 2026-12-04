//! Filesystem locations (XDG base directories with env overrides).
//!
//! | what            | override env              | default                              |
//! |-----------------|---------------------------|--------------------------------------|
//! | config dir      | `AGENT_SWARM_CONFIG_DIR`  | `$XDG_CONFIG_HOME/agent-swarm`       |
//! | data dir        | `AGENT_SWARM_DATA_DIR`    | `$XDG_DATA_HOME/agent-swarm`         |
//! | cache dir       | `AGENT_SWARM_CACHE_DIR`   | `$XDG_CACHE_HOME/agent-swarm`        |
//! | runtime dir     | `AGENT_SWARM_RUNTIME_DIR` | `$XDG_RUNTIME_DIR/agent-swarm`, else `/tmp/agent-swarm-<uid>` |
//!
//! Layout:
//! * `<config>/config.toml`
//! * `<data>/agent-swarm.db` (+ `-wal`, `-shm`)
//! * `<data>/runtime/<session-id>/` per-session generated files
//!   (identity.md, claude-settings.json) — removed with the session
//! * `<data>/tmux.conf` generated tmux server config
//! * `<data>/config.lock` held while the config file is rewritten
//! * `<cache>/logs/agent-swarm.log` (size-capped, rotated)
//! * `<runtime>/ssh/<host>.sock` shared SSH connections (see
//!   [`crate::core::ssh`]); the runtime dir is only created when needed

use std::path::{Path, PathBuf};

use crate::core::error::{Error, IoContext, Result};
use crate::core::util;

pub const ENV_CONFIG_DIR: &str = "AGENT_SWARM_CONFIG_DIR";
pub const ENV_DATA_DIR: &str = "AGENT_SWARM_DATA_DIR";
pub const ENV_CACHE_DIR: &str = "AGENT_SWARM_CACHE_DIR";
pub const ENV_RUNTIME_DIR: &str = "AGENT_SWARM_RUNTIME_DIR";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub cache_dir: PathBuf,
    /// Short-lived files that must stay short-pathed and private: the
    /// control sockets of shared SSH connections. Never created by
    /// [`Paths::ensure_dirs`]; [`crate::core::ssh`] creates it (0700) only
    /// to open a connection, and before every use of a socket or lock file
    /// in it checks that it and its `ssh` directory are this user's own and
    /// closed to everybody else.
    pub runtime_dir: PathBuf,
}

impl Paths {
    /// Resolve all directories from the process environment. A relative
    /// `AGENT_SWARM_*_DIR` is made absolute against the current directory:
    /// the paths are handed to hooks and sessions running elsewhere.
    ///
    /// A variable that is not valid UTF-8 is refused (never converted
    /// lossily, which would silently use another directory): the
    /// directories are handed to hooks (in a JSON settings file) and
    /// sessions as text. Except `$XDG_RUNTIME_DIR`: the session manager
    /// sets it, not the person, and only the SSH sockets would live there,
    /// so such a value is not used (as if unset: `/tmp/agent-swarm-<uid>`)
    /// instead of failing every command.
    pub fn from_env() -> Result<Paths> {
        for k in [
            ENV_CONFIG_DIR,
            ENV_DATA_DIR,
            ENV_CACHE_DIR,
            ENV_RUNTIME_DIR,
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
            runtime_dir: absolute(p.runtime_dir),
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
        // Sockets need a short path: `$XDG_RUNTIME_DIR` (a relative one is
        // ignored, as for the other XDG variables), else a per-user
        // directory in /tmp (anybody can create that name first: the SSH
        // layer checks its owner and mode before every use).
        let runtime_dir = match get(ENV_RUNTIME_DIR) {
            Some(v) => PathBuf::from(v),
            None => match get("XDG_RUNTIME_DIR")
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
            {
                Some(p) => p.join("agent-swarm"),
                None => PathBuf::from(format!("/tmp/agent-swarm-{}", util::current_uid())),
            },
        };
        Ok(Paths {
            config_dir,
            data_dir,
            cache_dir,
            runtime_dir,
        })
    }

    /// All directories rooted under one base directory (tests).
    pub fn under(root: &Path) -> Paths {
        Paths {
            config_dir: root.join("config"),
            data_dir: root.join("data"),
            cache_dir: root.join("cache"),
            runtime_dir: root.join("run"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// The lock taken around every rewrite of the config file (see
    /// [`crate::core::config::save_keys`]). In the data directory, not
    /// next to the config: nothing may appear in a config directory that
    /// is a dotfiles checkout, and a lock on that directory itself can be
    /// held by anybody who can read it. Not under [`Paths::runtime_root`]:
    /// `gc` walks that.
    pub fn config_lock_file(&self) -> PathBuf {
        self.data_dir.join("config.lock")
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

    /// The cached snapshot of another machine: `<cache>/hosts/<name>.json`.
    pub fn host_cache_file(&self, name: &str) -> PathBuf {
        self.cache_dir.join("hosts").join(format!("{name}.json"))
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
        // the config's lock is in the data directory, not next to it
        assert_eq!(
            p.config_lock_file(),
            PathBuf::from("/h/.local/share/agent-swarm/config.lock")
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

    #[test]
    fn runtime_dir_override_xdg_and_fallback() {
        let p = Paths::resolve(env(&[("HOME", "/h"), ("XDG_RUNTIME_DIR", "/run/user/7")])).unwrap();
        assert_eq!(p.runtime_dir, PathBuf::from("/run/user/7/agent-swarm"));
        let p = Paths::resolve(env(&[
            ("HOME", "/h"),
            ("XDG_RUNTIME_DIR", "/run/user/7"),
            ("AGENT_SWARM_RUNTIME_DIR", "/r"),
        ]))
        .unwrap();
        assert_eq!(p.runtime_dir, PathBuf::from("/r"));
        // none, empty or relative: the per-user directory in /tmp
        for xdg in [None, Some(""), Some("rel/run")] {
            let mut pairs = vec![("HOME", "/h")];
            if let Some(x) = xdg {
                pairs.push(("XDG_RUNTIME_DIR", x));
            }
            let p = Paths::resolve(env(&pairs)).unwrap();
            assert_eq!(
                p.runtime_dir,
                PathBuf::from(format!("/tmp/agent-swarm-{}", util::current_uid())),
                "{xdg:?}"
            );
        }
        assert_eq!(
            Paths::under(Path::new("/x")).runtime_dir,
            PathBuf::from("/x/run")
        );
    }

    /// `ensure_dirs` makes the session runtime and log directories private
    /// (also ones that were there already, open to others), and never
    /// creates the runtime directory of the SSH layer.
    #[test]
    fn ensure_dirs_makes_its_directories_private_and_leaves_the_runtime_dir_alone() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let p = Paths::under(root.path());
        std::fs::create_dir_all(p.log_dir()).unwrap();
        std::fs::set_permissions(p.log_dir(), std::fs::Permissions::from_mode(0o755)).unwrap();
        p.ensure_dirs().unwrap();
        let mode = |d: &Path| std::fs::metadata(d).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&p.runtime_root()), 0o700);
        assert_eq!(mode(&p.log_dir()), 0o700);
        assert_eq!(mode(&p.data_dir), 0o700);
        assert!(!p.runtime_dir.exists());
        // again: nothing changes
        p.ensure_dirs().unwrap();
        assert_eq!(mode(&p.log_dir()), 0o700);
    }

    /// A directory that cannot be created is an error that names it.
    #[test]
    fn ensure_dirs_names_a_directory_it_cannot_create() {
        let root = tempfile::tempdir().unwrap();
        let p = Paths::under(root.path());
        std::fs::write(&p.data_dir, "a file in its place").unwrap();
        let e = p.ensure_dirs().unwrap_err().to_string();
        assert!(e.contains(&p.data_dir.display().to_string()), "{e}");
    }

    /// The runtime directory as resolved is refused by the SSH layer before
    /// any use when it is open to others (as `/tmp/agent-swarm-<uid>` may
    /// be when somebody else made it first), and used once it is private.
    #[test]
    fn a_resolved_runtime_dir_open_to_others_is_refused_before_use() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::Builder::new()
            .prefix("as-p")
            .tempdir_in("/tmp")
            .unwrap();
        let rt = root.path().join("rt");
        let p = Paths::resolve(env(&[
            ("HOME", "/h"),
            ("AGENT_SWARM_RUNTIME_DIR", &rt.to_string_lossy()),
        ]))
        .unwrap();
        assert_eq!(p.runtime_dir, rt);
        let ssh = crate::core::ssh::Ssh::new(
            &crate::core::config::SshConfig {
                binary: "/nonexistent/ssh".into(),
                ..crate::core::config::SshConfig::default()
            },
            &p.runtime_dir,
        );
        let host = crate::core::ssh::Remote {
            name: "nugget".into(),
            dest: "nugget".into(),
            bin: "agent-swarm".into(),
        };
        // missing: not connected, and nothing is created
        assert_eq!(ssh.check(&host).unwrap(), crate::core::ssh::Check::Closed);
        assert!(!rt.exists());
        std::fs::create_dir_all(rt.join("ssh")).unwrap();
        std::fs::set_permissions(rt.join("ssh"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(&rt, std::fs::Permissions::from_mode(0o777)).unwrap();
        std::fs::write(rt.join("ssh/nugget.sock"), "").unwrap();
        let e = ssh.check(&host).unwrap_err().to_string();
        assert!(
            e.contains("mode 777") && e.contains(&rt.display().to_string()),
            "{e}"
        );
        // private: used (the missing binary is the next thing it meets)
        std::fs::set_permissions(&rt, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            ssh.check(&host),
            Err(crate::core::ssh::SshError::NotFound(_))
        ));
    }
}
