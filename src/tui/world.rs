//! One "world" per machine: what the TUI knows about the sessions of this
//! machine or of another one (phase 2 of `docs/multi-machine.md`).
//!
//! A session is identified by its machine and its id ([`SessionKey`]): two
//! machines can have sessions with the same id. Only the local world
//! exists at run time so far; [`crate::tui::app::App::add_host`] makes
//! another machine known (its status arrives as a
//! [`crate::tui::app::StatusUpdate`] with its [`HostId`]).

use std::collections::{HashMap, HashSet};
use std::fmt;

use std::time::Duration;

use crate::core::api::{ConfigInfo, GroupCount, GroupSelection};
use crate::core::death::DeathRecord;
use crate::core::hosts::{ClockOffset, HostState};
use crate::core::model::{Group, Session};
use crate::core::recover::RecoverSummary;
use crate::core::tmux::{PaneInfo, TmuxSnapshot};

/// A machine: this one, or another one by its `[hosts.<name>]` name.
///
/// Ordered as the list shows them: this machine first, then the others by
/// name.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum HostId {
    #[default]
    Local,
    Remote(String),
}

impl HostId {
    /// What this machine is called in the list (a name the config reserves
    /// for it: no `[hosts.local]`).
    pub const LOCAL_LABEL: &'static str = "local";

    pub fn remote(name: impl Into<String>) -> HostId {
        HostId::Remote(name.into())
    }

    pub fn is_local(&self) -> bool {
        matches!(self, HostId::Local)
    }

    /// The name shown for the machine.
    pub fn label(&self) -> &str {
        match self {
            HostId::Local => HostId::LOCAL_LABEL,
            HostId::Remote(name) => name,
        }
    }
}

impl fmt::Display for HostId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// A session of a machine: what the TUI keys sessions by (selection,
/// pending actions, preview cache, attach).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct SessionKey {
    pub host: HostId,
    pub id: String,
}

impl SessionKey {
    pub fn new(host: HostId, id: impl Into<String>) -> SessionKey {
        SessionKey {
            host,
            id: id.into(),
        }
    }

    /// A session of this machine.
    pub fn local(id: impl Into<String>) -> SessionKey {
        SessionKey::new(HostId::Local, id)
    }
}

impl fmt::Display for SessionKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.host, self.id)
    }
}

/// What the TUI knows about one machine: its last status pass and the
/// view state that belongs to it (folded groups, the folded host row).
#[derive(Debug, Clone)]
pub struct World {
    pub host: HostId,
    /// The sessions the list can show, in the order the machine lists them
    /// (group, creation time): non-archived ones, plus archived ones while
    /// the archived toggle is on.
    pub sessions: Vec<Session>,
    /// Every session of the last status pass (within the group scope).
    pub all_sessions: Vec<Session>,
    /// Newest death record per session id.
    pub deaths: HashMap<String, DeathRecord>,
    /// What `recover` would restart there.
    pub recover: RecoverSummary,
    pub groups: Vec<Group>,
    pub snapshot: Option<TmuxSnapshot>,
    pub tmux_error: Option<String>,
    pub pass_error: Option<String>,
    pub pass_ms: Option<f64>,
    /// A first status pass arrived.
    pub loaded: bool,
    /// Collapsed groups (`None` = the ungrouped pseudo-group).
    pub collapsed: HashSet<Option<String>>,
    /// Groups seen so far: a group's stored collapsed flag is taken only
    /// the first time it is seen.
    pub(crate) known_groups: HashSet<String>,
    /// The machine's row is folded (only while host rows are shown; kept
    /// in memory).
    pub folded: bool,
    /// Session id → action in progress on it ("stopping", ...).
    pub pending: HashMap<String, String>,
    /// The connection to another machine (none for this machine, and for
    /// a machine made known without one: [`crate::tui::app::App::add_host`],
    /// which is shown as if connected).
    pub link: Option<Link>,
}

/// What the TUI knows about the connection to another machine: what its
/// worker ([`crate::core::hosts`]) last reported.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    /// The ssh destination (`[hosts.<name>] ssh`, default the name).
    pub dest: String,
    pub state: HostState,
    /// The groups shown here (`[hosts.<name>] groups`; `Nothing`: not
    /// chosen yet).
    pub groups: GroupSelection,
    /// Every group there with its counts (the picker's lines).
    pub all_groups: Vec<GroupCount>,
    /// That machine's agent-swarm version and host name (last answer).
    pub version: Option<String>,
    pub hostname: Option<String>,
    /// Round trip of the last answer (without its status pass).
    pub rtt: Option<Duration>,
    /// Its clock against this one's (last answer, or the cache's).
    pub clock: Option<ClockOffset>,
    /// When it last answered (this machine's clock, ms).
    pub last_contact_ms: Option<i64>,
    /// When the sessions shown were received (this machine's clock, ms):
    /// a fresh answer's time or the cache file's. `None`: nothing shown.
    pub data_ms: Option<i64>,
    /// A fetch that failed while the connection stays open: the error and
    /// how many failed in a row.
    pub fetch_error: Option<(String, u32)>,
    /// A disconnect asked for that failed.
    pub disconnect_error: Option<String>,
    /// Its worker ended (the machine is no longer watched).
    pub worker_died: Option<String>,
    /// The group picker opened by itself once already (nothing chosen
    /// yet, first connect).
    pub picker_opened: bool,
    /// What its new-session dialog offers (tools, accounts), as of its
    /// last answer or the cache.
    pub config: Option<ConfigInfo>,
    /// The rows shown come from an answer fetched since the connection
    /// was (re)established: set when such an answer for the chosen groups
    /// is applied, cleared when the state leaves `Connected` and when a
    /// cache is applied ([`World::live`]).
    pub fresh: bool,
}

impl Link {
    pub fn new(dest: impl Into<String>, groups: GroupSelection) -> Link {
        Link {
            dest: dest.into(),
            state: HostState::NotConnected,
            groups,
            all_groups: Vec::new(),
            version: None,
            hostname: None,
            rtt: None,
            clock: None,
            last_contact_ms: None,
            data_ms: None,
            fetch_error: None,
            disconnect_error: None,
            worker_died: None,
            picker_opened: false,
            config: None,
            fresh: false,
        }
    }

    /// The machine has no connection a key could use: Enter connects it
    /// (not connected, lost, or failed without an open connection).
    pub fn needs_connect(&self) -> bool {
        self.worker_died.is_none()
            && match &self.state {
                HostState::NotConnected | HostState::Lost => true,
                HostState::Failed(f) => !f.connection_open,
                HostState::Waiting | HostState::Connecting | HostState::Connected => false,
            }
    }

    /// A connection is open or being opened (what `connect` closes or
    /// gives up).
    pub fn open_or_opening(&self) -> bool {
        match &self.state {
            HostState::Connected | HostState::Waiting | HostState::Connecting => true,
            HostState::Failed(f) => f.connection_open,
            HostState::NotConnected | HostState::Lost => false,
        }
    }

    /// The seconds to add to this machine's clock to get that one's.
    pub fn clock_s(&self) -> i64 {
        self.clock.map_or(0, |c| c.applied_s())
    }

    /// How many of the chosen groups are there, of how many groups there
    /// are (as of its last answer). The ungrouped sessions (`""`) are
    /// listed there only while there are some, but a choice of them is
    /// never missing: chosen, they count as a group that is there.
    pub fn groups_there(&self) -> (usize, usize) {
        let listed = |g: &str| self.all_groups.iter().any(|c| c.name == g);
        let total = self.all_groups.len();
        match &self.groups {
            GroupSelection::Nothing => (0, total),
            GroupSelection::All => (total, total),
            GroupSelection::Groups(l) => {
                let there = l.iter().filter(|g| g.is_empty() || listed(g)).count();
                let unlisted = l.iter().any(String::is_empty) && !listed("");
                (there, total + usize::from(unlisted))
            }
        }
    }

    /// Chosen groups that do not exist there (as of its last answer); never
    /// the ungrouped sessions (`""`).
    pub fn missing_groups(&self) -> Vec<String> {
        match &self.groups {
            GroupSelection::Groups(l)
                if self.last_contact_ms.is_some() || self.data_ms.is_some() =>
            {
                // ("" has no sessions now: it cannot be missing)
                l.iter()
                    .filter(|g| !g.is_empty() && !self.all_groups.iter().any(|c| c.name == **g))
                    .cloned()
                    .collect()
            }
            _ => Vec::new(),
        }
    }
}

impl World {
    pub fn new(host: HostId) -> World {
        World {
            host,
            sessions: Vec::new(),
            all_sessions: Vec::new(),
            deaths: HashMap::new(),
            recover: RecoverSummary::default(),
            groups: Vec::new(),
            snapshot: None,
            tmux_error: None,
            pass_error: None,
            pass_ms: None,
            loaded: false,
            collapsed: HashSet::new(),
            known_groups: HashSet::new(),
            folded: false,
            pending: HashMap::new(),
            link: None,
        }
    }

    /// What is shown of this machine is current: this machine, a machine
    /// without a link, or a connected one whose rows come from an answer
    /// fetched since it connected and whose worker still watches it. Only
    /// these count in the header and for `next_waiting`, are previewed and
    /// attached to.
    pub fn live(&self) -> bool {
        self.link
            .as_ref()
            .is_none_or(|l| l.state.is_connected() && l.fresh && l.worker_died.is_none())
    }

    /// Its rows show what was known before (the cache, or the last answer
    /// before the connection went): drawn dimmed, with their age.
    pub fn dimmed(&self) -> bool {
        !self.live() && self.loaded
    }

    /// Forget what was shown of the machine (its sessions, groups, panes):
    /// the view state (folds) stays.
    pub fn clear_data(&mut self) {
        self.sessions.clear();
        self.all_sessions.clear();
        self.deaths.clear();
        self.recover = RecoverSummary::default();
        self.groups.clear();
        self.snapshot = None;
        self.tmux_error = None;
        self.pass_error = None;
        self.pass_ms = None;
        self.loaded = false;
        if let Some(l) = &mut self.link {
            l.data_ms = None;
        }
    }

    pub fn session(&self, id: &str) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == id)
    }

    pub fn pane(&self, s: &Session) -> Option<&PaneInfo> {
        self.snapshot.as_ref()?.get(&s.tmux_session)
    }

    /// Whether the session's tmux session has a live pane (as of the last
    /// status pass).
    pub fn pane_live(&self, s: &Session) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|sn| sn.pane_live(&s.tmux_session))
    }

    /// How the session's current (last) launch ended, if it did.
    pub fn last_death(&self, s: &Session) -> Option<&DeathRecord> {
        self.deaths
            .get(&s.id)
            .filter(|d| d.launch_gen == s.launch_gen && !s.status.is_live())
    }

    /// Last activity of a session: the most recent of pane activity, stored
    /// activity and status change.
    pub fn activity_ms(&self, s: &Session) -> i64 {
        let pane = self
            .pane(s)
            .filter(|p| !p.dead && p.activity > 0)
            .map_or(0, |p| p.activity * 1000);
        pane.max(s.last_activity_at.unwrap_or(0))
            .max(s.status_updated_at)
    }

    /// Rebuild `sessions` from `all_sessions` for the archived toggle.
    pub fn refilter(&mut self, show_archived: bool) {
        self.sessions = self
            .all_sessions
            .iter()
            .filter(|s| show_archived || s.archived_at.is_none())
            .cloned()
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_machine_comes_first_then_the_others_by_name() {
        let mut hosts = vec![
            HostId::remote("zeta"),
            HostId::Local,
            HostId::remote("alpha"),
            HostId::remote("Beta"),
        ];
        hosts.sort();
        assert_eq!(
            hosts,
            vec![
                HostId::Local,
                HostId::remote("Beta"),
                HostId::remote("alpha"),
                HostId::remote("zeta"),
            ]
        );
        assert_eq!(HostId::Local.label(), "local");
        assert_eq!(HostId::remote("nugget").to_string(), "nugget");
        assert!(HostId::default().is_local());
    }

    /// A link that answered, listing these groups there.
    fn answered(chosen: &[&str], there: &[&str]) -> Link {
        let mut l = Link::new(
            "nugget",
            GroupSelection::Groups(chosen.iter().map(|g| (*g).to_string()).collect()),
        );
        l.last_contact_ms = Some(1);
        l.all_groups = there
            .iter()
            .map(|g| GroupCount {
                name: (*g).to_string(),
                sessions: 1,
                archived: 0,
            })
            .collect();
        l
    }

    #[test]
    fn the_ungrouped_sessions_are_never_a_missing_group() {
        assert!(answered(&[""], &["work"]).missing_groups().is_empty());
        assert!(answered(&[""], &[]).missing_groups().is_empty());
        assert_eq!(
            answered(&["", "gone"], &["work"]).missing_groups(),
            vec!["gone".to_string()]
        );
        // listed there (it has sessions now): not missing either
        assert!(
            answered(&["", "work"], &["", "work"])
                .missing_groups()
                .is_empty()
        );
        // nothing known yet: nothing is missing
        let mut l = answered(&["gone"], &[]);
        l.last_contact_ms = None;
        assert!(l.missing_groups().is_empty());
    }

    #[test]
    fn the_ungrouped_sessions_count_as_a_group_that_is_there() {
        // (chosen that are there, groups there)
        assert_eq!(answered(&[""], &["work", "play"]).groups_there(), (1, 3));
        assert_eq!(answered(&["", "work"], &["work"]).groups_there(), (2, 2));
        assert_eq!(answered(&["", "gone"], &["work"]).groups_there(), (1, 2));
        // listed there: counted once
        assert_eq!(
            answered(&["", "work"], &["", "work"]).groups_there(),
            (2, 2)
        );
        assert_eq!(answered(&["work"], &["", "work"]).groups_there(), (1, 2));
        assert_eq!(answered(&[], &[]).groups_there(), (0, 0));
        let all = Link {
            groups: GroupSelection::All,
            ..answered(&[], &["a", "b"])
        };
        assert_eq!(all.groups_there(), (2, 2));
        let nothing = Link {
            groups: GroupSelection::Nothing,
            ..answered(&[], &["a", "b"])
        };
        assert_eq!(nothing.groups_there(), (0, 2));
    }

    #[test]
    fn the_same_session_id_on_two_machines_is_two_keys() {
        let a = SessionKey::local("s1");
        let b = SessionKey::new(HostId::remote("nugget"), "s1");
        assert_ne!(a, b);
        let set: HashSet<SessionKey> = [a.clone(), b.clone(), a.clone()].into_iter().collect();
        assert_eq!(set.len(), 2);
        assert_eq!(b.to_string(), "nugget:s1");
    }
}
