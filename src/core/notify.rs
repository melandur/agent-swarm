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
//! Sounds are named after their files: [`list_sounds`] finds your own in
//! `<config dir>/sounds/` and adds the ones agent-swarm comes with
//! ([`BUNDLED_SOUNDS`], written to `<data dir>/sounds/` when played). A
//! sound can also be a path. The popup shows agent-swarm's logo
//! ([`ICON_PNG`], written to `<data dir>/icon.png`).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::core::config::{Config, NotifyConfig};
use crate::core::hook::{DETAIL_TURN_COMPLETE, HookEvent, HookOutcome, KIND_URGENT};
use crate::core::model::Status;
use crate::core::paths::Paths;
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

/// `(name, bytes of assets/sounds/<name>.oga)` for each name.
macro_rules! bundled_sounds {
    ($($name:literal),* $(,)?) => {
        [$(($name, include_bytes!(concat!("../../assets/sounds/", $name, ".oga")) as &[u8])),*]
    };
}

/// The sounds agent-swarm comes with, by name: its own, synthesized for it
/// (`assets/sounds/generate.py`: bubble, chime, ding, doorbell, error,
/// glass, harp, knock, marimba, pop, sparkle, success), and Aarni
/// Koskela's notification tones from akx/Notifications (CC0; imported and
/// levelled to match by `assets/sounds/akx.sh`, see `assets/sounds/CREDITS`).
/// Built into the binary and written to `<data dir>/sounds/<name>.oga`
/// when played.
pub const BUNDLED_SOUNDS: &[(&str, &[u8])] = &bundled_sounds![
    "alarmed",
    "beeper",
    "belligerent",
    "bubble",
    "calm",
    "chime",
    "chord",
    "chord2",
    "chord2-rev",
    "cloud",
    "ding",
    "doorbell",
    "doorbell2",
    "enharpment",
    "error",
    "flit-flute",
    "glass",
    "glass2",
    "glisten",
    "glitch",
    "harp",
    "information-bell",
    "information-block",
    "jinja",
    "jinja2",
    "knock",
    "koto",
    "marimba",
    "modular",
    "newsflash",
    "newsflash-bright",
    "pizzabox",
    "polite",
    "ponderous",
    "pop",
    "reverie",
    "sharp",
    "sonar",
    "sparkle",
    "success",
    "taptap",
    "tech",
    "unphased",
    "unstrung",
    "wahsup",
    "whistleronic",
    "whistleronic-down",
    "woodblock",
];

/// A sound `[notify] sound` can name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Sound {
    /// Its name (the file name without extension).
    pub name: String,
    /// The file played: your own, or where a bundled one is written when
    /// it is played.
    pub path: PathBuf,
    /// One of [`BUNDLED_SOUNDS`] (not a file of yours).
    pub builtin: bool,
}

/// Where your own sounds go: `<config dir>/sounds/`.
pub fn own_sounds_dir(config_dir: &Path) -> PathBuf {
    config_dir.join("sounds")
}

/// Every sound by name, sorted: the files in `<config dir>/sounds/`, then
/// the bundled ones (an own file named like one replaces it). Writes
/// nothing.
pub fn list_sounds(paths: &Paths) -> Vec<Sound> {
    list_sounds_in(&paths.config_dir, &paths.data_dir)
}

fn list_sounds_in(config_dir: &Path, data_dir: &Path) -> Vec<Sound> {
    let mut out: Vec<Sound> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(own_sounds_dir(config_dir)) {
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
                    builtin: false,
                });
            }
        }
    }
    for &(name, _) in BUNDLED_SOUNDS {
        if out.iter().all(|s| s.name != name) {
            out.push(Sound {
                name: name.to_string(),
                path: data_dir.join("sounds").join(format!("{name}.oga")),
                builtin: true,
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// `bytes` at `path`, unless the file holds them already. Written to a
/// temporary file and renamed into place: a player started meanwhile (by
/// another session's deliverer) never reads half a file.
fn install(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if std::fs::read(path).is_ok_and(|b| b == bytes) {
        return Ok(());
    }
    util::write_atomic(path, bytes).map_err(|e| format!("cannot write {}: {e}", path.display()))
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

/// The sound a spec means, without writing anything: a path (a leading `~`
/// is expanded; a relative one is taken from the config dir, never from
/// the current directory, which differs between a hook and a terminal), or
/// a name from [`list_sounds`].
pub fn find_sound(spec: &str, paths: &Paths) -> Result<Sound, String> {
    find_sound_in(
        spec,
        &paths.config_dir,
        &paths.data_dir,
        util::home_dir().as_deref(),
    )
}

fn find_sound_in(
    spec: &str,
    config_dir: &Path,
    data_dir: &Path,
    home: Option<&Path>,
) -> Result<Sound, String> {
    let spec = spec.trim();
    if is_path(spec) {
        let p = config_dir.join(util::expand_tilde(spec, home));
        return if p.is_file() {
            Ok(Sound {
                name: spec.to_string(),
                path: p,
                builtin: false,
            })
        } else {
            Err(format!("sound file {} not found", p.display()))
        };
    }
    list_sounds_in(config_dir, data_dir)
        .into_iter()
        .find(|s| s.name == spec)
        .ok_or_else(|| format!("unknown sound '{spec}' (`agent-swarm notify sounds` lists them)"))
}

/// The file to play for a sound spec ([`find_sound`]); a bundled sound is
/// written to the data dir first (and rewritten when this build's differs;
/// a copy that cannot be rewritten is played as it is).
pub fn resolve_sound(spec: &str, paths: &Paths) -> Result<PathBuf, String> {
    let sound = find_sound(spec, paths)?;
    if sound.builtin {
        if let Some((_, bytes)) = BUNDLED_SOUNDS.iter().find(|(n, _)| *n == sound.name) {
            if let Err(e) = install(&sound.path, bytes) {
                // an older build's copy still plays
                if !sound.path.is_file() {
                    return Err(e);
                }
                log::warn!("notify: {e}; playing the copy there");
            }
        }
    }
    Ok(sound.path)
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

/// The options that play a sound at `percent` (`[notify] volume`) with a
/// player known by its program's file name, to go right after the program
/// (before `canberra-gtk-play`'s `-f`, before your own arguments); `None`:
/// a player without a volume option agent-swarm knows (`aplay`, your
/// own). The percent is a desktop volume slider's, cubic like
/// PulseAudio's, PipeWire's and mpv's (50 % is an eighth of the amplitude,
/// -18 dB), whatever scale the player's own option has.
pub fn volume_args(program: &str, percent: u32) -> Option<Vec<String>> {
    let percent = percent.clamp(1, 100);
    let v = f64::from(percent) / 100.0;
    let gain = v.powi(3); // the amplitude's factor
    let name = Path::new(program).file_name()?.to_str()?;
    Some(match name {
        // a linear factor
        "pw-play" | "pw-cat" => vec![format!("--volume={gain:.4}")],
        // PulseAudio's cubic volume, 65536 = 100 %
        "paplay" => vec![format!("--volume={:.0}", (v * 65536.0).round())],
        // dB
        "canberra-gtk-play" => vec![format!("--volume={:.1}", 20.0 * gain.log10())],
        // cubic, 100 = as is
        "mpv" => vec![format!("--volume={percent}")],
        // linear, in whole percent
        "ffplay" => vec![
            "-volume".into(),
            format!("{:.0}", (gain * 100.0).round().max(1.0)),
        ],
        _ => return None,
    })
}

/// The command line that plays `file`: the player, at `[notify] volume`
/// when it is below 100 and the player has a volume option.
pub fn sound_argv(cfg: &NotifyConfig, file: &Path) -> Result<Vec<String>, String> {
    let mut argv = player(cfg).ok_or_else(|| {
        "no sound player found (install pipewire's pw-play or paplay, or set [notify] player)"
            .to_string()
    })?;
    if cfg.volume < 100 {
        if let Some(v) = volume_args(&argv[0], cfg.volume) {
            argv.splice(1..1, v);
        }
    }
    argv.push(file.to_string_lossy().into_owned());
    Ok(argv)
}

/// Start playing a sound spec (does not wait).
pub fn start_sound(cfg: &NotifyConfig, paths: &Paths, spec: &str) -> Result<Child, String> {
    let argv = sound_argv(cfg, &resolve_sound(spec, paths)?)?;
    spawn_quiet(&argv).map_err(|e| spawn_error(&argv[0], &e))
}

// ----- popups ----------------------------------------------------------------

/// The program that shows desktop notifications.
pub const NOTIFY_SEND: &str = "notify-send";

/// agent-swarm's logo, the header's "● ● ○" (`assets/icon.svg`): the
/// popup's icon.
pub const ICON_PNG: &[u8] = include_bytes!("../../assets/icon.png");

/// The popup's icon: the logo, written to `<data dir>/icon.png` (a daemon
/// takes an icon file, not its bytes); the event's theme icon when it
/// cannot be written.
pub fn popup_icon(paths: &Paths, event: NotifyEvent) -> String {
    let p = paths.data_dir.join("icon.png");
    match install(&p, ICON_PNG) {
        Ok(()) => p.to_string_lossy().into_owned(),
        Err(e) => {
            log::warn!("notify: {e}");
            event.icon().to_string()
        }
    }
}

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

/// The `notify-send` command line for a delivery, with `icon` (a file or
/// a theme icon's name).
pub fn popup_argv(cfg: &NotifyConfig, d: &Delivery, icon: &str) -> Vec<String> {
    vec![
        NOTIFY_SEND.to_string(),
        "--app-name=agent-swarm".to_string(),
        "--urgency=normal".to_string(),
        format!("--expire-time={}", cfg.timeout_ms),
        format!("--icon={icon}"),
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

/// What [`wait`] calls the sound player.
pub const SOUND_PLAYER: &str = "sound player";

impl Started {
    /// Take the sound player out of the children (the TUI keeps it, to
    /// stop it when the next sound plays).
    pub fn take_sound(&mut self) -> Option<Child> {
        let i = self.children.iter().position(|(w, _)| w == SOUND_PLAYER)?;
        Some(self.children.remove(i).1)
    }
}

/// Start the sound and the popup `cfg` asks for (does not wait for them).
pub fn start(cfg: &NotifyConfig, paths: &Paths, d: &Delivery) -> Started {
    let mut s = Started::default();
    if let Some(spec) = cfg.sound_for(d.event) {
        match start_sound(cfg, paths, spec) {
            Ok(c) => s.children.push((SOUND_PLAYER.into(), c)),
            Err(e) => s.problems.push(e),
        }
    }
    if cfg.desktop {
        match spawn_quiet(&popup_argv(cfg, d, &popup_icon(paths, d.event))) {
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
    paths: &Paths,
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
    let s = start(cfg, paths, d);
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
    fn sounds_are_own_files_and_the_bundled_ones() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        let (cfg, data) = (&paths.config_dir, &paths.data_dir);
        let home = t.path().join("home");
        touch(&cfg.join("sounds/mine.wav"));
        touch(&cfg.join("sounds/chime.ogg"));
        touch(&cfg.join("sounds/notes.txt"));
        let sounds = list_sounds_in(cfg, data);
        let mut names: Vec<&str> = BUNDLED_SOUNDS.iter().map(|(n, _)| *n).collect();
        names.push("mine");
        names.sort_unstable();
        assert_eq!(
            sounds.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(),
            names
        );
        // an own file replaces a bundled sound of its name
        let chime = sounds.iter().find(|s| s.name == "chime").unwrap();
        assert_eq!(chime.path, cfg.join("sounds/chime.ogg"));
        assert!(!chime.builtin);
        let ding = sounds.iter().find(|s| s.name == "ding").unwrap();
        assert_eq!(ding.path, data.join("sounds/ding.oga"));
        assert!(ding.builtin);
        // listing writes nothing
        assert!(!data.exists());

        let err = find_sound_in("nope", cfg, data, Some(&home)).unwrap_err();
        assert!(err.contains("unknown sound 'nope'"), "{err}");
        // paths, with ~
        touch(&home.join("ding.wav"));
        assert_eq!(
            find_sound_in("~/ding.wav", cfg, data, Some(&home))
                .unwrap()
                .path,
            home.join("ding.wav")
        );
        let err = find_sound_in("/no/such.wav", cfg, data, Some(&home)).unwrap_err();
        assert!(err.contains("not found"), "{err}");
        // a relative path is the config dir's, whatever the cwd; so is a
        // file name with a sound extension
        assert_eq!(
            find_sound_in("sounds/mine.wav", cfg, data, Some(&home))
                .unwrap()
                .path,
            cfg.join("sounds/mine.wav")
        );
        touch(&cfg.join("ding.WAV"));
        assert_eq!(
            find_sound_in("ding.WAV", cfg, data, Some(&home))
                .unwrap()
                .path,
            cfg.join("ding.WAV")
        );
        let err = find_sound_in("mine.wav", cfg, data, Some(&home)).unwrap_err();
        assert!(err.contains("not found"), "{err}");
    }

    #[test]
    fn a_bundled_sound_is_written_when_played_and_kept_current() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        let (name, bytes) = BUNDLED_SOUNDS[0];
        let p = resolve_sound(name, &paths).unwrap();
        assert_eq!(p, paths.data_dir.join(format!("sounds/{name}.oga")));
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
        // a stale or damaged copy is replaced
        std::fs::write(&p, b"old").unwrap();
        assert_eq!(resolve_sound(name, &paths).unwrap(), p);
        assert_eq!(std::fs::read(&p).unwrap(), bytes);
        // every bundled sound is a real Ogg file
        for (n, b) in BUNDLED_SOUNDS {
            assert!(b.starts_with(b"OggS") && b.len() > 1000, "{n}");
        }
    }

    #[test]
    fn a_bundled_sound_that_cannot_be_rewritten_plays_its_old_copy() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        let (name, _) = BUNDLED_SOUNDS[0];
        let p = paths.data_dir.join(format!("sounds/{name}.oga"));
        touch(&p);
        // the directory is read-only: the stale copy stays and plays
        let dir = p.parent().unwrap();
        let ro = |mode| {
            std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(mode))
                .unwrap()
        };
        ro(0o500);
        let got = resolve_sound(name, &paths);
        ro(0o700);
        if std::fs::read(&p).unwrap() == b"x" {
            assert_eq!(got.unwrap(), p);
        } // (else: running as root, the write went through)
        // nothing there and nothing writable: an error
        let file = t.path().join("file");
        touch(&file);
        let err = resolve_sound(name, &Paths::under(&file)).unwrap_err();
        assert!(err.contains("cannot write"), "{err}");
    }

    #[test]
    fn the_bundled_sounds_are_the_files_in_assets() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/sounds");
        let mut files: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "oga"))
            .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        files.sort();
        let mut names: Vec<&str> = BUNDLED_SOUNDS.iter().map(|(n, _)| *n).collect();
        names.sort_unstable();
        assert_eq!(
            files, names,
            "assets/sounds/*.oga and BUNDLED_SOUNDS differ"
        );
    }

    #[test]
    fn the_sound_player_can_be_taken_out() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        let cfg = NotifyConfig {
            sound: BUNDLED_SOUNDS[0].0.into(),
            player: vec!["/bin/true".into()],
            ..NotifyConfig::default()
        };
        let d = Delivery {
            event: NotifyEvent::Done,
            session_id: "sid".into(),
            name: "api".into(),
            text: "x".into(),
        };
        let mut s = start(&cfg, &paths, &d);
        assert!(s.problems.is_empty(), "{:?}", s.problems);
        let mut c = s.take_sound().expect("the sound player");
        assert!(c.wait().unwrap().success());
        assert!(s.children.is_empty());
        assert!(s.take_sound().is_none());
    }

    #[test]
    fn the_popup_icon_is_the_logo() {
        let t = tempfile::tempdir().unwrap();
        let paths = Paths::under(t.path());
        let icon = popup_icon(&paths, NotifyEvent::Done);
        assert_eq!(icon, paths.data_dir.join("icon.png").to_string_lossy());
        assert_eq!(std::fs::read(&icon).unwrap(), ICON_PNG);
        assert!(ICON_PNG.starts_with(b"\x89PNG"));
        // no data dir to write to: the theme's icon
        let file = t.path().join("file");
        touch(&file);
        let broken = Paths::under(&file);
        assert_eq!(popup_icon(&broken, NotifyEvent::Error), "dialog-error");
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
    fn the_volume_goes_to_the_player_on_its_scale() {
        let argv = |player: &[&str], volume| {
            let cfg = NotifyConfig {
                player: player.iter().map(|s| s.to_string()).collect(),
                volume,
                ..NotifyConfig::default()
            };
            sound_argv(&cfg, Path::new("/s/chime.oga")).unwrap()
        };
        // 100: the player as it is
        assert_eq!(argv(&["pw-play"], 100), ["pw-play", "/s/chime.oga"]);
        // 50 %: an eighth of the amplitude, on each player's own scale,
        // right after the program
        assert_eq!(
            argv(&["/usr/bin/pw-play"], 50),
            ["/usr/bin/pw-play", "--volume=0.1250", "/s/chime.oga"]
        );
        assert_eq!(
            argv(&["paplay"], 50),
            ["paplay", "--volume=32768", "/s/chime.oga"]
        );
        assert_eq!(
            argv(&["canberra-gtk-play", "-f"], 50),
            ["canberra-gtk-play", "--volume=-18.1", "-f", "/s/chime.oga"]
        );
        assert_eq!(
            argv(&["mpv", "--really-quiet"], 50),
            ["mpv", "--volume=50", "--really-quiet", "/s/chime.oga"]
        );
        assert_eq!(
            argv(&["ffplay", "-nodisp"], 50),
            ["ffplay", "-volume", "13", "-nodisp", "/s/chime.oga"]
        );
        // the quietest still plays something
        assert_eq!(volume_args("ffplay", 1).unwrap()[1], "1");
        assert_eq!(volume_args("pw-play", 0).unwrap(), ["--volume=0.0000"]);
        // no volume option known: as it is
        assert_eq!(argv(&["aplay", "-q"], 50), ["aplay", "-q", "/s/chime.oga"]);
        assert_eq!(
            argv(&["/bin/sh", "x.sh"], 50),
            ["/bin/sh", "x.sh", "/s/chime.oga"]
        );
        assert_eq!(volume_args("", 50), None);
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
            popup_argv(&cfg, &d, "/data/icon.png"),
            [
                "notify-send",
                "--app-name=agent-swarm",
                "--urgency=normal",
                "--expire-time=3000",
                "--icon=/data/icon.png",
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
        let paths = Paths::under(t.path());
        assert!(deliver(&cfg, &paths, || true, &d).is_empty());
        assert_eq!(played(), "");
        assert!(deliver(&cfg, &paths, || false, &d).is_empty());
        assert_eq!(played(), format!("{}\n", sound.display()));
        cfg.when_attached = true;
        assert!(deliver(&cfg, &paths, || true, &d).is_empty());
        assert_eq!(played().lines().count(), 2);
        cfg.events = vec![NotifyEvent::Input];
        assert!(deliver(&cfg, &paths, || false, &d).is_empty());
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
        let p = deliver(&cfg, &Paths::under(t.path()), || false, &d);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("unknown sound"), "{p:?}");
        let sound = t.path().join("s.wav");
        touch(&sound);
        let cfg = NotifyConfig {
            sound: sound.to_string_lossy().into_owned(),
            player: vec!["/bin/false".into()],
            ..NotifyConfig::default()
        };
        let p = deliver(&cfg, &Paths::under(t.path()), || false, &d);
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("sound player failed"), "{p:?}");
        let cfg = NotifyConfig {
            player: vec!["/no/such/player".into()],
            ..cfg
        };
        let p = deliver(&cfg, &Paths::under(t.path()), || false, &d);
        assert!(p[0].contains("/no/such/player not found"), "{p:?}");
    }
}
