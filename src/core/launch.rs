//! Building the command line, environment and runtime files for a session.
//!
//! Everything here is pure (inputs in, [`LaunchSpec`] out); the manager
//! writes the files and asks tmux to run the command.
//!
//! Claude Code specifics (verified against Claude Code 2.1.x docs/`--help`):
//! * first start: `--session-id <uuid>`; restart: `--resume <uuid>`;
//! * a fork's first start: `--resume <source uuid> --fork-session` ("when
//!   resuming, create a new session ID instead of reusing the original");
//!   `--help` does not say `--session-id` may pick that new id, so it is
//!   learned from the first hook (`SessionStart`, source `fork`);
//! * `--settings <file>` adds a per-session settings file whose `hooks` are
//!   merged with the user's own hooks (settings levels merge hook entries), so
//!   the user's settings.json is never edited;
//! * `--append-system-prompt-file <identity.md>` appends the identity text;
//! * `CLAUDE_CONFIG_DIR` selects the account; it is *not* exported when it
//!   equals the default `~/.claude`, because setting it also moves
//!   `~/.claude.json` into that directory and would look like a fresh login.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::core::config::Config;
use crate::core::error::{Error, Result};
use crate::core::model::{Session, Tool};
use crate::core::paths::Paths;
use crate::core::util::{self, sh_quote};

pub const ENV_SESSION_ID: &str = "AGENT_SWARM_SESSION_ID";
pub const ENV_BIN: &str = "AGENT_SWARM_BIN";

/// Claude hook events agent-swarm subscribes to.
pub const CLAUDE_HOOK_EVENTS: &[&str] = &[
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PermissionRequest",
    "Notification",
    "Stop",
    "StopFailure",
    "SessionEnd",
];

/// Events whose hooks take a tool-name matcher.
const TOOL_MATCHER_EVENTS: &[&str] = &["PreToolUse", "PostToolUse", "PermissionRequest"];

/// Seconds Claude waits for one of our hooks before cancelling it.
pub const HOOK_TIMEOUT_SECS: u64 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    /// New conversation (`--session-id`).
    Fresh,
    /// Continue the stored conversation (`--resume`).
    Resume,
    /// A new conversation that starts as a copy of the session's
    /// `fork_from` conversation (`--resume <id> --fork-session`; Claude
    /// picks the new id, a hook reports it).
    Fork,
}

/// Everything needed to start a session.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchSpec {
    /// Program + args; empty means the tmux server's default shell.
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: PathBuf,
    /// Claude conversation id used for this launch.
    pub tool_session_id: Option<String>,
    pub mode: LaunchMode,
    /// Files to write before launching (path, contents).
    pub files: Vec<(PathBuf, String)>,
}

/// Inputs for [`build`]; all environment lookups are injected for testing.
#[derive(Debug, Clone)]
pub struct LaunchInputs<'a> {
    pub session: &'a Session,
    pub config: &'a Config,
    pub paths: &'a Paths,
    /// Absolute agent-swarm binary path (hook commands).
    pub exe: &'a Path,
    pub socket: &'a str,
    pub home: Option<&'a Path>,
    pub mode: LaunchMode,
    /// Generation of this launch (embedded in hook commands).
    pub launch_gen: i64,
    /// Conversation id to use for a fresh claude start.
    pub fresh_tool_session_id: &'a str,
    /// Rendered identity.md contents.
    pub identity: &'a str,
    /// `AGENT_SWARM_*_DIR` overrides in effect, propagated into the session.
    pub passthrough_env: &'a [(String, String)],
}

pub fn identity_path(paths: &Paths, session_id: &str) -> PathBuf {
    paths.session_runtime_dir(session_id).join("identity.md")
}

/// Settings file for one launch generation. A new file per launch means a
/// dying previous process can never pick up (via settings reload) hooks that
/// carry the new generation.
pub fn claude_settings_path(paths: &Paths, session_id: &str, launch_gen: i64) -> PathBuf {
    paths
        .session_runtime_dir(session_id)
        .join(format!("claude-settings-{launch_gen}.json"))
}

/// The hook command line for one event.
pub fn hook_command(
    exe: &Path,
    event: &str,
    session_id: &str,
    data_dir: &Path,
    launch_gen: i64,
) -> String {
    format!(
        "{} hook {} --session {} --gen {} --data-dir {}",
        sh_quote(&exe.to_string_lossy()),
        event,
        sh_quote(session_id),
        launch_gen,
        sh_quote(&data_dir.to_string_lossy())
    )
}

/// The per-session settings JSON passed with `--settings`.
pub fn claude_settings_json(
    exe: &Path,
    session_id: &str,
    data_dir: &Path,
    launch_gen: i64,
) -> serde_json::Value {
    let mut hooks = serde_json::Map::new();
    for ev in CLAUDE_HOOK_EVENTS {
        let handler = json!({
            "type": "command",
            "command": hook_command(exe, ev, session_id, data_dir, launch_gen),
            "timeout": HOOK_TIMEOUT_SECS,
        });
        let group = if TOOL_MATCHER_EVENTS.contains(ev) {
            json!({ "matcher": "*", "hooks": [handler] })
        } else {
            json!({ "hooks": [handler] })
        };
        hooks.insert((*ev).to_string(), json!([group]));
    }
    json!({ "hooks": hooks })
}

/// Build the launch spec for a session.
pub fn build(inp: &LaunchInputs<'_>) -> Result<LaunchSpec> {
    let s = inp.session;
    let tool_cfg = inp.config.tool_config(&s.tool);
    let mut env: Vec<(String, String)> = vec![
        (ENV_SESSION_ID.into(), s.id.clone()),
        (
            crate::core::config::ENV_SOCKET.into(),
            inp.socket.to_string(),
        ),
        (ENV_BIN.into(), inp.exe.to_string_lossy().into_owned()),
    ];
    env.extend(inp.passthrough_env.iter().cloned());

    if let Some(acc_name) = &s.account {
        let acc = inp.config.accounts.get(acc_name).ok_or_else(|| {
            Error::Invalid(format!(
                "session uses unknown account '{acc_name}' (not in config)"
            ))
        })?;
        if s.tool == Tool::Claude {
            if let Some(dir) = inp.config.account_claude_dir(acc_name, inp.home) {
                let is_default = inp.home.is_some_and(|h| dir == h.join(".claude"));
                // `~/...` without a HOME stays unexpanded: exported, Claude
                // would use a directory literally named `~` under the
                // session's working directory.
                let unresolved = dir.to_string_lossy().starts_with('~');
                if unresolved {
                    log::warn!(
                        "account '{acc_name}': claude_config_dir {} cannot be resolved without \
                         HOME; CLAUDE_CONFIG_DIR is not set",
                        dir.display()
                    );
                }
                if !is_default && !unresolved {
                    env.push((
                        "CLAUDE_CONFIG_DIR".into(),
                        dir.to_string_lossy().into_owned(),
                    ));
                }
            }
        }
        env.extend(acc.env.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    env.extend(tool_cfg.env.iter().map(|(k, v)| (k.clone(), v.clone())));

    let command = util::expand_tilde(tool_cfg.command.trim(), inp.home)
        .to_string_lossy()
        .into_owned();
    let mut files = Vec::new();
    let mut tool_session_id = None;
    let mut mode = LaunchMode::Fresh;
    let argv: Vec<String> = match &s.tool {
        Tool::Shell => {
            if command.is_empty() {
                Vec::new()
            } else {
                std::iter::once(command)
                    .chain(tool_cfg.args.iter().cloned())
                    .collect()
            }
        }
        Tool::Custom(name) => {
            if command.is_empty() {
                return Err(Error::Invalid(format!("[tools.{name}] has no command")));
            }
            std::iter::once(command)
                .chain(tool_cfg.args.iter().cloned())
                .collect()
        }
        Tool::Claude => {
            let command = if command.is_empty() {
                "claude".to_string()
            } else {
                command
            };
            let settings = claude_settings_path(inp.paths, &s.id, inp.launch_gen);
            let identity = identity_path(inp.paths, &s.id);
            let settings_json =
                claude_settings_json(inp.exe, &s.id, &inp.paths.data_dir, inp.launch_gen);
            files.push((
                settings.clone(),
                serde_json::to_string_pretty(&settings_json)?,
            ));
            files.push((identity.clone(), inp.identity.to_string()));
            let mut argv = vec![command];
            argv.extend(tool_cfg.args.iter().cloned());
            match (
                inp.mode,
                s.tool_session_id.as_deref(),
                s.fork_from.as_deref(),
            ) {
                // The fork's own id is not known before Claude reports it.
                (LaunchMode::Fork, _, Some(origin)) => {
                    mode = LaunchMode::Fork;
                    argv.extend([
                        "--resume".into(),
                        origin.to_string(),
                        "--fork-session".into(),
                    ]);
                }
                (LaunchMode::Resume, Some(id), _) => {
                    mode = LaunchMode::Resume;
                    argv.extend(["--resume".into(), id.to_string()]);
                    tool_session_id = Some(id.to_string());
                }
                _ => {
                    let id = inp.fresh_tool_session_id.to_string();
                    argv.extend(["--session-id".into(), id.clone()]);
                    tool_session_id = Some(id);
                }
            }
            argv.push("--settings".into());
            argv.push(settings.to_string_lossy().into_owned());
            argv.push("--append-system-prompt-file".into());
            argv.push(identity.to_string_lossy().into_owned());
            argv
        }
    };
    Ok(LaunchSpec {
        argv,
        env,
        cwd: PathBuf::from(&s.path),
        tool_session_id,
        mode,
        files,
    })
}

/// Env overrides of agent-swarm's own directories (the runtime dir too:
/// SSH control sockets), to propagate into sessions so nested
/// `agent-swarm` calls use the same store and connections.
pub fn passthrough_env() -> Vec<(String, String)> {
    [
        crate::core::paths::ENV_CONFIG_DIR,
        crate::core::paths::ENV_DATA_DIR,
        crate::core::paths::ENV_CACHE_DIR,
        crate::core::paths::ENV_RUNTIME_DIR,
    ]
    .iter()
    .filter_map(|k| {
        std::env::var(k).ok().filter(|v| !v.is_empty()).map(|v| {
            // relative to this process's cwd, not the session's
            let v = crate::core::paths::absolute(v.into());
            ((*k).to_string(), v.to_string_lossy().into_owned())
        })
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::AccountConfig;
    use crate::core::db::tests::sample;

    fn cfg() -> Config {
        let mut c = Config::default();
        c.accounts.insert(
            "work".into(),
            AccountConfig {
                claude_config_dir: Some("~/.claude-work".into()),
                env: [("WORK".to_string(), "1".to_string())]
                    .into_iter()
                    .collect(),
            },
        );
        c.accounts.insert(
            "personal".into(),
            AccountConfig {
                claude_config_dir: Some("~/.claude".into()),
                env: Default::default(),
            },
        );
        c.tools.insert(
            "aider".into(),
            crate::core::config::ToolConfig {
                command: "aider".into(),
                args: vec!["--yes".into()],
                env: Default::default(),
            },
        );
        c
    }

    fn inputs<'a>(
        s: &'a Session,
        c: &'a Config,
        p: &'a Paths,
        mode: LaunchMode,
    ) -> LaunchInputs<'a> {
        LaunchInputs {
            session: s,
            config: c,
            paths: p,
            exe: Path::new("/opt/agent swarm/bin/agent-swarm"),
            socket: "sock",
            home: Some(Path::new("/home/u")),
            mode,
            launch_gen: 3,
            fresh_tool_session_id: "11111111-1111-4111-8111-111111111111",
            identity: "# identity",
            passthrough_env: &[],
        }
    }

    fn env_get<'a>(spec: &'a LaunchSpec, k: &str) -> Option<&'a str> {
        spec.env
            .iter()
            .find(|(kk, _)| kk == k)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn claude_fresh() {
        let c = cfg();
        let p = Paths::under(Path::new("/r"));
        let mut s = sample("sid", "t");
        s.tool = Tool::Claude;
        s.path = "/work/proj".into();
        s.account = Some("work".into());
        let spec = build(&inputs(&s, &c, &p, LaunchMode::Fresh)).unwrap();
        assert_eq!(
            spec.argv,
            vec![
                "claude",
                "--session-id",
                "11111111-1111-4111-8111-111111111111",
                "--settings",
                "/r/data/runtime/sid/claude-settings-3.json",
                "--append-system-prompt-file",
                "/r/data/runtime/sid/identity.md",
            ]
        );
        assert_eq!(spec.mode, LaunchMode::Fresh);
        assert_eq!(spec.cwd, PathBuf::from("/work/proj"));
        assert_eq!(
            env_get(&spec, "CLAUDE_CONFIG_DIR"),
            Some("/home/u/.claude-work")
        );
        assert_eq!(env_get(&spec, "WORK"), Some("1"));
        assert_eq!(env_get(&spec, ENV_SESSION_ID), Some("sid"));
        assert_eq!(env_get(&spec, "AGENT_SWARM_SOCKET"), Some("sock"));
        assert_eq!(spec.files.len(), 2);
        assert_eq!(
            spec.tool_session_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
    }

    #[test]
    fn claude_resume_and_default_account_dir_not_exported() {
        let c = cfg();
        let p = Paths::under(Path::new("/r"));
        let mut s = sample("sid", "t");
        s.tool = Tool::Claude;
        s.account = Some("personal".into());
        s.tool_session_id = Some("22222222-2222-4222-8222-222222222222".into());
        s.tool_resumable = true;
        let spec = build(&inputs(&s, &c, &p, LaunchMode::Resume)).unwrap();
        assert_eq!(spec.argv[1], "--resume");
        assert_eq!(spec.argv[2], "22222222-2222-4222-8222-222222222222");
        assert_eq!(spec.mode, LaunchMode::Resume);
        assert_eq!(env_get(&spec, "CLAUDE_CONFIG_DIR"), None);
    }

    /// A fork's first start resumes the source's conversation with
    /// `--fork-session` (Claude picks the new id); later starts resume the
    /// fork's own.
    #[test]
    fn claude_fork_and_its_later_resume() {
        let c = cfg();
        let p = Paths::under(Path::new("/r"));
        let mut s = sample("sid", "t");
        s.tool = Tool::Claude;
        s.fork_from = Some("22222222-2222-4222-8222-222222222222".into());
        let spec = build(&inputs(&s, &c, &p, LaunchMode::Fork)).unwrap();
        assert_eq!(
            spec.argv,
            vec![
                "claude",
                "--resume",
                "22222222-2222-4222-8222-222222222222",
                "--fork-session",
                "--settings",
                "/r/data/runtime/sid/claude-settings-3.json",
                "--append-system-prompt-file",
                "/r/data/runtime/sid/identity.md",
            ]
        );
        assert_eq!(spec.mode, LaunchMode::Fork);
        assert_eq!(spec.tool_session_id, None, "the fork's id is not known yet");
        // its own id learned: an ordinary resume of that one
        s.fork_from = None;
        s.tool_session_id = Some("33333333-3333-4333-8333-333333333333".into());
        s.tool_resumable = true;
        let spec = build(&inputs(&s, &c, &p, LaunchMode::Resume)).unwrap();
        assert_eq!(
            spec.argv[1..3],
            ["--resume", "33333333-3333-4333-8333-333333333333"]
        );
        assert!(!spec.argv.contains(&"--fork-session".to_string()));
        // Fork without an origin is a fresh start, never a plain resume
        let spec = build(&inputs(&s, &c, &p, LaunchMode::Fork)).unwrap();
        assert_eq!(spec.argv[1], "--session-id");
        assert_eq!(spec.mode, LaunchMode::Fresh);
    }

    #[test]
    fn unknown_account_is_error() {
        let c = cfg();
        let p = Paths::under(Path::new("/r"));
        let mut s = sample("sid", "t");
        s.tool = Tool::Claude;
        s.account = Some("ghost".into());
        assert!(build(&inputs(&s, &c, &p, LaunchMode::Fresh)).is_err());
    }

    #[test]
    fn shell_and_custom() {
        let c = cfg();
        let p = Paths::under(Path::new("/r"));
        let s = sample("sid", "t");
        let spec = build(&inputs(&s, &c, &p, LaunchMode::Fresh)).unwrap();
        assert!(spec.argv.is_empty(), "default shell = tmux default");
        assert!(spec.files.is_empty());
        assert_eq!(spec.tool_session_id, None);

        let mut s = sample("sid", "t");
        s.tool = Tool::Custom("aider".into());
        let spec = build(&inputs(&s, &c, &p, LaunchMode::Fresh)).unwrap();
        assert_eq!(spec.argv, vec!["aider", "--yes"]);
    }

    #[test]
    fn settings_json_has_all_hooks_with_quoted_absolute_exe() {
        let v = claude_settings_json(
            Path::new("/opt/agent swarm/agent-swarm"),
            "sid",
            Path::new("/d"),
            7,
        );
        let hooks = v["hooks"].as_object().unwrap();
        for ev in CLAUDE_HOOK_EVENTS {
            let groups = hooks[*ev].as_array().unwrap();
            assert_eq!(groups.len(), 1);
            let h = &groups[0]["hooks"][0];
            assert_eq!(h["type"], "command");
            assert_eq!(h["timeout"], HOOK_TIMEOUT_SECS);
            let cmd = h["command"].as_str().unwrap();
            assert!(
                cmd.starts_with("'/opt/agent swarm/agent-swarm' hook "),
                "{cmd}"
            );
            assert!(
                cmd.contains(&format!(" hook {ev} --session sid --gen 7 --data-dir /d")),
                "{cmd}"
            );
        }
        assert_eq!(hooks["PreToolUse"][0]["matcher"], "*");
        assert!(hooks["Stop"][0].get("matcher").is_none());
    }
}
