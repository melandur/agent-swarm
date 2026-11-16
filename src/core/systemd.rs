//! systemd integration: where processes live (cgroups), running the tmux
//! server in a transient scope of its own, per-pane OOM preferences, and
//! journal lookups that explain OOM kills.
//!
//! Facts verified on this project's reference system (systemd 262, tmux 3.8
//! built with systemd support, cgroup v2):
//!
//! * A tmux server inherits the cgroup of the process that started it. When
//!   that process runs in a tmux pane (each pane has its own
//!   `tmux-spawn-<uuid>.scope`) or a terminal's scope, the whole server, and
//!   with it every session, dies when that scope is stopped or killed (for
//!   example by systemd-oomd).
//! * `systemd-run --user --scope --unit <name> -- tmux ... new-session`
//!   puts the client, and the server it forks, in a scope of their own under
//!   `app.slice`. The server survives the launching terminal or TUI going
//!   away and is not affected when the launcher's scope is stopped.
//! * tmux still moves every new pane into its own `tmux-spawn-<uuid>.scope`
//!   in the server's slice. The move is asynchronous: right after
//!   `new-session` returns, the pane can still be in the server's scope for
//!   a few hundred milliseconds.
//! * `-p ManagedOOMPreference=avoid` on the server scope makes the user
//!   manager set the `user.oomd_avoid` xattr on its cgroup. systemd-oomd
//!   honours it for memory-pressure kills of descendants of `app.slice`
//!   (same owner), but not for swap-based kills (only root-owned cgroups).
//! * `systemctl --user set-property --runtime <scope> ManagedOOMPreference=avoid`
//!   on a running scope updates the property but does NOT set the xattr
//!   until the cgroup is re-realized; setting `MemoryAccounting=yes` in the
//!   same call does that. Transient drop-ins are removed with the scope.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::core::util::{run_command, which};

/// How long systemctl/journalctl/systemd-run may take.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// The cgroup v2 path of `pid` (`/user.slice/.../x.scope`), if readable.
pub fn cgroup_of(pid: u32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(str::to_string)
        .filter(|p| !p.is_empty())
}

/// The unit a cgroup path belongs to: its last component
/// (`tmux-spawn-<uuid>.scope`).
pub fn unit_of_cgroup(cgroup: &str) -> String {
    cgroup.rsplit('/').next().unwrap_or("").to_string()
}

/// The unit `pid` runs in, if it can be told.
pub fn unit_of_pid(pid: u32) -> Option<String> {
    cgroup_of(pid)
        .map(|c| unit_of_cgroup(&c))
        .filter(|u| !u.is_empty())
}

/// Whether a unit name is something systemctl can address.
pub fn is_unit_name(u: &str) -> bool {
    [".scope", ".service", ".slice"]
        .iter()
        .any(|s| u.ends_with(s))
}

/// Why `systemd-run --user` cannot be used here, or `Ok` if it looks
/// usable (the binary exists and the user manager's socket is there).
pub fn user_manager_available() -> Result<PathBuf, String> {
    let Some(bin) = which("systemd-run") else {
        return Err("systemd-run not found in PATH".into());
    };
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let Some(runtime) = runtime else {
        return Err("XDG_RUNTIME_DIR is not set (no systemd user session)".into());
    };
    let private = runtime.join("systemd/private");
    let bus = runtime.join("bus");
    if !private.exists() && !bus.exists() {
        return Err(format!(
            "no systemd user manager socket in {}",
            runtime.display()
        ));
    }
    Ok(bin)
}

/// Name of the transient scope the tmux server for `socket` runs in.
pub fn server_unit_name(socket: &str) -> String {
    format!("agent-swarm-tmux-{socket}.scope")
}

/// The command prefix that runs tmux (and the server it starts) in a
/// transient user scope of its own, deprioritized for systemd-oomd.
pub fn scope_wrapper(systemd_run: &Path, unit: &str) -> Vec<String> {
    vec![
        systemd_run.to_string_lossy().into_owned(),
        "--user".into(),
        "--scope".into(),
        "--quiet".into(),
        "--collect".into(),
        format!("--unit={unit}"),
        format!(
            "--description=agent-swarm tmux server ({})",
            unit.trim_end_matches(".scope")
        ),
        "--property=ManagedOOMPreference=avoid".into(),
        "--".into(),
    ]
}

/// True when the error text says systemd-run itself failed (as opposed to
/// tmux failing inside the scope): the unit name is taken, the user bus is
/// unreachable, ...
pub fn is_systemd_run_failure(stderr: &str) -> bool {
    let e = stderr.to_ascii_lowercase();
    e.contains("failed to start transient scope")
        || e.contains("failed to create bus")
        || e.contains("failed to connect to")
        || e.contains("unit ") && e.contains("already")
        || e.contains("transient unit")
        || e.contains("failed to find executable")
        || e.contains("was already loaded")
}

/// `systemctl --user show -p <prop> --value <unit>`.
pub fn unit_property(unit: &str, prop: &str) -> Option<String> {
    let out = run_command(
        "systemctl",
        &["--user", "show", "-p", prop, "--value", unit],
        CALL_TIMEOUT,
    )
    .ok()?;
    out.success().then(|| out.stdout.trim().to_string())
}

/// Ask the user manager to deprioritize `unit` (a running pane scope) for
/// systemd-oomd. `MemoryAccounting=yes` makes the manager re-realize the
/// cgroup so the `user.oomd_avoid` xattr is actually written. Runtime only:
/// the drop-ins live in the transient unit directory and vanish with it.
pub fn protect_unit(unit: &str) -> Result<(), String> {
    if !unit.starts_with("tmux-spawn-") || !unit.ends_with(".scope") {
        return Err(format!(
            "refusing to change unit '{unit}' (not a tmux pane scope)"
        ));
    }
    let out = run_command(
        "systemctl",
        &[
            "--user",
            "set-property",
            "--runtime",
            unit,
            "ManagedOOMPreference=avoid",
            "MemoryAccounting=yes",
        ],
        CALL_TIMEOUT,
    )
    .map_err(|e| e.to_string())?;
    if out.success() {
        Ok(())
    } else {
        Err(format!("systemctl set-property {unit}: {}", out.stderr))
    }
}

/// The `user.oomd_avoid` / `user.oomd_omit` xattr of a cgroup, read with
/// `getfattr` when it is installed (`None` when it cannot be read).
pub fn oomd_xattr(cgroup: &str) -> Option<String> {
    let path = format!("/sys/fs/cgroup{cgroup}");
    let out = run_command("getfattr", &["-d", "-m", "user.oomd_", &path], CALL_TIMEOUT).ok()?;
    if !out.success() {
        return None;
    }
    let attrs: Vec<String> = out
        .stdout
        .lines()
        .filter_map(|l| l.strip_prefix("user."))
        .map(|l| l.replace('"', ""))
        .collect();
    Some(if attrs.is_empty() {
        "none".into()
    } else {
        attrs.join(", ")
    })
}

/// What the user journal says killed `unit` around `at_ms` (systemd-oomd or
/// the kernel OOM killer), if anything. Only used on demand (`session
/// show`), never in a status pass.
pub fn journal_oom_lookup(unit: &str, at_ms: i64) -> Option<String> {
    if !is_unit_name(unit) {
        return None;
    }
    let since = format!("@{}", at_ms / 1000 - 600);
    let until = format!("@{}", at_ms / 1000 + 120);
    let out = run_command(
        "journalctl",
        &[
            "--user",
            "-u",
            unit,
            "-o",
            "cat",
            "--no-pager",
            "-q",
            "-n",
            "50",
            "--since",
            &since,
            "--until",
            &until,
        ],
        CALL_TIMEOUT,
    )
    .ok()?;
    if !out.success() {
        return None;
    }
    classify_journal(&out.stdout)
}

/// Pure part of [`journal_oom_lookup`].
pub fn classify_journal(text: &str) -> Option<String> {
    let line = |needle: &str| {
        text.lines()
            .find(|l| l.contains(needle))
            .map(|l| l.trim().to_string())
    };
    if let Some(l) = line("systemd-oomd killed") {
        return Some(format!("systemd-oomd (memory pressure or swap): {l}"));
    }
    if let Some(l) = line("OOM killer") {
        return Some(format!("kernel OOM killer: {l}"));
    }
    line("'oom-kill'").map(|l| format!("OOM kill: {l}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_names_and_wrapper() {
        assert_eq!(
            unit_of_cgroup(
                "/user.slice/user-1000.slice/user@1000.service/app.slice/tmux-spawn-1.scope"
            ),
            "tmux-spawn-1.scope"
        );
        assert!(is_unit_name("a.scope") && !is_unit_name("a"));
        assert_eq!(
            server_unit_name("agent-swarm"),
            "agent-swarm-tmux-agent-swarm.scope"
        );
        let w = scope_wrapper(
            Path::new("/usr/bin/systemd-run"),
            "agent-swarm-tmux-x.scope",
        );
        assert_eq!(w[0], "/usr/bin/systemd-run");
        assert!(w.contains(&"--scope".to_string()));
        assert!(w.contains(&"--unit=agent-swarm-tmux-x.scope".to_string()));
        assert!(w.contains(&"--property=ManagedOOMPreference=avoid".to_string()));
        assert_eq!(w.last().map(String::as_str), Some("--"));
        // only tmux pane scopes may be changed
        assert!(protect_unit("app.slice").is_err());
        assert!(protect_unit("user@1000.service").is_err());
    }

    #[test]
    fn own_cgroup_is_readable() {
        // Linux with cgroup v2 (the supported platform); skip elsewhere.
        if let Some(cg) = cgroup_of(std::process::id()) {
            assert!(cg.starts_with('/'), "{cg}");
        }
    }

    #[test]
    fn journal_classification() {
        let oomd = "Started tmux child pane.\n\
                    tmux-spawn-e7.scope: systemd-oomd killed 43 process(es) in this unit.\n\
                    tmux-spawn-e7.scope: Failed with result 'oom-kill'.\n";
        let v = classify_journal(oomd).unwrap();
        assert!(v.starts_with("systemd-oomd"), "{v}");
        let kernel = "x.scope: The kernel OOM killer killed some processes in this unit.\n";
        assert!(
            classify_journal(kernel)
                .unwrap()
                .starts_with("kernel OOM killer")
        );
        assert_eq!(classify_journal("Started x.\nStopped x.\n"), None);
    }

    #[test]
    fn systemd_run_failures_are_recognized() {
        assert!(is_systemd_run_failure(
            "Failed to start transient scope unit: Unit agent-swarm-tmux-x.scope was already loaded or has a fragment file."
        ));
        assert!(is_systemd_run_failure(
            "Failed to connect to user scope bus via local transport"
        ));
        assert!(!is_systemd_run_failure("duplicate session: as-1"));
    }
}
