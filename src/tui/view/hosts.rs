//! The words for another machine's connection: its row's state and its
//! preview's fields (`docs/multi-machine.md` section 8.1).

use ratatui::style::Style;

use super::{Spans, ago};
use crate::core::hosts::{HostState, Problem};
use crate::tui::app::{App, HostId, Link, needs_terminal};
use crate::tui::theme;

/// The state of `link` in words for its row, longest first: with its
/// hint, round trip and the age of what is shown; then without the hint;
/// then the state alone. The row takes the longest that fits.
pub(super) fn state_words(app: &App, link: &Link, dimmed: bool) -> Vec<Spans<'static>> {
    if link.worker_died.is_some() {
        let mut s = Spans::default();
        s.push("⚠ not watched", theme::error());
        return vec![s];
    }
    // (the state, its style, the details, the hint)
    let mut details: Vec<(String, Style)> = Vec::new();
    let (state, style, hint): (&str, Style, Option<&str>) = match &link.state {
        HostState::NotConnected => ("not connected", theme::secondary(), Some("⏎ connects")),
        HostState::Waiting => ("waiting to connect", theme::busy(), None),
        HostState::Connecting => ("connecting… touch your key", theme::busy(), None),
        HostState::Connected => {
            if let Some(rtt) = link.rtt {
                details.push((format!("{} ms", rtt.as_millis()), theme::secondary()));
            }
            if let Some((_, n)) = &link.fetch_error {
                details.push((format!("⚠ {n} failed"), theme::warn()));
            }
            ("connected", theme::ok(), None)
        }
        HostState::Lost => ("⚠ connection lost", theme::error(), Some("⏎ reconnects")),
        HostState::Failed(f) => (
            link.state.label(),
            theme::error(),
            (!f.connection_open).then_some("⏎ retries"),
        ),
    };
    if dimmed {
        if let Some(t) = link.data_ms {
            details.push((format!("as of {}", ago(t, app.now.wall_ms)), theme::faint()));
        }
    }
    let build = |hint: Option<&str>, details: &[(String, Style)]| {
        let mut s = Spans::default();
        s.push(state.to_string(), style);
        if let Some(h) = hint {
            s.push(format!(" · {h}"), theme::hint());
        }
        for (d, st) in details {
            s.push(" · ", theme::muted());
            s.push(d.clone(), *st);
        }
        s
    };
    let mut out = vec![build(hint, &details)];
    if hint.is_some() && !details.is_empty() {
        out.push(build(None, &details));
    }
    if hint.is_some() || !details.is_empty() {
        out.push(build(None, &[]));
    }
    // "connecting… touch your key" → "connecting…"
    if matches!(link.state, HostState::Connecting) {
        let mut s = Spans::default();
        s.push("connecting…", style);
        out.push(s);
    }
    out
}

/// One field of a machine's preview: label, value spans.
pub(super) type HostField = (&'static str, Spans<'static>);

fn text(s: impl Into<String>, style: Style) -> Spans<'static> {
    let mut sp = Spans::default();
    sp.push(s.into(), style);
    sp
}

/// The preview fields of machine `host` with its link.
pub(super) fn fields(app: &App, host: &HostId, link: &Link, dimmed: bool) -> Vec<HostField> {
    let now = app.now.wall_ms;
    let mut out: Vec<HostField> = Vec::new();
    out.push(("SSH", text(link.dest.clone(), theme::text())));
    let long = state_words(app, link, false).swap_remove(0);
    out.push(("State", long));
    if let Some(e) = &link.worker_died {
        out.push((
            "Problem",
            text(
                format!("its worker ended ({e}); restart agent-swarm to watch it again"),
                theme::error_text(),
            ),
        ));
    }
    if let HostState::Failed(f) = &link.state {
        out.push(("Reason", text(f.detail.clone(), theme::error_text())));
        if needs_terminal(f.problem) {
            out.push((
                "Fix",
                text(
                    format!("run `agent-swarm host connect {host}` in a terminal (it may ask you to type)"),
                    theme::hint(),
                ),
            ));
        } else if matches!(f.problem, Problem::AgentSwarmMissing | Problem::NeedsUpdate) {
            out.push((
                "Fix",
                text(format!("agent-swarm host install {host}"), theme::hint()),
            ));
        }
    }
    if let Some((e, n)) = &link.fetch_error {
        let what = if *n == 1 {
            "the last update failed".to_string()
        } else {
            format!("the last {n} updates failed")
        };
        out.push(("Problem", text(format!("{what}: {e}"), theme::warn())));
    }
    if let Some(e) = &link.disconnect_error {
        out.push((
            "Problem",
            text(format!("disconnecting failed: {e}"), theme::warn()),
        ));
    }
    if link.state.is_connected() {
        if let Some(rtt) = link.rtt {
            out.push((
                "Round trip",
                text(format!("{} ms", rtt.as_millis()), theme::text()),
            ));
        }
    }
    if let Some(v) = &link.version {
        let mut sp = text(v.clone(), theme::text());
        if let Some(note) = crate::cli::host::install::version_note(v) {
            sp.push(format!("  {note}"), theme::warn());
        }
        out.push(("Version", sp));
    }
    if let Some(h) = &link.hostname {
        out.push(("Host name", text(h.clone(), theme::text())));
    }
    if let Some(c) = &link.clock {
        if c.applied {
            let s = c.applied_s();
            let way = if s >= 0 { "ahead of" } else { "behind" };
            out.push((
                "Clock",
                text(
                    format!(
                        "{}s {way} this machine (its times are shown by its clock)",
                        s.abs()
                    ),
                    theme::secondary(),
                ),
            ));
        }
    }
    match link.last_contact_ms {
        Some(t) => out.push(("Last contact", text(ago(t, now), theme::secondary()))),
        None => out.push((
            "Last contact",
            text("never (since this start)", theme::secondary()),
        )),
    }
    if dimmed {
        if let Some(t) = link.data_ms {
            out.push((
                "Shown",
                text(
                    format!("as of {}: what was known before, not counted", ago(t, now)),
                    theme::faint(),
                ),
            ));
        }
    }
    out.push(("Groups", groups_words(link)));
    let missing = link.missing_groups();
    if !missing.is_empty() {
        let names: Vec<String> = missing
            .iter()
            .map(|g| {
                if g.is_empty() {
                    "(ungrouped)".to_string()
                } else {
                    g.clone()
                }
            })
            .collect();
        out.push((
            "Missing",
            text(format!("not there: {}", names.join(", ")), theme::warn()),
        ));
    }
    if let Some(w) = app.world(host) {
        if let Some(e) = &w.pass_error {
            out.push(("Its status", text(e.clone(), theme::error_text())));
        }
        if let Some(e) = &w.tmux_error {
            out.push(("Its tmux", text(e.clone(), theme::error_text())));
        }
    }
    out
}

/// "2 of 9 groups", "all groups", "none chosen yet".
fn groups_words(link: &Link) -> Spans<'static> {
    use crate::core::api::GroupSelection;
    let total = link.all_groups.len();
    match &link.groups {
        GroupSelection::Nothing => text("none chosen yet", theme::warn()),
        GroupSelection::All => text(
            if total > 0 {
                format!("all {total} groups, also new ones")
            } else {
                "all groups, also new ones".to_string()
            },
            theme::text(),
        ),
        GroupSelection::Groups(l) => {
            // a count "of N" only when that machine's groups are known:
            // the sessions without a group count as one that is there
            // ([`Link::groups_there`]), which alone would read "1 of 1"
            // on a machine nothing is known of
            let (there, total) = link.groups_there();
            if !link.all_groups.is_empty() {
                text(format!("{there} of {total} groups"), theme::text())
            } else {
                text(format!("{} chosen", l.len()), theme::text())
            }
        }
    }
}
