//! The reducer's part for actions on other machines
//! (`docs/multi-machine.md` section 8.2): which machine's rows can be acted
//! on ([`World::live`] only), the machine field of the new-session dialog
//! and its tools and accounts, the groups shown of a machine following an
//! action that moved a session out of them, and recover across machines.
//!
//! Nothing here performs IO: the runtime runs another machine's actions on
//! an action worker of that machine's own
//! ([`crate::tui::remote_actions::perform`]).

use crate::core::api::GroupSelection;
use crate::core::hosts::HostCmd;
use crate::core::recover::RecoverSummary;

use super::{
    Action, App, Confirm, ConfirmKind, Dialog, Effect, HostEffect, HostId, Level, Mode, NewForm,
    Row, World,
};

/// The machine field of the new-session dialog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MachineField {
    /// No other machine: no field (the dialog as it always was).
    None,
    /// This machine or another one whose rows are live.
    Choice,
    /// A child: its parent's machine.
    Fixed,
}

/// What the new-session dialog offers for one machine: this machine's
/// config, another machine's as its last answer had it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choices {
    pub tools: Vec<String>,
    pub default_tool: String,
    pub accounts: Vec<String>,
    pub default_account: Option<String>,
}

impl Choices {
    /// The index of the default tool (0 when it is not listed).
    pub fn default_tool_index(&self) -> usize {
        self.tools
            .iter()
            .position(|t| *t == self.default_tool)
            .unwrap_or(0)
    }

    /// The choices of a machine whose config is not known (no answer yet,
    /// or one without it): the two tools every agent-swarm has.
    fn unknown() -> Choices {
        Choices {
            tools: vec!["claude".into(), "shell".into()],
            default_tool: "claude".into(),
            accounts: Vec::new(),
            default_account: None,
        }
    }
}

/// How the groups shown of another machine follow an action there that
/// succeeded (`""`: the ungrouped sessions).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Follow {
    /// A session is now in this group (created, forked or moved there).
    Add(String),
    /// A group was renamed (from `""`: the ungrouped sessions went into a
    /// new group).
    Rename { from: String, to: String },
    /// A group was deleted; its sessions (if it had any) are ungrouped
    /// from now on.
    Remove { name: String, had_sessions: bool },
}

impl Follow {
    /// What `action` on `host` asks of the groups shown (nothing for this
    /// machine: it shows every group). `has_sessions`: whether a group of
    /// `host` has sessions now (a deleted one's become ungrouped).
    pub(super) fn of(
        host: &HostId,
        action: &Action,
        has_sessions: impl Fn(&str) -> bool,
    ) -> Option<Follow> {
        if host.is_local() {
            return None;
        }
        let name = |g: Option<&str>| g.map_or(String::new(), |g| g.trim().to_string());
        match action {
            Action::Add(r) => Some(Follow::Add(name(r.group.as_deref()))),
            // (`None`: the source's group, which is shown)
            Action::Fork(r) => r.group.as_ref().map(|g| Follow::Add(name(g.as_deref()))),
            Action::Move { group, .. } => Some(Follow::Add(name(group.as_deref()))),
            Action::RenameGroup { from, to } => Some(Follow::Rename {
                from: name(from.as_deref()),
                to: to.trim().to_string(),
            }),
            Action::DeleteGroup(g) => Some(Follow::Remove {
                name: g.trim().to_string(),
                had_sessions: has_sessions(g.trim()),
            }),
            _ => None,
        }
    }

    /// The selection after this change, if it changes. "All groups" needs
    /// nothing; nothing chosen yet is taken as no group.
    pub(super) fn apply(&self, sel: &GroupSelection) -> Option<GroupSelection> {
        let mut list = match sel {
            GroupSelection::All => return None,
            GroupSelection::Nothing => Vec::new(),
            GroupSelection::Groups(l) => l.clone(),
        };
        match self {
            Follow::Add(g) => {
                if list.contains(g) {
                    return None;
                }
                list.push(g.clone());
            }
            Follow::Rename { from, to } => {
                let at = list.iter().position(|x| x == from)?;
                if list.contains(to) {
                    list.remove(at);
                } else {
                    list[at] = to.clone();
                }
            }
            Follow::Remove { name, had_sessions } => {
                let at = list.iter().position(|x| x == name)?;
                list.remove(at);
                // (its sessions were shown: they stay shown, ungrouped)
                if *had_sessions && !list.iter().any(String::is_empty) {
                    list.push(String::new());
                }
            }
        }
        Some(GroupSelection::Groups(list))
    }

    /// The selection a quit leaves while this action is still in flight
    /// (its answer is never handled then): what it would show, whatever
    /// its outcome. A rename keeps the old name; a delete keeps the name and
    /// adds the ungrouped sessions when the group had sessions (if it was
    /// carried out, they are ungrouped there now and stay shown).
    pub(super) fn superset(&self, sel: &GroupSelection) -> Option<GroupSelection> {
        match self {
            Follow::Add(_) => self.apply(sel),
            Follow::Rename { from, to } => match sel {
                GroupSelection::Groups(l) if l.contains(from) && !l.contains(to) => {
                    let mut l = l.clone();
                    l.push(to.clone());
                    Some(GroupSelection::Groups(l))
                }
                _ => None,
            },
            Follow::Remove {
                name,
                had_sessions: true,
            } => match sel {
                GroupSelection::Groups(l)
                    if l.contains(name) && !l.iter().any(String::is_empty) =>
                {
                    let mut l = l.clone();
                    l.push(String::new());
                    Some(GroupSelection::Groups(l))
                }
                _ => None,
            },
            Follow::Remove { .. } => None,
        }
    }
}

/// "the ungrouped sessions" or "group 'x'".
fn group_words(g: &str) -> String {
    if g.is_empty() {
        "the ungrouped sessions".to_string()
    } else {
        format!("group '{g}'")
    }
}

/// "the ungrouped sessions are" or "group 'x' is".
fn group_words_are(g: &str) -> String {
    let verb = if g.is_empty() { "are" } else { "is" };
    format!("{} {verb}", group_words(g))
}

/// Where sessions to recover are: `None` when they are all this machine's
/// (worded as always); otherwise "3 here, 2 on nugget".
fn recover_where_of(counts: &[(HostId, usize)]) -> Option<String> {
    if counts.iter().all(|(h, _)| h.is_local()) {
        return None;
    }
    Some(
        counts
            .iter()
            .map(|(h, n)| match h {
                HostId::Local => format!("{n} here"),
                h => format!("{n} on {h}"),
            })
            .collect::<Vec<_>>()
            .join(", "),
    )
}

/// A recover line of this machine (`recover: …`, `nothing to recover`)
/// naming it, while there are other machines.
pub(super) fn name_recover_here(text: &str) -> String {
    if let Some(rest) = text.strip_prefix("recover: ") {
        format!("recover here: {rest}")
    } else if text == "nothing to recover" {
        "nothing to recover here".to_string()
    } else {
        text.to_string()
    }
}

/// Tell machine `host`'s worker (a machine of `[hosts]` only).
pub(super) fn send(host: &HostId, cmd: HostCmd, fx: &mut Vec<Effect>) {
    if let HostId::Remote(name) = host {
        fx.push(Effect::Host(HostEffect::Send {
            host: name.clone(),
            cmd,
        }));
    }
}

impl App {
    /// The groups of `host` shown here: its link's selection
    /// ([`GroupSelection::All`] for this machine and a machine without a
    /// link).
    pub(super) fn shown_groups(&self, host: &HostId) -> GroupSelection {
        self.world(host)
            .and_then(|w| w.link.as_ref())
            .map_or(GroupSelection::All, |l| l.groups.clone())
    }

    /// The selection of `host` the next save builds on: the last one asked
    /// for while a save is in flight (a follow's or the picker's), else the
    /// one saved. Every save builds on it, so that none undoes another.
    pub(super) fn groups_base(&self, host: &HostId) -> GroupSelection {
        match self.groups_wanted.get(host) {
            Some((_, sel)) => sel.clone(),
            None => self.shown_groups(host),
        }
    }

    /// Why machine `host`'s rows cannot be acted on now: they are not live
    /// ([`World::live`], the only test for it), or the machine is no longer
    /// known (removed while a dialog on its rows was open).
    pub(super) fn not_live(&self, host: &HostId) -> Option<String> {
        self.world(host)
            .is_none_or(|w| !w.live())
            .then(|| self.not_connected_message(host))
    }

    /// Says why and returns true when `host`'s rows cannot be acted on.
    pub(super) fn refuse_if_not_live(&mut self, host: &HostId) -> bool {
        match self.not_live(host) {
            Some(text) => {
                self.flash(text, Level::Info);
                true
            }
            None => false,
        }
    }

    /// [`App::refuse_if_not_live`] for the machine of the selected row.
    pub(super) fn refuse_if_not_live_selected(&mut self) -> bool {
        match self.selected_host().cloned() {
            Some(h) => self.refuse_if_not_live(&h),
            None => false,
        }
    }

    /// The tools and accounts the new-session dialog offers for `host`.
    pub fn choices_for(&self, host: &HostId) -> Choices {
        if host.is_local() {
            let s = &self.settings;
            return Choices {
                tools: s.tools.clone(),
                default_tool: s.default_tool.clone(),
                accounts: s.accounts.clone(),
                default_account: s.default_account.clone(),
            };
        }
        let Some(c) = self
            .world(host)
            .and_then(|w| w.link.as_ref())
            .and_then(|l| l.config.as_ref())
        else {
            return Choices::unknown();
        };
        let mut tools = c.tools.clone();
        if tools.is_empty() {
            tools = Choices::unknown().tools;
        }
        let default_tool = if c.default_tool.is_empty() {
            tools.first().cloned().unwrap_or_default()
        } else {
            c.default_tool.clone()
        };
        Choices {
            tools,
            default_tool,
            accounts: c.accounts.clone(),
            default_account: c.default_account.clone(),
        }
    }

    /// The path and group the new-session dialog proposes for `host`: the
    /// selected row's when it is of `host` (its session's path, its group),
    /// else this machine's working directory and `-g` group. Another
    /// machine's path is that machine's, as it is (`~` is only shortened
    /// for this machine's home).
    pub(super) fn new_defaults(&self, host: &HostId) -> (String, String) {
        let on = self.selected_host() == Some(host);
        let sel = self.selected_session().filter(|_| on);
        let path = sel
            .map(|s| s.path.clone())
            .or_else(|| self.settings.cwd.clone().filter(|_| host.is_local()))
            .unwrap_or_default();
        let path = if host.is_local() {
            crate::tui::text::tilde(&path, self.settings.home.as_deref())
        } else {
            path
        };
        let group = match self.selected_row().filter(|_| on) {
            Some(Row::Group { name, .. }) => name.clone(),
            _ => sel.and_then(|s| s.group.clone()),
        }
        .or_else(|| {
            self.settings
                .scope_group
                .clone()
                .filter(|_| host.is_local())
        });
        (path, group.unwrap_or_default())
    }

    /// The machines the new-session dialog offers: this one and every
    /// other one whose rows are live.
    pub fn new_session_machines(&self) -> Vec<HostId> {
        self.worlds()
            .filter(|w| w.host.is_local() || w.live())
            .map(|w| w.host.clone())
            .collect()
    }

    /// ←/→ on the machine field: the next (`by` = 1) or previous machine;
    /// its tools and accounts, and its path and group where the field still
    /// shows the proposal.
    pub(super) fn step_machine(&self, f: &mut NewForm, by: isize) {
        if f.machine != MachineField::Choice {
            return;
        }
        let list = self.new_session_machines();
        let n = list.len();
        if n < 2 && list.first() == Some(&f.host) {
            return;
        }
        let next = match list.iter().position(|h| *h == f.host) {
            Some(i) => {
                let step = by.rem_euclid(isize::try_from(n).unwrap_or(1));
                list[(i + step.unsigned_abs()) % n].clone()
            }
            // (gone from the list: the first one, or the last going back)
            None if by < 0 => list[n - 1].clone(),
            None => list[0].clone(),
        };
        if next == f.host {
            return;
        }
        let (path, group) = self.new_defaults(&next);
        if f.path.value() == f.proposed.0 {
            f.path.set(&path);
        }
        if f.group.value() == f.proposed.1 {
            f.group.set(&group);
        }
        *f.proposed = (path, group);
        f.tool = self.choices_for(&next).default_tool_index();
        f.account = 0;
        f.host = next;
        f.error = None;
    }

    /// An action on `host` succeeded that moved a session out of the
    /// groups shown of it (or renamed or deleted one of them): the
    /// selection follows, saved as the picker saves it. Returns what the
    /// status line adds. `done: false`: it failed but may have been
    /// carried out; the selection takes only what it would show whatever
    /// happened there ([`Follow::superset`], as at a quit).
    pub(super) fn follow_groups(
        &mut self,
        host: &HostId,
        follow: &Follow,
        done: bool,
        fx: &mut Vec<Effect>,
    ) -> Option<String> {
        let HostId::Remote(name) = host else {
            return None;
        };
        self.world(host)?.link.as_ref()?;
        // (a save still in flight: from what it asked for)
        let current = self.groups_base(host);
        let groups = if done {
            follow.apply(&current)?
        } else {
            follow.superset(&current)?
        };
        // (the group whose rows depend on the save: for a delete, the
        // ungrouped sessions when they were added)
        let ungrouped_added = matches!(follow, Follow::Remove { .. })
            && !current.contains(None)
            && groups.contains(None);
        let shown = match follow {
            Follow::Add(g) | Follow::Rename { to: g, .. } => Some(g.clone()),
            Follow::Remove { .. } => ungrouped_added.then(String::new),
        };
        // (the user's own ticks in an open picker of that machine stay)
        if let Mode::Dialog(Dialog::Groups(p)) = &mut self.mode {
            if p.host == *host {
                p.rebase(&groups);
            }
        }
        let req = self.save_groups(host, name, groups, fx);
        self.follow_saves.insert(req, (host.clone(), shown.clone()));
        match (follow, shown) {
            (Follow::Add(_) | Follow::Remove { .. }, Some(g)) => Some(format!(
                "{} of {host} shown here from now on",
                group_words(&g)
            )),
            _ => None,
        }
    }

    /// Save `groups` as the selection of `host` (machine `name`): the
    /// selection the next save builds on until it answered.
    pub(super) fn save_groups(
        &mut self,
        host: &HostId,
        name: &str,
        groups: GroupSelection,
        fx: &mut Vec<Effect>,
    ) -> u64 {
        let req = self.next_req;
        self.next_req += 1;
        self.groups_wanted
            .insert(host.clone(), (req, groups.clone()));
        fx.push(Effect::Host(HostEffect::SaveGroups {
            req,
            host: name.to_string(),
            groups,
        }));
        req
    }

    /// A save of `host`'s groups answered: it is no longer the one the
    /// next save builds on. Returns whether a later save of that machine
    /// is still in flight.
    pub(super) fn groups_answered(&mut self, host: &HostId, req: u64) -> bool {
        match self.groups_wanted.get(host) {
            Some((last, _)) if *last == req => {
                self.groups_wanted.remove(host);
                false
            }
            Some(_) => true,
            None => false,
        }
    }

    /// On quit: the saves that keep shown what the actions in flight
    /// would show once they succeeded (their answers are never handled),
    /// one per machine, built on the last selection asked for. Every
    /// request in flight counts, also one that waits behind a running
    /// call on that machine's thread and is then never carried out: its
    /// name stays selected and the machine's details show it as missing
    /// ("not there"). On purpose: a name that does not exist costs little,
    /// a session hidden after the next start costs more, and at quit it
    /// is not known whether a waiting request will still start.
    pub(super) fn quit_saves(&mut self, fx: &mut Vec<Effect>) {
        let mut reqs: Vec<u64> = self.actions.keys().copied().collect();
        reqs.sort_unstable();
        let mut wanted: Vec<(HostId, GroupSelection, bool)> = Vec::new();
        for r in reqs {
            let Some((host, Some(f))) = self.actions.get(&r).map(|i| (&i.host, &i.follow)) else {
                continue;
            };
            let at = match wanted.iter().position(|(h, ..)| h == host) {
                Some(at) => at,
                None => {
                    wanted.push((host.clone(), self.groups_base(host), false));
                    wanted.len() - 1
                }
            };
            if let Some(sel) = f.superset(&wanted[at].1) {
                wanted[at] = (host.clone(), sel, true);
            }
        }
        for (host, groups, changed) in wanted {
            if let (true, HostId::Remote(name)) = (changed, &host) {
                let name = name.clone();
                self.save_groups(&host, &name, groups, fx);
            }
        }
    }

    /// The answer to a save of [`App::follow_groups`] (`None`: `req` is
    /// not one, the picker's handling applies). `Some(text)`: what the
    /// status line says instead of the picker's "saved" (nothing on
    /// success: the action's own line said it).
    pub(super) fn follow_saved(
        &mut self,
        req: u64,
        result: &Result<String, String>,
    ) -> Option<Option<String>> {
        let (host, group) = self.follow_saves.remove(&req)?;
        // (a later save, built on this one's selection, may still show it)
        let later = self.groups_answered(&host, req);
        if result.is_err() && !later {
            // The session to select is in a group that is not shown: it
            // never appears, and must not take the cursor once it does.
            if self
                .select_on_appear
                .as_ref()
                .is_some_and(|k| k.host == host)
            {
                self.select_on_appear = None;
            }
        }
        Some(match (result, group) {
            (Ok(_), _) => None,
            (Err(e), Some(g)) if !later => Some(format!(
                "groups of {host} not saved: {e}; {} not shown here",
                group_words_are(&g)
            )),
            (Err(e), _) => Some(format!("groups of {host} not saved: {e}")),
        })
    }

    // ----- recover ----------------------------------------------------------

    /// The machines with sessions to recover, this one first: this one, and
    /// each other one whose rows are live (its last answer's count, within
    /// its groups shown here).
    pub fn recover_counts(&self) -> Vec<(HostId, RecoverSummary)> {
        self.worlds()
            .filter(|w| w.live() && w.recover.count > 0)
            .map(|w: &World| (w.host.clone(), w.recover))
            .collect()
    }

    /// Sessions to recover on every machine counted.
    pub fn recover_total(&self) -> usize {
        self.recover_counts().iter().map(|(_, r)| r.count).sum()
    }

    /// Where the sessions to recover are, for the banner and the dialog:
    /// `None` when they are all this machine's (worded as always);
    /// otherwise "3 here, 2 on nugget".
    pub fn recover_where(&self) -> Option<String> {
        let counts: Vec<(HostId, usize)> = self
            .recover_counts()
            .into_iter()
            .map(|(h, r)| (h, r.count))
            .collect();
        recover_where_of(&counts)
    }

    /// A recover of machine `host` is in flight (its counts change only
    /// with a later answer).
    fn recovering(&self, host: &HostId) -> bool {
        self.actions.values().any(|i| i.recover && i.host == *host)
    }

    /// A recover of this machine runs while there are others (its progress
    /// lines name it).
    pub(super) fn recovering_here(&self) -> bool {
        self.actions.values().any(|i| i.recover_here)
    }

    /// Key `v`: confirm, then restart what `recover` would restart, on
    /// every machine that has some and no recover running already.
    pub(super) fn open_recover_everywhere(&mut self) {
        let all = self.recover_counts();
        if all.is_empty() {
            self.flash("nothing to recover".into(), Level::Info);
            return;
        }
        // (a second recover would only queue behind the first one there)
        let counts: Vec<(HostId, usize)> = all
            .into_iter()
            .filter(|(h, _)| !self.recovering(h))
            .map(|(h, r)| (h, r.count))
            .collect();
        if counts.is_empty() {
            self.flash("a recover is already running".into(), Level::Info);
            return;
        }
        let n: usize = counts.iter().map(|(_, c)| c).sum();
        let message = match recover_where_of(&counts) {
            // (only this machine's: as it always was)
            None => {
                let what = if self.local.recover.after_server_exit {
                    "were running before the last server exit"
                } else {
                    "should be running but are not"
                };
                format!(
                    "{n} session(s) {what}. Restart them one at a time (Claude resumes its \
                     conversation)? Sessions that died within 15 s twice in a row stay stopped."
                )
            }
            Some(at) => format!(
                "{n} session(s) should be running but are not ({at}). Restart them one at a \
                 time on each machine (Claude resumes its conversation)? Sessions that died \
                 within 15 s twice in a row stay stopped."
            ),
        };
        self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
            kind: ConfirmKind::Recover(counts),
            title: "Recover sessions".into(),
            message,
            default_yes: true,
        }));
    }

    /// The recover confirmed: one per machine the dialog showed (and only
    /// those), this machine's within `-g`, another machine's within its
    /// groups shown here, each on its own machine's worker. A machine no
    /// longer live is left out, and said.
    pub(super) fn recover_everywhere(
        &mut self,
        counts: Vec<(HostId, usize)>,
        fx: &mut Vec<Effect>,
    ) {
        let mut sent = Vec::new();
        let mut gone = Vec::new();
        for (host, n) in counts {
            if host.is_local() {
                let group = self.settings.scope_group.clone();
                self.run(
                    &HostId::Local,
                    Action::Recover { group },
                    "recover".into(),
                    None,
                    fx,
                );
            } else if self.world(&host).is_some_and(World::live) {
                let label = format!("recover on {host}");
                self.run(&host, Action::Recover { group: None }, label, None, fx);
            } else {
                gone.push(format!("{host} is no longer connected: not recovered"));
                continue;
            }
            sent.push((host, n));
        }
        let n: usize = sent.iter().map(|(_, c)| c).sum();
        let mut text = match (sent.is_empty(), recover_where_of(&sent)) {
            (true, _) => String::new(),
            (false, None) => format!("recovering {n} session(s)…"),
            (false, Some(at)) => format!("recovering {n} session(s) ({at})…"),
        };
        for g in gone {
            if !text.is_empty() {
                text.push_str("; ");
            }
            text.push_str(&g);
        }
        self.flash(text, Level::Info);
    }
}
