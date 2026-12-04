//! The snapshot API: what one machine's agent-swarm tells another one that
//! shows its sessions (`docs/multi-machine.md` section 6).
//!
//! The remote side runs the hidden `agent-swarm api snapshot [--group
//! <name>]... [--all-groups]`: one status pass (like `list`, the
//! rate-limited startup gc included), then exactly one line on stdout, the
//! [`MARKER`] followed by compact JSON ([`Snapshot`]). The viewing side
//! ([`fetch`]) runs it over the open SSH connection and takes the last line
//! that starts with the marker, ignoring everything else on stdout, so a
//! shell startup file that prints something does not break it.
//!
//! The wire format is the serde JSON of the existing types (`Session`,
//! `Group`, `PaneInfo`, `TmuxSnapshot`, `DeathRecord`, `RecoverSummary`).
//! Reading is lenient where that is safe (unknown fields are ignored,
//! optional fields default); [`PROTO`] is bumped when a change is not
//! compatible, and a viewer that sees another one shows nothing from it.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::core::config::{Config, HostGroups, normalize_host_groups};
use crate::core::death::DeathRecord;
use crate::core::model::{Group, Session};
use crate::core::recover::{self, RecoverSummary};
use crate::core::ssh::{self, Output, Remote, Ssh, SshError};
use crate::core::tmux::TmuxSnapshot;
use crate::core::{Context, PassExtras, gc};

/// The snapshot format. Bumped when a change is not compatible.
///
/// `Status`, `StatusSource` and `Cause` are read strictly: a word an older
/// viewer does not know fails the whole snapshot there. So adding or
/// renaming one of their words is not compatible and needs a new `PROTO`
/// (a unit test pins the words of this one).
pub const PROTO: u32 = 1;

/// Starts the one line of `api snapshot` that carries the answer.
pub const MARKER: &str = "@agent-swarm-api@ ";

/// How much of an answer without a marker an error quotes.
const QUOTE_CHARS: usize = 200;

/// Which groups of a machine are fetched.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GroupSelection {
    /// None (not chosen yet): only the list of groups is filled.
    #[default]
    Nothing,
    /// Every group, also those created later, and the ungrouped sessions.
    All,
    /// These groups (`""`: the ungrouped sessions).
    Groups(Vec<String>),
}

impl GroupSelection {
    /// From `api snapshot`'s options: `--all-groups` wins.
    pub fn from_flags(groups: &[String], all: bool) -> GroupSelection {
        if all {
            GroupSelection::All
        } else if groups.is_empty() {
            GroupSelection::Nothing
        } else {
            GroupSelection::Groups(groups.iter().map(|g| g.trim().to_string()).collect())
        }
    }

    /// From `[hosts.<name>] groups` (absent: not chosen yet). Names are
    /// trimmed and each kept once ([`normalize_host_groups`]), as the
    /// answering machine reads them: a hand-written `" herald "` is
    /// `herald`.
    pub fn from_config(groups: Option<&HostGroups>) -> GroupSelection {
        match groups.map(normalize_host_groups) {
            None => GroupSelection::Nothing,
            Some(HostGroups::All) => GroupSelection::All,
            Some(HostGroups::List(l)) => GroupSelection::Groups(l),
        }
    }

    /// Whether a session in `group` (`None`: ungrouped) is chosen.
    pub fn contains(&self, group: Option<&str>) -> bool {
        match self {
            GroupSelection::Nothing => false,
            GroupSelection::All => true,
            GroupSelection::Groups(l) => {
                let g = group.unwrap_or("");
                l.iter().any(|x| x == g)
            }
        }
    }

    /// Whether no session can be chosen: nothing chosen yet, or an empty
    /// list (every group unticked). Both ask `api snapshot` for the same
    /// thing, only the list of groups.
    pub fn shows_nothing(&self) -> bool {
        match self {
            GroupSelection::Nothing => true,
            GroupSelection::All => false,
            GroupSelection::Groups(l) => l.is_empty(),
        }
    }

    /// The options of `api snapshot` that ask for this selection.
    pub fn to_args(&self) -> Vec<String> {
        match self {
            GroupSelection::Nothing => Vec::new(),
            GroupSelection::All => vec!["--all-groups".into()],
            GroupSelection::Groups(l) => l
                .iter()
                .flat_map(|g| ["--group".to_string(), g.clone()])
                .collect(),
        }
    }
}

/// The answering machine.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostInfo {
    pub hostname: String,
    /// Its own clock when the snapshot was taken (ms since the epoch).
    pub now_ms: i64,
}

/// What the new-session dialog of a viewer can offer for that machine.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ConfigInfo {
    pub default_tool: String,
    pub default_account: Option<String>,
    /// claude, shell and its `[tools.<name>]` entries.
    pub tools: Vec<String>,
    /// Its `[accounts.<name>]` names.
    pub accounts: Vec<String>,
}

/// One group of the machine with its session counts (`""`: the ungrouped
/// sessions).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupCount {
    pub name: String,
    /// Sessions that are not archived.
    pub sessions: usize,
    pub archived: usize,
}

/// One machine's state as seen by another (one status pass there).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Snapshot {
    pub proto: u32,
    /// That machine's agent-swarm version.
    pub version: String,
    pub host: HostInfo,
    pub config: ConfigInfo,
    /// Every group with counts, the chosen or not (what a group picker
    /// needs).
    pub all_groups: Vec<GroupCount>,
    /// The chosen groups that exist there.
    pub groups: Vec<Group>,
    /// Every session of the chosen groups, archived ones too.
    pub sessions: Vec<Session>,
    /// Only those sessions' panes; `None` when tmux failed.
    pub panes: Option<TmuxSnapshot>,
    pub tmux_error: Option<String>,
    /// The newest death of each of those sessions (without tails).
    pub deaths: HashMap<String, DeathRecord>,
    /// `recover` within the chosen groups.
    pub recover: RecoverSummary,
    /// How long the pass took there.
    pub pass_ms: f64,
    /// The pass itself failed (then the rest may be empty).
    pub error: Option<String>,
}

impl Default for Snapshot {
    fn default() -> Self {
        Snapshot {
            proto: PROTO,
            version: env!("CARGO_PKG_VERSION").to_string(),
            host: HostInfo::default(),
            config: ConfigInfo::default(),
            all_groups: Vec::new(),
            groups: Vec::new(),
            sessions: Vec::new(),
            panes: None,
            tmux_error: None,
            deaths: HashMap::new(),
            recover: RecoverSummary::default(),
            pass_ms: 0.0,
            error: None,
        }
    }
}

impl Snapshot {
    /// A snapshot that only says the pass failed (the config did not load,
    /// the database could not be opened, ...).
    pub fn failed(error: String) -> Snapshot {
        Snapshot {
            host: this_host(),
            error: Some(error),
            ..Snapshot::default()
        }
    }

    /// The one line `api snapshot` prints: the marker and compact JSON
    /// (JSON escapes every newline, so it stays one line).
    pub fn to_line(&self) -> String {
        let json = serde_json::to_string(self).unwrap_or_else(|e| {
            // Not expected (every field serializes); still one valid line.
            let failed = Snapshot::failed(format!("serializing the snapshot failed: {e}"));
            serde_json::to_string(&failed).unwrap_or_default()
        });
        format!("{MARKER}{json}")
    }
}

/// This machine's name and clock.
fn this_host() -> HostInfo {
    let hostname = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|h| h.trim().to_string())
        .ok()
        .filter(|h| !h.is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_default();
    HostInfo {
        hostname,
        now_ms: crate::core::util::now_ms(),
    }
}

fn config_info(cfg: &Config) -> ConfigInfo {
    let mut tools = vec!["claude".to_string(), "shell".to_string()];
    for name in cfg.tools.keys() {
        if !tools.contains(name) {
            tools.push(name.clone());
        }
    }
    ConfigInfo {
        default_tool: cfg.default_tool.clone(),
        default_account: cfg.default_account.clone(),
        tools,
        accounts: cfg.accounts.keys().cloned().collect(),
    }
}

/// Every group with its counts: the groups in their order, then group
/// names only sessions carry (sorted), then `""` when there are ungrouped
/// sessions. Pure.
pub fn all_groups(groups: &[Group], sessions: &[Session]) -> Vec<GroupCount> {
    let mut counts: BTreeMap<&str, (usize, usize)> = BTreeMap::new();
    for s in sessions {
        let c = counts.entry(s.group.as_deref().unwrap_or("")).or_default();
        if s.archived_at.is_some() {
            c.1 += 1;
        } else {
            c.0 += 1;
        }
    }
    let count = |name: &str| {
        let (sessions, archived) = counts.get(name).copied().unwrap_or_default();
        GroupCount {
            name: name.to_string(),
            sessions,
            archived,
        }
    };
    let mut out: Vec<GroupCount> = groups.iter().map(|g| count(&g.name)).collect();
    let known: HashSet<&str> = groups.iter().map(|g| g.name.as_str()).collect();
    for name in counts.keys() {
        if !name.is_empty() && !known.contains(name) {
            out.push(count(name));
        }
    }
    if counts.contains_key("") {
        out.push(count(""));
    }
    out
}

/// What one pass produced, before the groups are chosen.
#[derive(Debug, Clone, Default)]
pub struct PassParts {
    pub sessions: Vec<Session>,
    pub groups: Vec<Group>,
    pub panes: Option<TmuxSnapshot>,
    pub deaths: HashMap<String, DeathRecord>,
}

/// Keep only the chosen groups: their `Group` rows, sessions, those
/// sessions' panes and deaths. Pure.
pub fn select(parts: PassParts, sel: &GroupSelection) -> PassParts {
    let sessions: Vec<Session> = parts
        .sessions
        .into_iter()
        .filter(|s| sel.contains(s.group.as_deref()))
        .collect();
    let names: HashSet<&str> = sessions.iter().map(|s| s.tmux_session.as_str()).collect();
    let ids: HashSet<&str> = sessions.iter().map(|s| s.id.as_str()).collect();
    let panes = parts.panes.map(|mut p| {
        p.sessions.retain(|name, _| names.contains(name.as_str()));
        p
    });
    let deaths = parts
        .deaths
        .into_iter()
        .filter(|(id, _)| ids.contains(id.as_str()))
        .collect();
    let groups = parts
        .groups
        .into_iter()
        .filter(|g| sel.contains(Some(&g.name)))
        .collect();
    PassParts {
        sessions,
        groups,
        panes,
        deaths,
    }
}

/// The remote side: run one status pass (after the rate-limited startup
/// gc, like `list`) and build the snapshot of the chosen groups. A failed
/// pass is reported in `error`, never as an `Err`: the viewer shows it.
pub fn build(ctx: &Context, sel: &GroupSelection) -> Snapshot {
    if let Err(e) = gc::cheap(ctx) {
        log::warn!("startup gc failed: {e}");
    }
    let extras = PassExtras {
        groups: true,
        last_deaths: true,
    };
    let report = match ctx.status_pass_with(extras) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("api snapshot: status pass failed: {e}");
            return Snapshot {
                config: config_info(&ctx.config),
                ..Snapshot::failed(e.to_string())
            };
        }
    };
    let groups = report.groups.clone().unwrap_or_default();
    let all = all_groups(&groups, &report.sessions);
    let recover = match recover::summary_where(ctx, &report, &|s: &Session| {
        sel.contains(s.group.as_deref())
    }) {
        Ok(r) => r,
        Err(e) => {
            log::warn!("api snapshot: recover summary failed: {e}");
            RecoverSummary::default()
        }
    };
    let pass_ms = report.elapsed.as_secs_f64() * 1000.0;
    let tmux_error = report.tmux_error.clone();
    let chosen = select(
        PassParts {
            sessions: report.sessions,
            groups,
            panes: report.snapshot,
            deaths: report.last_deaths.unwrap_or_default(),
        },
        sel,
    );
    Snapshot {
        host: this_host(),
        config: config_info(&ctx.config),
        all_groups: all,
        groups: chosen.groups,
        sessions: chosen.sessions,
        panes: chosen.panes,
        tmux_error,
        deaths: chosen.deaths,
        recover,
        pass_ms,
        ..Snapshot::default()
    }
}

/// The viewing side: `api snapshot` on `host` over its open connection
/// (never a login: see [`Ssh::run`]), parsed.
pub fn fetch(ssh: &Ssh, host: &Remote, sel: &GroupSelection) -> Result<Snapshot, SshError> {
    let mut args = vec!["api".to_string(), "snapshot".to_string()];
    args.extend(sel.to_args());
    let out = ssh.run(host, &args, None, None)?;
    parse_answer(host, &out)
}

/// Read `api snapshot`'s answer: the last marker line wins; without one,
/// the exit status and stderr say what went wrong.
pub fn parse_answer(host: &Remote, out: &Output) -> Result<Snapshot, SshError> {
    if let Some(json) = out
        .stdout
        .lines()
        .rev()
        .find_map(|l| l.trim_end_matches('\r').strip_prefix(MARKER))
    {
        return decode(&host.name, json);
    }
    if out.code == Some(127) {
        return Err(SshError::RemoteMissing {
            host: host.name.clone(),
            bin: host.bin.clone(),
        });
    }
    if out.stderr.contains("unrecognized subcommand 'api'") {
        return Err(SshError::RemoteTooOld {
            host: host.name.clone(),
        });
    }
    if let Some(e) = ssh::classify(host, out) {
        return Err(e);
    }
    if !out.success() {
        return Err(SshError::failed(&host.name, out.code, &out.stderr));
    }
    let got = out.stdout.trim();
    let detail = if got.is_empty() {
        "no output".to_string()
    } else {
        let head: String = got.chars().take(QUOTE_CHARS).collect();
        let more = if got.chars().count() > QUOTE_CHARS {
            "…"
        } else {
            ""
        };
        format!("no answer line in {head:?}{more}")
    };
    Err(SshError::protocol(&host.name, &detail))
}

/// The JSON after the marker: `proto` is checked before anything else.
pub fn decode(host: &str, json: &str) -> Result<Snapshot, SshError> {
    let protocol = |detail: String| SshError::protocol(host, &detail);
    let v: serde_json::Value =
        serde_json::from_str(json).map_err(|e| protocol(format!("bad JSON: {e}")))?;
    match v.get("proto").and_then(serde_json::Value::as_u64) {
        Some(p) if p == u64::from(PROTO) => {
            serde_json::from_value(v).map_err(|e| protocol(format!("bad snapshot: {e}")))
        }
        Some(p) => Err(SshError::OtherProto {
            host: host.to_string(),
            proto: p,
            ours: PROTO,
        }),
        None => Err(protocol("the answer has no snapshot format (proto)".into())),
    }
}

#[cfg(test)]
mod tests;
