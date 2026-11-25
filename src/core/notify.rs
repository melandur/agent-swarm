//! Notifications: a sound and/or a desktop popup when a session finishes
//! its turn, needs input or fails (`[notify]`).
//!
//! The hook that sees the change (`Stop`, `PermissionRequest`, ...)
//! classifies it inside its transaction ([`classify`]). After the commit,
//! and only when `[notify]` wants that event, it starts `agent-swarm notify
//! deliver ...` detached (stdio closed, a process group of its own) and
//! returns: a hook never waits for a sound or a notification daemon. The
//! deliverer skips a session a terminal is attached to (unless
//! `when_attached`), then starts the sound and the popup and waits for both
//! (bounded).
//!
//! Sounds are named like the files of the freedesktop sound theme
//! (`complete`, `bell`, `message`, ...): [`list_sounds`] finds them in
//! `<config dir>/sounds/` (your own files, first) and in
//! `<XDG data dir>/sounds/<theme>/stereo/`. A sound can also be a path.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::core::config::{Config, NotifyConfig};
use crate::core::hook::{DETAIL_TURN_COMPLETE, HookEvent, HookOutcome, KIND_URGENT};
use crate::core::model::Status;
use crate::core::tmux::Tmux;
use crate::core::util;

/// What a notification is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NotifyEvent {
    /// The session finished its turn.
    Done,
    /// It waits for you: a permission prompt, a question, a `NEED:` line.
    Input,
    /// It failed (an API error).
    Error,
}

impl NotifyEvent {
    pub const ALL: [NotifyEvent; 3] = [NotifyEvent::Done, NotifyEvent::Input, NotifyEvent::Error];

    pub fn as_str(self) -> &'static str {
        match self {
            NotifyEvent::Done => "done",
            NotifyEvent::Input => "input",
            NotifyEvent::Error => "error",
        }
    }

    pub fn parse(s: &str) -> Option<NotifyEvent> {
        NotifyEvent::ALL
            .into_iter()
            .find(|e| e.as_str().eq_ignore_ascii_case(s.trim()))
    }

    /// What the popup's title says after the session's name.
    pub fn verb(self) -> &'static str {
        match self {
            NotifyEvent::Done => "finished",
            NotifyEvent::Input => "needs input",
            NotifyEvent::Error => "failed",
        }
    }

    /// Icon name of the popup (from the icon theme).
    fn icon(self) -> &'static str {
        match self {
            NotifyEvent::Done => "dialog-information",
            NotifyEvent::Input => "dialog-question",
            NotifyEvent::Error => "dialog-error",
        }
    }
}

impl std::fmt::Display for NotifyEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A change a hook found worth a notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub event: NotifyEvent,
    /// What finished or what is asked (one line).
    pub text: String,
}

/// Longest text in a notification.
const TEXT_MAX: usize = 200;

/// The notification a hook's status change calls for, if any. `from` is
/// the row's status and detail before the change; called only when the
/// hook did change them.
///
/// * a finished turn (`Stop` → `waiting` / `turn-complete`, not one that
///   was finished already): `Done` with the completion summary or the
///   first line of the final message; `Input` when that message asks
///   something (a `NEED:` line, a closing question);
/// * a permission prompt or another input dialog (`waiting` with another
///   detail), unless the session was waiting for input already (Claude
///   reports one prompt with several hooks): `Input`;
/// * a turn that ended with background work in flight is not `Done` (that
///   comes with the `Stop` of the turn the finished work starts), but a
///   question or `NEED:` line in it is `Input`;
/// * an API error (`StopFailure`): `Error`.
pub fn classify(ev: HookEvent, o: &HookOutcome, from: (Status, Option<&str>)) -> Option<Notice> {
    let (from_status, from_detail) = from;
    let was_finished = from_status == Status::Waiting && from_detail == Some(DETAIL_TURN_COMPLETE);
    let notice = |event, text: String| {
        Some(Notice {
            event,
            text: util::truncate(text.trim(), TEXT_MAX),
        })
    };
    match o.status? {
        Status::Waiting if o.detail.as_deref() == Some(DETAIL_TURN_COMPLETE) => {
            if was_finished {
                return None;
            }
            if let Some((KIND_URGENT, text)) = &o.notify_parent {
                return notice(NotifyEvent::Input, text.clone());
            }
            let text = match &o.done {
                Some(d) if d.ok => d.summary.clone(),
                Some(d) => format!("failed: {}", d.summary),
                None => o.note.clone().unwrap_or_else(|| "turn finished".into()),
            };
            notice(NotifyEvent::Done, text)
        }
        Status::Waiting => {
            if from_status == Status::Waiting && !was_finished {
                return None;
            }
            let text = o.note.clone().unwrap_or_else(|| {
                o.detail
                    .as_deref()
                    .unwrap_or("waiting for input")
                    .replace('_', " ")
            });
            notice(NotifyEvent::Input, text)
        }
        // The turn ended with background work in flight: not done yet, but
        // a question or a `NEED:` line waits for you all the same.
        Status::Running if ev == HookEvent::Stop => match &o.notify_parent {
            Some((KIND_URGENT, text)) => notice(NotifyEvent::Input, text.clone()),
            _ => None,
        },
        Status::Error if ev == HookEvent::StopFailure && from_status != Status::Error => {
            let text = match &o.notify_parent {
                Some((_, t)) => t.clone(),
                None => o.detail.clone().unwrap_or_else(|| "error".into()),
            };
            notice(NotifyEvent::Error, text)
        }
        _ => None,
    }
}

/// The first line of a message worth showing: no completion sentinel, no
/// code fence, no markdown heading, quote or list mark (a mark is followed
/// by a space: `--verbose` stays), no `**`/`` ` `` emphasis.
pub fn first_line(msg: &str) -> Option<String> {
    msg.lines()
        .map(str::trim)
        .filter(|l| {
            !l.starts_with(crate::core::identity::DONE_SENTINEL)
                && !l.starts_with("```")
                && !l.starts_with("~~~")
        })
        .map(|l| strip_marks(l).replace("**", "").replace('`', ""))
        .find(|l| !l.trim().is_empty())
}

/// `l` without its leading markdown marks: quotes (`>`, `>>`), and headings
/// and list items (`## `, `- `, `* `, `+ `, `1. `) only when a space
/// follows the mark.
fn strip_marks(mut l: &str) -> &str {
    loop {
        if let Some(rest) = l.strip_prefix('>') {
            l = rest.trim_start();
            continue;
        }
        let hashes = l.len() - l.trim_start_matches('#').len();
        let digits = l.len() - l.trim_start_matches(|c: char| c.is_ascii_digit()).len();
        let mark = if hashes > 0 {
            hashes
        } else if l.starts_with(['-', '*', '+']) {
            1
        } else if digits > 0 && l[digits..].starts_with(['.', ')']) {
            digits + 1
        } else {
            return l;
        };
        match l.get(mark..) {
            Some(rest) if rest.starts_with(' ') => l = rest.trim_start(),
            _ => return l,
        }
    }
}

// ----- sounds ----------------------------------------------------------------

/// File types looked at as sounds.
pub const SOUND_EXTS: [&str; 6] = ["oga", "ogg", "wav", "flac", "opus", "mp3"];

/// A sound found on this system.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sound {
    /// What `[notify] sound` names it by (the file name without extension).
    pub name: String,
    pub path: PathBuf,
}

/// Where sounds are looked for, in order: `<config dir>/sounds/`, then
/// `<dir>/sounds/<theme>/stereo/` of each XDG data dir (`$XDG_DATA_HOME`,
/// then `$XDG_DATA_DIRS`), freedesktop's theme first.
pub fn sound_dirs(config_dir: &Path) -> Vec<PathBuf> {
    sound_dirs_with(config_dir, &|k| std::env::var(k).ok())
}

fn sound_dirs_with(config_dir: &Path, env: &dyn Fn(&str) -> Option<String>) -> Vec<PathBuf> {
    let get = |k: &str| env(k).filter(|v| !v.is_empty());
    let mut data_dirs: Vec<PathBuf> = Vec::new();
    match get("XDG_DATA_HOME").map(PathBuf::from) {
        Some(d) if d.is_absolute() => data_dirs.push(d),
        _ => {
            if let Some(h) = get("HOME") {
                data_dirs.push(PathBuf::from(h).join(".local/share"));
            }
        }
    }
    let system = get("XDG_DATA_DIRS").unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    data_dirs.extend(
        system
            .split(':')
            .map(PathBuf::from)
            .filter(|d| d.is_absolute()),
    );
    let mut out = vec![config_dir.join("sounds")];
    for d in data_dirs {
        let root = d.join("sounds");
        let Ok(rd) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut themes: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter(|e| e.path().join("stereo").is_dir())
            .filter_map(|e| e.file_name().to_str().map(str::to_string))
            .collect();
        themes.sort_by_key(|t| (t != "freedesktop", t.clone()));
        out.extend(themes.iter().map(|t| root.join(t).join("stereo")));
    }
    out.dedup();
    out
}

/// Every sound in `dirs` by name (the first file of a name wins), sorted
/// by name.
pub fn list_sounds_in(dirs: &[PathBuf]) -> Vec<Sound> {
    let mut out: Vec<Sound> = Vec::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd.filter_map(|e| e.ok()).map(|e| e.path()).collect();
        files.sort();
        for path in files {
            let (Some(stem), Some(ext)) = (
                path.file_stem().and_then(|s| s.to_str()),
                path.extension().and_then(|s| s.to_str()),
            ) else {
                continue;
            };
            if !SOUND_EXTS.iter().any(|e| e.eq_ignore_ascii_case(ext)) || !path.is_file() {
                continue;
            }
            if out.iter().all(|s| s.name != stem) {
                out.push(Sound {
                    name: stem.to_string(),
                    path,
                });
            }
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// The sounds `[notify] sound` can name.
pub fn list_sounds(config_dir: &Path) -> Vec<Sound> {
    list_sounds_in(&sound_dirs(config_dir))
}

/// Whether a sound spec is a file rather than a name: a path, or a file
/// name with a sound extension (`ding.wav`).
fn is_path(spec: &str) -> bool {
    spec.contains('/')
        || spec.starts_with('~')
        || Path::new(spec)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| SOUND_EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)))
}

/// The file a sound spec means: a path (a leading `~` is expanded; a
/// relative one is taken from the config dir, never from the current
/// directory, which differs between a hook and a terminal), or a name from
/// [`list_sounds`] (the very file it lists).
pub fn resolve_sound(spec: &str, config_dir: &Path) -> Result<PathBuf, String> {
    resolve_sound_in(
        spec,
        &sound_dirs(config_dir),
        config_dir,
        util::home_dir().as_deref(),
    )
}

fn resolve_sound_in(
    spec: &str,
    dirs: &[PathBuf],
    config_dir: &Path,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let spec = spec.trim();
    if is_path(spec) {
        let p = config_dir.join(util::expand_tilde(spec, home));
        return if p.is_file() {
            Ok(p)
        } else {
            Err(format!("sound file {} not found", p.display()))
        };
    }
    list_sounds_in(dirs)
        .into_iter()
        .find(|s| s.name == spec)
        .map(|s| s.path)
        .ok_or_else(|| format!("unknown sound '{spec}' (`agent-swarm notify sounds` lists them)"))
}

/// Players tried in order when `[notify] player` is empty, with the
/// arguments that go before the file.
const PLAYERS: [(&str, &[&str]); 6] = [
    ("pw-play", &[]),
    ("paplay", &[]),
    ("canberra-gtk-play", &["-f"]),
    ("ffplay", &["-nodisp", "-autoexit", "-loglevel", "quiet"]),
    ("mpv", &["--no-video", "--really-quiet"]),
    ("aplay", &["-q"]),
];

/// The command (before the file) that plays sounds: `[notify] player`, or
/// the first known player in PATH.
pub fn player(cfg: &NotifyConfig) -> Option<Vec<String>> {
    if !cfg.player.is_empty() {
        return Some(cfg.player.clone());
    }
    PLAYERS
        .iter()
        .find(|(p, _)| util::which(p).is_some())
        .map(|(p, args)| {
            std::iter::once(*p)
                .chain(args.iter().copied())
                .map(str::to_string)
                .collect()
        })
}

fn spawn_quiet(argv: &[String]) -> std::io::Result<Child> {
    let (prog, args) = argv
        .split_first()
        .ok_or_else(|| std::io::Error::other("empty command"))?;
    Command::new(prog)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn spawn_error(prog: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("{prog} not found")
    } else {
        format!("{prog}: {e}")
    }
}

/// Start playing a sound spec (does not wait).
pub fn start_sound(cfg: &NotifyConfig, config_dir: &Path, spec: &str) -> Result<Child, String> {
    let path = resolve_sound(spec, config_dir)?;
    let mut argv = player(cfg).ok_or_else(|| {
        "no sound player found (install pipewire's pw-play or paplay, or set [notify] player)"
            .to_string()
    })?;
    argv.push(path.to_string_lossy().into_owned());
    spawn_quiet(&argv).map_err(|e| spawn_error(&argv[0], &e))
}

// ----- popups ----------------------------------------------------------------

/// The program that shows desktop notifications.
pub const NOTIFY_SEND: &str = "notify-send";

/// Text for a notification body: most notification daemons read it as
/// markup.
fn escape_markup(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// One notification to deliver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub event: NotifyEvent,
    pub session_id: String,
    /// `group/title`, or the title of an ungrouped session.
    pub name: String,
    pub text: String,
}

impl Delivery {
    /// The popup's title: `api finished`, `work/api needs input`.
    pub fn summary(&self) -> String {
        format!("{} {}", self.name, self.event.verb())
    }
}

/// The `notify-send` command line for a delivery.
pub fn popup_argv(cfg: &NotifyConfig, d: &Delivery) -> Vec<String> {
    vec![
        NOTIFY_SEND.to_string(),
        "--app-name=agent-swarm".to_string(),
        "--urgency=normal".to_string(),
        format!("--expire-time={}", cfg.timeout_ms),
        format!("--icon={}", d.event.icon()),
        // daemons that know the hint replace the previous popup of the
        // same session instead of stacking them
        format!(
            "--hint=string:x-canonical-private-synchronous:agent-swarm-{}",
            d.session_id
        ),
        "--".to_string(),
        d.summary(),
        escape_markup(&d.text),
    ]
}

/// What [`start`] started, and what it could not.
#[derive(Debug, Default)]
pub struct Started {
    pub children: Vec<(String, Child)>,
    pub problems: Vec<String>,
}

/// Start the sound and the popup `cfg` asks for (does not wait for them).
pub fn start(cfg: &NotifyConfig, config_dir: &Path, d: &Delivery) -> Started {
    let mut s = Started::default();
    if let Some(spec) = cfg.sound_for(d.event) {
        match start_sound(cfg, config_dir, spec) {
            Ok(c) => s.children.push(("sound player".into(), c)),
            Err(e) => s.problems.push(e),
        }
    }
    if cfg.desktop {
        match spawn_quiet(&popup_argv(cfg, d)) {
            Ok(c) => s.children.push((NOTIFY_SEND.into(), c)),
            Err(e) => s.problems.push(spawn_error(NOTIFY_SEND, &e)),
        }
    }
    s
}

/// Longest a deliverer waits for its sound and popup.
pub const DELIVER_TIMEOUT: Duration = Duration::from_secs(30);

/// Wait for started children (killing any still running after `timeout`);
/// the ones that failed.
pub fn wait(children: Vec<(String, Child)>, timeout: Duration) -> Vec<String> {
    let deadline = Instant::now() + timeout;
    let mut problems = Vec::new();
    for (what, mut c) in children {
        loop {
            match c.try_wait() {
                Ok(Some(st)) if st.success() => break,
                Ok(Some(st)) => {
                    problems.push(format!("{what} failed ({st})"));
                    break;
                }
                Ok(None) if Instant::now() >= deadline => {
                    let _ = c.kill();
                    let _ = c.wait();
                    problems.push(format!("{what} still running after {timeout:?}; killed"));
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => {
                    problems.push(format!("{what}: {e}"));
                    break;
                }
            }
        }
    }
    problems
}

/// Wait for started children on a thread of their own (a long-running
/// process must not leave zombies behind).
pub fn reap(children: Vec<(String, Child)>) {
    if children.is_empty() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("notify-reap".into())
        .spawn(move || {
            for p in wait(children, DELIVER_TIMEOUT) {
                log::warn!("notify: {p}");
            }
        });
    if let Err(e) = spawned {
        log::warn!("notify: cannot wait for the sound/popup: {e}");
    }
}

/// `agent-swarm notify deliver`: nothing for a session a terminal is
/// attached to (unless `when_attached`), else the sound and the popup,
/// waited for. Returns the problems.
pub fn deliver(
    cfg: &NotifyConfig,
    config_dir: &Path,
    attached: impl FnOnce() -> bool,
    d: &Delivery,
) -> Vec<String> {
    if !cfg.wants(d.event) {
        return Vec::new();
    }
    if !cfg.when_attached && attached() {
        log::debug!(
            "notify: {} {} skipped: a terminal is attached to it",
            d.name,
            d.event
        );
        return Vec::new();
    }
    let s = start(cfg, config_dir, d);
    let mut problems = s.problems;
    problems.extend(wait(s.children, DELIVER_TIMEOUT));
    problems
}

/// Whether a terminal is attached to the tmux session `name` (false when
/// tmux cannot tell).
pub fn attached(tmux: &Tmux, name: &str) -> bool {
    match tmux.session_attached(name) {
        Ok(a) => a,
        Err(e) => {
            log::debug!("notify: cannot tell whether {name} is attached: {e}");
            false
        }
    }
}

// ----- from a hook -------------------------------------------------------------

/// The session a hook's notice is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Subject {
    pub session_id: String,
    pub title: String,
    pub group: Option<String>,
    pub tmux_name: String,
}

impl Subject {
    /// `group/title`, or the title of an ungrouped session.
    pub fn name(&self) -> String {
        match &self.group {
            Some(g) => format!("{g}/{}", self.title),
            None => self.title.clone(),
        }
    }
}

/// The `notify deliver` arguments for a notice (values in `--opt=value`
/// form: a title or a text may start with `-`).
pub fn deliver_args(subject: &Subject, notice: &Notice) -> Vec<String> {
    vec![
        "notify".into(),
        "deliver".into(),
        format!("--event={}", notice.event),
        format!("--session={}", subject.session_id),
        format!("--name={}", subject.name()),
        format!("--tmux={}", subject.tmux_name),
        format!("--text={}", notice.text),
    ]
    .into_iter()
    // (an argument cannot hold a NUL: the spawn would fail)
    .map(|a| a.replace('\0', ""))
    .collect()
}

/// After a hook committed a notice: when `[notify]` wants its event, start
/// the deliverer detached and return at once. Never fails (a config that
/// does not load means no notification; it is logged).
pub fn after_hook(config_file: &Path, exe: &Path, subject: &Subject, notice: &Notice) {
    let cfg = match Config::load(config_file) {
        Ok(c) => c.notify,
        Err(e) => {
            log::debug!("notify: config not loaded: {e}");
            return;
        }
    };
    if !cfg.wants(notice.event) {
        return;
    }
    use std::os::unix::process::CommandExt;
    let spawned = Command::new(exe)
        .args(deliver_args(subject, notice))
        .stdin(Stdio::null())
        // Claude waits for the hook's output to close: never hand it on
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // a Ctrl-C in the pane must not cut the sound short
        .process_group(0)
        .spawn();
    if let Err(e) = spawned {
        log::warn!("notify: cannot start {}: {e}", exe.display());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]
    use super::*;
    use crate::core::hook::{HookPayload, map_event};

    fn payload(json: &str) -> HookPayload {
        HookPayload::from_json(json.as_bytes())
    }

    fn classify_json(ev: HookEvent, json: &str, from: (Status, Option<&str>)) -> Option<Notice> {
        let o = map_event(ev, &payload(json));
        classify(ev, &o, from)
    }

    fn n(event: NotifyEvent, text: &str) -> Option<Notice> {
        Some(Notice {
            event,
            text: text.into(),
        })
    }

    #[test]
    fn a_finished_turn_is_done_with_the_first_line() {
        let msg = r###"{"last_assistant_message":"## **Fixed** the `parser`\n\nDetails..."}"###;
        assert_eq!(
            classify_json(HookEvent::Stop, msg, (Status::Running, None)),
            n(NotifyEvent::Done, "Fixed the parser")
        );
        assert_eq!(
            classify_json(HookEvent::Stop, "{}", (Status::Running, None)),
            n(NotifyEvent::Done, "turn finished")
        );
        // a turn finished after a permission prompt
        assert_eq!(
            classify_json(
                HookEvent::Stop,
                "{}",
                (Status::Waiting, Some("permission_prompt"))
            ),
            n(NotifyEvent::Done, "turn finished")
        );
    }

    #[test]
    fn a_turn_that_was_finished_already_is_not_notified_again() {
        assert_eq!(
            classify_json(
                HookEvent::Stop,
                "{}",
                (Status::Waiting, Some(DETAIL_TURN_COMPLETE))
            ),
            None
        );
    }

    #[test]
    fn the_completion_summary_beats_the_first_line() {
        let msg = r#"{"last_assistant_message":"All good.\n===AGENT_SWARM_DONE=== status=ok summary=tests green"}"#;
        assert_eq!(
            classify_json(HookEvent::Stop, msg, (Status::Running, None)),
            n(NotifyEvent::Done, "tests green")
        );
        let msg =
            r#"{"last_assistant_message":"===AGENT_SWARM_DONE=== status=fail summary=no build"}"#;
        assert_eq!(
            classify_json(HookEvent::Stop, msg, (Status::Running, None)),
            n(NotifyEvent::Done, "failed: no build")
        );
    }

    #[test]
    fn a_question_or_need_line_needs_input() {
        let msg = r#"{"last_assistant_message":"Which one?\nShould I use A or B?"}"#;
        assert_eq!(
            classify_json(HookEvent::Stop, msg, (Status::Running, None)),
            n(NotifyEvent::Input, "question: Should I use A or B?")
        );
        let msg = r#"{"last_assistant_message":"Stuck.\nNEED: the API key"}"#;
        assert_eq!(
            classify_json(HookEvent::Stop, msg, (Status::Running, None)),
            n(NotifyEvent::Input, "NEED: the API key")
        );
    }

    #[test]
    fn background_work_in_flight_is_not_done_but_a_question_asks() {
        let msg = r#"{"background_tasks":[{"type":"subagent","status":"running"}]}"#;
        assert_eq!(
            classify_json(HookEvent::Stop, msg, (Status::Running, None)),
            None
        );
        let msg = r#"{"background_tasks":[{"type":"shell","status":"running"}],"last_assistant_message":"Server is up.\nNEED: which DB?"}"#;
        assert_eq!(
            classify_json(HookEvent::Stop, msg, (Status::Running, None)),
            n(NotifyEvent::Input, "NEED: which DB?")
        );
    }

    #[test]
    fn a_permission_prompt_needs_input_once() {
        let req = r#"{"tool_name":"Bash"}"#;
        assert_eq!(
            classify_json(HookEvent::PermissionRequest, req, (Status::Running, None)),
            n(NotifyEvent::Input, "permission to use Bash")
        );
        let note = r#"{"notification_type":"permission_prompt","message":"Claude needs your permission to use Bash"}"#;
        assert_eq!(
            classify_json(HookEvent::Notification, note, (Status::Running, None)),
            n(
                NotifyEvent::Input,
                "Claude needs your permission to use Bash"
            )
        );
        // the Notification that follows the PermissionRequest
        assert_eq!(
            classify_json(
                HookEvent::Notification,
                note,
                (Status::Waiting, Some("permission_prompt: Bash"))
            ),
            None
        );
        // a background subagent asking while the main agent is done
        assert_eq!(
            classify_json(
                HookEvent::PermissionRequest,
                req,
                (Status::Waiting, Some(DETAIL_TURN_COMPLETE))
            ),
            n(NotifyEvent::Input, "permission to use Bash")
        );
        // other notifications change nothing
        let idle = r#"{"notification_type":"idle_prompt","message":"waiting"}"#;
        assert_eq!(
            classify_json(HookEvent::Notification, idle, (Status::Running, None)),
            None
        );
    }

    #[test]
    fn an_api_error_is_an_error() {
        assert_eq!(
            classify_json(
                HookEvent::StopFailure,
                r#"{"error":"rate_limit"}"#,
                (Status::Running, None)
            ),
            n(NotifyEvent::Error, "API error: rate_limit")
        );
        assert_eq!(
            classify_json(
                HookEvent::StopFailure,
                r#"{"error":"rate_limit"}"#,
                (Status::Error, Some("api error: rate_limit"))
            ),
            None
        );
    }

    #[test]
    fn running_and_idle_are_not_notified() {
        for ev in [
            HookEvent::UserPromptSubmit,
            HookEvent::PreToolUse,
            HookEvent::SessionStart,
            HookEvent::SessionEnd,
        ] {
            assert_eq!(classify_json(ev, "{}", (Status::Waiting, None)), None);
        }
    }

    #[test]
    fn long_texts_are_cut() {
        let long = "x".repeat(1000);
        let msg = format!(r#"{{"last_assistant_message":"{long}"}}"#);
        let got = classify_json(HookEvent::Stop, &msg, (Status::Running, None)).unwrap();
        assert!(got.text.chars().count() <= TEXT_MAX);
    }

    #[test]
    fn events_parse_and_print() {
        for e in NotifyEvent::ALL {
            assert_eq!(NotifyEvent::parse(e.as_str()), Some(e));
        }
        assert_eq!(NotifyEvent::parse(" Input "), Some(NotifyEvent::Input));
        assert_eq!(NotifyEvent::parse("nope"), None);
    }

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, b"x").unwrap();
    }

    #[test]
    fn sounds_are_found_by_name_own_ones_first() {
        let t = tempfile::tempdir().unwrap();
        let cfg = t.path().join("config");
        let home = t.path().join("home");
        let sys = t.path().join("sys");
        touch(&cfg.join("sounds/mine.wav"));
        touch(&cfg.join("sounds/bell.ogg"));
        touch(&cfg.join("sounds/notes.txt"));
        touch(&sys.join("sounds/freedesktop/stereo/bell.oga"));
        touch(&sys.join("sounds/freedesktop/stereo/complete.oga"));
        touch(&sys.join("sounds/alpha/stereo/complete.wav"));
        touch(&sys.join("sounds/alpha/stereo/zing.flac"));
        touch(&sys.join("sounds/alsa/Front_Center.wav"));
        let env = |k: &str| match k {
            "HOME" => Some(home.to_string_lossy().into_owned()),
            "XDG_DATA_DIRS" => Some(format!("relative:{}", sys.display())),
            _ => None,
        };
        let dirs = sound_dirs_with(&cfg, &env);
        assert_eq!(
            dirs,
            vec![
                cfg.join("sounds"),
                sys.join("sounds/freedesktop/stereo"),
                sys.join("sounds/alpha/stereo"),
            ]
        );
        let sounds = list_sounds_in(&dirs);
        let names: Vec<&str> = sounds.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["bell", "complete", "mine", "zing"]);
        // the config dir's own file wins; freedesktop beats other themes
        assert_eq!(sounds[0].path, cfg.join("sounds/bell.ogg"));
        assert_eq!(
            sounds[1].path,
            sys.join("sounds/freedesktop/stereo/complete.oga")
        );

        assert_eq!(
            resolve_sound_in("complete", &dirs, &cfg, Some(&home)).unwrap(),
            sys.join("sounds/freedesktop/stereo/complete.oga")
        );
        let err = resolve_sound_in("nope", &dirs, &cfg, Some(&home)).unwrap_err();
        assert!(err.contains("unknown sound 'nope'"), "{err}");
        // paths, with ~
        touch(&home.join("ding.wav"));
        assert_eq!(
            resolve_sound_in("~/ding.wav", &dirs, &cfg, Some(&home)).unwrap(),
            home.join("ding.wav")
        );
        let err = resolve_sound_in("/no/such.wav", &dirs, &cfg, Some(&home)).unwrap_err();
        assert!(err.contains("not found"), "{err}");
        // a relative path is the config dir's, whatever the cwd; so is a
        // file name with a sound extension
        assert_eq!(
            resolve_sound_in("sounds/mine.wav", &dirs, &cfg, Some(&home)).unwrap(),
            cfg.join("sounds/mine.wav")
        );
        touch(&cfg.join("ding.WAV"));
        assert_eq!(
            resolve_sound_in("ding.WAV", &dirs, &cfg, Some(&home)).unwrap(),
            cfg.join("ding.WAV")
        );
        let err = resolve_sound_in("mine.wav", &dirs, &cfg, Some(&home)).unwrap_err();
        assert!(err.contains("not found"), "{err}");
        // a name plays the file the listing shows, also when one directory
        // has it in two formats
        touch(&sys.join("sounds/freedesktop/stereo/complete.flac"));
        let listed = list_sounds_in(&dirs)
            .into_iter()
            .find(|s| s.name == "complete")
            .unwrap()
            .path;
        assert_eq!(listed, sys.join("sounds/freedesktop/stereo/complete.flac"));
        assert_eq!(
            resolve_sound_in("complete", &dirs, &cfg, Some(&home)).unwrap(),
            listed
        );
    }

    #[test]
    fn first_lines_lose_markdown_marks_only() {
        for (msg, want) in [
            ("## **Fixed** the `parser`", "Fixed the parser"),
            ("--verbose flag added", "--verbose flag added"),
            ("- item one", "item one"),
            ("* star item", "star item"),
            ("1. first step", "first step"),
            ("> quoted text", "quoted text"),
            (">> nested quote", "nested quote"),
            ("#123 is fixed", "#123 is fixed"),
            ("*emphasis* stays", "*emphasis* stays"),
            ("```rust\nlet x = 1;\n```", "let x = 1;"),
            ("\n\n  \nlate start", "late start"),
            ("===AGENT_SWARM_DONE=== status=ok summary=x", ""),
        ] {
            assert_eq!(first_line(msg).unwrap_or_default(), want, "{msg:?}");
        }
    }

    #[test]
    fn xdg_data_home_replaces_the_home_default() {
        let t = tempfile::tempdir().unwrap();
        let data = t.path().join("data");
        touch(&data.join("sounds/x/stereo/a.oga"));
        let env = |k: &str| match k {
            "XDG_DATA_HOME" => Some(data.to_string_lossy().into_owned()),
            "XDG_DATA_DIRS" => Some(String::new()),
            "HOME" => Some("/nonexistent-home".into()),
            _ => None,
        };
        let dirs = sound_dirs_with(Path::new("/nonexistent-config"), &env);
        assert!(dirs.contains(&data.join("sounds/x/stereo")), "{dirs:?}");
    }

    #[test]
    fn sound_choice_per_event() {
        let mut c = NotifyConfig::default();
        assert!(c.is_off());
        c.sound = "complete".into();
        assert_eq!(c.sound_for(NotifyEvent::Done), Some("complete"));
        assert_eq!(c.sound_for(NotifyEvent::Input), Some("complete"));
        c.input_sound = Some("bell".into());
        assert_eq!(c.sound_for(NotifyEvent::Input), Some("bell"));
        assert_eq!(c.sound_for(NotifyEvent::Error), Some("bell"));
        c.input_sound = Some(String::new());
        assert_eq!(c.sound_for(NotifyEvent::Input), None);
        assert!(c.wants(NotifyEvent::Done));
        assert!(!c.wants(NotifyEvent::Input));
        c.desktop = true;
        assert!(c.wants(NotifyEvent::Input));
        c.events = vec![NotifyEvent::Input];
        assert!(!c.wants(NotifyEvent::Done));
        assert!(c.wants(NotifyEvent::Input));
    }

    #[test]
    fn the_popup_command() {
        let cfg = NotifyConfig {
            timeout_ms: 3000,
            ..NotifyConfig::default()
        };
        let d = Delivery {
            event: NotifyEvent::Input,
            session_id: "sid".into(),
            name: "work/-api".into(),
            text: "use <b> & co".into(),
        };
        assert_eq!(
            popup_argv(&cfg, &d),
            [
                "notify-send",
                "--app-name=agent-swarm",
                "--urgency=normal",
                "--expire-time=3000",
                "--icon=dialog-question",
                "--hint=string:x-canonical-private-synchronous:agent-swarm-sid",
                "--",
                "work/-api needs input",
                "use &lt;b&gt; &amp; co",
            ]
        );
    }

    #[test]
    fn deliver_args_keep_leading_dashes_as_values() {
        let s = Subject {
            session_id: "sid".into(),
            title: "-t".into(),
            group: None,
            tmux_name: "as-sid".into(),
        };
        let notice = Notice {
            event: NotifyEvent::Done,
            text: "-- all done".into(),
        };
        assert_eq!(
            deliver_args(&s, &notice),
            [
                "notify",
                "deliver",
                "--event=done",
                "--session=sid",
                "--name=-t",
                "--tmux=as-sid",
                "--text=-- all done",
            ]
        );
        let grouped = Subject {
            group: Some("g".into()),
            ..s
        };
        assert_eq!(grouped.name(), "g/-t");
        let nul = Notice {
            event: NotifyEvent::Done,
            text: "a\0b".into(),
        };
        assert_eq!(deliver_args(&grouped, &nul)[6], "--text=ab");
    }

    #[test]
    fn deliver_skips_attached_sessions_and_unwanted_events() {
        let t = tempfile::tempdir().unwrap();
        let out = t.path().join("played");
        let script = t.path().join("player.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho \"$1\" >> {}\n", out.display()),
        )
        .unwrap();
        let sound = t.path().join("s.wav");
        touch(&sound);
        let mut cfg = NotifyConfig {
            sound: sound.to_string_lossy().into_owned(),
            player: vec!["/bin/sh".into(), script.to_string_lossy().into_owned()],
            ..NotifyConfig::default()
        };
        let d = Delivery {
            event: NotifyEvent::Done,
            session_id: "sid".into(),
            name: "api".into(),
            text: "done".into(),
        };
        let played = || std::fs::read_to_string(&out).unwrap_or_default();
        assert!(deliver(&cfg, t.path(), || true, &d).is_empty());
        assert_eq!(played(), "");
        assert!(deliver(&cfg, t.path(), || false, &d).is_empty());
        assert_eq!(played(), format!("{}\n", sound.display()));
        cfg.when_attached = true;
        assert!(deliver(&cfg, t.path(), || true, &d).is_empty());
        assert_eq!(played().lines().count(), 2);
        cfg.events = vec![NotifyEvent::Input];
        assert!(deliver(&cfg, t.path(), || false, &d).is_empty());
        assert_eq!(played().lines().count(), 2);
    }

    #[test]
    fn problems_are_reported() {
        let t = tempfile::tempdir().unwrap();
        let cfg = NotifyConfig {
            sound: "no-such-sound-anywhere".into(),
            player: vec!["/bin/true".into()],
            ..NotifyConfig::default()
        };
        let d = Delivery {
            event: NotifyEvent::Done,
            session_id: "sid".into(),
            name: "api".into(),
            text: "x".into(),
        };
        let p = deliver(&cfg, t.path(), || false, &d);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("unknown sound"), "{p:?}");
        let sound = t.path().join("s.wav");
        touch(&sound);
        let cfg = NotifyConfig {
            sound: sound.to_string_lossy().into_owned(),
            player: vec!["/bin/false".into()],
            ..NotifyConfig::default()
        };
        let p = deliver(&cfg, t.path(), || false, &d);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("sound player failed"), "{p:?}");
        let cfg = NotifyConfig {
            player: vec!["/no/such/player".into()],
            ..cfg
        };
        let p = deliver(&cfg, t.path(), || false, &d);
        assert!(p[0].contains("/no/such/player not found"), "{p:?}");
    }
}
