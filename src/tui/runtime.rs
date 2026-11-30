//! The IO side of the TUI: terminal setup and teardown, the event loop that
//! feeds the reducer, and the worker threads that do every blocking call.
//!
//! Threads (all named `agent-swarm-*`):
//!
//! * **input** reads terminal events (crossterm) and forwards them. It can
//!   be paused so that an attached tmux client owns the terminal input.
//! * **status** owns its own [`Context`] and runs a status pass every
//!   `[status] interval_ms` (or on request), sending the result.
//! * **preview** captures the selected pane on request (one at a time).
//! * **action** owns its own [`Context`] and runs mutating operations
//!   (start, stop, delete, recover, ...) sequentially.
//! * **signals** turns SIGTERM, SIGHUP and SIGINT into a quit message, so
//!   the terminal is restored like on `q` (a second signal restores it and
//!   exits at once).
//!
//! The UI thread only blocks on its channel. It never calls tmux or the
//! database, except to attach, which suspends the UI by design. The only
//! file it writes is the config file, when the keybinding screen changes a
//! key (`[keys]`, a small atomic write).

use std::collections::VecDeque;
use std::io::{self, IsTerminal};
use std::panic::{self, AssertUnwindSafe, PanicHookInfo};
use std::path::PathBuf;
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

use crate::core::util::now_ms;
use crate::core::{Context, Error, ForkOptions, NewSession, PassExtras, perf, recover};
use crate::tui::TuiOptions;
use crate::tui::ansi;
use crate::tui::app::{
    Action, ActionOk, ActionOutcome, ActionRequest, App, CaptureRequest, Effect, Msg, Now,
    PreviewError, PreviewUpdate, Settings, StatusUpdate,
};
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

/// Owns the ratatui terminal; restores the real terminal when dropped.
struct Term {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
    active: bool,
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
            }),
            Err(e) => {
                restore_terminal();
                Err(e).context("setting up the terminal")
            }
        }
    }

    fn suspend(&mut self) {
        restore_terminal();
        self.active = false;
    }

    fn resume(&mut self) -> Result<()> {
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

// ----- preview worker --------------------------------------------------------

fn preview_loop(ctx: &Context, rx: &Receiver<CaptureRequest>, tx: &Sender<Envelope>) {
    while let Ok(req) = rx.recv() {
        let captured_at_ms = now_ms();
        let t = Instant::now();
        let mut recorded = false;
        let result = match ctx.capture_tmux(&req.tmux_session, req.lines, true) {
            Ok(text) => Ok(ansi::parse(&text)),
            // Not running: the lines recorded when it ended, if any.
            Err(Error::NotRunning(_)) => match ctx.last_tail(&req.id) {
                Ok(Some(tail)) => {
                    recorded = true;
                    Ok(ansi::parse(&tail))
                }
                Ok(None) => Err(PreviewError::NotRunning),
                Err(e) => Err(PreviewError::Failed(e.to_string())),
            },
            Err(e) => Err(PreviewError::Failed(e.to_string())),
        };
        perf::record("tui.preview", t.elapsed());
        let update = PreviewUpdate {
            id: req.id,
            result,
            activity: req.activity,
            captured_at_ms,
            lines: req.lines,
            recorded,
        };
        if tx
            .send(Envelope::new(Msg::Preview(Box::new(update))))
            .is_err()
        {
            break;
        }
    }
}

// ----- action worker -----------------------------------------------------------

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
fn perform_with(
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

fn action_loop(ctx: &Context, rx: &Receiver<ActionRequest>, tx: &Sender<Envelope>) {
    while let Ok(req) = rx.recv() {
        let t = Instant::now();
        let mut progress = |m: String| {
            let _ = tx.send(Envelope::new(Msg::Progress(m)));
        };
        let result = perform_with(ctx, req.action, &mut progress).map_err(|e| e.to_string());
        perf::record("tui.action", t.elapsed());
        if let Err(e) = &result {
            log::warn!("tui action failed: {e}");
        }
        let out = ActionOutcome {
            req: req.req,
            result,
        };
        if tx.send(Envelope::new(Msg::ActionDone(out))).is_err() {
            break;
        }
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

/// A second connection to the same store, bound to the same tmux socket.
fn worker_context(ctx: &Context) -> Result<Context> {
    ctx.sibling()
        .context("opening a worker database connection")
}

/// Forward SIGTERM/SIGHUP/SIGINT to the event loop as [`Msg::Signal`]. A
/// second signal before the TUI is gone restores the terminal and exits
/// right away (the event loop may be blocked in an attached session).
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
                let mut seen = 0;
                for sig in signals.forever() {
                    seen += 1;
                    log::info!("tui: received signal {sig}");
                    if seen > 1 {
                        restore_terminal();
                        std::process::exit(128 + sig);
                    }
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

struct Workers {
    status: Sender<StatusCtl>,
    preview: Sender<CaptureRequest>,
    action: Sender<ActionRequest>,
    input: Arc<InputCtl>,
    handles: Vec<(&'static str, JoinHandle<()>)>,
}

impl Workers {
    fn start(ctx: &Context, tx: &Sender<Envelope>, scope: Option<String>) -> Result<Workers> {
        let status_ctx = worker_context(ctx)?;
        let action_ctx = worker_context(ctx)?;
        let preview_ctx = worker_context(ctx)?;
        let interval = Duration::from_millis(ctx.config.status.interval_ms.max(100));
        let (status, status_rx) = mpsc::channel();
        let (preview, preview_rx) = mpsc::channel();
        let (action, action_rx) = mpsc::channel();
        let input = Arc::new(InputCtl::default());
        let mut handles = Vec::new();
        let ictl = Arc::clone(&input);
        handles.push((
            INPUT_WORKER,
            spawn_worker(INPUT_WORKER, tx.clone(), move |tx| {
                if input_loop(&ictl, tx) {
                    let _ = tx.send(Envelope::new(Msg::WorkerDied(INPUT_WORKER.into())));
                }
                ictl.mark_exited();
            })?,
        ));
        handles.push((
            "status",
            spawn_worker("status", tx.clone(), move |tx| {
                status_loop(&status_ctx, interval, scope.as_deref(), &status_rx, tx);
            })?,
        ));
        handles.push((
            "preview",
            spawn_worker("preview", tx.clone(), move |tx| {
                preview_loop(&preview_ctx, &preview_rx, tx);
            })?,
        ));
        handles.push((
            "action",
            spawn_worker("action", tx.clone(), move |tx| {
                action_loop(&action_ctx, &action_rx, tx);
            })?,
        ));
        Ok(Workers {
            status,
            preview,
            action,
            input,
            handles,
        })
    }

    /// Ask every worker to stop and give them a moment (an in-flight action
    /// such as a start is allowed to finish; a tmux call is bounded by its
    /// timeout).
    fn shutdown(self) {
        let Workers {
            status,
            preview,
            action,
            input,
            handles,
        } = self;
        input.quit();
        let _ = status.send(StatusCtl::Quit);
        drop(status);
        drop(preview);
        drop(action);
        let deadline = Instant::now() + Duration::from_secs(3);
        for (name, h) in handles {
            while !h.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            if h.is_finished() {
                let _ = h.join();
            } else {
                log::warn!("{name} thread still busy at exit");
            }
        }
    }
}

/// Leave the TUI, attach to session `id` (blocks until detach), come back.
/// The outer error is fatal (the terminal could not be restored).
fn attach(term: &mut Term, ctx: &Context, w: &Workers, id: &str) -> Result<Result<(), String>> {
    w.input.pause();
    let _ = w.status.send(StatusCtl::Pause);
    term.suspend();
    let r = ctx.attach(id).map_err(|e| e.to_string());
    let resumed = term.resume();
    w.input.resume();
    let _ = w.status.send(StatusCtl::Resume);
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
) -> Result<()> {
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
                    return Ok(());
                }
                Effect::RefreshStatus => {
                    let _ = w.status.send(StatusCtl::Refresh);
                }
                Effect::Run(req) => {
                    if w.action.send(req).is_err() {
                        queue.extend(app.update(Msg::WorkerDied("action".into()), Now::current()));
                    }
                }
                Effect::Capture(req) => {
                    if w.preview.send(req).is_err() {
                        queue.extend(app.update(Msg::WorkerDied("preview".into()), Now::current()));
                    }
                }
                Effect::SaveKeys(edits) => {
                    // The one file the UI thread writes: small, and saved
                    // before the next key is read (never lost on quit).
                    let path = ctx.paths.config_file();
                    let t = Instant::now();
                    let result = crate::core::config::save_keys(&path, &edits)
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
                    let result = crate::core::config::save_table(&path, "notify", &edits)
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
                Effect::Attach(id) => {
                    let result = attach(term, ctx, w, &id)?;
                    queue.extend(app.update(Msg::AttachDone { id, result }, Now::current()));
                    if let Ok((cols, rows)) = terminal::size() {
                        queue.extend(app.update(Msg::Resize(cols, rows), Now::current()));
                    }
                    app.dirty = true;
                }
            }
        }
    }
}

/// Run the TUI until the user quits. Returns the signal that ended it, if
/// one did (the terminal is restored either way).
pub fn run(ctx: Context, opts: TuiOptions) -> Result<Option<i32>> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        bail!(
            "the TUI needs an interactive terminal (stdin and stdout must be a tty); \
             see `agent-swarm --help` for the command line interface"
        );
    }
    let mut settings = Settings::from_config(&ctx.config);
    settings.scope_group = opts.group.clone();
    settings.sounds = crate::core::notify::list_sounds(&ctx.paths)
        .into_iter()
        .map(|s| s.name)
        .collect();
    let (tx, rx) = mpsc::channel::<Envelope>();
    let hook = PanicHook::install();
    // Before the terminal changes: a signal from here on restores it.
    let signals = SignalWatch::start(tx.clone())?;
    let mut term = Term::enter()?;
    let workers = match Workers::start(&ctx, &tx, opts.group) {
        Ok(w) => w,
        Err(e) => {
            drop(term);
            return Err(e);
        }
    };
    drop(tx);
    log::info!(
        "tui started (socket {}, interval {} ms)",
        ctx.tmux.socket_name(),
        ctx.config.status.interval_ms
    );
    let size = terminal::size().unwrap_or((80, 24));
    let mut app = App::new(settings, size, Now::current());
    app.set_keymap(crate::tui::keys::Keymap::from_config(&ctx.config.keys));
    let result = event_loop(&mut app, &mut term, &rx, &ctx, &workers);
    // Give the user their terminal back first, then wind down.
    drop(term);
    workers.shutdown();
    drop(signals);
    drop(hook);
    ctx.flush_perf();
    match &result {
        Err(e) => log::error!("tui: {e:#}"),
        Ok(()) => log::info!(
            "tui exited{}",
            app.exit_signal
                .map(|s| format!(" on signal {s}"))
                .unwrap_or_default()
        ),
    }
    result.map(|()| app.exit_signal)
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
}
