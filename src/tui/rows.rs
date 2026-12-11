//! The visible list: machines, groups, their sessions and parent/child
//! nesting. Pure functions of the session lists and the view settings.

use std::collections::{HashMap, HashSet};

use crate::core::model::{Group, Session, Status};
use crate::tui::world::{HostId, SessionKey};

/// Status counts indexed by [`status_index`].
pub type Counts = [usize; 6];

pub fn status_index(s: Status) -> usize {
    match s {
        Status::Starting => 0,
        Status::Running => 1,
        Status::Waiting => 2,
        Status::Idle => 3,
        Status::Stopped => 4,
        Status::Error => 5,
    }
}

pub fn count_statuses<'a>(sessions: impl IntoIterator<Item = &'a Session>) -> Counts {
    let mut c = [0; 6];
    for s in sessions {
        c[status_index(s.status)] += 1;
    }
    c
}

#[derive(Debug, Clone, PartialEq)]
pub enum Row {
    /// A machine's header: only listed when another machine than this one
    /// is known (see [`build_machines`]). `total` and `counts` cover its
    /// listed sessions (those the filters let through).
    Host {
        host: HostId,
        collapsed: bool,
        total: usize,
        counts: Counts,
    },
    /// A group header. `name` is `None` for ungrouped sessions.
    Group {
        host: HostId,
        name: Option<String>,
        collapsed: bool,
        total: usize,
        counts: Counts,
    },
    /// A session: its machine, the index into that machine's session slice
    /// and the nesting depth, plus what its tree guides need (see
    /// [`Guides`]).
    Session {
        host: HostId,
        index: usize,
        depth: usize,
        guides: Guides,
    },
}

impl Row {
    /// The machine the row belongs to.
    pub fn host(&self) -> &HostId {
        match self {
            Row::Host { host, .. } | Row::Group { host, .. } | Row::Session { host, .. } => host,
        }
    }
}

/// Tree guides of a session row, derived from the row order: whether the
/// row is the last of its siblings (`└─` rather than `├─`) and, per
/// ancestor depth, whether a rail (`│`) runs through the row because a
/// later sibling of that ancestor follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Guides {
    pub last: bool,
    /// Bit `d` set: a rail at depth `d` (depths of 64 and more never have
    /// one).
    pub rails: u64,
}

impl Guides {
    pub fn rail(self, depth: usize) -> bool {
        depth < 64 && self.rails & (1 << depth) != 0
    }
}

/// Whether the list draws a blank line above row `i`: above every machine
/// row but the first, so one machine's last row does not touch the next
/// machine's name. Never drawn above the top visible row (see
/// [`top_for`]).
pub fn gap_above(rows: &[Row], i: usize) -> bool {
    i > 0 && matches!(rows.get(i), Some(Row::Host { .. }))
}

/// The first row that can be at the top of a list `h` lines tall with row
/// `last` still on screen, counting the blank lines of [`gap_above`].
/// `last` itself when `h` is 0 or 1.
pub fn top_for(rows: &[Row], last: usize, h: usize) -> usize {
    let mut top = last;
    let mut used = 1;
    // Showing row `top - 1` too also brings in the gap above `top`.
    while top > 0 {
        let more = 1 + usize::from(gap_above(rows, top));
        if used + more > h {
            break;
        }
        used += more;
        top -= 1;
    }
    top
}

/// Guides for a depth-first ordered list of `(index, depth)` (one group's
/// sessions): one backward pass, `later[d]` = a later row at depth `d`
/// follows before the subtree it belongs to ends.
fn guides(items: &[(usize, usize)]) -> Vec<Guides> {
    let mut out = vec![Guides::default(); items.len()];
    let mut later: Vec<bool> = Vec::new();
    for (k, &(_, depth)) in items.iter().enumerate().rev() {
        if later.len() <= depth {
            later.resize(depth + 1, false);
        }
        let mut rails = 0u64;
        for (d, &on) in later.iter().enumerate().take(depth.min(64)) {
            if on {
                rails |= 1 << d;
            }
        }
        out[k] = Guides {
            last: !later[depth],
            rails,
        };
        later[depth] = true;
        // Deeper rows seen so far belonged to this row's subtree.
        for l in later.iter_mut().skip(depth + 1) {
            *l = false;
        }
    }
    out
}

/// Stable identity of a row, used to keep the selection when the list
/// changes under the cursor.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RowKey {
    Host(HostId),
    Group(HostId, Option<String>),
    Session(SessionKey),
}

/// What [`build`] needs besides the data.
#[derive(Debug, Clone, Copy)]
pub struct View<'a> {
    pub collapsed: &'a HashSet<Option<String>>,
    pub filter: &'a str,
    pub status: Option<Status>,
    /// Include archived sessions (shown in their groups).
    pub archived: bool,
}

/// How a filter term may match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Match {
    /// Case-insensitive substring of the title, group or path, or the
    /// exact tool name.
    Substring,
    /// Additionally a subsequence of the title ("asv" finds "api-server").
    Fuzzy,
}

/// Every whitespace-separated term of `filter` must match (see [`Match`]).
pub fn matches(s: &Session, filter: &str, how: Match) -> bool {
    matches_on(s, None, filter, how)
}

/// [`matches`], where a term may also be a substring of the name of the
/// session's machine (`machine`: given while machine rows are listed).
pub fn matches_on(s: &Session, machine: Option<&str>, filter: &str, how: Match) -> bool {
    let filter = filter.trim();
    if filter.is_empty() {
        return true;
    }
    let title = s.title.to_lowercase();
    let group = s.group.as_deref().unwrap_or("").to_lowercase();
    let path = s.path.to_lowercase();
    let tool = s.tool.as_str().to_lowercase();
    let machine = machine.map(str::to_lowercase);
    filter.split_whitespace().all(|term| {
        let t = term.to_lowercase();
        title.contains(&t)
            || group.contains(&t)
            || path.contains(&t)
            || tool == t
            || machine.as_ref().is_some_and(|m| m.contains(&t))
            || (how == Match::Fuzzy && is_subsequence(&t, &title))
    })
}

/// Substring matching, falling back to fuzzy matching only when no
/// session matches by substring (fuzzy alone is too noisy).
pub fn filter_mode(sessions: &[Session], filter: &str) -> Match {
    filter_mode_in(sessions, filter)
}

/// [`filter_mode`] over sessions from several places (all machines: the
/// filter falls back to fuzzy only when no machine has a substring match).
pub fn filter_mode_in<'a>(sessions: impl IntoIterator<Item = &'a Session>, filter: &str) -> Match {
    if filter.trim().is_empty()
        || sessions
            .into_iter()
            .any(|s| s.archived_at.is_none() && matches(s, filter, Match::Substring))
    {
        Match::Substring
    } else {
        Match::Fuzzy
    }
}

/// [`filter_mode_in`] where each session comes with the name of its
/// machine (see [`matches_on`]).
pub fn filter_mode_on<'a>(
    sessions: impl IntoIterator<Item = (Option<&'a str>, &'a Session)>,
    filter: &str,
) -> Match {
    if filter.trim().is_empty()
        || sessions
            .into_iter()
            .any(|(m, s)| s.archived_at.is_none() && matches_on(s, m, filter, Match::Substring))
    {
        Match::Substring
    } else {
        Match::Fuzzy
    }
}

fn is_subsequence(needle: &str, hay: &str) -> bool {
    let mut it = hay.chars();
    needle.chars().all(|c| it.any(|h| h == c))
}

/// Build the visible rows.
///
/// * Ungrouped sessions come first; they get a header only when real groups
///   are shown too.
/// * Groups follow in `groups` order; groups referenced by sessions but
///   missing from `groups` come last, sorted by name.
/// * Empty groups are shown (header only) unless a filter is active.
/// * While a filter is active, collapsed groups are shown expanded.
/// * Within a group, a session whose parent is visible in the same group is
///   nested under it (depth-first, creation order); others are roots.
pub fn build(sessions: &[Session], groups: &[Group], view: View<'_>) -> Vec<Row> {
    let how = filter_mode(sessions, view.filter);
    build_one(&HostId::Local, None, sessions, groups, view, how)
}

/// Whether session `s` (of the machine named `machine`, see
/// [`matches_on`]) passes the archived toggle and the filters.
fn listed(s: &Session, machine: Option<&str>, view: &View<'_>, how: Match) -> bool {
    (s.archived_at.is_none() || view.archived)
        && view.status.is_none_or(|st| s.status == st)
        && matches_on(s, machine, view.filter, how)
}

/// One machine's data and fold state, for [`build_machines`].
#[derive(Debug, Clone, Copy)]
pub struct Machine<'a> {
    pub host: &'a HostId,
    /// The name it is shown under ([`crate::tui::app::App::label`]).
    pub label: &'a str,
    pub sessions: &'a [Session],
    pub groups: &'a [Group],
    pub collapsed: &'a HashSet<Option<String>>,
    /// The machine's row is folded.
    pub folded: bool,
}

/// The filters [`build_machines`] applies to every machine.
#[derive(Debug, Clone, Copy)]
pub struct Filters<'a> {
    pub filter: &'a str,
    pub status: Option<Status>,
    /// Include archived sessions (shown in their groups).
    pub archived: bool,
}

/// Build the rows of several machines, in the order given (this machine
/// first, then the others by name).
///
/// * With only this machine the rows are exactly [`build`]'s: no machine
///   row.
/// * As soon as another machine is in `machines`, each machine gets a
///   [`Row::Host`] with its rows (as [`build`] makes them) below it,
///   unless it is folded. A machine with no sessions is listed (its row
///   only) unless a filter is active; while a filter is active, a machine
///   with no match is left out and folded machines are shown expanded.
/// * The text filter falls back to fuzzy matching only when no machine has
///   a substring match. While machine rows are listed, a term may also
///   match the machine's name.
pub fn build_machines(machines: &[Machine<'_>], filters: Filters<'_>) -> Vec<Row> {
    let hosts = machines.iter().any(|m| !m.host.is_local());
    // (the machine's name, matched while machine rows are listed)
    fn label<'a>(hosts: bool, m: &Machine<'a>) -> Option<&'a str> {
        hosts.then_some(m.label)
    }
    let how = filter_mode_on(
        machines
            .iter()
            .flat_map(|m| m.sessions.iter().map(move |s| (label(hosts, m), s))),
        filters.filter,
    );
    let filtering = !filters.filter.trim().is_empty() || filters.status.is_some();
    let mut rows = Vec::new();
    for m in machines {
        let view = View {
            collapsed: m.collapsed,
            filter: filters.filter,
            status: filters.status,
            archived: filters.archived,
        };
        let own = build_one(m.host, label(hosts, m), m.sessions, m.groups, view, how);
        if !hosts {
            rows.extend(own);
            continue;
        }
        if filtering && own.is_empty() {
            continue;
        }
        let shown: Vec<&Session> = m
            .sessions
            .iter()
            .filter(|s| listed(s, label(hosts, m), &view, how))
            .collect();
        let collapsed = m.folded && !filtering;
        rows.push(Row::Host {
            host: m.host.clone(),
            collapsed,
            total: shown.len(),
            counts: count_statuses(shown),
        });
        if !collapsed {
            rows.extend(own);
        }
    }
    rows
}

/// [`build`] for the sessions of machine `host`, with the filter's match
/// mode decided by the caller.
fn build_one(
    host: &HostId,
    machine: Option<&str>,
    sessions: &[Session],
    groups: &[Group],
    view: View<'_>,
    how: Match,
) -> Vec<Row> {
    let filtering = !view.filter.trim().is_empty() || view.status.is_some();
    let mut by_group: HashMap<Option<&str>, Vec<usize>> = HashMap::new();
    for (i, s) in sessions.iter().enumerate() {
        if !listed(s, machine, &view, how) {
            continue;
        }
        by_group.entry(s.group.as_deref()).or_default().push(i);
    }

    let mut order: Vec<Option<&str>> = vec![None];
    let mut seen: HashSet<&str> = HashSet::new();
    for g in groups {
        if seen.insert(g.name.as_str()) {
            order.push(Some(g.name.as_str()));
        }
    }
    let mut extra: Vec<&str> = by_group
        .keys()
        .filter_map(|k| *k)
        .filter(|k| !seen.contains(k))
        .collect();
    extra.sort_unstable();
    order.extend(extra.into_iter().map(Some));

    let empty: Vec<usize> = Vec::new();
    let shown = |k: &Option<&str>| -> bool {
        let n = by_group.get(k).map_or(0, Vec::len);
        match k {
            None => n > 0,
            Some(_) => n > 0 || !filtering,
        }
    };
    let real_groups_shown = order.iter().any(|k| k.is_some() && shown(k));

    let mut rows = Vec::new();
    for key in &order {
        if !shown(key) {
            continue;
        }
        let members = by_group.get(key).unwrap_or(&empty);
        let header = key.is_some() || real_groups_shown;
        let owned_key = key.map(str::to_string);
        let collapsed = header && !filtering && view.collapsed.contains(&owned_key);
        if header {
            rows.push(Row::Group {
                host: host.clone(),
                name: owned_key,
                collapsed,
                total: members.len(),
                counts: count_statuses(members.iter().map(|&i| &sessions[i])),
            });
        }
        if !collapsed {
            let items = tree(sessions, members);
            for (&(index, depth), guides) in items.iter().zip(guides(&items)) {
                rows.push(Row::Session {
                    host: host.clone(),
                    index,
                    depth,
                    guides,
                });
            }
        }
    }
    rows
}

/// Depth-first parent/child order of `members` (indices into `sessions`).
fn tree(sessions: &[Session], members: &[usize]) -> Vec<(usize, usize)> {
    let ids: HashSet<&str> = members.iter().map(|&i| sessions[i].id.as_str()).collect();
    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut roots = Vec::new();
    for &i in members {
        let s = &sessions[i];
        match s.parent_id.as_deref() {
            Some(p) if p != s.id && ids.contains(p) => children.entry(p).or_default().push(i),
            _ => roots.push(i),
        }
    }
    let mut out = Vec::with_capacity(members.len());
    let mut done: HashSet<usize> = HashSet::new();
    let mut walk = |root: usize, out: &mut Vec<(usize, usize)>| {
        let mut stack = vec![(root, 0usize)];
        while let Some((i, depth)) = stack.pop() {
            if !done.insert(i) {
                continue;
            }
            out.push((i, depth));
            if let Some(kids) = children.get(sessions[i].id.as_str()) {
                for &k in kids.iter().rev() {
                    stack.push((k, depth + 1));
                }
            }
        }
    };
    for r in roots {
        walk(r, &mut out);
    }
    // Members never reached from a root sit on a parent cycle (impossible
    // through the API, but the data is not trusted): show them as roots.
    for &i in members {
        walk(i, &mut out);
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::core::model::{StatusSource, Tool};

    pub(crate) fn sess(id: &str, title: &str, group: Option<&str>, status: Status) -> Session {
        Session {
            id: id.to_string(),
            title: title.to_string(),
            path: format!("/work/{title}"),
            group: group.map(str::to_string),
            tool: Tool::Claude,
            account: None,
            status,
            status_source: StatusSource::Tmux,
            status_detail: None,
            status_updated_at: 0,
            status_rev: 0,
            tmux_session: format!("as-{id}"),
            tool_session_id: None,
            tool_resumable: false,
            parent_id: None,
            created_at: 0,
            last_activity_at: None,
            archived_at: None,
            launch_gen: 0,
            desired_running: false,
            ended_gen: 0,
            started_at: None,
            launch_boot_id: None,
            launch_server_start: None,
            launch_unit: None,
            launch_server_unit: None,
            launch_pane_id: None,
            launch_pane_pid: None,
            launch_pane_start: None,
            fork_from: None,
        }
    }

    pub(crate) fn group(name: &str) -> Group {
        Group {
            name: name.to_string(),
            sort_order: 0,
            collapsed: false,
            created_at: 0,
            session_count: 0,
        }
    }

    fn render(rows: &[Row], sessions: &[Session]) -> Vec<String> {
        rows.iter()
            .map(|r| match r {
                Row::Host { .. } => panic!("no machine rows for one machine"),
                Row::Group {
                    name,
                    collapsed,
                    total,
                    ..
                } => format!(
                    "{}{}({total})",
                    if *collapsed { "+" } else { "-" },
                    name.as_deref().unwrap_or("~")
                ),
                Row::Session { index, depth, .. } => {
                    format!("{}{}", "  ".repeat(*depth + 1), sessions[*index].title)
                }
            })
            .collect()
    }

    fn view<'a>(collapsed: &'a HashSet<Option<String>>, filter: &'a str) -> View<'a> {
        View {
            collapsed,
            filter,
            status: None,
            archived: false,
        }
    }

    #[test]
    fn ungrouped_only_has_no_header() {
        let s = vec![
            sess("1", "a", None, Status::Idle),
            sess("2", "b", None, Status::Idle),
        ];
        let c = HashSet::new();
        let rows = build(&s, &[], view(&c, ""));
        assert_eq!(render(&rows, &s), vec!["  a", "  b"]);
    }

    #[test]
    fn groups_order_collapse_and_empty_groups() {
        let s = vec![
            sess("1", "loose", None, Status::Idle),
            sess("2", "w1", Some("work"), Status::Running),
            sess("3", "p1", Some("play"), Status::Waiting),
            sess("4", "x1", Some("zzz-unknown"), Status::Idle),
        ];
        let groups = vec![group("work"), group("play"), group("empty")];
        let mut c = HashSet::new();
        let rows = build(&s, &groups, view(&c, ""));
        assert_eq!(
            render(&rows, &s),
            vec![
                "-~(1)",
                "  loose",
                "-work(1)",
                "  w1",
                "-play(1)",
                "  p1",
                "-empty(0)",
                "-zzz-unknown(1)",
                "  x1"
            ]
        );
        c.insert(Some("work".to_string()));
        c.insert(None);
        let rows = build(&s, &groups, view(&c, ""));
        assert_eq!(
            render(&rows, &s),
            vec![
                "+~(1)",
                "+work(1)",
                "-play(1)",
                "  p1",
                "-empty(0)",
                "-zzz-unknown(1)",
                "  x1"
            ]
        );
        // a filter shows matches even in collapsed groups, hides empty groups
        let rows = build(&s, &groups, view(&c, "w1"));
        assert_eq!(render(&rows, &s), vec!["-work(1)", "  w1"]);
        // status filter
        let rows = build(
            &s,
            &groups,
            View {
                collapsed: &c,
                filter: "",
                status: Some(Status::Waiting),
                archived: false,
            },
        );
        assert_eq!(render(&rows, &s), vec!["-play(1)", "  p1"]);
        if let Row::Group { counts, .. } = &rows[0] {
            assert_eq!(counts[status_index(Status::Waiting)], 1);
        } else {
            panic!("expected group row");
        }
    }

    #[test]
    fn children_nest_under_parents() {
        let mut s = vec![
            sess("p", "parent", None, Status::Idle),
            sess("c1", "child1", None, Status::Idle),
            sess("o", "other", None, Status::Idle),
            sess("g", "grandchild", None, Status::Idle),
            sess("c2", "child2", None, Status::Idle),
            sess("x", "elsewhere", Some("g2"), Status::Idle),
        ];
        s[1].parent_id = Some("p".into());
        s[3].parent_id = Some("c1".into());
        s[4].parent_id = Some("p".into());
        s[5].parent_id = Some("p".into()); // different group: a root there
        let c = HashSet::new();
        let rows = build(&s, &[], view(&c, ""));
        assert_eq!(
            render(&rows, &s),
            vec![
                "-~(5)",
                "  parent",
                "    child1",
                "      grandchild",
                "    child2",
                "  other",
                "-g2(1)",
                "  elsewhere"
            ]
        );
        // parent filtered out: the child becomes a root
        let rows = build(&s, &[], view(&c, "child1"));
        assert_eq!(render(&rows, &s), vec!["  child1"]);
    }

    /// Session rows as tree art: a rail `│` per ancestor depth that
    /// continues, then `├` or `└` (last sibling), then the title.
    fn tree_art(rows: &[Row], sessions: &[Session]) -> Vec<String> {
        rows.iter()
            .filter_map(|r| match r {
                Row::Session {
                    index,
                    depth,
                    guides,
                    ..
                } => {
                    let mut s = String::new();
                    for d in 0..*depth {
                        s.push_str(if guides.rail(d) { "│ " } else { "  " });
                    }
                    s.push_str(if guides.last { "└ " } else { "├ " });
                    s.push_str(&sessions[*index].title);
                    Some(s)
                }
                Row::Group { .. } | Row::Host { .. } => None,
            })
            .collect()
    }

    #[test]
    fn tree_guides_mark_last_siblings_and_continuing_rails() {
        let mut s = vec![
            sess("p", "parent", Some("g"), Status::Idle),
            sess("c1", "child1", Some("g"), Status::Idle),
            sess("o", "other", Some("g"), Status::Idle),
            sess("g", "grandchild", Some("g"), Status::Idle),
            sess("c2", "child2", Some("g"), Status::Idle),
            sess("l", "lastroot", Some("g"), Status::Idle),
            sess("lc", "lastchild", Some("g"), Status::Idle),
            sess("x", "alone", Some("h"), Status::Idle),
        ];
        s[1].parent_id = Some("p".into());
        s[3].parent_id = Some("c1".into());
        s[4].parent_id = Some("p".into());
        s[6].parent_id = Some("l".into());
        let c = HashSet::new();
        let rows = build(&s, &[], view(&c, ""));
        assert_eq!(
            tree_art(&rows, &s),
            vec![
                "├ parent",
                "│ ├ child1",
                "│ │ └ grandchild",
                "│ └ child2",
                "├ other",
                "└ lastroot",
                "  └ lastchild",
                // each group has its own tree
                "└ alone",
            ]
        );
        // filtered-out parents: their children become roots, and the
        // guides follow the visible rows only
        let rows = build(&s, &[], view(&c, "child"));
        assert_eq!(
            tree_art(&rows, &s),
            vec!["├ child1", "│ └ grandchild", "├ child2", "└ lastchild"]
        );
        let rows = build(&s, &[], view(&c, "child1"));
        assert_eq!(tree_art(&rows, &s), vec!["└ child1"]);
    }

    #[test]
    fn deep_nesting_keeps_rails_bounded() {
        let mut s: Vec<Session> = (0..80)
            .map(|i| sess(&format!("s{i}"), &format!("t{i}"), None, Status::Idle))
            .collect();
        for (i, x) in s.iter_mut().enumerate().skip(1) {
            x.parent_id = Some(format!("s{}", i - 1));
        }
        let c = HashSet::new();
        let rows = build(&s, &[], view(&c, ""));
        assert_eq!(rows.len(), 80);
        for r in &rows {
            if let Row::Session { guides, .. } = r {
                assert!(guides.last);
                assert!(!guides.rail(70));
            }
        }
    }

    #[test]
    fn parent_cycles_and_self_parents_do_not_hang_or_drop_rows() {
        let mut s = vec![
            sess("a", "a", None, Status::Idle),
            sess("b", "b", None, Status::Idle),
            sess("c", "c", None, Status::Idle),
        ];
        s[0].parent_id = Some("b".into());
        s[1].parent_id = Some("a".into());
        s[2].parent_id = Some("c".into());
        let c = HashSet::new();
        let rows = build(&s, &[], view(&c, ""));
        assert_eq!(rows.len(), 3);
        let titles = render(&rows, &s);
        assert!(titles.iter().any(|t| t.trim() == "a"));
        assert!(titles.iter().any(|t| t.trim() == "b"));
        assert!(titles.iter().any(|t| t.trim() == "c"));
    }

    #[test]
    fn archived_sessions_are_hidden() {
        let mut s = vec![sess("a", "a", None, Status::Idle)];
        s[0].archived_at = Some(1);
        let c = HashSet::new();
        assert!(build(&s, &[], view(&c, "")).is_empty());
    }

    #[test]
    fn archived_sessions_show_with_the_toggle() {
        let mut s = vec![
            sess("a", "a", Some("g"), Status::Stopped),
            sess("b", "b", Some("g"), Status::Idle),
        ];
        s[0].archived_at = Some(1);
        let c = HashSet::new();
        let v = View {
            archived: true,
            ..view(&c, "")
        };
        assert_eq!(render(&build(&s, &[], v), &s), vec!["-g(2)", "  a", "  b"]);
    }

    #[test]
    fn filter_matching() {
        let mut s = sess("1", "api-server", Some("Work"), Status::Idle);
        s.path = "/home/u/code/backend".into();
        let m = |f: &str| matches(&s, f, Match::Substring);
        assert!(m(""));
        assert!(m("API"));
        assert!(m("work"));
        assert!(m("backend"));
        assert!(m("claude"));
        assert!(!m("asv"));
        assert!(matches(&s, "asv", Match::Fuzzy)); // subsequence of the title
        assert!(m("api backend"));
        assert!(!m("api frontend"));
        assert!(!matches(&s, "zzz", Match::Fuzzy));
    }

    #[test]
    fn fuzzy_only_when_nothing_matches_by_substring() {
        let s = vec![
            sess("1", "beta", None, Status::Idle),
            sess(
                "2",
                "a long title that should be truncated",
                None,
                Status::Idle,
            ),
        ];
        let c = HashSet::new();
        // "bet" is a substring of "beta": no fuzzy noise from the long title
        assert_eq!(render(&build(&s, &[], view(&c, "bet")), &s), vec!["  beta"]);
        // "lgt" matches nothing by substring: fuzzy finds the long title
        assert_eq!(
            render(&build(&s, &[], view(&c, "lgt")), &s),
            vec!["  a long title that should be truncated"]
        );
        assert_eq!(filter_mode(&s, "lgt"), Match::Fuzzy);
        assert_eq!(filter_mode(&s, ""), Match::Substring);
    }

    // ----- several machines ---------------------------------------------------

    struct M {
        host: HostId,
        sessions: Vec<Session>,
        groups: Vec<Group>,
        collapsed: HashSet<Option<String>>,
        folded: bool,
    }

    fn m(host: HostId, sessions: Vec<Session>, groups: Vec<Group>) -> M {
        M {
            host,
            sessions,
            groups,
            collapsed: HashSet::new(),
            folded: false,
        }
    }

    fn filters(filter: &str, status: Option<Status>) -> Filters<'_> {
        Filters {
            filter,
            status,
            archived: false,
        }
    }

    fn build_ms(ms: &[M], f: Filters<'_>) -> Vec<Row> {
        let machines: Vec<Machine<'_>> = ms
            .iter()
            .map(|x| Machine {
                host: &x.host,
                label: x.host.label(),
                sessions: &x.sessions,
                groups: &x.groups,
                collapsed: &x.collapsed,
                folded: x.folded,
            })
            .collect();
        build_machines(&machines, f)
    }

    /// Rows as text: `@host-(n)` / `@host+(n)` for machine rows, `-group(n)`
    /// for groups, `host:title` for sessions.
    fn render_ms(rows: &[Row], ms: &[M]) -> Vec<String> {
        let world = |h: &HostId| ms.iter().find(|x| x.host == *h).unwrap();
        rows.iter()
            .map(|r| match r {
                Row::Host {
                    host,
                    collapsed,
                    total,
                    ..
                } => format!("@{host}{}({total})", if *collapsed { "+" } else { "-" }),
                Row::Group {
                    host, name, total, ..
                } => format!("{host}/{}({total})", name.as_deref().unwrap_or("~")),
                Row::Session { host, index, .. } => {
                    format!("{host}:{}", world(host).sessions[*index].title)
                }
            })
            .collect()
    }

    #[test]
    fn one_machine_has_no_machine_row_and_the_rows_of_build() {
        let s = vec![
            sess("1", "loose", None, Status::Idle),
            sess("2", "w1", Some("work"), Status::Running),
        ];
        let groups = vec![group("work"), group("empty")];
        let ms = [m(HostId::Local, s.clone(), groups.clone())];
        let c = HashSet::new();
        for (f, st) in [
            ("", None),
            ("w1", None),
            ("", Some(Status::Idle)),
            ("zzz", None),
        ] {
            let v = View {
                collapsed: &c,
                filter: f,
                status: st,
                archived: false,
            };
            assert_eq!(
                build_ms(&ms, filters(f, st)),
                build(&s, &groups, v),
                "{f} {st:?}"
            );
        }
        assert!(build_ms(&[], filters("", None)).is_empty());
    }

    #[test]
    fn machine_rows_appear_once_another_machine_is_known() {
        let nug = HostId::remote("nugget");
        let ms = [
            m(
                HostId::Local,
                vec![
                    sess("1", "loose", None, Status::Waiting),
                    sess("2", "w1", Some("work"), Status::Running),
                ],
                vec![group("work")],
            ),
            // the same session id as on this machine
            m(
                nug.clone(),
                vec![
                    sess("1", "getaway", Some("herald"), Status::Running),
                    sess("3", "shell", Some("herald"), Status::Idle),
                ],
                vec![group("herald")],
            ),
            // known, but no sessions (or not loaded yet)
            m(HostId::remote("uplink"), vec![], vec![]),
        ];
        let rows = build_ms(&ms, filters("", None));
        assert_eq!(
            render_ms(&rows, &ms),
            vec![
                "@local-(2)",
                "local/~(1)",
                "local:loose",
                "local/work(1)",
                "local:w1",
                "@nugget-(2)",
                "nugget/herald(2)",
                "nugget:getaway",
                "nugget:shell",
                "@uplink-(0)",
            ]
        );
        let Row::Host { counts, .. } = &rows[5] else {
            panic!("machine row expected")
        };
        assert_eq!(counts[status_index(Status::Running)], 1);
        assert_eq!(counts[status_index(Status::Idle)], 1);
        assert_eq!(rows[5].host(), &nug);
        // a machine with only ungrouped sessions: no group header under it
        let ms2 = [
            m(
                HostId::Local,
                vec![sess("1", "a", None, Status::Idle)],
                vec![],
            ),
            m(
                nug.clone(),
                vec![sess("1", "b", None, Status::Idle)],
                vec![],
            ),
        ];
        assert_eq!(
            render_ms(&build_ms(&ms2, filters("", None)), &ms2),
            vec!["@local-(1)", "local:a", "@nugget-(1)", "nugget:b"]
        );
        // only another machine (this one not given): still machine rows
        let ms3 = [m(nug, vec![], vec![])];
        assert_eq!(
            render_ms(&build_ms(&ms3, filters("", None)), &ms3),
            vec!["@nugget-(0)"]
        );
    }

    #[test]
    fn folded_machines_and_filters() {
        let nug = HostId::remote("nugget");
        let mut ms = [
            m(
                HostId::Local,
                vec![
                    sess("1", "api", Some("work"), Status::Waiting),
                    sess("2", "db", Some("work"), Status::Idle),
                ],
                vec![group("work")],
            ),
            m(
                nug.clone(),
                vec![sess("1", "getaway", Some("work"), Status::Waiting)],
                vec![group("work")],
            ),
        ];
        ms[1].folded = true;
        ms[0].collapsed.insert(Some("work".into()));
        assert_eq!(
            render_ms(&build_ms(&ms, filters("", None)), &ms),
            vec!["@local-(2)", "local/work(2)", "@nugget+(1)"]
        );
        // the status filter works across machines and shows folded ones
        // expanded
        assert_eq!(
            render_ms(&build_ms(&ms, filters("", Some(Status::Waiting))), &ms),
            vec![
                "@local-(1)",
                "local/work(1)",
                "local:api",
                "@nugget-(1)",
                "nugget/work(1)",
                "nugget:getaway"
            ]
        );
        // a machine without a match is left out while filtering
        assert_eq!(
            render_ms(&build_ms(&ms, filters("geta", None)), &ms),
            vec!["@nugget-(1)", "nugget/work(1)", "nugget:getaway"]
        );
        assert!(build_ms(&ms, filters("nothing-matches", None)).is_empty());
        // "gw" matches nothing by substring anywhere: fuzzy finds "getaway"
        assert_eq!(
            render_ms(&build_ms(&ms, filters("gw", None)), &ms),
            vec!["@nugget-(1)", "nugget/work(1)", "nugget:getaway"]
        );
        // the match mode is decided across machines: "ay" is a substring of
        // "getaway" there, so "antsy" here (a subsequence) is not fuzzy noise
        ms[0].sessions.push(sess("3", "antsy", None, Status::Idle));
        assert_eq!(
            render_ms(&build_ms(&ms, filters("ay", None)), &ms),
            vec!["@nugget-(1)", "nugget/work(1)", "nugget:getaway"]
        );
    }
}
