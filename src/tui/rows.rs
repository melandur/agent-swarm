//! The visible list: groups, their sessions and parent/child nesting.
//! Pure functions of the session list and the view settings.

use std::collections::{HashMap, HashSet};

use crate::core::model::{Group, Session, Status};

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
    /// A group header. `name` is `None` for ungrouped sessions.
    Group {
        name: Option<String>,
        collapsed: bool,
        total: usize,
        counts: Counts,
    },
    /// A session: index into the session slice and nesting depth, plus
    /// what its tree guides need (see [`Guides`]).
    Session {
        index: usize,
        depth: usize,
        guides: Guides,
    },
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
    Group(Option<String>),
    Session(String),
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
    let filter = filter.trim();
    if filter.is_empty() {
        return true;
    }
    let title = s.title.to_lowercase();
    let group = s.group.as_deref().unwrap_or("").to_lowercase();
    let path = s.path.to_lowercase();
    let tool = s.tool.as_str().to_lowercase();
    filter.split_whitespace().all(|term| {
        let t = term.to_lowercase();
        title.contains(&t)
            || group.contains(&t)
            || path.contains(&t)
            || tool == t
            || (how == Match::Fuzzy && is_subsequence(&t, &title))
    })
}

/// Substring matching, falling back to fuzzy matching only when no
/// session matches by substring (fuzzy alone is too noisy).
pub fn filter_mode(sessions: &[Session], filter: &str) -> Match {
    if filter.trim().is_empty()
        || sessions
            .iter()
            .any(|s| s.archived_at.is_none() && matches(s, filter, Match::Substring))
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
    let filtering = !view.filter.trim().is_empty() || view.status.is_some();
    let how = filter_mode(sessions, view.filter);
    let mut by_group: HashMap<Option<&str>, Vec<usize>> = HashMap::new();
    for (i, s) in sessions.iter().enumerate() {
        if (s.archived_at.is_some() && !view.archived)
            || view.status.is_some_and(|st| s.status != st)
            || !matches(s, view.filter, how)
        {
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

impl Row {
    pub fn key(&self, sessions: &[Session]) -> Option<RowKey> {
        match self {
            Row::Group { name, .. } => Some(RowKey::Group(name.clone())),
            Row::Session { index, .. } => {
                sessions.get(*index).map(|s| RowKey::Session(s.id.clone()))
            }
        }
    }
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
                } => {
                    let mut s = String::new();
                    for d in 0..*depth {
                        s.push_str(if guides.rail(d) { "│ " } else { "  " });
                    }
                    s.push_str(if guides.last { "└ " } else { "├ " });
                    s.push_str(&sessions[*index].title);
                    Some(s)
                }
                Row::Group { .. } => None,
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
}
