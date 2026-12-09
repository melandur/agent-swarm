//! The IO side of the TUI: terminal setup and teardown, the event loop that
//! feeds the reducer, and the worker threads that do every blocking call.
//!
//! Threads (all named `agent-swarm-*`):
//!
//! * **input** reads terminal events (crossterm) and forwards them. It can
//!   be paused so that an attached tmux client owns the terminal input.
//! * **status** owns its own [`Context`] and runs a status pass of this
//!   machine every `[status] interval_ms` (or on request), sending the
//!   result.
//! * **preview** captures the selected pane on request (one at a time).
//! * **action** owns its own [`Context`] and runs mutating operations
//!   (start, stop, delete, recover, ...) sequentially.
//! * **remote action** (one per machine of `[hosts]`, with its own queue)
//!   runs that machine's actions in the order they were asked for, over
//!   its open connection only ([`remote_actions::perform`]): a slow or hung
//!   machine holds up neither this machine's actions nor another one's.
//!
//! Every request names its machine ([`HostId`]). The action worker of this
//! machine refuses another machine's request (see [`unsupported`]) and
//! never touches this machine with it.
//! * **signals** turns SIGTERM, SIGHUP and SIGINT into a quit message, so
//!   the terminal is restored like on `q` (a second signal restores it and
//!   exits at once, except a hang-up after a hang-up: see
//!   [`exits_at_once`]).
//!
//! The UI thread only blocks on its channel. It never calls tmux or the
//! database, except to attach, which suspends the UI by design. The only
//! file it writes is the config file, when the keybinding screen changes a
//! key (`[keys]`, a small atomic write).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, IsTerminal, Write};
use std::panic::{self, AssertUnwindSafe, PanicHookInfo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, DisableBracketedPaste, EnableBracketedPaste, Event, KeyEventKind};
use crossterm::execute;
use crossterm::terminal::{self, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;

use crate::cli::remote::STANDBY_REPLACED;
use crate::core::api::GroupSelection;
use crate::core::config::{Config, HostConfig, HostGroups};
use crate::core::hosts::{self, HostCmd, HostEventKind, Hosts};
use crate::core::ssh::{Remote, Ssh, SshError};
use crate::core::util::now_ms;
use crate::core::{Context, Error, ForkOptions, NewSession, PassExtras, perf, recover};
use crate::tui::TuiOptions;
use crate::tui::ansi;
use crate::tui::app::{
    Action, ActionFailed, ActionOk, ActionOutcome, ActionRequest, App, CaptureRequest, Carry,
    Effect, HostEffect, HostId, Level, Msg, Now, PreviewError, PreviewUpdate, SessionKey, Settings,
    StatusUpdate,
};
use crate::tui::clipboard;
use crate::tui::remote_actions;
use crate::tui::standby::Standbys;
use crate::tui::view;

/// Thread name prefix; the panic hook leaves the terminal alone for these.
const THREAD_PREFIX: &str = "agent-swarm-";
/// How long the input thread blocks in one poll (bounds attach latency).
const INPUT_POLL: Duration = Duration::from_millis(100);
const PERF_FLUSH_EVERY: Duration = Duration::from_secs(60);
/// Consecutive input errors (100 ms apart) before the TUI gives up.
const MAX_INPUT_ERRORS: u32 = 30;
/// Name the input thread reports itself dead with.
const INPUT_WORKER: &str = "input";
/// Most messages handled before a redraw.
const BATCH: usize = 256;

/// A message plus, for key presses, when the key was read (latency stats).
pub(crate) struct Envelope {
    msg: Msg,
    key_at: Option<Instant>,
}

impl Envelope {
    fn new(msg: Msg) -> Envelope {
        Envelope { msg, key_at: None }
    }
}

// ----- terminal --------------------------------------------------------------

/// Put the terminal back: cooked mode, main screen, visible cursor.
/// Safe to call repeatedly.
pub fn restore_terminal() {
    let _ = terminal::disable_raw_mode();
    let _ = execute!(
        io::stdout(),
        DisableBracketedPaste,
        LeaveAlternateScreen,
        Show
    );
}

fn enable_terminal() -> io::Result<()> {
    terminal::enable_raw_mode()?;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableBracketedPaste,
        Hide
    )
}

/// The lines kept free below the cursor on the main screen while an
/// attached program has the terminal (see [`Term::suspend`]).
const ATTACH_ROOM: u16 = 8;

/// Owns the ratatui terminal; restores the real terminal when dropped.
struct Term {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    active: bool,
    /// The terminal's size when [`Term::suspend`] saved the cursor's
    /// place (`None`: no place is saved).
    saved: Option<(u16, u16)>,
}

impl Term {
    fn enter() -> Result<Term> {
        if let Err(e) = enable_terminal() {
            restore_terminal();
            return Err(e).context("setting up the terminal");
        }
        match Terminal::new(CrosstermBackend::new(io::stdout())) {
            Ok(terminal) => Ok(Term {
                terminal,
                active: true,
                saved: None,
            }),
            Err(e) => {
                restore_terminal();
                Err(e).context("setting up the terminal")
            }
        }
    }

    /// Leave the TUI for a program that takes the terminal (an attach).
    /// What that program leaves on the main screen once it ends (tmux's
    /// "[detached (from session ..)]", a message of the other machine) can
    /// be erased by [`Term::resume`]: the cursor's place is saved here,
    /// with [`ATTACH_ROOM`] lines below it so that those lines do not
    /// scroll the screen (a saved place at the last line would end up
    /// below them).
    fn suspend(&mut self) {
        restore_terminal();
        self.saved = None;
        if let Ok((cols, rows)) = terminal::size() {
            let room = ATTACH_ROOM.min(rows.saturating_sub(1));
            if room > 0 {
                let mut out = io::stdout();
                // (newlines make the room, scrolling only when needed;
                // then back up and DECSC)
                let _ = write!(out, "{}\x1b[{room}A\x1b7", "\n".repeat(room.into()));
                let _ = out.flush();
                self.saved = Some((cols, rows));
            }
        }
        self.active = false;
    }

    /// Back into the TUI. With `erase`, what the program left below the
    /// place saved by [`Term::suspend`] is erased first: only when the
    /// terminal still has the size it had then (after a resize the saved
    /// place may point into the lines above, which are not ours to
    /// erase). Without it (the program failed) its message stays on the
    /// main screen, where it is the only place that says why.
    fn resume(&mut self, erase: bool) -> Result<()> {
        let saved = self.saved.take();
        if erase && saved.is_some() && terminal::size().ok() == saved {
            // DECRC, then erase from there down
            let mut out = io::stdout();
            let _ = write!(out, "\x1b8\x1b[J");
            let _ = out.flush();
        }
        enable_terminal().context("re-entering the TUI")?;
        self.active = true;
        self.terminal.clear().context("redrawing")?;
        Ok(())
    }
}

impl Drop for Term {
    fn drop(&mut self) {
        if self.active {
            restore_terminal();
        }
    }
}

type Hook = Box<dyn Fn(&PanicHookInfo<'_>) + Sync + Send + 'static>;

/// Panic hook: a panic on the UI thread restores the terminal before the
/// message is printed. Worker panics are only logged (printing would
/// corrupt the screen); the worker reports itself dead over its channel.
struct PanicHook {
    prev: Option<Arc<Hook>>,
}

impl PanicHook {
    fn install() -> PanicHook {
        PanicHook::install_with(restore_terminal)
    }

    fn install_with(restore: fn()) -> PanicHook {
        let prev: Arc<Hook> = Arc::new(panic::take_hook());
        let chained = Arc::clone(&prev);
        panic::set_hook(Box::new(move |info| {
            let current = thread::current();
            let name = current.name().unwrap_or("");
            if name.starts_with(THREAD_PREFIX) {
                log::error!("panic in thread {name}: {info}");
                return;
            }
            restore();
            chained(info);
        }));
        PanicHook { prev: Some(prev) }
    }
}

impl Drop for PanicHook {
    fn drop(&mut self) {
        // take_hook/set_hook panic while panicking; leave ours in place then.
        if thread::panicking() {
            return;
        }
        if let Some(prev) = self.prev.take() {
            let _ = panic::take_hook();
            panic::set_hook(Box::new(move |info| prev(info)));
        }
    }
}

// ----- input thread ------------------------------------------------------------

#[derive(Default)]
struct InputState {
    pause: bool,
    paused: bool,
    quit: bool,
    exited: bool,
}

#[derive(Default)]
struct InputCtl {
    state: Mutex<InputState>,
    cv: Condvar,
}

impl InputCtl {
    fn lock(&self) -> MutexGuard<'_, InputState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stop reading terminal input; returns once the thread is idle.
    fn pause(&self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut st = self.lock();
        st.pause = true;
        while !st.paused && !st.exited {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log::warn!("input thread did not pause in time");
                break;
            }
            st = match self.cv.wait_timeout(st, left) {
                Ok((g, _)) => g,
                Err(e) => e.into_inner().0,
            };
        }
    }

    fn resume(&self) {
        let mut st = self.lock();
        st.pause = false;
        self.cv.notify_all();
    }

    fn quit(&self) {
        let mut st = self.lock();
        st.quit = true;
        self.cv.notify_all();
    }

    fn mark_exited(&self) {
        let mut st = self.lock();
        st.exited = true;
        self.cv.notify_all();
    }
}

fn translate(ev: Event) -> Option<Msg> {
    match ev {
        Event::Key(k) if k.kind != KeyEventKind::Release => Some(Msg::Key(k)),
        Event::Paste(s) => Some(Msg::Paste(s)),
        Event::Resize(w, h) => Some(Msg::Resize(w, h)),
        _ => None,
    }
}

/// Read terminal events until told to quit. Returns true if reading
/// failed persistently (the terminal is gone).
fn input_loop(ctl: &InputCtl, tx: &Sender<Envelope>) -> bool {
    let mut errors = 0u32;
    loop {
        {
            let mut st = ctl.lock();
            while st.pause && !st.quit {
                st.paused = true;
                ctl.cv.notify_all();
                st = ctl.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            st.paused = false;
            if st.quit {
                return false;
            }
        }
        let res = match event::poll(INPUT_POLL) {
            Ok(true) => event::read().map(Some),
            Ok(false) => Ok(None),
            Err(e) => Err(e),
        };
        match res {
            Ok(ev) => {
                errors = 0;
                if let Some(msg) = ev.and_then(translate) {
                    let key_at = matches!(msg, Msg::Key(_)).then(Instant::now);
                    if tx.send(Envelope { msg, key_at }).is_err() {
                        return false;
                    }
                }
            }
            Err(e) => {
                errors += 1;
                log::warn!("reading terminal input: {e}");
                if errors >= MAX_INPUT_ERRORS {
                    log::error!("terminal input keeps failing; giving up");
                    return true;
                }
                thread::sleep(INPUT_POLL);
            }
        }
    }
}

// ----- status worker ---------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StatusCtl {
    Refresh,
    Pause,
    Resume,
    Quit,
}

fn status_pass(ctx: &Context, scope: Option<&str>) -> StatusUpdate {
    let extras = PassExtras {
        groups: true,
        last_deaths: true,
    };
    match ctx.status_pass_with(extras) {
        Ok(r) => {
            let (recover, error) = match recover::summary(ctx, &r, scope) {
                Ok(s) => (Some(s), None),
                Err(e) => (None, Some(e.to_string())),
            };
            StatusUpdate {
                sessions: Some(r.sessions),
                groups: r.groups,
                snapshot: r.snapshot,
                tmux_error: r.tmux_error,
                error,
                elapsed: r.elapsed,
                deaths: r.last_deaths,
                recover,
            }
        }
        Err(e) => {
            log::warn!("status pass failed: {e}");
            StatusUpdate {
                error: Some(e.to_string()),
                ..StatusUpdate::default()
            }
        }
    }
}

fn status_loop(
    ctx: &Context,
    interval: Duration,
    scope: Option<&str>,
    rx: &Receiver<StatusCtl>,
    tx: &Sender<Envelope>,
) {
    let mut paused = false;
    let mut next = Instant::now();
    let mut last_flush = Instant::now();
    loop {
        let first = if paused {
            match rx.recv() {
                Ok(c) => Some(c),
                Err(_) => break,
            }
        } else {
            match rx.recv_timeout(next.saturating_duration_since(Instant::now())) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        let mut run_now = first.is_none();
        let mut quit = false;
        let mut apply = |c: StatusCtl| match c {
            StatusCtl::Refresh => run_now = true,
            StatusCtl::Pause => paused = true,
            StatusCtl::Resume => {
                paused = false;
                run_now = true;
            }
            StatusCtl::Quit => quit = true,
        };
        if let Some(c) = first {
            apply(c);
        }
        loop {
            match rx.try_recv() {
                Ok(c) => apply(c),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    quit = true;
                    break;
                }
            }
        }
        if quit {
            break;
        }
        if paused || !run_now {
            continue;
        }
        let update = status_pass(ctx, scope);
        if tx
            .send(Envelope::new(Msg::Status(Box::new(update))))
            .is_err()
        {
            break;
        }
        next = Instant::now() + interval;
        if last_flush.elapsed() >= PERF_FLUSH_EVERY {
            ctx.flush_perf();
            last_flush = Instant::now();
        }
    }
    ctx.flush_perf();
}

// ----- other machines ----------------------------------------------------------

/// What a worker answers for a request about another machine than this
/// one: nothing is done (and nothing on this machine), the request ends
/// with this message. `what` names the request ("a preview", "an action",
/// "attaching").
fn unsupported(what: &str, host: &HostId) -> String {
    format!("not supported yet: {what} on {host} (another machine)")
}

/// How this machine reaches the machines of `[hosts]`: its ssh client and
/// each machine's destination and binary (for previews and attaching;
/// both only over an open shared connection, never logging in).
#[derive(Debug, Clone)]
struct RemoteAccess {
    ssh: Ssh,
    remotes: HashMap<String, Remote>,
}

impl RemoteAccess {
    fn of(ctx: &Context) -> RemoteAccess {
        RemoteAccess {
            ssh: ctx.ssh(),
            remotes: ctx
                .config
                .hosts
                .iter()
                .map(|(name, h)| (name.clone(), Remote::new(name, h)))
                .collect(),
        }
    }

    /// This access for a worker thread: its client ends a call in progress
    /// once `stop` is set and starts none after (see [`Ssh::with_cancel`]).
    ///
    /// Ending the client ends only this machine's ssh child: the command on
    /// the other machine has no terminal and is not signalled, it goes on
    /// to its end there. The attach and anything on the UI thread keep the
    /// plain client.
    fn stopped_by(&self, stop: &Arc<AtomicBool>) -> RemoteAccess {
        RemoteAccess {
            ssh: self
                .ssh
                .clone()
                .with_cancel(Arc::clone(stop))
                .with_channel(),
            remotes: self.remotes.clone(),
        }
    }

    fn remote(&self, host: &HostId) -> Option<&Remote> {
        match host {
            HostId::Local => None,
            HostId::Remote(name) => self.remotes.get(name),
        }
    }
}

/// The last `n` lines of `text` (all of it when it has fewer): what is
/// kept of another machine's preview before it is parsed. That machine
/// is asked for `n` lines, but its answer is not trusted to hold no more
/// (millions of empty lines would each become a line here).
fn last_lines(text: &str, n: usize) -> &str {
    if n == 0 {
        return "";
    }
    match text.match_indices('\n').rev().nth(n - 1) {
        Some((i, _)) => &text[i + 1..],
        None => text,
    }
}

/// The preview of another machine's session: `session output` there over
/// the open connection.
fn capture_remote(
    access: &RemoteAccess,
    remote: &Remote,
    req: &CaptureRequest,
) -> Result<Vec<ratatui::text::Line<'static>>, PreviewError> {
    match hosts::session_output(&access.ssh, remote, &req.id, req.lines) {
        Ok(text) => Ok(ansi::parse(last_lines(&text, req.lines))),
        Err(SshError::NotConnected(_)) => Err(PreviewError::Failed(format!(
            "{} is not connected",
            remote.name
        ))),
        // (the other side's own answer for a stopped session, typed by
        // the connection layer; never the words found in a cut error text)
        Err(SshError::NotRunning { .. }) => Err(PreviewError::NotRunning),
        Err(e) => Err(PreviewError::Failed(e.to_string())),
    }
}

// ----- preview worker --------------------------------------------------------

/// Capture the pane of `req`'s session (or the lines recorded when it
/// ended). Returns the lines and whether they were recorded.
fn capture(
    ctx: &Context,
    access: Option<&RemoteAccess>,
    req: &CaptureRequest,
) -> (
    Result<Vec<ratatui::text::Line<'static>>, PreviewError>,
    bool,
) {
    if !req.host.is_local() {
        // (whether these lines were recorded the reducer knows: a session
        // without a pane there)
        return match access.and_then(|a| a.remote(&req.host).map(|r| (a, r))) {
            Some((a, r)) => (capture_remote(a, r, req), false),
            None => (
                Err(PreviewError::Failed(unsupported("a preview", &req.host))),
                false,
            ),
        };
    }
    match ctx.capture_tmux(&req.tmux_session, req.lines, true) {
        Ok(text) => (Ok(ansi::parse(&text)), false),
        // Not running: the lines recorded when it ended, if any.
        Err(Error::NotRunning(_)) => match ctx.last_tail(&req.id) {
            Ok(Some(tail)) => (Ok(ansi::parse(&tail)), true),
            Ok(None) => (Err(PreviewError::NotRunning), false),
            Err(e) => (Err(PreviewError::Failed(e.to_string())), false),
        },
        Err(e) => (Err(PreviewError::Failed(e.to_string())), false),
    }
}

fn preview_loop(
    ctx: &Context,
    access: Option<&RemoteAccess>,
    rx: &Receiver<CaptureRequest>,
    tx: &Sender<Envelope>,
) {
    while let Ok(req) = rx.recv() {
        let captured_at_ms = now_ms();
        let t = Instant::now();
        let (result, recorded) = capture(ctx, access, &req);
        perf::record(
            if req.host.is_local() {
                "tui.preview"
            } else {
                "tui.preview_remote"
            },
            t.elapsed(),
        );
        let update = PreviewUpdate {
            id: req.id,
            result,
            activity: req.activity,
            captured_at_ms,
            lines: req.lines,
            recorded,
        };
        // (answered for the request's machine, also when refused)
        if tx
            .send(Envelope::new(Msg::preview(req.host, update)))
            .is_err()
        {
            break;
        }
    }
}

/// The previews of one other machine's sessions, on a thread of its own
/// (a capture there can take up to `[ssh] command_timeout_ms`: a slow or
/// hung machine holds up only its own previews).
///
/// Only the newest request queued is served: the reducer forgets a
/// capture in flight after a while and asks again, so behind a call that
/// hangs requests pile up, and each would cost a call when the machine
/// answers again. Its mark names the newest request it sent, so the
/// older ones are dropped unanswered.
fn remote_preview_loop(
    access: &RemoteAccess,
    rx: &Receiver<CaptureRequest>,
    tx: &Sender<Envelope>,
) {
    while let Ok(mut req) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            req = newer;
        }
        let captured_at_ms = now_ms();
        let t = Instant::now();
        // (whether these lines were recorded the reducer knows: a session
        // without a pane there)
        let result = match access.remote(&req.host) {
            Some(r) => capture_remote(access, r, &req),
            None => Err(PreviewError::Failed(unsupported("a preview", &req.host))),
        };
        perf::record("tui.preview_remote", t.elapsed());
        let update = PreviewUpdate {
            id: req.id,
            result,
            activity: req.activity,
            captured_at_ms,
            lines: req.lines,
            recorded: false,
        };
        if tx
            .send(Envelope::new(Msg::preview(req.host, update)))
            .is_err()
        {
            break;
        }
    }
}

// ----- action worker -----------------------------------------------------------

/// The answer to a request an action worker received after the user quit
/// (nothing is shown any more; the request is not carried out).
const STOPPING: &str = "agent-swarm is stopping; the action was not carried out";

fn message(m: String) -> ActionOk {
    ActionOk {
        message: Some(m),
        ..ActionOk::default()
    }
}

/// Run one mutating action against the core API (tests; the action
/// worker uses [`perform_with`] to report progress).
#[cfg(test)]
fn perform(ctx: &Context, action: Action) -> crate::core::Result<ActionOk> {
    perform_with(ctx, action, &mut |_| {})
}

/// Run one mutating action against the core API. `progress` receives
/// intermediate messages of long actions (recover).
pub fn perform_with(
    ctx: &Context,
    action: Action,
    progress: &mut dyn FnMut(String),
) -> crate::core::Result<ActionOk> {
    Ok(match action {
        Action::Start(id) => message(format!("started {}", ctx.start_session(&id)?.title)),
        Action::Stop(id) => message(format!("stopped {}", ctx.stop_session(&id)?.title)),
        Action::Restart(id) => message(format!("restarted {}", ctx.restart_session(&id)?.title)),
        Action::Delete(id) => {
            let s = ctx.get_session(&id)?;
            ctx.remove_session(&id, true)?;
            message(format!("deleted {}", s.title))
        }
        Action::Ack(id) => {
            let s = ctx.get_session(&id)?;
            if ctx.acknowledge(&id)? {
                message(format!("acknowledged {}", s.title))
            } else {
                message(format!("{} had nothing to acknowledge", s.title))
            }
        }
        Action::Rename { id, title } => message(format!(
            "renamed to {}",
            ctx.rename_session(&id, &title)?.title
        )),
        Action::Move { id, group } => {
            let s = ctx.move_session(&id, group.as_deref())?;
            message(match &s.group {
                Some(g) => format!("moved {} to {g}", s.title),
                None => format!("{} is now ungrouped", s.title),
            })
        }
        Action::Add(r) => {
            let no_parent = r.parent.is_none();
            let s = ctx.add_session(NewSession {
                path: PathBuf::from(&r.path),
                title: r.title,
                group: r.group,
                tool: Some(r.tool),
                account: r.account,
                parent: r.parent,
                no_parent,
            })?;
            if !r.start {
                ActionOk {
                    message: Some(format!("created {}", s.title)),
                    select: Some(s.id),
                    ..ActionOk::default()
                }
            } else {
                match ctx.start_session(&s.id) {
                    Ok(_) => ActionOk {
                        message: Some(format!("created and started {}", s.title)),
                        select: Some(s.id),
                        ..ActionOk::default()
                    },
                    Err(e) => ActionOk {
                        message: Some(format!("created {}, but starting it failed: {e}", s.title)),
                        warning: true,
                        select: Some(s.id),
                        attach: None,
                    },
                }
            }
        }
        Action::Fork(r) => {
            let src = ctx.get_session(&r.source)?;
            let s = ctx.fork_session(
                &r.source,
                ForkOptions {
                    title: r.title,
                    group: r.group,
                },
            )?;
            let forked = format!("forked {} as {}", src.title, s.title);
            let (message, warning) = if !r.start {
                (forked, false)
            } else {
                match ctx.start_session(&s.id) {
                    Ok(_) => (format!("{forked} and started it"), false),
                    Err(e) => (format!("{forked}, but starting it failed: {e}"), true),
                }
            };
            ActionOk {
                message: Some(message),
                warning,
                select: Some(s.id),
                attach: None,
            }
        }
        Action::StartThenAttach(id) => ActionOk {
            attach: Some(ctx.start_session(&id)?.id),
            ..ActionOk::default()
        },
        Action::SetCollapsed { group, collapsed } => {
            ctx.set_group_collapsed(&group, collapsed)?;
            ActionOk::default()
        }
        Action::DeleteGroup(name) => {
            ctx.remove_group(&name)?;
            message(format!("deleted group {name}"))
        }
        Action::RenameGroup { from, to } => {
            let to = ctx.rename_group(from.as_deref(), &to)?;
            message(match from {
                Some(from) => format!("renamed group {from} to {to}"),
                None => format!("moved the ungrouped sessions to group {to}"),
            })
        }
        Action::Recover { group } => {
            let opts = recover::RecoverOptions {
                group,
                ..recover::RecoverOptions::default()
            };
            let mut n = 0usize;
            let report = recover::recover(ctx, &opts, &mut |it| {
                n += 1;
                progress(format!(
                    "recover: {} {:?}: {}",
                    it.title, it.outcome, it.detail
                ));
            })?;
            let bad = report.count(recover::Outcome::Failed) + report.count(recover::Outcome::Died);
            ActionOk {
                message: Some(if report.items.is_empty() {
                    "nothing to recover".into()
                } else {
                    format!("recover: {}", recover::report_line(&report))
                }),
                warning: bad > 0,
                ..ActionOk::default()
            }
        }
    })
}

/// Run one request on its machine: this machine's through the core API;
/// another machine's is refused (see [`unsupported`]).
fn perform_request(
    ctx: &Context,
    host: &HostId,
    action: Action,
    progress: &mut dyn FnMut(String),
) -> Result<ActionOk, ActionFailed> {
    if !host.is_local() {
        return Err(ActionFailed::not_done(unsupported("an action", host)));
    }
    // (not done: the core call that failed returned here, after the fact,
    // and the partial results it knows are warnings of `Ok`)
    perform_with(ctx, action, progress).map_err(|e| ActionFailed::not_done(e.to_string()))
}

fn action_loop(
    ctx: &Context,
    stop: &AtomicBool,
    rx: &Receiver<ActionRequest>,
    tx: &Sender<Envelope>,
) {
    action_loop_with(stop, rx, tx, |host, action, progress| {
        perform_request(ctx, host, action, progress)
    });
}

/// [`action_loop`] with the executor given (tests use a stand-in).
fn action_loop_with(
    stop: &AtomicBool,
    rx: &Receiver<ActionRequest>,
    tx: &Sender<Envelope>,
    mut perform: impl FnMut(&HostId, Action, &mut dyn FnMut(String)) -> Result<ActionOk, ActionFailed>,
) {
    while let Ok(req) = rx.recv() {
        let ActionRequest {
            req: id,
            host,
            action,
            ..
        } = req;
        let result = if stop.load(Ordering::SeqCst) {
            Err(ActionFailed::not_done(STOPPING))
        } else {
            let t = Instant::now();
            let mut progress = |m: String| {
                let _ = tx.send(Envelope::new(Msg::Progress(m)));
            };
            // (a panic fails this request only: its busy mark clears and
            // the requests behind it are still carried out)
            let result =
                panic::catch_unwind(AssertUnwindSafe(|| perform(&host, action, &mut progress)))
                    .unwrap_or_else(|_| {
                        log::error!("tui action {id} panicked");
                        Err(ActionFailed::maybe_done(
                            "the action failed unexpectedly; it may have been carried out in part",
                        ))
                    });
            perf::record("tui.action", t.elapsed());
            result
        };
        if let Err(e) = &result {
            log::warn!("tui action failed: {e}");
        }
        let out = ActionOutcome { req: id, result };
        if tx.send(Envelope::new(Msg::ActionDone(out))).is_err() {
            break;
        }
    }
}

/// The action worker of another machine: its requests one after the
/// other, each over the open connection (never logging in), answered like
/// this machine's.
fn remote_action_loop(
    ssh: &Ssh,
    remote: &Remote,
    stop: &AtomicBool,
    rx: &Receiver<ActionRequest>,
    tx: &Sender<Envelope>,
) {
    remote_action_loop_with(remote, stop, rx, tx, |shown, action, progress| {
        remote_actions::perform(ssh, remote, shown, action, progress)
    });
}

/// [`remote_action_loop`] with the executor given (tests use a stand-in).
fn remote_action_loop_with(
    remote: &Remote,
    stop: &AtomicBool,
    rx: &Receiver<ActionRequest>,
    tx: &Sender<Envelope>,
    mut perform: impl FnMut(
        &GroupSelection,
        Action,
        &mut dyn FnMut(String),
    ) -> Result<ActionOk, ActionFailed>,
) {
    while let Ok(req) = rx.recv() {
        let ActionRequest {
            req: id,
            host,
            action,
            shown,
        } = req;
        let result = if stop.load(Ordering::SeqCst) {
            Err(ActionFailed::not_done(STOPPING))
        } else if host == HostId::remote(remote.name.as_str()) {
            let t = Instant::now();
            let mut progress = |m: String| {
                let _ = tx.send(Envelope::new(Msg::Progress(m)));
            };
            // (a panic fails this request only, as on this machine)
            let result = panic::catch_unwind(AssertUnwindSafe(|| {
                perform(&shown, action, &mut progress)
            }))
            .unwrap_or_else(|_| {
                log::error!("tui action {id} on {} panicked", remote.name);
                Err(ActionFailed::maybe_done(format!(
                    "the action on {} failed unexpectedly; it may still have been carried out",
                    remote.name
                )))
            });
            perf::record("tui.action_remote", t.elapsed());
            result
        } else {
            // (never another machine's request on this one's connection)
            Err(ActionFailed::not_done(unsupported("an action", &host)))
        };
        if let Err(e) = &result {
            log::warn!("tui action on {} failed: {e}", remote.name);
        }
        let out = ActionOutcome { req: id, result };
        if tx.send(Envelope::new(Msg::ActionDone(out))).is_err() {
            break;
        }
    }
}

/// Name of the action workers of the other machines (in the shutdown's
/// log; their threads are `agent-swarm-action-<name>`).
const REMOTE_ACTION_WORKER: &str = "remote action";

/// The queue of each machine's action worker, by name.
type ActionQueues = HashMap<String, Sender<ActionRequest>>;

/// Start an action worker per machine of `[hosts]`: their queues by name,
/// and their threads.
fn start_remote_actions(
    access: &RemoteAccess,
    stop: &Arc<AtomicBool>,
    tx: &Sender<Envelope>,
) -> Result<(ActionQueues, Vec<JoinHandle<()>>)> {
    let mut queues = HashMap::new();
    let mut handles = Vec::new();
    for (name, remote) in &access.remotes {
        let (q, rx) = mpsc::channel();
        // (its client ends a call in progress at the quit: see
        // [`RemoteAccess::stopped_by`])
        let ssh = access
            .ssh
            .clone()
            .with_cancel(Arc::clone(stop))
            .with_channel();
        let remote = remote.clone();
        let stop = Arc::clone(stop);
        let h = spawn_worker(&format!("action-{name}"), tx.clone(), move |tx| {
            remote_action_loop(&ssh, &remote, &stop, &rx, tx);
        })?;
        queues.insert(name.clone(), q);
        handles.push(h);
    }
    Ok((queues, handles))
}

/// Hand `req` to the action worker of its machine. What to tell the
/// reducer when that is not possible.
fn send_action(w: &Workers, req: ActionRequest) -> Option<Msg> {
    let HostId::Remote(name) = req.host.clone() else {
        return w
            .action
            .send(req)
            .err()
            .map(|_| Msg::WorkerDied("action".into()));
    };
    let queue = w.machines.as_ref().and_then(|m| m.actions.get(&name));
    // (never handed to a worker: nothing was done)
    let failed = |req: &ActionRequest, e: String| {
        Msg::ActionDone(ActionOutcome {
            req: req.req,
            result: Err(ActionFailed::not_done(e)),
        })
    };
    match queue {
        None => Some(failed(&req, unsupported("an action", &req.host))),
        Some(q) => match q.send(req) {
            Ok(()) => None,
            Err(mpsc::SendError(req)) => {
                let e = format!("the action worker of {name} has stopped; restart agent-swarm");
                Some(failed(&req, e))
            }
        },
    }
}

// ----- wiring ----------------------------------------------------------------

/// Spawn a named worker; a panic inside it is reported as
/// [`Msg::WorkerDied`] instead of tearing down the UI.
fn spawn_worker(
    name: &str,
    tx: Sender<Envelope>,
    body: impl FnOnce(&Sender<Envelope>) + Send + 'static,
) -> Result<JoinHandle<()>> {
    #[cfg(test)]
    if let Some(left) = SPAWNS_LEFT.get() {
        if left == 0 {
            bail!("spawning the {name} thread: refused for a test");
        }
        SPAWNS_LEFT.set(Some(left - 1));
    }
    let label = name.to_string();
    thread::Builder::new()
        .name(format!("{THREAD_PREFIX}{name}"))
        .spawn(move || {
            if panic::catch_unwind(AssertUnwindSafe(|| body(&tx))).is_err() {
                let _ = tx.send(Envelope::new(Msg::WorkerDied(label)));
            }
        })
        .with_context(|| format!("spawning the {name} thread"))
}

#[cfg(test)]
thread_local! {
    /// Tests: how many more [`spawn_worker`] calls on this thread start
    /// their thread before one fails (`None`: every one does), so that a
    /// test can make any step of [`Workers::start`] fail.
    static SPAWNS_LEFT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

/// A second connection to the same store, bound to the same tmux socket.
fn worker_context(ctx: &Context) -> Result<Context> {
    ctx.sibling()
        .context("opening a worker database connection")
}

/// Whether `sig`, a signal that came after `first` (the one that started
/// the quit), ends the program at once. A hang-up after a hang-up does
/// not: closing a terminal window can deliver SIGHUP twice a few
/// milliseconds apart (the shell passes it on to its jobs, then the kernel
/// sends it to the foreground process group), which is nobody asking
/// twice, and exiting then would lose the saves the quit handed to the
/// store thread. Any other second signal (a second SIGTERM or SIGINT, or a
/// different one) is somebody insisting.
fn exits_at_once(first: i32, sig: i32) -> bool {
    !(first == signal_hook::consts::SIGHUP && sig == signal_hook::consts::SIGHUP)
}

/// Forward SIGTERM/SIGHUP/SIGINT to the event loop as [`Msg::Signal`]. A
/// second signal before the TUI is gone restores the terminal and exits
/// right away (the event loop may be blocked in an attached session),
/// unless it is a hang-up after a hang-up ([`exits_at_once`]), which is
/// left alone.
struct SignalWatch {
    handle: signal_hook::iterator::Handle,
    thread: Option<JoinHandle<()>>,
}

impl SignalWatch {
    fn start(tx: Sender<Envelope>) -> Result<SignalWatch> {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        let mut signals = signal_hook::iterator::Signals::new([SIGTERM, SIGHUP, SIGINT])
            .context("installing signal handlers")?;
        let handle = signals.handle();
        let thread = thread::Builder::new()
            .name(format!("{THREAD_PREFIX}signals"))
            .spawn(move || {
                let mut first = None;
                for sig in signals.forever() {
                    log::info!("tui: received signal {sig}");
                    if let Some(first) = first {
                        if exits_at_once(first, sig) {
                            restore_terminal();
                            std::process::exit(128 + sig);
                        }
                        // (the quit is under way already)
                        continue;
                    }
                    first = Some(sig);
                    if tx.send(Envelope::new(Msg::Signal(sig))).is_err() {
                        break;
                    }
                }
            })
            .context("spawning the signals thread")?;
        Ok(SignalWatch {
            handle,
            thread: Some(thread),
        })
    }
}

impl Drop for SignalWatch {
    fn drop(&mut self) {
        self.handle.close();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

// ----- other machines' store ---------------------------------------------------

/// `[hosts.<name>] groups` for a selection (`Nothing`: the key goes).
fn host_groups_of(sel: &GroupSelection) -> Option<HostGroups> {
    match sel {
        GroupSelection::Nothing => None,
        GroupSelection::All => Some(HostGroups::All),
        GroupSelection::Groups(l) => Some(HostGroups::List(l.clone())),
    }
}

/// Carry out one of the writes for the other machines: groups to the
/// config file (answered), view state to the `meta` table (a failure is
/// logged: the view works on without it).
fn store(ctx: &Context, fx: HostEffect, tx: &Sender<Envelope>) -> bool {
    match fx {
        HostEffect::SaveGroups { req, host, groups } => {
            let path = ctx.paths.config_file();
            let result = crate::core::config::set_host_groups(
                &path,
                &ctx.paths.config_lock_file(),
                &host,
                host_groups_of(&groups).as_ref(),
            )
            .map(|()| crate::core::util::tilde_home(&path.to_string_lossy()))
            .map_err(|e| format!("{e:#}"));
            if let Err(e) = &result {
                log::warn!("tui: saving the groups of {host} failed: {e}");
            }
            let msg = Msg::HostGroupsSaved {
                req,
                host,
                groups,
                result,
            };
            tx.send(Envelope::new(msg)).is_ok()
        }
        HostEffect::SaveView { key, value } => {
            if let Err(e) = ctx.db.set_meta(&key, &value) {
                log::warn!("tui: storing {key} failed: {e:#}");
            }
            true
        }
        // (sent by the event loop itself)
        HostEffect::Send { .. } => true,
    }
}

fn store_loop(ctx: &Context, rx: &Receiver<HostEffect>, tx: &Sender<Envelope>) {
    while let Ok(fx) = rx.recv() {
        if !store(ctx, fx, tx) {
            break;
        }
    }
}

/// The machines of `[hosts]` while the TUI runs: their workers, how to
/// reach them, the thread that stores their settings.
struct Machines {
    hosts: Hosts,
    access: RemoteAccess,
    store: Sender<HostEffect>,
    /// The queue of each machine's action worker, by name.
    actions: ActionQueues,
    /// Each machine's preview thread ([`remote_preview_loop`]), by name;
    /// dropped with this, which ends them.
    previews: HashMap<String, Sender<CaptureRequest>>,
    /// The attach kept ready per machine (`tui::standby`); ended with
    /// this.
    standbys: Arc<Standbys>,
}

impl Machines {
    /// Start a worker per machine; their events become [`Msg`]s.
    fn start(ctx: &Context, tx: &Sender<Envelope>, store: Sender<HostEffect>) -> Result<Machines> {
        let events = tx.clone();
        let access = RemoteAccess::of(ctx);
        let standbys = Arc::new(Standbys::new(access.ssh.clone().with_channel()));
        let (ready, remotes) = (Arc::clone(&standbys), access.remotes.clone());
        let hosts = Hosts::start(&ctx.config, &ctx.paths, move |ev| {
            // (the machine just answered: its connection is open)
            if matches!(ev.kind, HostEventKind::Snapshot(_)) {
                if let Some(r) = remotes.get(&ev.host) {
                    ready.prepare(r);
                }
            }
            let _ = events.send(Envelope::new(Msg::host_event(ev)));
        })
        .context("starting the machine workers")?;
        Ok(Machines {
            hosts,
            access,
            store,
            actions: HashMap::new(),
            previews: HashMap::new(),
            standbys,
        })
    }

    fn send_all(&self, cmd: HostCmd) {
        self.hosts.send_all(cmd);
    }
}

struct Workers {
    /// Set first at [`Workers::shutdown`]: the action workers carry out no
    /// request they still receive, and the calls of the other machines'
    /// action and preview threads end (see [`RemoteAccess::stopped_by`]).
    stop: Arc<AtomicBool>,
    status: Sender<StatusCtl>,
    preview: Sender<CaptureRequest>,
    action: Sender<ActionRequest>,
    input: Arc<InputCtl>,
    handles: Vec<(&'static str, JoinHandle<()>)>,
    /// With `[hosts]` (and no `-g`): the other machines.
    machines: Option<Machines>,
}

/// What the threads of [`Workers::start`] are given, made before the first
/// of them starts.
struct Threads<I> {
    scope: Option<String>,
    input_body: I,
    status_ctx: Context,
    status_rx: Receiver<StatusCtl>,
    preview_ctx: Context,
    preview_rx: Receiver<CaptureRequest>,
    action_ctx: Context,
    action_rx: Receiver<ActionRequest>,
    /// With the machines of `[hosts]`: the store thread's context.
    store_ctx: Option<Context>,
}

impl Workers {
    /// Start the workers; `hosts`: also those of the machines of
    /// `[hosts]`, with a store thread for their settings.
    fn start(
        ctx: &Context,
        tx: &Sender<Envelope>,
        scope: Option<String>,
        hosts: bool,
    ) -> Result<Workers> {
        Workers::start_with(ctx, tx, scope, hosts, input_loop)
    }

    /// [`Workers::start`] with the body of the input thread given (tests
    /// use one that reads no terminal).
    fn start_with(
        ctx: &Context,
        tx: &Sender<Envelope>,
        scope: Option<String>,
        hosts: bool,
        input_body: impl FnOnce(&InputCtl, &Sender<Envelope>) -> bool + Send + 'static,
    ) -> Result<Workers> {
        // Everything that can fail before a thread runs comes first: an
        // error here has nothing to stop.
        let status_ctx = worker_context(ctx)?;
        let action_ctx = worker_context(ctx)?;
        let preview_ctx = worker_context(ctx)?;
        let store_ctx = hosts.then(|| worker_context(ctx)).transpose()?;
        let stop = Arc::new(AtomicBool::new(false));
        let (status, status_rx) = mpsc::channel();
        let (preview, preview_rx) = mpsc::channel();
        let (action, action_rx) = mpsc::channel();
        let mut workers = Workers {
            stop,
            status,
            preview,
            action,
            input: Arc::new(InputCtl::default()),
            handles: Vec::new(),
            machines: None,
        };
        let threads = Threads {
            scope,
            input_body,
            status_ctx,
            status_rx,
            preview_ctx,
            preview_rx,
            action_ctx,
            action_rx,
            store_ctx,
        };
        // From the first thread on, every error stops what was started:
        // only the shutdown tells the input thread to quit, and it would
        // otherwise go on reading the terminal after `run` restored it.
        match workers.start_threads(ctx, tx, threads) {
            Ok(()) => Ok(workers),
            Err(e) => {
                workers.shutdown();
                Err(e)
            }
        }
    }

    /// The threads of [`Workers::start`], in order; the first error ends
    /// the start (the caller stops what runs by then).
    fn start_threads(
        &mut self,
        ctx: &Context,
        tx: &Sender<Envelope>,
        t: Threads<impl FnOnce(&InputCtl, &Sender<Envelope>) -> bool + Send + 'static>,
    ) -> Result<()> {
        let Threads {
            scope,
            input_body,
            status_ctx,
            status_rx,
            preview_ctx,
            preview_rx,
            action_ctx,
            action_rx,
            store_ctx,
        } = t;
        let hosts = store_ctx.is_some();
        let access = hosts.then(|| RemoteAccess::of(ctx).stopped_by(&self.stop));
        let interval = Duration::from_millis(ctx.config.status.interval_ms.max(100));
        let ictl = Arc::clone(&self.input);
        self.handles.push((
            INPUT_WORKER,
            spawn_worker(INPUT_WORKER, tx.clone(), move |tx| {
                if input_body(&ictl, tx) {
                    let _ = tx.send(Envelope::new(Msg::WorkerDied(INPUT_WORKER.into())));
                }
                ictl.mark_exited();
            })?,
        ));
        self.handles.push((
            "status",
            spawn_worker("status", tx.clone(), move |tx| {
                status_loop(&status_ctx, interval, scope.as_deref(), &status_rx, tx);
            })?,
        ));
        self.handles.push((
            "preview",
            spawn_worker("preview", tx.clone(), move |tx| {
                preview_loop(&preview_ctx, access.as_ref(), &preview_rx, tx);
            })?,
        ));
        let action_stop = Arc::clone(&self.stop);
        self.handles.push((
            "action",
            spawn_worker("action", tx.clone(), move |tx| {
                action_loop(&action_ctx, &action_stop, &action_rx, tx);
            })?,
        ));
        let Some(store_ctx) = store_ctx else {
            return Ok(());
        };
        let (store, store_rx) = mpsc::channel();
        self.handles.push((
            "store",
            spawn_worker("store", tx.clone(), move |tx| {
                store_loop(&store_ctx, &store_rx, tx);
            })?,
        ));
        self.machines = Some(Machines::start(ctx, tx, store)?);
        // (their threads end with the other workers: the stop flag ends a
        // call in progress, so none is left behind for long)
        if let Some(m) = &mut self.machines {
            let (queues, handles) = start_remote_actions(&m.access, &self.stop, tx)?;
            m.actions = queues;
            self.handles
                .extend(handles.into_iter().map(|h| (REMOTE_ACTION_WORKER, h)));
        }
        self.start_remote_previews(ctx, tx)
    }

    /// With machines: a preview thread for each (a slow or hung machine
    /// holds up only its own previews). They end when [`Machines`] goes.
    fn start_remote_previews(&mut self, ctx: &Context, tx: &Sender<Envelope>) -> Result<()> {
        let Some(m) = self.machines.as_mut() else {
            return Ok(());
        };
        for name in ctx.config.hosts.keys() {
            let (ptx, prx) = mpsc::channel();
            let access = m.access.stopped_by(&self.stop);
            let h = spawn_worker(&format!("preview-{name}"), tx.clone(), move |tx| {
                remote_preview_loop(&access, &prx, tx);
            })?;
            self.handles.push(("preview-remote", h));
            m.previews.insert(name.clone(), ptx);
        }
        Ok(())
    }

    /// Hand a capture to the thread of its machine: another machine's to
    /// its own, this machine's (and one of a machine without a thread,
    /// which is refused there) to the preview worker. The error: the name
    /// of a worker that is gone.
    fn send_capture(&self, req: CaptureRequest) -> Result<(), String> {
        if let HostId::Remote(name) = &req.host {
            if let Some(p) = self.machines.as_ref().and_then(|m| m.previews.get(name)) {
                let worker = format!("preview-{name}");
                return p.send(req).map_err(|_| worker);
            }
        }
        self.preview.send(req).map_err(|_| "preview".to_string())
    }

    /// Ask every worker to stop and give them a moment, [`SHUTDOWN_LIMIT`]
    /// in all (an in-flight action of this machine such as a start is
    /// allowed to finish within it; a tmux call is bounded by its timeout).
    /// The stop flag goes first: no action worker carries out a request
    /// still queued, and the other machines' calls in progress end at once
    /// (their commands there go on to their end: see
    /// [`RemoteAccess::stopped_by`]).
    fn shutdown(self) {
        let Workers {
            stop,
            status,
            preview,
            action,
            input,
            handles,
            machines,
        } = self;
        // (one deadline for all of it, the machines' workers included)
        let deadline = Instant::now() + SHUTDOWN_LIMIT;
        stop.store(true, Ordering::SeqCst);
        input.quit();
        let _ = status.send(StatusCtl::Quit);
        drop(status);
        drop(preview);
        drop(action);
        // The machines' workers stop (their open connections stay); the
        // store thread finishes what it was given.
        let hosts = machines.map(|m| {
            drop(m.store);
            m.standbys.close_all();
            m.hosts
        });
        if let Some(h) = hosts {
            h.stop();
        }
        join_workers(handles, deadline.max(Instant::now() + SHUTDOWN_FLOOR));
    }
}

/// The bound on [`Workers::shutdown`].
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(3);
/// The least time the worker threads are given at the end of a shutdown,
/// also when stopping the machines' workers used up [`SHUTDOWN_LIMIT`]
/// (enough for a thread whose call was just cancelled to return).
const SHUTDOWN_FLOOR: Duration = Duration::from_millis(200);

/// Join the threads that finish by `until`; the others are left behind
/// (logged).
fn join_workers(handles: Vec<(&'static str, JoinHandle<()>)>, until: Instant) {
    for (name, h) in handles {
        while !h.is_finished() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        if h.is_finished() {
            let _ = h.join();
        } else {
            log::warn!("{name} thread still busy at exit");
        }
    }
}

/// How to attach to `session`: on this machine, or the ssh client that
/// attaches there (the error: why not, before the TUI is left).
enum AttachTarget {
    Local(String),
    Remote(Box<(std::process::Command, Remote)>),
}

/// The attach for `session`. Another machine's session only over its open
/// connection: the client never logs in by itself (`BatchMode`, no
/// `ProxyCommand`, `ControlMaster=no`). Nothing is checked over the
/// connection here (this runs on the UI thread): the reducer attaches only
/// to a machine whose rows are live, and without a connection the guard
/// ends the client at once ([`attach_failure`] says so). The directories
/// of the socket are checked here, like for every other use of it (only
/// file checks): one open to others is refused before the TUI is left.
fn attach_target(
    session: &SessionKey,
    access: Option<&RemoteAccess>,
) -> Result<AttachTarget, String> {
    if session.host.is_local() {
        return Ok(AttachTarget::Local(session.id.clone()));
    }
    let Some((a, r)) = access.and_then(|a| a.remote(&session.host).map(|r| (a, r))) else {
        return Err(unsupported("attaching", &session.host));
    };
    let line = crate::cli::remote::attach_line(&r.bin, &session.id);
    // Not connected in the TUI's own words (as the preview and a failed
    // attach say it): the error's text is the command line's, whose hint
    // to connect at a terminal does not fit here.
    let cmd = a.ssh.attach_command(r, &line).map_err(|e| match e {
        SshError::NotConnected(_) => format!("{} is not connected", r.name),
        e => e.to_string(),
    })?;
    Ok(AttachTarget::Remote(Box::new((cmd, r.clone()))))
}

/// Most of an attach client's stderr kept (its end).
const ATTACH_STDERR_MAX: usize = 64 << 10;

/// How long the reader of an attach client's stderr is waited for once
/// the client exited. The shared connection's master holds the pipe's
/// write end for as long as the session's channel exists (with the network
/// hanging, until it gives up): the TUI comes back without the rest.
const ATTACH_PIPE_GRACE: Duration = Duration::from_millis(500);

/// Read `r` to its end, keeping the last `max` bytes (lossy UTF-8).
fn read_tail(mut r: impl std::io::Read, max: usize) -> String {
    let mut kept: Vec<u8> = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                kept.extend_from_slice(&buf[..n]);
                if kept.len() > max {
                    let cut = kept.len() - max;
                    kept.drain(..cut);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}

/// Why an attach to another machine's session ended with `code` (`None`:
/// a signal), from the ssh client's stderr. With `-tt` the other side's
/// own messages went to the terminal: the client writes only its own (and
/// "Shared connection to X closed."), so mostly the exit status says it.
/// `agent-swarm session attach --no-start` there exits 1 for a session
/// that is not running or gone, 2 when it is too old to know the option;
/// its `sh -c` wrapper 127 (not found) or 126 (cannot be executed); ssh
/// itself 255.
fn attach_failure(remote: &Remote, code: Option<i32>, stderr: &str) -> String {
    let name = &remote.name;
    let out = crate::core::ssh::Output {
        stdout: String::new(),
        stderr: stderr.to_string(),
        code,
    };
    match crate::core::ssh::classify(remote, &out) {
        Some(SshError::NotConnected(_)) => return format!("{name} is not connected"),
        Some(e) => return e.to_string(),
        None => {}
    }
    let last = stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("Shared connection to"))
        .map(crate::core::ssh::remote_text)
        .unwrap_or_default();
    if code == Some(255) {
        // ssh's own failure: the connection went while attached (or as
        // the attach began)
        let lost = format!("the connection to {name} was lost");
        return if last.is_empty() {
            lost
        } else {
            format!("{lost} ({last})")
        };
    }
    if !last.is_empty() {
        let code = code.map_or_else(|| "a signal".to_string(), |c| format!("exit {c}"));
        return format!("attaching on {name} ended with {code}: {last}");
    }
    match code {
        Some(1) => format!("it is not running on {name}, or is gone there"),
        Some(127) => SshError::RemoteMissing {
            host: name.clone(),
            bin: remote.bin.clone(),
        }
        .to_string(),
        Some(126) => format!(
            "the agent-swarm at '{}' on {name} cannot be executed (exit 126); check it there or \
             set [hosts.{name}] bin",
            remote.bin
        ),
        Some(2) => format!("the agent-swarm on {name} is too old to attach: update it"),
        Some(c) => format!("attaching on {name} ended with exit {c}"),
        None => format!("attaching on {name} ended with a signal"),
    }
}

/// Run the remote attach's ssh client at the terminal. Its own messages
/// (stderr) are read, not shown: the session comes over the terminal.
/// Once the client exited its stderr is waited for only briefly
/// ([`ATTACH_PIPE_GRACE`]).
fn attach_remote(mut cmd: std::process::Command, remote: &Remote) -> Result<(), String> {
    cmd.stdin(std::process::Stdio::inherit())
        .stdout(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("running ssh for {}: {e}", remote.name))?;
    let (text_tx, text_rx) = mpsc::channel();
    if let Some(err) = child.stderr.take() {
        // (no reader: nothing is said but the exit status)
        let _ = thread::Builder::new()
            .name(format!("{THREAD_PREFIX}attach-stderr"))
            .spawn(move || {
                let _ = text_tx.send(read_tail(err, ATTACH_STDERR_MAX));
            });
    }
    let status = child
        .wait()
        .map_err(|e| format!("waiting for ssh to {}: {e}", remote.name))?;
    let stderr = text_rx.recv_timeout(ATTACH_PIPE_GRACE).unwrap_or_default();
    if status.success() {
        return Ok(());
    }
    Err(attach_failure(remote, status.code(), &stderr))
}

/// Leave the TUI, attach to `session` (blocks until detach), come back.
/// The outer error is fatal (the terminal could not be restored). What
/// cannot be attached is refused before the TUI is left. The machines'
/// workers are told that the terminal is taken: they only keep their
/// connections alive, and one granted its turn to connect after that gives
/// the turn back, so no new key touch is asked for while another program
/// has the terminal. A connect already running (or starting in the same
/// instant) is not cancelled: it runs to its end, up to `[ssh]
/// connect_timeout_ms`, while the other program has the terminal, because
/// cancelling it would cost a second key touch later.
fn attach(
    term: &mut Term,
    ctx: &Context,
    w: &Workers,
    session: &SessionKey,
) -> Result<Result<(), String>> {
    let access = w.machines.as_ref().map(|m| &m.access);
    let target = match attach_target(session, access) {
        Ok(t) => t,
        Err(e) => return Ok(Err(e)),
    };
    w.input.pause();
    let _ = w.status.send(StatusCtl::Pause);
    if let Some(m) = &w.machines {
        m.send_all(HostCmd::Suspended(true));
    }
    term.suspend();
    let r = match target {
        AttachTarget::Local(id) => ctx.attach(&id).map_err(|e| e.to_string()),
        AttachTarget::Remote(b) => {
            let (cmd, remote) = *b;
            let ready = w
                .machines
                .as_ref()
                .and_then(|m| m.standbys.take_ready(&remote.name));
            match ready.map(|sb| sb.attach(&session.id)) {
                Some(Ok(end)) if end.code == Some(0) && end.broken.is_none() => Ok(()),
                // The standby did not attach (it was gone already, or
                // another agent-swarm is there by now): the usual way.
                Some(Ok(end)) if !end.shown || end.code == Some(i32::from(STANDBY_REPLACED)) => {
                    attach_remote(cmd, &remote)
                }
                Some(Ok(end)) => Err(match end.broken {
                    Some(e) => format!("attaching on {}: {e}", remote.name),
                    None => attach_failure(&remote, end.code, &end.stderr),
                }),
                Some(Err(e)) => {
                    log::debug!("standby attach on {}: {e}", remote.name);
                    attach_remote(cmd, &remote)
                }
                None => attach_remote(cmd, &remote),
            }
        }
    };
    let resumed = term.resume(r.is_ok());
    w.input.resume();
    let _ = w.status.send(StatusCtl::Resume);
    if let Some(m) = &w.machines {
        m.send_all(HostCmd::Suspended(false));
    }
    resumed?;
    Ok(r)
}

/// Stop the sound the notification screen plays, at once (the player is
/// killed: its stream goes with it) and reap it.
fn stop_sound(playing: &mut Option<std::process::Child>) {
    if let Some(mut c) = playing.take() {
        let _ = c.kill();
        let _ = c.wait();
    }
}

fn event_loop(
    app: &mut App,
    term: &mut Term,
    rx: &Receiver<Envelope>,
    ctx: &Context,
    w: &Workers,
) -> Result<Ended> {
    let mut queue: VecDeque<Effect> = VecDeque::new();
    let mut unrendered_key: Option<Instant> = None;
    // The sound preview playing (the notification screen): the next one
    // stops it, so stepping through the sounds never plays them at once.
    let mut preview_sound: Option<std::process::Child> = None;
    loop {
        if app.dirty {
            let t = Instant::now();
            term.terminal
                .draw(|f| view::render(app, f))
                .context("drawing")?;
            app.dirty = false;
            perf::record("tui.draw", t.elapsed());
            if let Some(k) = unrendered_key.take() {
                perf::record("tui.key_to_frame", k.elapsed());
            }
        }
        let first = match app.next_deadline() {
            Some(d) => match rx.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => {
                    bail!("internal error: all TUI threads stopped")
                }
            },
            None => match rx.recv() {
                Ok(e) => Some(e),
                Err(_) => bail!("internal error: all TUI threads stopped"),
            },
        };
        let now = Now::current();
        match first {
            None => queue.extend(app.update(Msg::Tick, now)),
            Some(env) => {
                let mut next = Some(env);
                let mut n = 0;
                while let Some(e) = next.take() {
                    if matches!(&e.msg, Msg::WorkerDied(name) if name == INPUT_WORKER) {
                        // Without input the user could not even quit.
                        bail!("reading terminal input failed (see the log)");
                    }
                    if let Some(k) = e.key_at {
                        unrendered_key.get_or_insert(k);
                    }
                    queue.extend(app.update(e.msg, now));
                    n += 1;
                    if n < BATCH {
                        next = rx.try_recv().ok();
                    }
                }
            }
        }
        while let Some(fx) = queue.pop_front() {
            match fx {
                Effect::Quit => {
                    stop_sound(&mut preview_sound);
                    return Ok(Ended::Quit);
                }
                Effect::Reload => {
                    stop_sound(&mut preview_sound);
                    return Ok(Ended::Reload);
                }
                Effect::RenameMachine { host, to } => {
                    stop_sound(&mut preview_sound);
                    return Ok(Ended::Rename { host, to });
                }
                Effect::RefreshStatus => {
                    let _ = w.status.send(StatusCtl::Refresh);
                }
                Effect::Run(req) => {
                    if let Some(msg) = send_action(w, req) {
                        queue.extend(app.update(msg, Now::current()));
                    }
                }
                Effect::Capture(req) => {
                    if let Err(name) = w.send_capture(req) {
                        queue.extend(app.update(Msg::WorkerDied(name), Now::current()));
                    }
                }
                Effect::SaveKeys(edits) => {
                    // The one file the UI thread writes: small, and saved
                    // before the next key is read (never lost on quit).
                    let path = ctx.paths.config_file();
                    let t = Instant::now();
                    let result = crate::core::config::save_keys(
                        &path,
                        &ctx.paths.config_lock_file(),
                        &edits,
                    )
                    .map(|()| crate::core::util::tilde_home(&path.to_string_lossy()))
                    .map_err(|e| e.to_string());
                    perf::record("tui.save_keys", t.elapsed());
                    if let Err(e) = &result {
                        log::warn!("tui: saving [keys] failed: {e}");
                    }
                    queue.extend(app.update(Msg::KeysSaved { edits, result }, Now::current()));
                }
                Effect::SaveNotify(edits) => {
                    // Like the keys: small, saved before the next key is read.
                    let path = ctx.paths.config_file();
                    let t = Instant::now();
                    let result = crate::core::config::save_table(
                        &path,
                        &ctx.paths.config_lock_file(),
                        "notify",
                        &edits,
                    )
                    .map(|()| crate::core::util::tilde_home(&path.to_string_lossy()))
                    .map_err(|e| e.to_string());
                    perf::record("tui.save_notify", t.elapsed());
                    if let Err(e) = &result {
                        log::warn!("tui: saving [notify] failed: {e}");
                    }
                    queue.extend(app.update(Msg::NotifySaved { edits, result }, Now::current()));
                }
                Effect::PlaySound(spec) => {
                    // Started, not waited for; the previous one stops first.
                    stop_sound(&mut preview_sound);
                    let problems =
                        match crate::core::notify::start_sound(&app.notify, &ctx.paths, &spec) {
                            Ok(child) => {
                                preview_sound = Some(child);
                                Vec::new()
                            }
                            Err(e) => vec![e],
                        };
                    let what = format!("playing {spec}");
                    queue.extend(app.update(Msg::NotifyTried { what, problems }, Now::current()));
                }
                Effect::StopSound => stop_sound(&mut preview_sound),
                Effect::Copy(text) => {
                    let t = Instant::now();
                    let result = clipboard::copy(&text, &mut io::stdout());
                    perf::record("tui.copy", t.elapsed());
                    queue.extend(app.update(Msg::Copied { text, result }, Now::current()));
                }
                Effect::TestNotify(event) => {
                    let d = crate::core::notify::Delivery {
                        event,
                        session_id: "test".into(),
                        name: "agent-swarm".into(),
                        text: format!("a test {event} notification"),
                    };
                    // its sound is the screen's one playing sound too
                    stop_sound(&mut preview_sound);
                    let mut s = crate::core::notify::start(&app.notify, &ctx.paths, &d);
                    preview_sound = s.take_sound();
                    crate::core::notify::reap(s.children);
                    let what = format!("test {event}");
                    queue.extend(app.update(
                        Msg::NotifyTried {
                            what,
                            problems: s.problems,
                        },
                        Now::current(),
                    ));
                }
                Effect::Attach(session) => {
                    let result = attach(term, ctx, w, &session)?;
                    queue.extend(app.update(Msg::attach_done(session, result), Now::current()));
                    if let Ok((cols, rows)) = terminal::size() {
                        queue.extend(app.update(Msg::Resize(cols, rows), Now::current()));
                    }
                    app.dirty = true;
                }
                Effect::Host(fx) => host_effect(w, fx),
            }
        }
    }
}

/// Carry out a [`HostEffect`]: commands go to the machine's worker, writes
/// to the store thread (never on the UI thread). Without machines (none in
/// `[hosts]`, or `-g`) there is nothing to do.
fn host_effect(w: &Workers, fx: HostEffect) {
    let Some(m) = &w.machines else {
        return;
    };
    match fx {
        HostEffect::Send { host, cmd } => {
            if !m.hosts.send(&host, cmd) {
                log::warn!("tui: the worker of {host} is gone");
            }
        }
        fx => {
            if m.store.send(fx).is_err() {
                log::warn!("tui: the store thread is gone");
            }
        }
    }
}

/// How the event loop ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ended {
    Quit,
    /// [`Effect::Reload`]: start over with the config file as it is now.
    Reload,
    /// [`Effect::RenameMachine`]: rename the machine, then start over.
    Rename {
        host: HostId,
        to: String,
    },
}

/// Carry out an [`Effect::RenameMachine`] while no worker runs (none uses
/// the machine's connection or writes its cache under the old name):
/// what to say, the name its row has afterwards, and the machine to
/// connect again (one that was connected: its connection is found by the
/// name and had to be closed).
fn rename_machine(
    ctx: &Context,
    host: &HostId,
    to: &str,
) -> ((String, Level), HostId, Option<String>) {
    use crate::cli::host;
    let failed = |e: anyhow::Error| {
        log::warn!("tui: renaming {host} to {to} failed: {e:#}");
        (
            (format!("renaming failed: {e:#}"), Level::Error),
            host.clone(),
            None,
        )
    };
    match host {
        HostId::Local => match host::rename_this_machine(&ctx.paths, &ctx.config, to) {
            Ok(()) => (
                (format!("this machine is called {to} now"), Level::Ok),
                HostId::Local,
                None,
            ),
            Err(e) => failed(e),
        },
        HostId::Remote(old) => {
            let ssh = RemoteAccess::of(ctx).ssh;
            match host::rename_machine(&ctx.paths, &ctx.config, &ssh, old, to) {
                Ok(r) => {
                    for w in &r.warnings {
                        log::warn!("tui: renaming {old} to {to}: {w}");
                    }
                    let text = match r.warnings.first() {
                        Some(w) => format!("renamed {old} to {to} ({w})"),
                        None => format!("renamed {old} to {to}"),
                    };
                    (
                        (text, Level::Ok),
                        HostId::remote(to),
                        r.was_connected.then(|| to.to_string()),
                    )
                }
                Err(e) => failed(e),
            }
        }
    }
}

// ----- the config file ---------------------------------------------------------

/// How often the config file is looked at for a change of `[hosts]`.
const CONFIG_POLL: Duration = Duration::from_secs(1);

/// What of `[hosts]` a running TUI cannot follow by itself: everything but
/// the groups shown (the TUI writes those itself, and shows them as saved).
fn watched_hosts(c: &Config) -> Watched {
    let hosts = c
        .hosts
        .iter()
        .map(|(name, h)| {
            let h = HostConfig {
                groups: None,
                ..h.clone()
            };
            (name.clone(), h)
        })
        .collect();
    (hosts, c.machine_name().to_string())
}

/// What [`watched_hosts`] compares: the machines, and what this one is
/// called.
type Watched = (BTreeMap<String, HostConfig>, String);

/// When and how long the config file is (`None`: not there, or unreadable).
fn config_stamp(file: &Path) -> Option<(std::time::SystemTime, u64)> {
    let m = std::fs::metadata(file).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Watch the config file: when its machines differ from `shown` (the ones
/// this TUI started with), send [`Msg::ConfigChanged`] once and end. The
/// file is read only when it changed (and once at the start: it may have
/// changed since it was loaded); one that cannot be read or is not valid
/// (half-written, a typo) is looked at again at its next change.
fn config_watch_loop(
    file: &Path,
    shown: &Watched,
    stop: &AtomicBool,
    every: Duration,
    tx: &Sender<Envelope>,
) {
    let mut seen = config_stamp(file);
    let mut look = true;
    loop {
        if look {
            match Config::load(file) {
                Ok(c) if watched_hosts(&c) != *shown => {
                    log::info!("tui: [hosts] in {} changed", file.display());
                    let _ = tx.send(Envelope::new(Msg::ConfigChanged));
                    return;
                }
                Ok(_) => {}
                Err(e) => log::debug!("tui: the changed config is not used: {e:#}"),
            }
        }
        let until = Instant::now() + every;
        while Instant::now() < until {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_millis(50).min(every));
        }
        let now = config_stamp(file);
        look = now != seen;
        seen = now;
    }
}

/// The thread of [`config_watch_loop`]; it ends when this is dropped.
struct ConfigWatch {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ConfigWatch {
    fn start(ctx: &Context, tx: Sender<Envelope>) -> Result<ConfigWatch> {
        let file = ctx.paths.config_file();
        let shown = watched_hosts(&ctx.config);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = spawn_worker("config", tx, move |tx| {
            config_watch_loop(&file, &shown, &flag, CONFIG_POLL, tx);
        })?;
        Ok(ConfigWatch {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for ConfigWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The context for the config file as it is now (after [`Ended::Reload`]).
fn reloaded(ctx: &Context) -> Result<Context> {
    let config = Config::load(&ctx.paths.config_file())?;
    Ok(Context::from_parts(ctx.paths.clone(), config)?)
}

/// A signal that arrived while nothing read `rx` (between two runs of the
/// event loop).
fn pending_signal(rx: &Receiver<Envelope>) -> Option<i32> {
    rx.try_iter().find_map(|e| match e.msg {
        Msg::Signal(sig) => Some(sig),
        _ => None,
    })
}

/// The state for one run of the event loop: the app as `ctx`'s config says,
/// with what `carry` kept of the run before, and its machines.
fn new_app(ctx: &Context, opts: &TuiOptions, workers: &Workers, carry: Option<Carry>) -> App {
    let hosts = workers.machines.is_some();
    let mut settings = Settings::from_config(&ctx.config);
    settings.scope_group = opts.group.clone();
    settings.sounds = crate::core::notify::list_sounds(&ctx.paths)
        .into_iter()
        .map(|s| s.name)
        .collect();
    let size = terminal::size().unwrap_or((80, 24));
    let mut app = App::new(settings, size, Now::current());
    // (the actions for other machines take their default keys only with
    // machines shown)
    app.set_keymap(crate::tui::keys::Keymap::with_machines(
        &ctx.config.keys,
        hosts,
    ));
    let connect = carry.as_ref().and_then(|c| c.connect.clone());
    if let Some(c) = carry {
        app.restore(c);
    }
    if !hosts {
        return app;
    }
    for (name, h) in &ctx.config.hosts {
        let view = ctx
            .db
            .get_meta(&crate::tui::app::view_key(name))
            .unwrap_or_else(|e| {
                log::warn!("tui: reading the view state of {name} failed: {e:#}");
                None
            });
        app.add_remote(
            name,
            h.destination(name),
            GroupSelection::from_config(h.groups.as_ref()),
            view.as_deref(),
        );
        // (a row folded at the last start: its worker polls slowly)
        let host = crate::tui::app::HostId::remote(name.as_str());
        if app.world(&host).is_some_and(|w| w.folded) {
            host_effect(
                workers,
                HostEffect::Send {
                    host: name.clone(),
                    cmd: HostCmd::Folded(true),
                },
            );
        }
        // (renamed while connected: no key is asked for, as with `C`)
        if connect.as_deref() == Some(name.as_str()) {
            host_effect(
                workers,
                HostEffect::Send {
                    host: name.clone(),
                    cmd: HostCmd::Connect,
                },
            );
        }
    }
    app
}

/// Run the TUI until the user quits. Returns the signal that ended it, if
/// one did (the terminal is restored either way).
///
/// When `[hosts]` in the config file changes (a machine added, removed or
/// changed, by `agent-swarm host …` or by hand) the TUI starts over in
/// place with the file as it is then: the screen stays, the workers stop
/// and start again, and the selected session and the filters are kept.
/// Not with `-g`, which shows no machines.
pub fn run(mut ctx: Context, opts: TuiOptions) -> Result<Option<i32>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!(
            "the TUI needs an interactive terminal (stdin and stdout must be a tty); \
             see `agent-swarm --help` for the command line interface"
        );
    }
    let (mut tx, mut rx) = mpsc::channel::<Envelope>();
    let hook = PanicHook::install();
    // Before the terminal changes: a signal from here on restores it.
    let mut signals = SignalWatch::start(tx.clone())?;
    let mut term = Term::enter()?;
    let mut carry: Option<Carry> = None;
    // (off after a reload that failed: the file would ask for it again)
    let mut watch = opts.group.is_none();
    let (result, exit_signal) = loop {
        // The other machines: not with `-g` (one group of this machine).
        let hosts = opts.group.is_none() && !ctx.config.hosts.is_empty();
        let workers = match Workers::start(&ctx, &tx, opts.group.clone(), hosts) {
            Ok(w) => w,
            Err(e) => {
                drop(term);
                return Err(e);
            }
        };
        let config_watch = if watch {
            match ConfigWatch::start(&ctx, tx.clone()) {
                Ok(w) => Some(w),
                Err(e) => {
                    drop(term);
                    workers.shutdown();
                    return Err(e);
                }
            }
        } else {
            None
        };
        drop(tx);
        log::info!(
            "tui started (socket {}, interval {} ms)",
            ctx.tmux.socket_name(),
            ctx.config.status.interval_ms
        );
        let mut app = new_app(&ctx, &opts, &workers, carry.take());
        let result = event_loop(&mut app, &mut term, &rx, &ctx, &workers);
        let rename = match result {
            Ok(Ended::Reload) => None,
            Ok(Ended::Rename { host, to }) => Some((host, to)),
            result => {
                // Give the user their terminal back first, then wind down.
                drop(term);
                drop(config_watch);
                workers.shutdown();
                break (result.map(|_| ()), app.exit_signal);
            }
        };
        let mut kept = app.carry();
        drop(config_watch);
        workers.shutdown();
        ctx.flush_perf();
        let renamed = rename.map(|(host, to)| {
            let (note, row, connect) = rename_machine(&ctx, &host, &to);
            kept.host_row = Some(row);
            kept.connect = connect;
            note
        });
        kept.note = Some(match reloaded(&ctx) {
            Ok(c) => {
                ctx = c;
                log::info!("tui: starting over with the changed config");
                renamed.unwrap_or_else(|| {
                    (
                        "the machines in the config changed: reloaded".to_string(),
                        Level::Info,
                    )
                })
            }
            Err(e) => {
                log::warn!("tui: the changed config was not loaded: {e:#}");
                watch = false;
                (
                    format!("the changed config was not loaded ({e:#}); restart agent-swarm"),
                    Level::Error,
                )
            }
        });
        carry = Some(kept);
        // A new channel: what a thread left behind still sends goes
        // nowhere. The new signal watch starts before the old one ends, and
        // a signal the old one passed on meanwhile is not lost.
        let (new_tx, new_rx) = mpsc::channel::<Envelope>();
        let new_signals = match SignalWatch::start(new_tx.clone()) {
            Ok(s) => s,
            Err(e) => {
                drop(term);
                return Err(e);
            }
        };
        drop(std::mem::replace(&mut signals, new_signals));
        let old_rx = std::mem::replace(&mut rx, new_rx);
        tx = new_tx;
        if let Some(sig) = pending_signal(&old_rx) {
            drop(term);
            break (Ok(()), Some(sig));
        }
    };
    drop(signals);
    drop(hook);
    ctx.flush_perf();
    match &result {
        Err(e) => log::error!("tui: {e:#}"),
        Ok(()) => log::info!(
            "tui exited{}",
            exit_signal
                .map(|s| format!(" on signal {s}"))
                .unwrap_or_default()
        ),
    }
    result.map(|()| exit_signal)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static RESTORED: AtomicUsize = AtomicUsize::new(0);

    fn fake_restore() {
        RESTORED.fetch_add(1, Ordering::SeqCst);
    }

    fn panic_in(name: &str) {
        let r = thread::Builder::new()
            .name(name.to_string())
            .spawn(|| panic!("deliberate test panic"))
            .unwrap()
            .join();
        assert!(r.is_err());
    }

    #[test]
    fn panic_hook_restores_the_terminal_for_the_ui_thread_only() {
        let hook = PanicHook::install_with(fake_restore);
        let before = RESTORED.load(Ordering::SeqCst);
        panic_in(&format!("{THREAD_PREFIX}test-worker"));
        assert_eq!(
            RESTORED.load(Ordering::SeqCst),
            before,
            "a worker panic must not touch the terminal"
        );
        panic_in("ui");
        assert!(RESTORED.load(Ordering::SeqCst) > before);
        drop(hook);
    }

    /// A context in a temp dir on a private tmux socket that no test starts
    /// a server on. Never build one with `Context::from_parts` here: it
    /// follows `$AGENT_SWARM_SOCKET`, which every managed session sets, so
    /// tests run inside agent-swarm would reach the user's real server.
    fn test_ctx() -> (tempfile::TempDir, Context) {
        crate::core::manager::tests::test_ctx()
    }

    #[test]
    fn actions_map_onto_the_core_api() {
        let (dir, ctx) = test_ctx();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let add = |title: &str| {
            perform(
                &ctx,
                Action::Add(crate::tui::app::AddRequest {
                    path: work.to_string_lossy().into_owned(),
                    title: Some(title.into()),
                    group: Some("g".into()),
                    tool: "shell".into(),
                    account: None,
                    start: false,
                    parent: None,
                }),
            )
        };
        let ok = add("one").unwrap();
        let id = ok.select.clone().unwrap();
        assert_eq!(ok.message.as_deref(), Some("created one"));
        assert!(!ok.warning && ok.attach.is_none());
        // a duplicate title is an error (shown in the dialog)
        assert!(
            add("one")
                .unwrap_err()
                .to_string()
                .contains("already exists")
        );
        let ok = perform(
            &ctx,
            Action::Rename {
                id: id.clone(),
                title: "two".into(),
            },
        )
        .unwrap();
        assert_eq!(ok.message.as_deref(), Some("renamed to two"));
        let ok = perform(
            &ctx,
            Action::Move {
                id: id.clone(),
                group: None,
            },
        )
        .unwrap();
        assert_eq!(ok.message.as_deref(), Some("two is now ungrouped"));
        let ok = perform(
            &ctx,
            Action::SetCollapsed {
                group: "g".into(),
                collapsed: true,
            },
        )
        .unwrap();
        assert_eq!(ok, ActionOk::default());
        assert!(ctx.list_groups().unwrap()[0].collapsed);
        let ok = perform(&ctx, Action::Ack(id.clone())).unwrap();
        assert!(ok.message.unwrap().contains("nothing to acknowledge"));
        perform(&ctx, Action::DeleteGroup("g".into())).unwrap();
        assert!(ctx.list_groups().unwrap().is_empty());
        let ok = perform(&ctx, Action::Delete(id.clone())).unwrap();
        assert_eq!(ok.message.as_deref(), Some("deleted two"));
        assert!(
            ctx.list_sessions(&crate::core::ListFilter::default())
                .unwrap()
                .is_empty()
        );
        assert!(perform(&ctx, Action::Stop(id)).is_err());
    }

    #[test]
    fn the_fork_action_maps_onto_the_core_api() {
        // (no start: no tmux server is involved)
        let (dir, ctx) = test_ctx();
        let src = ctx
            .add_session(NewSession {
                path: dir.path().to_path_buf(),
                title: Some("api".into()),
                group: Some("g".into()),
                tool: Some("claude".into()),
                no_parent: true,
                ..NewSession::default()
            })
            .unwrap();
        ctx.db
            .set_tool_session(&src.id, Some("0a1b2c3d-1111-4222-8333-444455556666"), true)
            .unwrap();
        let fork = |title: Option<&str>, group: Option<Option<&str>>| {
            perform(
                &ctx,
                Action::Fork(crate::tui::app::ForkRequest {
                    source: src.id.clone(),
                    title: title.map(str::to_string),
                    group: group.map(|g| g.map(str::to_string)),
                    start: false,
                }),
            )
        };
        let ok = fork(None, None).unwrap();
        assert_eq!(ok.message.as_deref(), Some("forked api as api-fork"));
        assert!(!ok.warning && ok.attach.is_none());
        let f = ctx.get_session(ok.select.as_deref().unwrap()).unwrap();
        assert_eq!(f.group.as_deref(), Some("g"));
        assert_eq!(
            f.fork_from.as_deref(),
            Some("0a1b2c3d-1111-4222-8333-444455556666")
        );
        // a name taken in the group is an error (shown in the dialog)
        assert_eq!(
            fork(Some("api-fork"), None).unwrap_err().to_string(),
            "a session titled 'api-fork' already exists in group 'g'"
        );
        let ok = fork(None, Some(None)).unwrap();
        let f = ctx.get_session(ok.select.as_deref().unwrap()).unwrap();
        assert_eq!((f.title.as_str(), f.group), ("api-fork", None));
        assert_eq!(
            fork(None, None).unwrap().message.as_deref(),
            Some("forked api as api-fork-2")
        );
    }

    /// Titles are unique per group: the dialogs' actions succeed for the
    /// same title in another group and fail with errors naming the group.
    #[test]
    fn title_clash_errors_reach_the_dialogs() {
        let (dir, ctx) = test_ctx();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let add = |title: &str, group: Option<&str>| {
            perform(
                &ctx,
                Action::Add(crate::tui::app::AddRequest {
                    path: work.to_string_lossy().into_owned(),
                    title: Some(title.into()),
                    group: group.map(str::to_string),
                    tool: "shell".into(),
                    account: None,
                    start: false,
                    parent: None,
                }),
            )
        };
        let a = add("shell", Some("a")).unwrap().select.unwrap();
        let b = add("shell", Some("b")).unwrap().select.unwrap();
        let u = add("shell", None).unwrap().select.unwrap();
        assert_eq!(
            add("shell", Some("a")).unwrap_err().to_string(),
            "a session titled 'shell' already exists in group 'a'"
        );
        let moved = |id: &str, group: Option<&str>| {
            perform(
                &ctx,
                Action::Move {
                    id: id.into(),
                    group: group.map(str::to_string),
                },
            )
        };
        let e = moved(&a, Some("b")).unwrap_err().to_string();
        assert!(
            e.contains("cannot move 'shell'") && e.contains("in group 'b'"),
            "{e}"
        );
        let e = moved(&b, None).unwrap_err().to_string();
        assert!(e.contains("among the ungrouped sessions"), "{e}");
        let ok = perform(
            &ctx,
            Action::Rename {
                id: u.clone(),
                title: "solo".into(),
            },
        )
        .unwrap();
        assert_eq!(ok.message.as_deref(), Some("renamed to solo"));
        let e = perform(
            &ctx,
            Action::Rename {
                id: u.clone(),
                title: "shell".into(),
            },
        );
        assert!(e.is_ok(), "'shell' is free among the ungrouped again");
        let e = perform(&ctx, Action::DeleteGroup("a".into()))
            .unwrap_err()
            .to_string();
        assert!(e.contains("cannot delete group 'a'"), "{e}");
        assert_eq!(ctx.list_groups().unwrap().len(), 2);
        let e = perform(
            &ctx,
            Action::RenameGroup {
                from: Some("a".into()),
                to: "b".into(),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("a group named 'b' already exists"), "{e}");
        let ok = perform(
            &ctx,
            Action::RenameGroup {
                from: Some("a".into()),
                to: "c".into(),
            },
        )
        .unwrap();
        assert_eq!(ok.message.as_deref(), Some("renamed group a to c"));
        let names: Vec<String> = ctx
            .list_groups()
            .unwrap()
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, ["c", "b"]);
        let ok = perform(
            &ctx,
            Action::RenameGroup {
                from: None,
                to: "loose".into(),
            },
        )
        .unwrap();
        assert_eq!(
            ok.message.as_deref(),
            Some("moved the ungrouped sessions to group loose")
        );
        assert_eq!(ctx.get_session(&u).unwrap().group.as_deref(), Some("loose"));
        let e = perform(
            &ctx,
            Action::RenameGroup {
                from: None,
                to: "more".into(),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(e.contains("there are no ungrouped sessions"), "{e}");
    }

    #[test]
    fn input_events_are_translated() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut k = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        assert!(matches!(translate(Event::Key(k)), Some(Msg::Key(_))));
        k.kind = KeyEventKind::Release;
        assert!(translate(Event::Key(k)).is_none());
        assert!(matches!(
            translate(Event::Resize(10, 5)),
            Some(Msg::Resize(10, 5))
        ));
        assert!(matches!(
            translate(Event::Paste("x".into())),
            Some(Msg::Paste(_))
        ));
        assert!(translate(Event::FocusGained).is_none());
    }

    #[test]
    fn status_worker_obeys_pause_refresh_and_quit() {
        let (_dir, ctx) = test_ctx();
        let (ctl, ctl_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let h =
            thread::spawn(move || status_loop(&ctx, Duration::from_secs(3600), None, &ctl_rx, &tx));
        let wait = |rx: &Receiver<Envelope>| rx.recv_timeout(Duration::from_secs(20));
        // first pass right away (no tmux server on this socket: not an error)
        let first = wait(&rx).unwrap();
        let Msg::Status(u) = first.msg else {
            panic!("expected a status update")
        };
        assert!(u.error.is_none(), "{:?}", u.error);
        assert_eq!(u.sessions.as_deref().map(<[_]>::len), Some(0));
        assert!(u.snapshot.as_ref().is_some_and(|s| !s.server_running));
        // a refresh request runs a pass now
        ctl.send(StatusCtl::Refresh).unwrap();
        assert!(matches!(wait(&rx).unwrap().msg, Msg::Status(_)));
        // paused: refreshes are ignored until resumed
        ctl.send(StatusCtl::Pause).unwrap();
        ctl.send(StatusCtl::Refresh).unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
        ctl.send(StatusCtl::Resume).unwrap();
        assert!(matches!(wait(&rx).unwrap().msg, Msg::Status(_)));
        ctl.send(StatusCtl::Quit).unwrap();
        h.join().unwrap();
    }

    // ----- other machines --------------------------------------------------

    /// Every action for another machine is refused with "not supported
    /// yet", and nothing happens on this machine, also to a session there
    /// with the same id.
    #[test]
    fn actions_for_another_machine_are_refused_and_leave_this_one_alone() {
        let (dir, ctx) = test_ctx();
        let s = ctx
            .add_session(NewSession {
                path: dir.path().to_path_buf(),
                title: Some("here".into()),
                group: Some("g".into()),
                tool: Some("shell".into()),
                no_parent: true,
                ..NewSession::default()
            })
            .unwrap();
        let nug = HostId::remote("nugget");
        let id = s.id.clone();
        let actions = vec![
            Action::Start(id.clone()),
            Action::Stop(id.clone()),
            Action::Restart(id.clone()),
            Action::Delete(id.clone()),
            Action::Ack(id.clone()),
            Action::Rename {
                id: id.clone(),
                title: "renamed".into(),
            },
            Action::Move {
                id: id.clone(),
                group: None,
            },
            Action::Add(crate::tui::app::AddRequest {
                path: dir.path().to_string_lossy().into_owned(),
                title: Some("new".into()),
                group: None,
                tool: "shell".into(),
                account: None,
                start: false,
                parent: None,
            }),
            Action::Fork(crate::tui::app::ForkRequest {
                source: id.clone(),
                title: None,
                group: None,
                start: false,
            }),
            Action::StartThenAttach(id.clone()),
            Action::SetCollapsed {
                group: "g".into(),
                collapsed: true,
            },
            Action::DeleteGroup("g".into()),
            Action::RenameGroup {
                from: Some("g".into()),
                to: "h".into(),
            },
            Action::Recover { group: None },
        ];
        for a in actions {
            let mut progressed = false;
            let e = perform_request(&ctx, &nug, a.clone(), &mut |_| progressed = true)
                .expect_err("refused");
            assert_eq!(
                e,
                ActionFailed::not_done("not supported yet: an action on nugget (another machine)"),
                "{a:?}"
            );
            assert!(!progressed);
        }
        // this machine's session and group are as they were
        let all = ctx
            .list_sessions(&crate::core::ListFilter::default())
            .unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].title, "here");
        assert_eq!(all[0].group.as_deref(), Some("g"));
        let groups = ctx.list_groups().unwrap();
        assert_eq!(groups.len(), 1);
        assert!(!groups[0].collapsed);
        // the same request for this machine runs
        let ok = perform_request(
            &ctx,
            &HostId::Local,
            Action::Rename {
                id,
                title: "renamed".into(),
            },
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(ok.message.as_deref(), Some("renamed to renamed"));
    }

    #[test]
    fn captures_and_attaches_for_another_machine_are_refused() {
        let (_dir, ctx) = test_ctx();
        let req = |host: HostId| CaptureRequest {
            host,
            id: "s1".into(),
            tmux_session: "as-s1".into(),
            lines: 10,
            activity: 0,
        };
        let (r, recorded) = capture(&ctx, None, &req(HostId::remote("nugget")));
        assert_eq!(
            r.unwrap_err(),
            PreviewError::Failed("not supported yet: a preview on nugget (another machine)".into())
        );
        assert!(!recorded);
        // this machine's (no tmux server here: not running)
        let (r, _) = capture(&ctx, None, &req(HostId::Local));
        assert_eq!(r.unwrap_err(), PreviewError::NotRunning);
        assert!(matches!(
            attach_target(&SessionKey::local("s1"), None),
            Ok(AttachTarget::Local(id)) if id == "s1"
        ));
        assert!(matches!(
            attach_target(&SessionKey::new(HostId::remote("nugget"), "s1"), None),
            Err(e) if e == "not supported yet: attaching on nugget (another machine)"
        ));
    }

    /// The workers answer a request for another machine for that machine:
    /// the reducer gets it back with its host.
    #[test]
    fn workers_answer_for_the_machine_of_the_request() {
        let (_dir, ctx) = test_ctx();
        let (tx, rx) = mpsc::channel();
        let (preq, prx) = mpsc::channel();
        let ptx = tx.clone();
        let pctx = ctx.sibling().unwrap();
        let p = thread::spawn(move || preview_loop(&pctx, None, &prx, &ptx));
        preq.send(CaptureRequest {
            host: HostId::remote("nugget"),
            id: "s1".into(),
            tmux_session: "as-s1".into(),
            lines: 10,
            activity: 7,
        })
        .unwrap();
        drop(preq);
        p.join().unwrap();
        let (areq, arx) = mpsc::channel();
        let a = thread::spawn(move || action_loop(&ctx, &AtomicBool::new(false), &arx, &tx));
        areq.send(ActionRequest {
            req: 3,
            host: HostId::remote("nugget"),
            action: Action::Stop("s1".into()),
            shown: GroupSelection::All,
        })
        .unwrap();
        drop(areq);
        a.join().unwrap();
        let msgs: Vec<Msg> = rx.try_iter().map(|e| e.msg).collect();
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        match &msgs[0] {
            Msg::Host(host, crate::tui::app::HostMsg::Preview(u)) => {
                assert_eq!(host, &HostId::remote("nugget"));
                assert_eq!((u.id.as_str(), u.activity, u.lines), ("s1", 7, 10));
                assert!(
                    matches!(&u.result, Err(PreviewError::Failed(m)) if m.contains("not supported yet"))
                );
            }
            m => panic!("a preview for nugget expected: {m:?}"),
        }
        match &msgs[1] {
            Msg::ActionDone(o) => {
                assert_eq!(o.req, 3);
                assert!(
                    o.result
                        .as_ref()
                        .is_err_and(|e| e.message.contains("not supported yet") && !e.maybe_done)
                );
            }
            m => panic!("an action outcome expected: {m:?}"),
        }
    }

    // ----- previews and attaching over a connection (stand-in programs) ----

    /// A stand-in program: an executable `sh` script `name` in `dir` that
    /// answers `--probe` (run once here, until a freshly written script
    /// can be executed: ETXTBSY while another test thread forks).
    fn stand_in(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        let text = format!("#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\n{body}\n");
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        for _ in 0..200 {
            match std::process::Command::new(&path)
                .arg("--probe")
                .stdin(std::process::Stdio::null())
                .status()
            {
                Ok(s) if s.success() => return path,
                Ok(s) => panic!("probe of {}: {s}", path.display()),
                Err(e) if e.raw_os_error() == Some(26) => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("probe of {}: {e}", path.display()),
            }
        }
        panic!("cannot execute {}", path.display());
    }

    /// Machine nugget (`me@nug`, agent-swarm at `~/bin/agent-swarm`)
    /// reached with the ssh client `binary` and runtime dir `rt`.
    fn access(binary: &std::path::Path, rt: &std::path::Path) -> (RemoteAccess, Remote) {
        let cfg = crate::core::config::SshConfig {
            binary: binary.to_string_lossy().into_owned(),
            command_timeout_ms: 5_000,
            // (the scripts of these tests answer single calls)
            channel: false,
            ..crate::core::config::SshConfig::default()
        };
        let host = crate::core::config::HostConfig {
            ssh: Some("me@nug".into()),
            bin: "~/bin/agent-swarm".into(),
            ..crate::core::config::HostConfig::default()
        };
        let remote = Remote::new("nugget", &host);
        // (sockets are used only in a private runtime dir)
        let _ = std::fs::set_permissions(rt, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        let a = RemoteAccess {
            ssh: Ssh::new(&cfg, rt),
            remotes: [("nugget".to_string(), remote.clone())]
                .into_iter()
                .collect(),
        };
        (a, remote)
    }

    fn nug_remote() -> Remote {
        access(
            std::path::Path::new("/nonexistent/ssh"),
            std::path::Path::new("/nonexistent"),
        )
        .1
    }

    fn sh(script: &str) -> std::process::Command {
        let mut c = std::process::Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    #[test]
    fn attaching_there_is_the_guarded_client_and_needs_no_check_first() {
        // (the client is never run here: no socket, no `-O check` either)
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let bin = stand_in(
            dir.path(),
            "fake-ssh",
            &format!("touch {}\nexit 0", marker.display()),
        );
        let (a, _) = access(&bin, dir.path());
        crate::core::ssh::ensure_private_dir(&a.ssh.socket_dir()).unwrap();
        let key = SessionKey::new(HostId::remote("nugget"), "-id with 'quotes'");
        let Ok(AttachTarget::Remote(b)) = attach_target(&key, Some(&a)) else {
            panic!("an attach there");
        };
        let (cmd, r) = *b;
        assert!(!marker.exists(), "nothing runs before the TUI is left");
        assert_eq!(r.name, "nugget");
        assert_eq!(cmd.get_program(), bin.as_os_str());
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let has = |w: &str| args.iter().any(|a| a == w);
        let cp = a.ssh.control_path(&r).unwrap();
        assert!(has(&format!("ControlPath={}", cp.display())), "{args:?}");
        for w in [
            "ControlMaster=no",
            "ProxyCommand=false",
            "BatchMode=yes",
            "-tt",
        ] {
            assert!(has(w), "{w}: {args:?}");
        }
        assert!(!has("ControlPath=none") && !has("-T"), "{args:?}");
        // `--` before the destination; the line last, with `--` before the id
        let n = args.len();
        assert_eq!(&args[n - 3..n - 1], ["--", "me@nug"], "{args:?}");
        let line = &args[n - 1];
        assert!(
            line.contains("session attach --no-start -- '-id with '"),
            "{line}"
        );
        assert!(
            line.contains("~/bin/agent-swarm") || line.contains("bin/agent-swarm"),
            "{line}"
        );
        // a machine not in [hosts]: refused before the TUI is left
        let ghost = SessionKey::new(HostId::remote("ghost"), "s1");
        assert!(matches!(
            attach_target(&ghost, Some(&a)),
            Err(e) if e.contains("ghost")
        ));
    }

    /// An attach there uses the control socket like every other call, so
    /// it is refused the same way when the runtime directory or its `ssh`
    /// directory is open to others (a program of theirs could sit behind
    /// the socket's name and get what the person types): the reason
    /// comes back before the TUI is left, and no command is built. Without
    /// an `ssh` directory no connection can exist: "not connected".
    #[test]
    fn attaching_there_is_refused_when_the_socket_directory_is_not_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let bin = stand_in(
            dir.path(),
            "fake-ssh",
            &format!("touch {}\nexit 0", marker.display()),
        );
        let (a, _) = access(&bin, dir.path());
        let key = SessionKey::new(HostId::remote("nugget"), "s1");
        let refused = |a: &RemoteAccess| match attach_target(&key, Some(a)) {
            Err(e) => e,
            Ok(_) => panic!("an attach command was built"),
        };
        // no `ssh` directory yet
        // (the TUI's own words: the command line's hint to connect at a
        // terminal does not fit here)
        assert_eq!(refused(&a), "nugget is not connected");
        assert!(!a.ssh.socket_dir().exists(), "nothing is created");
        // the `ssh` directory open to others
        let sd = a.ssh.socket_dir();
        std::fs::create_dir(&sd).unwrap();
        std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = refused(&a);
        assert!(
            e.contains(&sd.display().to_string()) && e.contains("mode 755"),
            "{e}"
        );
        // the runtime directory open to others (its `ssh` directory private)
        std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = refused(&a);
        assert!(
            e.contains(&dir.path().display().to_string()) && e.contains("mode 755"),
            "{e}"
        );
        // both private: the attach
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            attach_target(&key, Some(&a)),
            Ok(AttachTarget::Remote(_))
        ));
        assert!(!marker.exists(), "nothing ran");
    }

    #[test]
    fn a_failed_attach_there_says_why_by_its_exit_status() {
        let r = nug_remote();
        let cases: [(&str, &str); 9] = [
            ("exit 1", "not running on nugget, or is gone there"),
            (
                "exit 127",
                "no agent-swarm at '~/bin/agent-swarm' on nugget (exit 127)",
            ),
            ("exit 126", "cannot be executed (exit 126)"),
            (
                "exit 2",
                "the agent-swarm on nugget is too old to attach: update it",
            ),
            ("exit 255", "the connection to nugget was lost"),
            (
                "echo 'Shared connection to me@nug closed.' >&2; exit 255",
                "the connection to nugget was lost",
            ),
            (
                "echo 'Connection closed by UNKNOWN port 65535' >&2; exit 255",
                "nugget is not connected",
            ),
            ("exit 9", "attaching on nugget ended with exit 9"),
            // (with -tt the other side's own error went to the terminal:
            // the client's closing line is all its stderr holds)
            (
                "echo 'Shared connection to me@nug closed.' >&2; exit 1",
                "it is not running on nugget, or is gone there",
            ),
        ];
        for (script, want) in cases {
            let e = attach_remote(sh(script), &r).expect_err(script);
            assert!(e.contains(want), "{script}: {e}");
        }
        assert_eq!(attach_remote(sh("exit 0"), &r), Ok(()));
        // ssh's own last line, cleaned (never an escape sequence)
        let e = attach_remote(sh("printf 'x\\n\\033[31mboom\\n' >&2; exit 3"), &r).unwrap_err();
        assert!(e.contains("exit 3: \\u{1b}[31mboom"), "{e}");
        assert!(!e.contains('\u{1b}'), "{e:?}");
        // ended by a signal
        let e = attach_remote(sh("kill -9 $$"), &r).unwrap_err();
        assert!(e.contains("ended with a signal"), "{e}");
        // ssh cannot be started
        let e = attach_remote(std::process::Command::new("/nonexistent/ssh"), &r).unwrap_err();
        assert!(e.starts_with("running ssh for nugget: "), "{e}");
    }

    #[test]
    fn an_attach_returns_soon_after_its_client_exited_whoever_holds_its_stderr() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let script = format!("sleep 30 >&2 & echo $! > {}; exit 3", pidfile.display());
        let t = Instant::now();
        let e = attach_remote(sh(&script), &nug_remote()).unwrap_err();
        let took = t.elapsed();
        // (end the sleep that held the pipe)
        let pid = std::fs::read_to_string(&pidfile).unwrap();
        let _ = std::process::Command::new("kill").arg(pid.trim()).status();
        assert!(took < Duration::from_millis(1500), "took {took:?}");
        assert!(e.contains("exit 3"), "{e}");
    }

    #[test]
    fn an_attach_keeps_only_the_end_of_a_long_stderr() {
        let big = "x".repeat(200 << 10) + "\nthe end";
        let text = read_tail(std::io::Cursor::new(big.into_bytes()), ATTACH_STDERR_MAX);
        assert!(text.len() <= ATTACH_STDERR_MAX, "{}", text.len());
        assert!(text.ends_with("\nthe end"));
        assert_eq!(read_tail(std::io::Cursor::new(Vec::new()), 10), "");
    }

    #[test]
    fn a_preview_there_keeps_only_the_lines_asked_for() {
        let many = "\n".repeat(2_000_000);
        assert!(last_lines(&many, 40).lines().count() <= 40);
        assert!(ansi::parse(last_lines(&many, 40)).len() <= 40);
        assert_eq!(last_lines("a\nb\nc", 2), "b\nc");
        assert_eq!(last_lines("a\nb\nc", 3), "a\nb\nc");
        assert_eq!(last_lines("a\nb\nc", 9), "a\nb\nc");
        assert_eq!(last_lines("a\nb\nc", 0), "");
        assert_eq!(last_lines("", 5), "");
    }

    #[test]
    fn previews_there_map_every_answer() {
        let dir = tempfile::tempdir().unwrap();
        let mode = dir.path().join("mode");
        let answer = dir.path().join("answer.json");
        // `-O check`: no connection there (after the guard's line)
        let bin = stand_in(
            dir.path(),
            "fake-ssh",
            &format!(
                "for a in \"$@\"; do [ \"$a\" = -O ] && {{ echo 'No such file or directory' >&2; exit 255; }}; done\n\
                 case $(cat {mode}) in\n\
                 ok) cat {answer}; exit 0;;\n\
                 gone) echo \"agent-swarm: session 'x' is not running\" >&2; exit 1;;\n\
                 missing) exit 127;;\n\
                 boom) echo boom >&2; exit 3;;\n\
                 guard) echo 'Connection closed by UNKNOWN port 65535' >&2; exit 255;;\n\
                 esac",
                mode = mode.display(),
                answer = answer.display()
            ),
        );
        let (a, r) = access(&bin, dir.path());
        let req = CaptureRequest {
            host: HostId::remote("nugget"),
            id: "s1".into(),
            tmux_session: "as-s1".into(),
            lines: 40,
            activity: 0,
        };
        // no connection (no socket): not connected, nothing run
        std::fs::write(&mode, "ok").unwrap();
        assert_eq!(
            capture_remote(&a, &r, &req),
            Err(PreviewError::Failed("nugget is not connected".into()))
        );
        let cp = a.ssh.control_path(&r).unwrap();
        crate::core::ssh::ensure_private_dir(cp.parent().unwrap()).unwrap();
        std::fs::write(&cp, "").unwrap();
        // its lines, cut to the lines asked for
        let lines: Vec<String> = (0..100).map(|i| format!("line {i}")).collect();
        std::fs::write(&answer, serde_json::json!({ "lines": lines }).to_string()).unwrap();
        let got = capture_remote(&a, &r, &req).unwrap();
        assert_eq!(got.len(), 40);
        assert_eq!(got[39].to_string(), "line 99");
        let cases = [
            ("gone", PreviewError::NotRunning),
            (
                "boom",
                PreviewError::Failed("ssh to nugget failed (exit Some(3)): boom".into()),
            ),
            (
                "guard",
                PreviewError::Failed("nugget is not connected".into()),
            ),
        ];
        for (m, want) in cases {
            std::fs::write(&mode, m).unwrap();
            assert_eq!(capture_remote(&a, &r, &req), Err(want), "{m}");
        }
        std::fs::write(&mode, "missing").unwrap();
        let e = capture_remote(&a, &r, &req).unwrap_err();
        assert!(
            matches!(&e, PreviewError::Failed(m) if m.contains("no agent-swarm at '~/bin/agent-swarm' on nugget")),
            "{e:?}"
        );
        // a machine's own thread answers for it (each request sent once
        // the one before was answered: it serves only the newest queued)
        std::fs::write(&mode, "ok").unwrap();
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel();
        let h = thread::spawn(move || remote_preview_loop(&a, &qrx, &tx));
        let mut msgs: Vec<Msg> = Vec::new();
        for r in [
            req.clone(),
            CaptureRequest {
                host: HostId::remote("ghost"),
                ..req
            },
        ] {
            qtx.send(r).unwrap();
            msgs.push(rx.recv_timeout(Duration::from_secs(20)).unwrap().msg);
        }
        drop(qtx);
        h.join().unwrap();
        msgs.extend(rx.try_iter().map(|e| e.msg));
        assert_eq!(msgs.len(), 2, "{msgs:?}");
        match &msgs[0] {
            Msg::Host(host, crate::tui::app::HostMsg::Preview(u)) => {
                assert_eq!(host, &HostId::remote("nugget"));
                assert_eq!(u.result.as_ref().map(Vec::len), Ok(40));
                assert!(!u.recorded);
            }
            m => panic!("{m:?}"),
        }
        match &msgs[1] {
            Msg::Host(host, crate::tui::app::HostMsg::Preview(u)) => {
                assert_eq!(host, &HostId::remote("ghost"));
                assert!(
                    matches!(&u.result, Err(PreviewError::Failed(m)) if m.contains("not supported"))
                );
            }
            m => panic!("{m:?}"),
        }
    }

    fn ghost_request(id: &str, activity: i64) -> CaptureRequest {
        CaptureRequest {
            host: HostId::remote("ghost"),
            id: id.into(),
            tmux_session: format!("as-{id}"),
            lines: 10,
            activity,
        }
    }

    /// The previews it answers: (machine, session, activity).
    fn previews(rx: &Receiver<Envelope>) -> Vec<(HostId, String, i64)> {
        rx.try_iter()
            .map(|e| match e.msg {
                Msg::Host(host, crate::tui::app::HostMsg::Preview(u)) => (host, u.id, u.activity),
                m => panic!("a preview expected: {m:?}"),
            })
            .collect()
    }

    /// Requests that queued up behind a slow call are not all carried out
    /// one after the other: the thread serves the newest one (the one the
    /// reducer waits for), the older ones are dropped unanswered.
    #[test]
    fn a_machines_preview_thread_serves_only_the_newest_request() {
        let (a, _) = access(
            std::path::Path::new("/nonexistent/ssh"),
            std::path::Path::new("/nonexistent"),
        );
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel();
        for (i, id) in ["s1", "s2", "s3"].into_iter().enumerate() {
            qtx.send(ghost_request(id, i as i64)).unwrap();
        }
        drop(qtx);
        let h = thread::spawn(move || remote_preview_loop(&a, &qrx, &tx));
        h.join().unwrap();
        assert_eq!(
            previews(&rx),
            vec![(HostId::remote("ghost"), "s3".to_string(), 2)]
        );
    }

    // ----- quitting and panics in the action workers ----------------------

    fn stop_request(req: u64, host: HostId) -> ActionRequest {
        ActionRequest {
            req,
            host,
            action: Action::Stop(format!("s{req}")),
            shown: GroupSelection::All,
        }
    }

    /// The action outcomes among `msgs`, by request; nothing else but
    /// progress notes.
    fn outcomes(msgs: Vec<Msg>) -> Vec<(u64, Result<ActionOk, ActionFailed>)> {
        msgs.into_iter()
            .filter_map(|m| match m {
                Msg::ActionDone(o) => Some((o.req, o.result)),
                Msg::Progress(_) => None,
                m => panic!("an action outcome expected: {m:?}"),
            })
            .collect()
    }

    /// Requests still queued when the user quits are not carried out (the
    /// channel's sender being dropped does not stop `recv` from handing
    /// them out): no ssh call there, each answered with an error.
    #[test]
    fn a_quit_leaves_the_requests_queued_there_undone() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls");
        let bin = stand_in(
            dir.path(),
            "fake-ssh",
            &format!("echo \"$*\" >> {}\nexit 0", log.display()),
        );
        // (a plain client: the worker itself must not start the call)
        let (a, r) = access(&bin, dir.path());
        let cp = a.ssh.control_path(&r).unwrap();
        crate::core::ssh::ensure_private_dir(cp.parent().unwrap()).unwrap();
        std::fs::write(&cp, "").unwrap();
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel();
        qtx.send(stop_request(1, HostId::remote("nugget"))).unwrap();
        qtx.send(stop_request(2, HostId::remote("nugget"))).unwrap();
        drop(qtx);
        let stop = AtomicBool::new(true);
        remote_action_loop(&a.ssh, &r, &stop, &qrx, &tx);
        drop(tx);
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(calls, "", "no call there after the quit");
        // the stopped client of the workers starts nothing either, not
        // even the check before a changing call
        let stopped = a.ssh.clone().with_cancel(Arc::new(AtomicBool::new(true)));
        let e = remote_actions::perform(
            &stopped,
            &r,
            &GroupSelection::All,
            Action::Stop("s1".into()),
            &mut |_| {},
        )
        .unwrap_err();
        assert!(e.message.contains("cancelled"), "{e}");
        let calls = std::fs::read_to_string(&log).unwrap_or_default();
        assert_eq!(calls, "", "no call with a stopped client");
        let got = outcomes(rx.iter().map(|e| e.msg).collect());
        assert_eq!(got.len(), 2, "{got:?}");
        for (i, (req, result)) in got.iter().enumerate() {
            assert_eq!(*req, i as u64 + 1);
            // (nothing was done: the dialog may send it again)
            assert_eq!(result, &Err(ActionFailed::not_done(STOPPING)));
        }
    }

    /// The same for this machine's action worker.
    #[test]
    fn a_quit_leaves_the_requests_queued_here_undone() {
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel();
        qtx.send(stop_request(1, HostId::Local)).unwrap();
        qtx.send(stop_request(2, HostId::Local)).unwrap();
        drop(qtx);
        let stop = AtomicBool::new(true);
        let mut calls = 0;
        action_loop_with(&stop, &qrx, &tx, |_, _, _| {
            calls += 1;
            Ok(ActionOk::default())
        });
        drop(tx);
        assert_eq!(calls, 0, "nothing carried out after the quit");
        let got = outcomes(rx.iter().map(|e| e.msg).collect());
        assert_eq!(
            got,
            vec![
                (1, Err(ActionFailed::not_done(STOPPING))),
                (2, Err(ActionFailed::not_done(STOPPING)))
            ]
        );
    }

    /// Ends the process `pid` names when dropped (in every outcome of a
    /// test), if it is still there.
    struct KillOnDrop(PathBuf);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            if let Ok(pid) = std::fs::read_to_string(&self.0) {
                let _ = std::process::Command::new("kill")
                    .args(["-9", pid.trim()])
                    .stderr(std::process::Stdio::null())
                    .status();
            }
        }
    }

    fn alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// A call in progress on another machine's action worker ends at once
    /// when the stop flag is set: its ssh child is ended, the worker
    /// returns. Its previews' client carries the same flag.
    #[test]
    fn a_quit_ends_the_call_in_progress_there() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let bin = stand_in(
            dir.path(),
            "fake-ssh",
            // (`-O check` answers, as the local connection process does;
            // the command call stays)
            &format!(
                "for a in \"$@\"; do [ \"$a\" = -O ] && exit 0; done\n\
                 echo $$ > {}.tmp; mv {0}.tmp {0}\nexec sleep 30",
                pidfile.display()
            ),
        );
        let _kill = KillOnDrop(pidfile.clone());
        let (a, r) = access(&bin, dir.path());
        let cp = a.ssh.control_path(&r).unwrap();
        crate::core::ssh::ensure_private_dir(cp.parent().unwrap()).unwrap();
        std::fs::write(&cp, "").unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let previews = a.stopped_by(&stop);
        let (tx, rx) = mpsc::channel();
        let (queues, handles) = start_remote_actions(&a, &stop, &tx).unwrap();
        drop(tx);
        queues["nugget"]
            .send(stop_request(1, HostId::remote("nugget")))
            .unwrap();
        let t = Instant::now();
        while !pidfile.exists() {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "the call never started"
            );
            thread::sleep(Duration::from_millis(10));
        }
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        assert!(!previews.ssh.cancelled());
        stop.store(true, Ordering::SeqCst);
        drop(queues);
        let t = Instant::now();
        for h in handles {
            while !h.is_finished() && t.elapsed() < Duration::from_secs(5) {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(h.is_finished(), "the worker is still in its call");
            h.join().unwrap();
        }
        let took = t.elapsed();
        assert!(took < Duration::from_millis(1500), "took {took:?}");
        assert!(!alive(&pid), "the ssh child {pid} is left");
        let got = outcomes(rx.iter().map(|e| e.msg).collect());
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].1.is_err(), "{got:?}");
        assert!(
            previews.ssh.cancelled(),
            "the previews' client is stopped too"
        );
    }

    /// The wait for the workers at the quit ends at its deadline: a thread
    /// still busy is left behind, one that finished is joined.
    #[test]
    fn the_wait_for_the_workers_ends_at_its_deadline() {
        let (go, wait) = mpsc::channel::<()>();
        let busy = thread::spawn(move || {
            let _ = wait.recv_timeout(Duration::from_secs(10));
        });
        let done = thread::spawn(|| {});
        while !done.is_finished() {
            thread::sleep(Duration::from_millis(5));
        }
        let t = Instant::now();
        join_workers(
            vec![("busy", busy), ("done", done)],
            t + Duration::from_millis(300),
        );
        let took = t.elapsed();
        assert!(
            took >= Duration::from_millis(300) && took < Duration::from_secs(2),
            "took {took:?}"
        );
        // (the busy one ends now)
        go.send(()).unwrap();
    }

    /// A panic while one request is carried out fails only that request;
    /// the worker goes on with the next (no "worker died").
    #[test]
    fn a_panic_in_an_action_there_fails_only_that_request() {
        let r = nug_remote();
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel();
        qtx.send(stop_request(1, HostId::remote("nugget"))).unwrap();
        qtx.send(stop_request(2, HostId::remote("nugget"))).unwrap();
        drop(qtx);
        let h = spawn_worker("test-panic-remote", tx, move |tx| {
            let mut n = 0;
            remote_action_loop_with(&r, &AtomicBool::new(false), &qrx, tx, |_, _, _| {
                n += 1;
                if n == 1 {
                    panic!("deliberate test panic");
                }
                Ok(message("done".into()))
            });
        })
        .unwrap();
        h.join().unwrap();
        let got = outcomes(rx.iter().map(|e| e.msg).collect());
        assert_eq!(
            got,
            vec![
                (
                    1,
                    Err(ActionFailed::maybe_done(
                        "the action on nugget failed unexpectedly; it may still have been carried out"
                    ))
                ),
                (2, Ok(message("done".into()))),
            ]
        );
    }

    /// The same for this machine's action worker.
    #[test]
    fn a_panic_in_an_action_here_fails_only_that_request() {
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel();
        qtx.send(stop_request(1, HostId::Local)).unwrap();
        qtx.send(stop_request(2, HostId::Local)).unwrap();
        drop(qtx);
        let h = spawn_worker("test-panic-local", tx, move |tx| {
            let mut n = 0;
            action_loop_with(&AtomicBool::new(false), &qrx, tx, |_, _, _| {
                n += 1;
                if n == 1 {
                    panic!("deliberate test panic");
                }
                Ok(message("done".into()))
            });
        })
        .unwrap();
        h.join().unwrap();
        let got = outcomes(rx.iter().map(|e| e.msg).collect());
        assert_eq!(
            got,
            vec![
                (
                    1,
                    Err(ActionFailed::maybe_done(
                        "the action failed unexpectedly; it may have been carried out in part"
                    ))
                ),
                (2, Ok(message("done".into()))),
            ]
        );
    }

    /// "Not running" is the other side's own answer for a stopped session
    /// (its last stderr line), however much a login shell printed before
    /// it; the words elsewhere in a failure are not taken for it.
    #[test]
    fn a_preview_there_knows_a_stopped_session_by_its_answer_not_its_words() {
        let dir = tempfile::tempdir().unwrap();
        let mode = dir.path().join("mode");
        let bin = stand_in(
            dir.path(),
            "fake-ssh",
            &format!(
                "case $(cat {mode}) in\n\
                 long) i=0; while [ $i -lt 400 ]; do echo \"motd line $i of a chatty login shell\" >&2; i=$((i+1)); done; \
                 echo \"agent-swarm: session 'x' is not running\" >&2; exit 1;;\n\
                 middle) echo 'the job is not running yet, said the banner' >&2; echo boom >&2; exit 1;;\n\
                 esac",
                mode = mode.display(),
            ),
        );
        let (a, r) = access(&bin, dir.path());
        let cp = a.ssh.control_path(&r).unwrap();
        crate::core::ssh::ensure_private_dir(cp.parent().unwrap()).unwrap();
        std::fs::write(&cp, "").unwrap();
        let req = CaptureRequest {
            host: HostId::remote("nugget"),
            id: "s1".into(),
            tmux_session: "as-s1".into(),
            lines: 40,
            activity: 0,
        };
        std::fs::write(&mode, "long").unwrap();
        assert_eq!(capture_remote(&a, &r, &req), Err(PreviewError::NotRunning));
        std::fs::write(&mode, "middle").unwrap();
        let e = capture_remote(&a, &r, &req).unwrap_err();
        assert!(
            matches!(&e, PreviewError::Failed(m) if m.contains("boom")),
            "{e:?}"
        );
    }

    /// Run the config watch on `path` against the machines of `shown`,
    /// polling fast; returns its channel, stop flag and thread.
    fn watch(path: &Path, shown: &str) -> (Receiver<Envelope>, Arc<AtomicBool>, JoinHandle<()>) {
        let shown = watched_hosts(&toml::from_str::<Config>(shown).unwrap());
        let (tx, rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let (flag, file) = (Arc::clone(&stop), path.to_path_buf());
        let h = thread::spawn(move || {
            config_watch_loop(&file, &shown, &flag, Duration::from_millis(5), &tx);
        });
        (rx, stop, h)
    }

    #[test]
    fn the_config_watch_reports_a_machine_added_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let wait = Duration::from_secs(10);
        // the groups shown (which the TUI writes itself) and another
        // table: nothing to report
        std::fs::write(&path, "[hosts.nugget]\n").unwrap();
        let (rx, stop, h) = watch(&path, "[hosts.nugget]\n");
        std::fs::write(
            &path,
            "[hosts.nugget]\ngroups = [\"work\"]\n\n[keys]\nquit = \"Q\"\n",
        )
        .unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        // not valid: looked at again at its next change
        std::fs::write(&path, "[hosts.nugget\n").unwrap();
        assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
        // a machine more
        std::fs::write(
            &path,
            "[hosts.nugget]\n\n[hosts.biscuit]\nssh = \"u@biscuit\"\n",
        )
        .unwrap();
        assert!(matches!(
            rx.recv_timeout(wait).unwrap().msg,
            Msg::ConfigChanged
        ));
        h.join().unwrap();
        assert!(!stop.load(Ordering::SeqCst));
        // changed before the watch started (since the TUI loaded it): seen
        // at once; a setting of a machine counts, and a machine removed
        for shown in [
            "[hosts.nugget]\n\n[hosts.biscuit]\n",
            "[hosts.nugget]\n\n[hosts.biscuit]\nssh = \"u@biscuit\"\n\n[hosts.crumb]\n",
        ] {
            let (rx, _stop, h) = watch(&path, shown);
            assert!(matches!(
                rx.recv_timeout(wait).unwrap().msg,
                Msg::ConfigChanged
            ));
            h.join().unwrap();
        }
        // nothing changes: it ends when told to
        let (rx, stop, h) = watch(
            &path,
            "[hosts.nugget]\n\n[hosts.biscuit]\nssh = \"u@biscuit\"\n",
        );
        assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
        stop.store(true, Ordering::SeqCst);
        h.join().unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn a_machine_is_renamed_between_two_runs() {
        let (_dir, ctx) = test_ctx();
        let path = ctx.paths.config_file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[hosts.nugget]\ngroups = \"all\"\n").unwrap();
        let ctx = reloaded(&ctx).unwrap();
        ctx.db
            .set_meta(&crate::tui::app::view_key("nugget"), "{\"folded\":true}")
            .unwrap();
        // another machine: its entry and its folds go to the new name; it
        // was not connected, so there is nothing to connect again
        let ((text, level), row, connect) =
            rename_machine(&ctx, &HostId::remote("nugget"), "biscuit");
        assert_eq!(
            (text.as_str(), level),
            ("renamed nugget to biscuit", Level::Ok)
        );
        assert_eq!((row, connect), (HostId::remote("biscuit"), None));
        let ctx = reloaded(&ctx).unwrap();
        assert_eq!(ctx.config.hosts.keys().collect::<Vec<_>>(), ["biscuit"]);
        assert!(ctx.config.hosts["biscuit"].groups.is_some());
        let view = |name: &str| ctx.db.get_meta(&crate::tui::app::view_key(name)).unwrap();
        assert_eq!(view("nugget"), None);
        assert!(view("biscuit").is_some());
        // this machine: `[tui] machine_name`, which the watch follows
        let before = watched_hosts(&ctx.config);
        let ((text, level), row, connect) = rename_machine(&ctx, &HostId::Local, "laptop");
        assert_eq!(
            (text.as_str(), level),
            ("this machine is called laptop now", Level::Ok)
        );
        assert_eq!((row, connect), (HostId::Local, None));
        let ctx = reloaded(&ctx).unwrap();
        assert_eq!(ctx.config.machine_name(), "laptop");
        assert_ne!(watched_hosts(&ctx.config), before);
        // refused: said, and everything is as it was
        for (host, to) in [
            (HostId::Local, "biscuit"),
            (HostId::remote("biscuit"), "laptop"),
            (HostId::remote("gone"), "crumb"),
        ] {
            let ((text, level), row, connect) = rename_machine(&ctx, &host, to);
            assert!(text.starts_with("renaming failed: "), "{text}");
            assert_eq!((level, row, connect), (Level::Error, host, None));
        }
        let same = reloaded(&ctx).unwrap();
        assert_eq!(same.config, ctx.config);
        // back to the default: the entry goes
        rename_machine(&ctx, &HostId::Local, "local");
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("machine_name")
        );
    }

    #[test]
    fn a_signal_between_two_runs_is_found() {
        let (tx, rx) = mpsc::channel();
        assert_eq!(pending_signal(&rx), None);
        tx.send(Envelope::new(Msg::Tick)).unwrap();
        tx.send(Envelope::new(Msg::Signal(15))).unwrap();
        assert_eq!(pending_signal(&rx), Some(15));
    }

    #[test]
    fn the_store_thread_answers_every_group_save() {
        let (_dir, ctx) = test_ctx();
        let path = ctx.paths.config_file();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "[hosts.nugget]\n").unwrap();
        let (tx, rx) = mpsc::channel();
        let save = |host: &str, groups: GroupSelection| HostEffect::SaveGroups {
            req: 7,
            host: host.into(),
            groups,
        };
        let answer = |rx: &Receiver<Envelope>| match rx.try_recv().unwrap().msg {
            Msg::HostGroupsSaved {
                req,
                host,
                groups,
                result,
            } => (req, host, groups, result),
            m => panic!("{m:?}"),
        };
        let g = GroupSelection::Groups(vec!["work".into()]);
        assert!(store(&ctx, save("nugget", g.clone()), &tx));
        let (req, host, groups, result) = answer(&rx);
        assert_eq!((req, host.as_str(), &groups), (7, "nugget", &g));
        assert!(result.is_ok(), "{result:?}");
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("groups = [\"work\"]")
        );
        // a machine not in the config
        assert!(store(&ctx, save("ghost", GroupSelection::All), &tx));
        let (_, host, _, result) = answer(&rx);
        assert_eq!(host, "ghost");
        assert!(result.unwrap_err().contains("no host named 'ghost'"));
        // a file that cannot be read as a config
        std::fs::write(&path, "[hosts.nugget\n").unwrap();
        assert!(store(&ctx, save("nugget", GroupSelection::All), &tx));
        let (_, _, _, result) = answer(&rx);
        assert!(result.is_err());
        // view state: stored, not answered
        let view = HostEffect::SaveView {
            key: "tui.host.nugget".into(),
            value: "{}".into(),
        };
        assert!(store(&ctx, view, &tx));
        assert!(rx.try_recv().is_err());
        assert_eq!(
            ctx.db.get_meta("tui.host.nugget").unwrap().as_deref(),
            Some("{}")
        );
        // the UI gone: the thread ends
        drop(rx);
        assert!(!store(&ctx, save("nugget", GroupSelection::All), &tx));
    }

    #[test]
    fn only_a_hangup_after_a_hangup_does_not_exit_at_once() {
        use signal_hook::consts::{SIGHUP, SIGINT, SIGTERM};
        assert!(!exits_at_once(SIGHUP, SIGHUP));
        assert!(exits_at_once(SIGHUP, SIGTERM));
        assert!(exits_at_once(SIGHUP, SIGINT));
        assert!(exits_at_once(SIGTERM, SIGTERM));
        assert!(exits_at_once(SIGINT, SIGINT));
        assert!(exits_at_once(SIGTERM, SIGHUP));
        assert!(exits_at_once(SIGINT, SIGHUP));
    }

    // ----- several threads, several machines ------------------------------

    /// Requests for one machine from several threads at once are carried
    /// out one at a time, each sender's in the order it sent them, and
    /// each answered exactly once, in the order they were carried out.
    #[test]
    fn requests_from_several_threads_for_one_machine_run_one_at_a_time_in_order() {
        use std::sync::atomic::AtomicUsize;
        const SENDERS: u64 = 4;
        const EACH: u64 = 25;
        let r = nug_remote();
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel::<ActionRequest>();
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(Mutex::new(Vec::new()));
        let (running2, most2, done2) = (Arc::clone(&running), Arc::clone(&most), Arc::clone(&done));
        let worker = thread::spawn(move || {
            remote_action_loop_with(&r, &AtomicBool::new(false), &qrx, &tx, |_, a, _| {
                let n = running2.fetch_add(1, Ordering::SeqCst) + 1;
                most2.fetch_max(n, Ordering::SeqCst);
                // (long enough for the senders to queue up behind it)
                thread::sleep(Duration::from_millis(1));
                let Action::Stop(id) = a else { panic!("{a:?}") };
                done2.lock().unwrap().push(id.clone());
                running2.fetch_sub(1, Ordering::SeqCst);
                Ok(message(id))
            });
        });
        let senders: Vec<_> = (0..SENDERS)
            .map(|t| {
                let q = qtx.clone();
                thread::spawn(move || {
                    for i in 0..EACH {
                        q.send(stop_request(t * 1000 + i, HostId::remote("nugget")))
                            .unwrap();
                    }
                })
            })
            .collect();
        drop(qtx);
        for h in senders {
            h.join().unwrap();
        }
        worker.join().unwrap();
        assert_eq!(most.load(Ordering::SeqCst), 1, "two ran at once");
        let done = done.lock().unwrap().clone();
        let got = outcomes(rx.try_iter().map(|e| e.msg).collect());
        assert_eq!(got.len() as u64, SENDERS * EACH);
        // answered in the order carried out, each once
        let answered: Vec<String> = got
            .iter()
            .map(|(req, r)| {
                let ok = r.as_ref().unwrap();
                assert_eq!(ok.message.as_deref(), Some(format!("s{req}").as_str()));
                format!("s{req}")
            })
            .collect();
        assert_eq!(answered, done);
        let mut reqs: Vec<u64> = got.iter().map(|(r, _)| *r).collect();
        reqs.sort_unstable();
        reqs.dedup();
        assert_eq!(reqs.len() as u64, SENDERS * EACH, "answered twice");
        // each sender's in its own order
        for t in 0..SENDERS {
            let mine: Vec<u64> = got
                .iter()
                .map(|(r, _)| *r)
                .filter(|r| r / 1000 == t)
                .collect();
            let want: Vec<u64> = (0..EACH).map(|i| t * 1000 + i).collect();
            assert_eq!(mine, want, "sender {t}");
        }
    }

    /// A request for another machine than the worker's own is refused,
    /// never sent over its connection.
    #[test]
    fn a_machines_action_worker_refuses_another_machines_request() {
        let r = nug_remote();
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel();
        qtx.send(stop_request(1, HostId::remote("other"))).unwrap();
        qtx.send(stop_request(2, HostId::Local)).unwrap();
        drop(qtx);
        let mut calls = 0;
        remote_action_loop_with(&r, &AtomicBool::new(false), &qrx, &tx, |_, _, _| {
            calls += 1;
            Ok(ActionOk::default())
        });
        drop(tx);
        assert_eq!(calls, 0);
        assert_eq!(
            outcomes(rx.iter().map(|e| e.msg).collect()),
            vec![
                (
                    1,
                    Err(ActionFailed::not_done(
                        "not supported yet: an action on other (another machine)"
                    ))
                ),
                // (never handed to it: `send_action` gives this machine's
                // requests to this machine's worker)
                (
                    2,
                    Err(ActionFailed::not_done(
                        "not supported yet: an action on local (another machine)"
                    ))
                ),
            ]
        );
    }

    /// Machines nugget (`me@nug`) and hung (`me@hung`) reached with the
    /// ssh client `binary`, both connected (their control paths exist).
    fn two_machines(binary: &std::path::Path, rt: &std::path::Path) -> RemoteAccess {
        let (mut a, _) = access(binary, rt);
        let host = crate::core::config::HostConfig {
            ssh: Some("me@hung".into()),
            bin: "~/bin/agent-swarm".into(),
            ..crate::core::config::HostConfig::default()
        };
        a.remotes.insert("hung".into(), Remote::new("hung", &host));
        for r in a.remotes.values() {
            let cp = a.ssh.control_path(r).unwrap();
            crate::core::ssh::ensure_private_dir(cp.parent().unwrap()).unwrap();
            std::fs::write(&cp, "").unwrap();
        }
        a
    }

    /// A machine whose calls hang holds up neither another machine's
    /// actions nor its previews; the quit then ends every thread at once,
    /// the hung call's ssh child with it, and nothing is answered twice.
    #[test]
    fn a_hung_machine_holds_up_no_other_machine_and_the_quit_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let bin = stand_in(
            dir.path(),
            "fake-ssh",
            &format!(
                "for a in \"$@\"; do [ \"$a\" = -O ] && exit 0; done\n\
                 case \"$*\" in\n\
                 *me@hung*) echo $$ > {pid}.tmp; mv {pid}.tmp {pid}; exec sleep 30;;\n\
                 *'session output'*) echo '{{\"lines\":[\"hello from nugget\"]}}';;\n\
                 *) echo '{{\"id\":\"s2\",\"title\":\"two\"}}';;\n\
                 esac",
                pid = pidfile.display()
            ),
        );
        let _kill = KillOnDrop(pidfile.clone());
        let a = two_machines(&bin, dir.path());
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (queues, mut handles) = start_remote_actions(&a, &stop, &tx).unwrap();
        assert_eq!(handles.len(), 2);
        let (ptx, prx) = mpsc::channel();
        let previews = a.stopped_by(&stop);
        let ptx_env = tx.clone();
        handles.push(thread::spawn(move || {
            remote_preview_loop(&previews, &prx, &ptx_env);
        }));
        drop(tx);
        queues["hung"]
            .send(stop_request(1, HostId::remote("hung")))
            .unwrap();
        let t = Instant::now();
        while !pidfile.exists() {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "the call never started"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // while hung's call hangs: nugget's action and preview are answered
        queues["nugget"]
            .send(stop_request(2, HostId::remote("nugget")))
            .unwrap();
        ptx.send(CaptureRequest {
            host: HostId::remote("nugget"),
            id: "s2".into(),
            tmux_session: "as-s2".into(),
            lines: 10,
            activity: 0,
        })
        .unwrap();
        let mut seen = Vec::new();
        while seen.len() < 2 {
            let m = rx
                .recv_timeout(Duration::from_secs(20))
                .expect("nugget was held up by hung")
                .msg;
            match m {
                Msg::ActionDone(o) => {
                    assert_eq!(o.req, 2);
                    assert_eq!(o.result, Ok(message("stopped two".into())));
                    seen.push("action");
                }
                Msg::Host(host, crate::tui::app::HostMsg::Preview(u)) => {
                    assert_eq!(host, HostId::remote("nugget"));
                    let lines = u.result.unwrap();
                    assert_eq!(lines[0].to_string(), "hello from nugget");
                    seen.push("preview");
                }
                Msg::Progress(_) => {}
                m => panic!("{m:?}"),
            }
        }
        let pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .to_string();
        assert!(alive(&pid), "hung's call ended by itself");
        // the quit
        stop.store(true, Ordering::SeqCst);
        drop(queues);
        drop(ptx);
        let t = Instant::now();
        join_workers(
            handles.into_iter().map(|h| ("test", h)).collect(),
            t + SHUTDOWN_LIMIT,
        );
        let took = t.elapsed();
        assert!(took < Duration::from_millis(1500), "took {took:?}");
        assert!(!alive(&pid), "the ssh child {pid} is left");
        // hung's request answered once, as failed; nothing else
        let rest: Vec<Msg> = rx.try_iter().map(|e| e.msg).collect();
        let got = outcomes(rest);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].0, 1);
        assert!(got[0].1.as_ref().is_err_and(|e| e.maybe_done), "{got:?}");
    }

    /// Where the event loop hands a request: the worker of its machine; a
    /// machine without one (removed, or never in `[hosts]`) and a worker
    /// that has stopped are answered at once, as not done.
    #[test]
    fn requests_for_a_machine_without_a_worker_are_answered_at_once() {
        for hosts in [false, true] {
            let (_dir, ctx) = test_ctx();
            let (tx, rx) = mpsc::channel();
            let (ended_tx, _ended) = mpsc::channel();
            let mut w = Workers::start_with(&ctx, &tx, None, hosts, idle_input(ended_tx)).unwrap();
            let refused = |m: Option<Msg>, want: &str| match m {
                Some(Msg::ActionDone(o)) => {
                    assert_eq!(o.req, 9);
                    assert_eq!(o.result, Err(ActionFailed::not_done(want)));
                }
                m => panic!("{m:?}"),
            };
            refused(
                send_action(&w, stop_request(9, HostId::remote("ghost"))),
                "not supported yet: an action on ghost (another machine)",
            );
            if let Some(m) = &mut w.machines {
                let (dead, rx) = mpsc::channel();
                drop(rx);
                m.actions.insert("gone".into(), dead);
                refused(
                    send_action(&w, stop_request(9, HostId::remote("gone"))),
                    "the action worker of gone has stopped; restart agent-swarm",
                );
            }
            // a capture for a machine without a thread: refused by the
            // preview worker, answered for that machine
            w.send_capture(CaptureRequest {
                host: HostId::remote("ghost"),
                id: "s1".into(),
                tmux_session: "as-s1".into(),
                lines: 10,
                activity: 3,
            })
            .unwrap();
            let deadline = Instant::now() + Duration::from_secs(20);
            let answer = loop {
                let left = deadline.saturating_duration_since(Instant::now());
                match rx.recv_timeout(left).expect("no answer to the capture").msg {
                    Msg::Host(h, crate::tui::app::HostMsg::Preview(u)) => break (h, u),
                    // (the status thread's first pass)
                    Msg::Status(_) => {}
                    m => panic!("{m:?}"),
                }
            };
            assert_eq!(answer.0, HostId::remote("ghost"));
            assert_eq!(
                answer.1.result,
                Err(PreviewError::Failed(
                    "not supported yet: a preview on ghost (another machine)".into()
                ))
            );
            w.shutdown();
        }
    }

    /// The preview thread of a machine behind a slow call: the call is
    /// answered, then of the requests that queued behind it the newest.
    #[test]
    fn a_preview_queued_behind_a_slow_call_is_served_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let go = dir.path().join("go");
        let started = dir.path().join("started");
        let bin = stand_in(
            dir.path(),
            "fake-ssh",
            &format!(
                "for a in \"$@\"; do [ \"$a\" = -O ] && exit 0; done\n\
                 case \"$*\" in\n\
                 *slow*) : > {started}; i=0; while [ ! -e {go} ] && [ $i -lt 300 ]; do sleep 0.1; i=$((i+1)); done;;\n\
                 esac\n\
                 echo '{{\"lines\":[\"x\"]}}'",
                started = started.display(),
                go = go.display()
            ),
        );
        let (a, r) = access(&bin, dir.path());
        let cp = a.ssh.control_path(&r).unwrap();
        crate::core::ssh::ensure_private_dir(cp.parent().unwrap()).unwrap();
        std::fs::write(&cp, "").unwrap();
        let req = |id: &str| CaptureRequest {
            host: HostId::remote("nugget"),
            id: id.into(),
            tmux_session: format!("as-{id}"),
            lines: 10,
            activity: 0,
        };
        let (tx, rx) = mpsc::channel();
        let (qtx, qrx) = mpsc::channel();
        let h = thread::spawn(move || remote_preview_loop(&a, &qrx, &tx));
        qtx.send(req("slow")).unwrap();
        let t = Instant::now();
        while !started.exists() {
            assert!(
                t.elapsed() < Duration::from_secs(10),
                "the call never started"
            );
            thread::sleep(Duration::from_millis(10));
        }
        for id in ["s1", "s2", "s3"] {
            qtx.send(req(id)).unwrap();
        }
        std::fs::write(&go, "").unwrap();
        drop(qtx);
        h.join().unwrap();
        let got: Vec<String> = previews(&rx).into_iter().map(|(_, id, _)| id).collect();
        assert_eq!(got, ["slow", "s3"]);
    }

    /// With the UI gone (its channel closed) the action workers carry out
    /// nothing more than the request in hand, and the preview thread of a
    /// machine ends after its answer could not be delivered.
    #[test]
    fn the_workers_stop_once_the_ui_is_gone() {
        let queue = |host: HostId| {
            let (qtx, qrx) = mpsc::channel();
            qtx.send(stop_request(1, host.clone())).unwrap();
            qtx.send(stop_request(2, host)).unwrap();
            // (kept open: the loop must end by itself)
            (qtx, qrx)
        };
        let gone = || {
            let (tx, rx) = mpsc::channel::<Envelope>();
            drop(rx);
            tx
        };
        let (_q, qrx) = queue(HostId::remote("nugget"));
        let mut calls = 0;
        remote_action_loop_with(
            &nug_remote(),
            &AtomicBool::new(false),
            &qrx,
            &gone(),
            |_, _, _| {
                calls += 1;
                Ok(ActionOk::default())
            },
        );
        assert_eq!(calls, 1);
        let (_q, qrx) = queue(HostId::Local);
        let mut calls = 0;
        action_loop_with(&AtomicBool::new(false), &qrx, &gone(), |_, _, _| {
            calls += 1;
            Ok(ActionOk::default())
        });
        assert_eq!(calls, 1);
        let (a, _) = access(
            std::path::Path::new("/nonexistent/ssh"),
            std::path::Path::new("/nonexistent"),
        );
        let (q, qrx) = mpsc::channel();
        q.send(ghost_request("s1", 0)).unwrap();
        remote_preview_loop(&a, &qrx, &gone());
        drop(q);
    }

    // ----- starting and stopping the workers ------------------------------

    /// A stand-in for the input thread's body that reads no terminal: it
    /// waits, as the real one does between polls, until it is told to quit,
    /// then says on `ended` that it has ended.
    fn idle_input(ended: Sender<()>) -> impl FnOnce(&InputCtl, &Sender<Envelope>) -> bool {
        move |ctl, _| {
            let mut st = ctl.lock();
            while !st.quit {
                st = ctl.cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            drop(st);
            let _ = ended.send(());
            false
        }
    }

    /// Start the workers with the `fails_at`-th thread (from 0: input,
    /// status, preview, action, store) refused: the error, and whether the
    /// input thread ended within a generous limit.
    fn start_failing_at(fails_at: usize, hosts: bool) -> (String, bool) {
        let (_dir, ctx) = test_ctx();
        let (tx, _rx) = mpsc::channel();
        let (ended_tx, ended) = mpsc::channel();
        SPAWNS_LEFT.set(Some(fails_at));
        let r = Workers::start_with(&ctx, &tx, None, hosts, idle_input(ended_tx));
        SPAWNS_LEFT.set(None);
        let Err(e) = r else {
            panic!("the start succeeded with thread {fails_at} refused");
        };
        let gone = ended.recv_timeout(Duration::from_secs(10)).is_ok();
        (format!("{e:#}"), gone)
    }

    /// Every error exit of `Workers::start` after the first thread was
    /// started stops what it started: the input thread, which only the
    /// shutdown tells to quit, does not go on reading the terminal after
    /// `run()` restored it.
    #[test]
    fn a_failed_start_of_the_workers_stops_the_input_thread() {
        for (fails_at, hosts, name) in [
            (1, false, "status"),
            (2, false, "preview"),
            (3, false, "action"),
            (4, true, "store"),
        ] {
            let (e, gone) = start_failing_at(fails_at, hosts);
            assert!(e.contains(&format!("spawning the {name} thread")), "{e}");
            assert!(
                gone,
                "the input thread still runs after the {name} thread failed"
            );
        }
    }

    /// The first thread refused: nothing was started, the error is its own.
    #[test]
    fn a_start_of_the_workers_whose_first_thread_fails_returns_its_error() {
        let (_dir, ctx) = test_ctx();
        let (tx, _rx) = mpsc::channel();
        let (ended_tx, ended) = mpsc::channel();
        SPAWNS_LEFT.set(Some(0));
        let r = Workers::start_with(&ctx, &tx, None, false, idle_input(ended_tx));
        SPAWNS_LEFT.set(None);
        let Err(e) = r else {
            panic!("the start succeeded with no thread");
        };
        assert!(
            format!("{e:#}").contains("spawning the input thread"),
            "{e:#}"
        );
        // (its body was dropped unrun: the channel is closed, nothing sent)
        assert_eq!(
            ended.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        );
    }

    /// A start that succeeds, with and without the machines' threads, and
    /// its shutdown: every thread ends within the shutdown's bound.
    #[test]
    fn the_workers_started_end_at_their_shutdown() {
        for hosts in [false, true] {
            let (_dir, ctx) = test_ctx();
            let (tx, _rx) = mpsc::channel();
            let (ended_tx, ended) = mpsc::channel();
            let w = Workers::start_with(&ctx, &tx, None, hosts, idle_input(ended_tx)).unwrap();
            assert_eq!(w.machines.is_some(), hosts);
            let n = w.handles.len();
            assert_eq!(n, if hosts { 5 } else { 4 });
            let t = Instant::now();
            w.shutdown();
            assert!(
                t.elapsed() < SHUTDOWN_LIMIT + Duration::from_secs(2),
                "{:?}",
                t.elapsed()
            );
            assert_eq!(ended.recv_timeout(Duration::from_secs(5)), Ok(()));
        }
    }

    #[test]
    fn group_selections_map_onto_the_config() {
        assert_eq!(host_groups_of(&GroupSelection::Nothing), None);
        assert_eq!(host_groups_of(&GroupSelection::All), Some(HostGroups::All));
        assert_eq!(
            host_groups_of(&GroupSelection::Groups(vec!["a".into(), "b".into()])),
            Some(HostGroups::List(vec!["a".into(), "b".into()]))
        );
        assert_eq!(
            host_groups_of(&GroupSelection::Groups(vec![])),
            Some(HostGroups::List(vec![]))
        );
    }
}
