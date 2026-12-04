//! The reducer's part for the other machines (`docs/multi-machine.md`
//! section 8.1, step 2B): their workers' events, connecting and
//! disconnecting, the group picker, their stored fold state.
//!
//! Nothing here performs IO: the runtime starts the workers
//! ([`crate::core::hosts::Hosts`]), turns their events into
//! [`HostMsg::Event`](super::HostMsg::Event) and carries out
//! [`HostEffect`]s.

use std::collections::HashSet;
use std::time::Duration;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{
    App, Confirm, ConfirmKind, Dialog, Effect, Fallback, HostEffect, HostId, Level, Link, Mode,
    Snapshot, StatusUpdate, World,
};
use crate::core::api::{GroupCount, GroupSelection};
use crate::core::hosts::{Cached, Fetched, HostCmd, HostEventKind, HostState, Problem};
use crate::tui::keys::Cmd;
use crate::tui::rows::RowKey;

/// Another machine's session is asked for its output at most this often.
pub const REMOTE_PREVIEW_GAP: Duration = Duration::from_secs(1);

/// The `meta` key under which this machine keeps the view state of
/// machine `name` (its row's fold and its groups' folds).
pub fn view_key(name: &str) -> String {
    format!("tui.host.{name}")
}

/// The stored view state: the machine's row folded, its collapsed groups
/// (`None`: the ungrouped sessions). Anything unreadable is nothing.
pub fn parse_view(value: &str) -> (bool, HashSet<Option<String>>) {
    let Ok(v) = serde_json::from_str::<serde_json::Value>(value) else {
        return (false, HashSet::new());
    };
    let folded = v
        .get("folded")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let collapsed = v
        .get("collapsed")
        .and_then(serde_json::Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|g| match g {
                    serde_json::Value::Null => Some(None),
                    serde_json::Value::String(s) => Some(Some(s.clone())),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();
    (folded, collapsed)
}

/// The stored form of a machine's view state ([`parse_view`] reads it).
pub fn view_value(w: &World) -> String {
    let mut collapsed: Vec<&Option<String>> = w.collapsed.iter().collect();
    collapsed.sort();
    serde_json::json!({ "folded": w.folded, "collapsed": collapsed }).to_string()
}

/// `agent-swarm <args>` as typed for machine `host`: with `-H <name>` for
/// another machine (a command typed here acts on this one).
pub fn command_on(host: &HostId, args: &str) -> String {
    match host {
        HostId::Local => format!("agent-swarm {args}"),
        HostId::Remote(name) => format!("agent-swarm -H {name} {args}"),
    }
}

/// The command that unarchives session `id` of machine `host`.
pub fn unarchive_command(host: &HostId, id: &str) -> String {
    command_on(
        host,
        &format!("session unarchive {}", crate::core::util::short_id(id)),
    )
}

/// A snapshot as the status pass it is (an answer whose pass failed
/// keeps what is shown, as a failed pass of this machine does).
fn status_update_of(s: Snapshot) -> StatusUpdate {
    let elapsed = Duration::try_from_secs_f64(s.pass_ms / 1000.0).unwrap_or_default();
    if s.error.is_some() {
        return StatusUpdate {
            error: s.error,
            elapsed,
            ..StatusUpdate::default()
        };
    }
    StatusUpdate {
        sessions: Some(s.sessions),
        groups: Some(s.groups),
        snapshot: s.panes,
        tmux_error: s.tmux_error,
        error: None,
        elapsed,
        deaths: Some(s.deaths),
        recover: Some(s.recover),
    }
}

/// One line of the group picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PickerLine {
    /// The group's name (`""`: the ungrouped sessions).
    pub name: String,
    pub sessions: usize,
    pub archived: usize,
    /// It exists there (a chosen group that does not is listed too, so it
    /// can be unticked).
    pub exists: bool,
    pub checked: bool,
}

/// The group picker of another machine: which of its groups are shown
/// here. Line 0 is "all groups, also new ones", then the groups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupPicker {
    pub host: HostId,
    pub lines: Vec<PickerLine>,
    /// "all groups, also new ones" is ticked.
    pub all: bool,
    /// 0: the "all" line; `i`: `lines[i - 1]`.
    pub selected: usize,
    /// The save in flight.
    pub busy: Option<u64>,
    pub error: Option<String>,
    /// It opened by itself (nothing chosen yet).
    pub auto: bool,
    /// The user's own changes since it opened, in order: the "all" line
    /// as last set, and each group's tick as set. Its save applies them
    /// to the selection asked for last, so that it undoes no change made
    /// meanwhile (a group shown because an action put a session there).
    edits: Vec<(String, bool)>,
    all_edit: Option<bool>,
}

impl GroupPicker {
    /// The picker for `link`'s groups, ticked as `base` (the selection
    /// asked for last) has them.
    pub fn new(host: HostId, link: &Link, base: &GroupSelection, auto: bool) -> GroupPicker {
        let lines = link
            .all_groups
            .iter()
            .map(|g: &GroupCount| PickerLine {
                name: g.name.clone(),
                sessions: g.sessions,
                archived: g.archived,
                exists: true,
                checked: false,
            })
            .collect();
        let mut p = GroupPicker {
            host,
            lines,
            all: false,
            selected: 0,
            busy: None,
            error: None,
            auto,
            edits: Vec::new(),
            all_edit: None,
        };
        p.rebase(base);
        p
    }

    /// Tick the lines as `base` has them, then as the user changed them.
    /// A chosen group that does not exist there is listed too, so it can
    /// be unticked; the ungrouped sessions chosen are listed as existing
    /// (they only have no sessions now).
    pub fn rebase(&mut self, base: &GroupSelection) {
        for l in &mut self.lines {
            l.checked = base.contains(Some(l.name.as_str()).filter(|n| !n.is_empty()));
        }
        if let GroupSelection::Groups(chosen) = base {
            for g in chosen {
                if !self.lines.iter().any(|x| x.name == *g) {
                    self.lines.push(PickerLine {
                        name: g.clone(),
                        sessions: 0,
                        archived: 0,
                        exists: g.is_empty(),
                        checked: true,
                    });
                }
            }
        }
        self.all = *base == GroupSelection::All;
        if let Some(all) = self.all_edit {
            // (off from all groups: what was shown, every group, ticked)
            if self.all && !all {
                for l in &mut self.lines {
                    l.checked = l.exists;
                }
            }
            self.all = all;
        }
        for (name, on) in &self.edits {
            if let Some(l) = self.lines.iter_mut().find(|l| l.name == *name) {
                l.checked = *on;
            }
        }
    }

    /// What the picker saves: `base` (the selection asked for last) with
    /// the user's own changes, in `base`'s order.
    pub fn edited(&self, base: &GroupSelection) -> GroupSelection {
        if self.all_edit.unwrap_or(*base == GroupSelection::All) {
            return GroupSelection::All;
        }
        let mut list: Vec<String> = match base {
            GroupSelection::Groups(l) => l.clone(),
            GroupSelection::Nothing => Vec::new(),
            GroupSelection::All => self
                .lines
                .iter()
                .filter(|l| l.exists)
                .map(|l| l.name.clone())
                .collect(),
        };
        for (name, on) in &self.edits {
            let at = list.iter().position(|x| x == name);
            match (on, at) {
                (true, None) => list.push(name.clone()),
                (false, Some(i)) => {
                    list.remove(i);
                }
                _ => {}
            }
        }
        GroupSelection::Groups(list)
    }

    /// Nothing was ticked or unticked since it opened (moving the cursor
    /// is no edit): Enter then just closes it, whatever the base, so that
    /// the picker that opened by itself never saves "no group" unasked.
    pub fn untouched(&self) -> bool {
        self.edits.is_empty() && self.all_edit.is_none()
    }

    /// What the picker says now.
    pub fn selection(&self) -> GroupSelection {
        if self.all {
            GroupSelection::All
        } else {
            GroupSelection::Groups(
                self.lines
                    .iter()
                    .filter(|l| l.checked)
                    .map(|l| l.name.clone())
                    .collect(),
            )
        }
    }

    /// Whether line `i` (0: all) shows a tick.
    pub fn ticked(&self, i: usize) -> bool {
        match i {
            0 => self.all,
            i => self.all || self.lines.get(i - 1).is_some_and(|l| l.checked),
        }
    }

    /// Space on the selected line; the change is kept as the user's own.
    pub(super) fn toggle(&mut self) {
        let (all, before) = (self.all, self.lines.clone());
        self.flip();
        if self.all != all {
            self.all_edit = Some(self.all);
        }
        for (l, b) in self.lines.iter().zip(before) {
            if l.checked != b.checked {
                self.edits.push((l.name.clone(), l.checked));
            }
        }
    }

    fn flip(&mut self) {
        match self.selected {
            0 => {
                // Off again: what was shown (every group) stays ticked.
                if self.all {
                    for l in &mut self.lines {
                        l.checked = l.exists;
                    }
                }
                self.all = !self.all;
            }
            i => {
                if self.all {
                    self.all = false;
                    for l in &mut self.lines {
                        l.checked = l.exists;
                    }
                }
                if let Some(l) = self.lines.get_mut(i - 1) {
                    l.checked = !l.checked;
                }
            }
        }
        self.error = None;
    }
}

impl App {
    /// Make machine `name` of `[hosts]` known with its link: destination
    /// `dest`, the groups chosen for it, and the view state stored for it
    /// ([`view_key`]; `None`: nothing stored). Returns false as
    /// [`App::add_host`] does.
    pub fn add_remote(
        &mut self,
        name: &str,
        dest: &str,
        groups: GroupSelection,
        view: Option<&str>,
    ) -> bool {
        if !self.add_host(name) {
            return false;
        }
        let host = HostId::remote(name);
        let key = self.selected_key();
        if let Some(w) = self.world_mut(&host) {
            w.link = Some(Link::new(dest, groups));
            if let Some(v) = view {
                let (folded, collapsed) = parse_view(v);
                w.folded = folded;
                w.collapsed = collapsed;
            }
        }
        self.rebuild(key, Fallback::Clamp);
        true
    }

    /// Why machine `host`'s rows are not live ([`World::live`]), with the
    /// connect key only where connecting helps: "nugget is not connected:
    /// C connects".
    pub(super) fn not_connected_message(&self, host: &HostId) -> String {
        if self.world(host).is_none() {
            return format!("{host} is no longer configured");
        }
        let link = self.world(host).and_then(|w| w.link.as_ref());
        if let Some(e) = link.and_then(|l| l.worker_died.as_ref()) {
            return format!("{host} is no longer watched ({e}): restart agent-swarm");
        }
        let state = link.map(|l| &l.state);
        let what = match state {
            Some(HostState::Lost) => format!("the connection to {host} was lost"),
            Some(s @ HostState::Failed(_)) => {
                format!("{host}: {}", s.label().trim_start_matches("⚠ "))
            }
            Some(HostState::Waiting | HostState::Connecting) => format!("{host} is connecting"),
            Some(HostState::Connected) => {
                format!("{host} is connected, waiting for its first answer")
            }
            _ => format!("{host} is not connected"),
        };
        match self.keymap.label(Cmd::Connect) {
            Some(k) if link.is_some_and(Link::needs_connect) => format!("{what}: {k} connects"),
            _ => what,
        }
    }

    fn send_host(host: &HostId, cmd: HostCmd, fx: &mut Vec<Effect>) {
        if let HostId::Remote(name) = host {
            fx.push(Effect::Host(HostEffect::Send {
                host: name.clone(),
                cmd,
            }));
        }
    }

    /// Store machine `host`'s view state (only a machine of `[hosts]`).
    pub(super) fn save_view(&self, host: &HostId, fx: &mut Vec<Effect>) {
        let (HostId::Remote(name), Some(w)) = (host, self.world(host)) else {
            return;
        };
        if w.link.is_none() {
            return;
        }
        fx.push(Effect::Host(HostEffect::SaveView {
            key: view_key(name),
            value: view_value(w),
        }));
    }

    /// Machine `host`'s row was folded or unfolded.
    pub(super) fn host_folded(&self, host: &HostId, folded: bool, fx: &mut Vec<Effect>) {
        if self.world(host).is_some_and(|w| w.link.is_some()) {
            Self::send_host(host, HostCmd::Folded(folded), fx);
            self.save_view(host, fx);
        }
    }

    /// Ask machine `host`'s worker to connect (never interactive: a key
    /// touch works, anything to type is done in a terminal).
    pub(super) fn connect(&mut self, host: &HostId, fx: &mut Vec<Effect>) {
        if let Some(l) = self.world_mut(host).and_then(|w| w.link.as_mut()) {
            l.disconnect_error = None;
        }
        Self::send_host(host, HostCmd::Connect, fx);
        self.flash(format!("connecting {host}…"), Level::Info);
    }

    /// `connect`: connect or disconnect the machine of the selected row.
    pub(super) fn connect_selected(&mut self, fx: &mut Vec<Effect>) {
        if !self.hosts_shown() {
            return;
        }
        let Some(host) = self.selected_host().cloned() else {
            return;
        };
        let Some(link) = self.world(&host).and_then(|w| w.link.as_ref()) else {
            self.flash(
                "this machine needs no connection: select a row of another machine".into(),
                Level::Info,
            );
            return;
        };
        if let Some(e) = &link.worker_died {
            let text = format!("{host} is no longer watched ({e}): restart agent-swarm");
            self.flash(text, Level::Error);
            return;
        }
        match &link.state {
            HostState::Connecting => {
                self.flash(
                    format!("{host} is connecting (touch your key if it asks)"),
                    Level::Info,
                );
            }
            _ if link.open_or_opening() => match self.running_on(&host) {
                // (closing the connection under it would make it fail)
                Some(label) => {
                    self.mode = Mode::Dialog(Dialog::Confirm(Confirm {
                        kind: ConfirmKind::Disconnect(host.clone()),
                        title: "Disconnect".into(),
                        message: format!(
                            "An action on {host} is still running ({label}): disconnect anyway?"
                        ),
                        default_yes: false,
                    }));
                }
                None => self.disconnect(&host, fx),
            },
            _ => self.connect(&host, fx),
        }
    }

    /// Ask machine `host`'s worker to disconnect (if it is still open or
    /// opening: a confirm may answer late, and then says why nothing is
    /// sent, as the other late answers do).
    pub(super) fn disconnect(&mut self, host: &HostId, fx: &mut Vec<Effect>) {
        let open = self
            .world(host)
            .and_then(|w| w.link.as_ref())
            .is_some_and(Link::open_or_opening);
        if open {
            Self::send_host(host, HostCmd::Disconnect, fx);
            self.flash(format!("disconnecting {host}…"), Level::Info);
        } else {
            let text = format!(
                "nothing to disconnect: {}",
                self.not_connected_message(host)
            );
            self.flash(text, Level::Info);
        }
    }

    /// `host_groups`: the picker of the selected row's machine.
    pub(super) fn open_picker_selected(&mut self) {
        if !self.hosts_shown() {
            return;
        }
        let Some(host) = self.selected_host().cloned() else {
            return;
        };
        let Some(link) = self.world(&host).and_then(|w| w.link.as_ref()) else {
            self.flash(
                "this machine shows all its groups: select a row of another machine".into(),
                Level::Info,
            );
            return;
        };
        if link.last_contact_ms.is_none() && link.data_ms.is_none() {
            let text = format!(
                "the groups of {host} are not known yet: {}",
                self.not_connected_message(&host)
            );
            self.flash(text, Level::Info);
            return;
        }
        let p = GroupPicker::new(host.clone(), link, &self.groups_base(&host), false);
        self.mode = Mode::Dialog(Dialog::Groups(p));
    }

    pub(super) fn key_picker(&mut self, k: KeyEvent, mut p: GroupPicker, fx: &mut Vec<Effect>) {
        let last = p.lines.len();
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Esc | KeyCode::Char('q') if !ctrl => return,
            KeyCode::Up | KeyCode::Char('k') if !ctrl => p.selected = p.selected.saturating_sub(1),
            KeyCode::Char('p') if ctrl => p.selected = p.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Char('j') if !ctrl => p.selected = (p.selected + 1).min(last),
            KeyCode::Char('n') if ctrl => p.selected = (p.selected + 1).min(last),
            KeyCode::Home | KeyCode::Char('g') => p.selected = 0,
            KeyCode::End | KeyCode::Char('G') => p.selected = last,
            KeyCode::Char(' ') => p.toggle(),
            KeyCode::Enter => {
                // (built on the selection asked for last: a save in flight
                // or made meanwhile is kept, apart from the user's changes)
                let base = self.groups_base(&p.host);
                let groups = normalized(p.edited(&base));
                if self.world(&p.host).and_then(|w| w.link.as_ref()).is_none()
                    || p.untouched()
                    || groups == base
                {
                    return; // unchanged: just close
                }
                if let HostId::Remote(name) = &p.host {
                    let name = name.clone();
                    p.busy = Some(self.save_groups(&p.host, &name, groups, fx));
                    p.error = None;
                }
            }
            _ => {}
        }
        self.mode = Mode::Dialog(Dialog::Groups(p));
    }

    pub(super) fn on_host_groups_saved(
        &mut self,
        req: u64,
        name: &str,
        groups: crate::core::api::GroupSelection,
        result: Result<String, String>,
        fx: &mut Vec<Effect>,
    ) {
        let host = HostId::remote(name);
        let in_dialog =
            matches!(&self.mode, Mode::Dialog(Dialog::Groups(p)) if p.busy == Some(req));
        // (a save after an action there: says nothing when it worked)
        let follow = self.follow_saved(req, &result);
        // (the picker's: the next save no longer builds on it; one in
        // flight after it was built on it and saves its changes too)
        let later = follow.is_none() && self.groups_answered(&host, req);
        match result {
            Err(e) => {
                // An open picker of that machine ticks what the next save
                // builds on: with nothing in flight that is the saved
                // selection again, so that what it ticks is what Enter
                // saves (the user's own ticks stay). (On success the base
                // is what it already shows.)
                let base = self.groups_base(&host);
                if let Mode::Dialog(Dialog::Groups(p)) = &mut self.mode {
                    if p.host == host {
                        p.rebase(&base);
                    }
                }
                let text = follow.clone().flatten().unwrap_or_else(|| {
                    let mut t = format!("groups of {name} not saved: {e}");
                    if later {
                        t.push_str("; the save in flight after it includes these changes");
                    }
                    t
                });
                if in_dialog {
                    if let Mode::Dialog(d) = &mut self.mode {
                        d.fail(text);
                    }
                } else {
                    self.flash(text, Level::Error);
                }
            }
            Ok(path) => {
                if in_dialog {
                    self.mode = Mode::Normal;
                }
                let key = self.selected_key();
                let show_archived = self.show_archived;
                let Some(w) = self.world_mut(&host) else {
                    return;
                };
                let Some(link) = w.link.as_mut() else {
                    return;
                };
                link.groups = groups.clone();
                if link.state.is_connected() {
                    // The next answer (asked for now) lists them; the
                    // groups no longer chosen go at once.
                    w.all_sessions
                        .retain(|s| groups.contains(s.group.as_deref()));
                    w.groups.retain(|g| groups.contains(Some(g.name.as_str())));
                    w.refilter(show_archived);
                } else {
                    // What was known before is of other groups.
                    w.clear_data();
                }
                Self::send_host(&host, HostCmd::SetGroups(groups), fx);
                self.rebuild(key, Fallback::Clamp);
                if follow.is_none() {
                    self.flash(format!("groups of {name} saved to {path}"), Level::Ok);
                }
            }
        }
        self.dirty = true;
    }

    /// What machine `host`'s worker reported. A machine not known (removed,
    /// or never added) or without a link takes nothing.
    pub(super) fn on_host_event(&mut self, host: HostId, ev: HostEventKind, fx: &mut Vec<Effect>) {
        let _ = &fx;
        if self.world(&host).and_then(|w| w.link.as_ref()).is_none() {
            return;
        }
        match ev {
            HostEventKind::State(s) => self.on_host_state(&host, s),
            HostEventKind::Snapshot(f) => self.on_fetched(&host, *f),
            HostEventKind::Cached(c) => self.on_cached(&host, *c),
            HostEventKind::FetchFailed { error, consecutive } => {
                if let Some(l) = self.link_mut(&host) {
                    l.fetch_error = Some((error, consecutive));
                }
            }
            HostEventKind::DisconnectFailed(e) => {
                if let Some(l) = self.link_mut(&host) {
                    l.disconnect_error = Some(e.clone());
                }
                self.flash(format!("disconnecting {host} failed: {e}"), Level::Error);
            }
            HostEventKind::WorkerDied(e) => {
                if let Some(l) = self.link_mut(&host) {
                    l.worker_died = Some(e.clone());
                }
                self.flash(
                    format!(
                        "internal error: {host} is no longer watched ({e}); restart agent-swarm"
                    ),
                    Level::Error,
                );
            }
        }
        self.dirty = true;
    }

    fn link_mut(&mut self, host: &HostId) -> Option<&mut Link> {
        self.world_mut(host)?.link.as_mut()
    }

    fn on_host_state(&mut self, host: &HostId, s: HostState) {
        let Some(link) = self.link_mut(host) else {
            return;
        };
        let was = std::mem::replace(&mut link.state, s.clone());
        if s.is_connected() {
            link.fetch_error = None;
        } else {
            // (what is shown is old from now on, also after a reconnect)
            link.fresh = false;
        }
        let asked = matches!(was, HostState::Connecting | HostState::Waiting);
        match &s {
            HostState::Failed(f) if asked || !f.connection_open => {
                let mut text = format!("{host}: {} ({})", s.label(), f.detail);
                if needs_terminal(f.problem) {
                    text.push_str(&format!(
                        "; run `agent-swarm host connect {host}` in a terminal"
                    ));
                }
                self.flash(text, Level::Error);
            }
            HostState::Failed(f) if was.is_connected() => {
                let text = format!("{host}: {} ({})", s.label(), f.detail);
                self.flash(text, Level::Error);
            }
            HostState::Lost if was != HostState::Lost => {
                self.flash(
                    format!("{host}: connection lost; nothing logs in again by itself"),
                    Level::Error,
                );
            }
            HostState::Connected if !was.is_connected() => {
                self.flash(format!("{host} connected"), Level::Ok);
            }
            _ => {}
        }
        // Counts, filters and the next waiting session follow the state.
        self.rebuild(self.selected_key(), Fallback::Clamp);
        // A preview of that machine waits for it.
        self.preview_when_live(host);
    }

    /// Capture the preview of machine `host`'s session now if it is
    /// selected and the machine's rows are live.
    fn preview_when_live(&mut self, host: &HostId) {
        if self.world(host).is_some_and(World::live)
            && self.preview.target_key().is_some_and(|k| k.host == *host)
            && !self.target_in_flight()
        {
            self.preview.due = Some(self.now.mono);
        }
    }

    fn on_fetched(&mut self, host: &HostId, f: Fetched) {
        let Some(link) = self.link_mut(host) else {
            return;
        };
        link.rtt = Some(f.rtt);
        link.clock = f.clock;
        link.last_contact_ms = Some(f.received_ms);
        link.version = Some(f.snapshot.version.clone());
        link.config = Some(f.snapshot.config.clone());
        link.hostname = Some(f.snapshot.host.hostname.clone()).filter(|h| !h.is_empty());
        link.all_groups = f.snapshot.all_groups.clone();
        link.fetch_error = None;
        // An answer for groups chosen before a change: only its facts.
        if f.groups != link.groups {
            return;
        }
        link.data_ms = Some(f.received_ms);
        let was_fresh = std::mem::replace(&mut link.fresh, true);
        let nothing_chosen = link.groups == GroupSelection::Nothing;
        let auto = nothing_chosen && !link.picker_opened && self.mode == Mode::Normal;
        self.on_status(host.clone(), status_update_of(f.snapshot));
        if !was_fresh {
            self.became_fresh(host);
        }
        if auto {
            let base = self.groups_base(host);
            if let Some(link) = self.link_mut(host) {
                link.picker_opened = true;
                let p = GroupPicker::new(host.clone(), link, &base, true);
                self.mode = Mode::Dialog(Dialog::Groups(p));
            }
        }
    }

    /// Machine `host`'s rows come from a fresh answer now (also one equal
    /// to what was shown, which `on_status` takes as unchanged): drawn
    /// undimmed and counted, its selected session previewed.
    fn became_fresh(&mut self, host: &HostId) {
        self.rebuild(self.selected_key(), Fallback::Clamp);
        self.preview_when_live(host);
    }

    fn on_cached(&mut self, host: &HostId, c: Cached) {
        let Some(w) = self.world(host) else {
            return;
        };
        // (a fresh answer is never replaced by the cache)
        if w.loaded || w.link.as_ref().is_none_or(|l| l.state.is_connected()) {
            return;
        }
        if let Some(link) = self.link_mut(host) {
            link.fresh = false;
            link.clock = c.clock;
            link.data_ms = Some(c.saved_ms);
            link.all_groups = c.snapshot.all_groups.clone();
            link.version = Some(c.snapshot.version.clone());
            link.config = Some(c.snapshot.config.clone());
        }
        self.on_status(host.clone(), status_update_of(c.snapshot));
        // (`on_status` unchanged keeps the selection: rebuilt for the rows)
        let key = self.selected_key().or(Some(RowKey::Host(host.clone())));
        self.rebuild(key, Fallback::Clamp);
    }
}

/// The selection as the config file keeps it (`[hosts.<name>] groups`:
/// names trimmed, duplicates dropped), so that what the TUI holds and
/// sends its worker is what the file holds. Only a hostile machine has
/// group names that differ.
pub fn normalized(sel: GroupSelection) -> GroupSelection {
    match sel {
        GroupSelection::Groups(l) => {
            let g = crate::core::config::HostGroups::List(l);
            match crate::core::config::normalize_host_groups(&g) {
                crate::core::config::HostGroups::List(l) => GroupSelection::Groups(l),
                crate::core::config::HostGroups::All => GroupSelection::All,
            }
        }
        other => other,
    }
}

/// Failures only a person at a terminal can get past (a password or
/// passphrase, a host key to accept).
pub fn needs_terminal(p: Problem) -> bool {
    matches!(p, Problem::LoginFailed | Problem::UnknownHostKey)
}
