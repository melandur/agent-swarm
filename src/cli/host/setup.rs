//! `host setup`: a machine from nothing to usable, one step at a time,
//! asking before each change. Every step looks first and only acts on
//! what is missing, so running it again finishes or repairs a setup.
//!
//! 1. **The machine**: its name here and SSH destination (asked when not
//!    given). An existing `[hosts.<name>]` is set up further.
//! 2. **Login**: a direct login that may ask nothing and takes only a
//!    host key known already ([`Ssh::probe_login`]). An unknown host key:
//!    one login that only checks it (no authentication, so no session
//!    there), in which ssh itself shows the fingerprint and asks; still
//!    unknown after it, the setup stops. No key login: the public key is
//!    put into `~/.ssh/authorized_keys` there (one login with the
//!    password, to the host key checked before; a key already there, also
//!    behind options or with another comment, is not added again). The
//!    key is a key pair's `.pub`, else the public half of a private key
//!    without one (`ssh-keygen -y`), else, when asked, a `.pub` without
//!    its private key, else one made now with `ssh-keygen` (never over a
//!    file that exists). Declined, every connect asks for the password
//!    instead. An unreachable machine or a changed host key stops the
//!    setup. None of these logins forwards the ssh-agent or X11.
//! 3. **The entry** is saved (`host add`, or a changed `bin` of an
//!    existing one): only now, so a setup that stopped before changed
//!    nothing.
//! 4. **The connection** is opened (the person may be asked once more).
//! 5. **Tools there**: the system, `tmux` (required) and `claude` on the
//!    `PATH` of commands run over ssh.
//! 6. **agent-swarm there**: found elsewhere than `bin` (and answering
//!    as agent-swarm): `bin` is set to it; missing or too old: installed
//!    (`host install`). Another version is replaced only when it is older
//!    (the default answer; a newer one is kept unless the person says
//!    otherwise). The install replaces only a file that answers as
//!    agent-swarm, and never with an older version unless the person said
//!    yes against the default ([`install::Careful`]). An install is
//!    checked once more and never repeated.
//! 7. **Groups** shown here and **connect** (`auto` or `manual`).
//! 8. **The check** (`host check`), then what to do next.
//!
//! Logins only happen with a person at a terminal (stdin and stderr). In a
//! script `--yes` takes the default answers, and a step that would need a
//! login stops the setup instead.

use std::io::{BufRead, Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};

use super::super::args::HostSetupArgs;
use super::super::output::clean;
use super::{
    CheckReport, FIND_SCRIPT, at_terminal, check_connected, check_text, group_label, install, say,
    selection_label,
};
use crate::core::api::{self, GroupSelection, Snapshot};
use crate::core::config::{
    self, Config, ConnectMode, HostConfig, HostGroups, host_name_problem, ssh_destination_problem,
};
use crate::core::paths::Paths;
use crate::core::ssh::{Remote, Ssh, SshError, classify, remote_quote};

/// The keys looked for in `~/.ssh` when `--key` is not given, in this
/// order: first a key pair (`<name>` and `<name>.pub`) of any of them,
/// then a private `<name>` without its `.pub`, then a `<name>.pub`
/// without its private key ([`find_key`]).
pub const KEY_NAMES: [&str; 5] = [
    "id_ed25519",
    "id_ed25519_sk",
    "id_ecdsa",
    "id_ecdsa_sk",
    "id_rsa",
];

/// Adds the public key on stdin to `~/.ssh/authorized_keys` there, unless
/// a line there holds that key already (its type and base64 body as two
/// words in a row, so also behind options such as `from="…"`, after tabs
/// or several blanks, with another comment, or with a CR after the body,
/// which sshd skips as it skips any blank there; a line commented out with
/// `#` does not count, as for sshd), creating both with
/// owner-only permissions. The key is written with one `printf` (one
/// write: two copies at the same time do not mix their lines), after a
/// newline when the file's last line has none, so that line stays intact.
/// Answers with a marked line, `added` or `present`; exit 2 for input that
/// is not two words or more. No single quote and no backslash (see
/// `install.rs`): it reads the same in sh and fish; the newline is made
/// with `echo`. The lines are read in a command substitution, so a shell
/// that runs a redirected loop in a subshell decides the same; its `case`
/// patterns have their opening `(`, which bash 3.2 (macOS `sh`) needs
/// there.
const KEY_SCRIPT: &str = "m=@agent-swarm-install@; umask 077; set -f; \
     mkdir -p \"$HOME/.ssh\" || exit 1; f=\"$HOME/.ssh/authorized_keys\"; \
     k=$(cat); set -- $k; [ $# -ge 2 ] || exit 2; t=$1; b=$2; \
     touch \"$f\" || exit 1; \
     p=$(while read -r l || [ -n \"$l\" ]; do case $l in (\"#\"*) ;; \
     (*) q=; for w in $l; do if [ \"$q\" = \"$t\" ]; then \
     while :; do case $w in (*[[:space:]]) w=${w%?};; (*) break;; esac; done; \
     if [ \"$w\" = \"$b\" ]; then echo y; break 2; fi; fi; q=$w; done;; \
     esac; done < \"$f\"); \
     if [ -n \"$p\" ]; then echo \"$m key present\"; exit 0; fi; \
     n=$(echo; echo x); n=${n%x}; s=; \
     if [ -s \"$f\" ] && [ -n \"$(tail -c 1 \"$f\")\" ]; then s=$n; fi; \
     printf \"%s%s%s\" \"$s\" \"$k\" \"$n\" >> \"$f\" && echo \"$m key added\"";

/// What the machine has: the system and where `tmux` and `claude` are,
/// for commands run over ssh (the `PATH` agent-swarm there will have).
const TOOLS_SCRIPT: &str = "m=@agent-swarm-install@; \
     printf \"%s system %s %s\" \"$m\" \"$(uname -s)\" \"$(uname -m)\"; echo; \
     if command -v tmux >/dev/null 2>&1; then \
     printf \"%s tmux %s\" \"$m\" \"$(tmux -V 2>/dev/null)\"; echo; fi; \
     c=$(command -v claude 2>/dev/null) && { printf \"%s claude %s\" \"$m\" \"$c\"; echo; }; \
     exit 0";

/// Number of steps, for the step headers.
const STEPS: u32 = 8;

/// First on the login that only accepts a host key: ssh asks (`ask`, also
/// when the user's ssh config says `accept-new` or `no`, which would take
/// the key without showing it; `BatchMode=no`, or it could not ask), then
/// authenticates with nothing (`none`): no password is typed there and no
/// session opens, so the other machine never gets this terminal.
const HOST_KEY_ONLY_OPTS: [&str; 6] = [
    "-o",
    "BatchMode=no",
    "-o",
    "StrictHostKeyChecking=ask",
    "-o",
    "PreferredAuthentications=none",
];

/// First on the login that puts the key there: only the host key the
/// probe found known (`StrictHostKeyChecking ask` there) is taken, so the
/// password goes to that machine and no other.
const KNOWN_HOST_KEY_OPTS: [&str; 2] = ["-o", "StrictHostKeyChecking=yes"];

/// Most output kept from either stream of a step-2 login (its answer is
/// one marked line); one that prints more is stopped.
const LOGIN_OUTPUT_MAX: usize = 64 << 10;

/// The largest public key file read (an RSA key of 16384 bits is under
/// 3 KiB).
const PUBLIC_KEY_MAX: u64 = 64 << 10;

/// The longest path taken from what the other machine found
/// ([`plausible_path`]).
const FOUND_PATH_MAX: usize = 4096;

pub fn setup(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    a: &HostSetupArgs,
    json: bool,
) -> Result<ExitCode> {
    if json {
        bail!(
            "host setup asks as it goes and has no --json; use `host add`, `host install` and \
             `host check --json` in scripts"
        );
    }
    let terminal = at_terminal();
    if !terminal && !a.yes {
        bail!(
            "host setup asks questions: run it at a terminal, or pass --yes to take the default \
             answers (it then never logs in: a connection must already be open, or the machine \
             must take a key that asks for nothing)"
        );
    }
    let stdin = std::io::stdin();
    let mut ask = Ask {
        yes: a.yes,
        input: Box::new(stdin.lock()),
    };
    let mut s = Setup {
        paths,
        ssh,
        a,
        terminal,
        problems: Vec::new(),
    };
    s.run(cfg, &mut ask)
}

/// The questions: answered from `input`, or with the default under
/// `--yes`.
pub struct Ask<'a> {
    pub yes: bool,
    pub input: Box<dyn BufRead + 'a>,
}

impl Ask<'_> {
    /// The answer line (trimmed); `None` under `--yes`. A closed input is
    /// an error (nobody answers).
    fn read(&mut self, prompt: &str) -> Result<Option<String>> {
        if self.yes {
            say(format_args!("{prompt}(--yes)"));
            return Ok(None);
        }
        print!("{prompt}");
        std::io::stdout().flush()?;
        let mut line = String::new();
        if self.input.read_line(&mut line)? == 0 {
            bail!("no answer (the input is closed)");
        }
        Ok(Some(line.trim().to_string()))
    }

    /// Yes or no; empty is `default`. Asked again after anything else.
    pub fn yes_no(&mut self, question: &str, default: bool) -> Result<bool> {
        let hint = if default { "[Y/n]" } else { "[y/N]" };
        loop {
            let Some(answer) = self.read(&format!("{question} {hint} "))? else {
                return Ok(default);
            };
            match parse_yes_no(&answer, default) {
                Some(b) => return Ok(b),
                None => say("  answer y or n"),
            }
        }
    }

    /// A line; empty is `default` (none: asked again).
    pub fn line(&mut self, question: &str, default: Option<&str>) -> Result<String> {
        let prompt = match default {
            Some(d) => format!("{question} [{d}]: "),
            None => format!("{question}: "),
        };
        loop {
            match self.read(&prompt)? {
                None => match default {
                    Some(d) => return Ok(d.to_string()),
                    None => bail!("--yes has no answer to \"{question}\"; give it as an option"),
                },
                Some(l) if l.is_empty() => {
                    if let Some(d) = default {
                        return Ok(d.to_string());
                    }
                }
                Some(l) => return Ok(l),
            }
        }
    }
}

/// `y`/`yes`/`n`/`no` in any case; empty is `default`; anything else
/// `None`.
pub fn parse_yes_no(answer: &str, default: bool) -> Option<bool> {
    match answer.trim().to_ascii_lowercase().as_str() {
        "" => Some(default),
        "y" | "yes" => Some(true),
        "n" | "no" => Some(false),
        _ => None,
    }
}

/// The groups answer: `all`, or names separated by commas, where `-` (or
/// `(ungrouped)`) is the ungrouped sessions. `None`: nothing usable.
pub fn parse_groups(answer: &str) -> Option<HostGroups> {
    let a = answer.trim();
    if a.eq_ignore_ascii_case("all") {
        return Some(HostGroups::All);
    }
    let list: Vec<String> = a
        .split(',')
        .map(str::trim)
        .filter(|g| !g.is_empty())
        .map(|g| match g {
            "-" | "(ungrouped)" => String::new(),
            g => g.to_string(),
        })
        .collect();
    if list.is_empty() {
        return None;
    }
    Some(config::normalize_host_groups(&HostGroups::List(list)))
}

/// A key of the person's in `~/.ssh` ([`find_key`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyFound {
    /// The `.pub` of a key pair (its private key is next to it).
    Public(PathBuf),
    /// A private key without its `.pub` next to it.
    PrivateOnly(PathBuf),
    /// A `.pub` without its private key: the key may be in an ssh-agent
    /// or on a security key, or it was deleted (a retired key, which must
    /// not be let in anywhere new): offered only when the person says so.
    LonePublic(PathBuf),
}

/// The key to offer from `ssh_dir`, by [`KEY_NAMES`]: the first key pair
/// (both files), else the first private key (whose `.pub` is missing),
/// else the first `.pub` (whose private key is missing).
pub fn find_key(ssh_dir: &Path) -> Option<KeyFound> {
    let file = |n: &str| Some(ssh_dir.join(n)).filter(|p| p.is_file());
    let public = |n: &&str| file(&format!("{n}.pub"));
    KEY_NAMES
        .iter()
        .find_map(|n| file(n).and(public(n)).map(KeyFound::Public))
        .or_else(|| {
            KEY_NAMES
                .iter()
                .find_map(|n| file(n).map(KeyFound::PrivateOnly))
        })
        .or_else(|| {
            KEY_NAMES
                .iter()
                .find_map(|n| public(n).map(KeyFound::LonePublic))
        })
}

/// Whether `p`, found there by [`FIND_SCRIPT`], is taken as a path to
/// offer and save as `bin`: absolute or under `~/`, at most
/// [`FOUND_PATH_MAX`] bytes, without blanks, control characters or
/// invisible ones (a zero width or a direction change, which would show
/// another path than the one saved).
pub fn plausible_path(p: &str) -> bool {
    let invisible = |c: char| {
        matches!(c,
            '\u{00AD}' | '\u{061C}' | '\u{180E}' | '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
    };
    (p.starts_with('/') || p.starts_with("~/"))
        && p.len() <= FOUND_PATH_MAX
        && !p
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || invisible(c))
}

/// How `theirs` compares with `ours` by the numbers of
/// `major.minor.patch` (a leading `v` and anything after the numbers, such
/// as `-dev`, are not compared; a missing number is 0). `None` when either
/// has no number.
pub fn compare_versions(theirs: &str, ours: &str) -> Option<std::cmp::Ordering> {
    fn numbers(v: &str) -> Option<Vec<u64>> {
        let v = v.trim().trim_start_matches('v');
        let end = v
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(v.len());
        let n: Vec<u64> = v[..end].split('.').map_while(|p| p.parse().ok()).collect();
        (!n.is_empty()).then_some(n)
    }
    let (a, b) = (numbers(theirs)?, numbers(ours)?);
    let len = a.len().max(b.len());
    let at = |v: &[u64], i: usize| v.get(i).copied().unwrap_or(0);
    Some(
        (0..len)
            .map(|i| at(&a, i).cmp(&at(&b, i)))
            .find(|o| o.is_ne())
            .unwrap_or(std::cmp::Ordering::Equal),
    )
}

/// Whether agent-swarm `theirs` is older than this one (not comparable:
/// no).
pub fn older_than_this(theirs: &str) -> bool {
    compare_versions(theirs, env!("CARGO_PKG_VERSION")) == Some(std::cmp::Ordering::Less)
}

/// The one line of a public key file, checked to look like one (no
/// private key is ever sent by mistake).
pub fn public_key_line(text: &str) -> std::result::Result<String, String> {
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    let [line] = lines.as_slice() else {
        return Err("it should hold exactly one line (a public key)".into());
    };
    if line.contains("PRIVATE KEY") {
        return Err("it is a private key; give the .pub file".into());
    }
    let kind = line.split_whitespace().next().unwrap_or("");
    let known = kind.starts_with("ssh-")
        || kind.starts_with("ecdsa-")
        || kind.starts_with("sk-ssh-")
        || kind.starts_with("sk-ecdsa-");
    if !known || line.split_whitespace().count() < 2 {
        // (Nothing of the file is quoted: a secret given by mistake must
        // not reach the terminal or the log.)
        return Err(
            "it does not look like a public key (it does not start with a key type such as \
             ssh-ed25519, ecdsa-… or sk-…)"
                .into(),
        );
    }
    if line.chars().any(char::is_control) {
        return Err("it holds control characters".into());
    }
    Ok((*line).to_string())
}

/// The key line of public key file `p` ([`public_key_line`]) and its name
/// for messages.
fn read_public_key(p: &Path) -> Result<(String, String)> {
    // A file only (a FIFO would block the open, a device never end), and a
    // small one.
    let meta = std::fs::metadata(p).with_context(|| format!("reading {}", p.display()))?;
    if !meta.is_file() {
        bail!("{} is not a file", p.display());
    }
    if meta.len() > PUBLIC_KEY_MAX {
        bail!(
            "{} is too large for a public key ({} bytes)",
            p.display(),
            meta.len()
        );
    }
    let mut bytes = Vec::new();
    std::fs::File::open(p)
        .and_then(|f| f.take(PUBLIC_KEY_MAX).read_to_end(&mut bytes))
        .with_context(|| format!("reading {}", p.display()))?;
    let text =
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{}: it is not text", p.display()))?;
    let line = public_key_line(&text).map_err(|e| anyhow::anyhow!("{}: {e}", p.display()))?;
    Ok((p.display().to_string(), line))
}

/// Wait for a step-2 login. A person is at the terminal (Ctrl-C ends it),
/// so there is no time limit; its piped stdout and stderr are read up to
/// [`LOGIN_OUTPUT_MAX`] each, and a login that prints more is killed: what
/// the other machine prints must not fill this one's memory. Returns the
/// status and what was read (stdout, stderr).
fn wait_capped(mut child: Child) -> Result<(ExitStatus, Vec<u8>, Vec<u8>)> {
    fn reader(
        mut pipe: impl Read + Send + 'static,
        full: Arc<AtomicBool>,
        done: mpsc::Sender<()>,
    ) -> Arc<Mutex<Vec<u8>>> {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let kept = buf.clone();
        std::thread::spawn(move || {
            let mut chunk = [0u8; 8192];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        let mut b = kept.lock().unwrap_or_else(PoisonError::into_inner);
                        if b.len() + n > LOGIN_OUTPUT_MAX {
                            full.store(true, Ordering::SeqCst);
                            break;
                        }
                        b.extend_from_slice(&chunk[..n]);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
            let _ = done.send(());
        });
        buf
    }
    let full = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<()>();
    let mut readers = 0;
    let out = child.stdout.take().map(|p| {
        readers += 1;
        reader(p, full.clone(), tx.clone())
    });
    let err = child.stderr.take().map(|p| {
        readers += 1;
        reader(p, full.clone(), tx.clone())
    });
    drop(tx);
    let too_much = || {
        anyhow::anyhow!(
            "ssh printed more than {} KiB there; the login was stopped",
            LOGIN_OUTPUT_MAX >> 10
        )
    };
    let status = loop {
        if full.load(Ordering::SeqCst) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(too_much());
        }
        if let Some(st) = child.try_wait().context("waiting for ssh")? {
            break st;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    // What is still in the pipes, for a moment (a program ssh started may
    // hold them open).
    let until = Instant::now() + Duration::from_millis(500);
    while readers > 0 {
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() || rx.recv_timeout(left).is_err() {
            break;
        }
        readers -= 1;
    }
    if full.load(Ordering::SeqCst) {
        return Err(too_much());
    }
    let take = |b: Option<Arc<Mutex<Vec<u8>>>>| {
        b.map(|b| std::mem::take(&mut *b.lock().unwrap_or_else(PoisonError::into_inner)))
            .unwrap_or_default()
    };
    Ok((status, take(out), take(err)))
}

/// What ssh said, for the end of a message: its lines (cleaned, at most
/// ten) marked as its own; nothing when it said nothing.
fn said(text: &str) -> String {
    let lines: String = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(10)
        .map(|l| format!("\n    | {}", clean(l)))
        .collect();
    if lines.is_empty() {
        lines
    } else {
        format!("; ssh said:{lines}")
    }
}

/// What the tools answer says: `(system, tmux version, claude path)`.
pub fn parse_tools(out: &str) -> (Option<String>, Option<String>, Option<String>) {
    let m = install::marked(out);
    let get = |k: &str| {
        m.iter()
            .rev()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| clean(v).into_owned())
    };
    (
        get("system"),
        get("tmux").map(|v| if v.is_empty() { "tmux".into() } else { v }),
        get("claude").filter(|v| !v.is_empty()),
    )
}

/// How a login probe ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Probe {
    /// In without being asked anything.
    KeyLogin,
    /// The host key is not known here yet.
    UnknownHostKey,
    /// The host key is not the one known here.
    ChangedHostKey,
    /// Not let in without asking (no accepted key, a passphrase no agent
    /// holds, a second factor).
    NeedsPassword,
    /// Anything else: the error to show.
    Failed(String),
}

/// Read a [`Ssh::probe_login`] result.
pub fn read_probe(host: &Remote, out: &crate::core::ssh::Output) -> Probe {
    // Before success: with `StrictHostKeyChecking no` ssh logs in past a
    // changed key, saying so (the probe asks for `ask`, so this is a second
    // guard). A revoked key stops it the same way.
    if out
        .stderr
        .contains("REMOTE HOST IDENTIFICATION HAS CHANGED")
        || out.stderr.contains("REVOKED HOST KEY")
    {
        return Probe::ChangedHostKey;
    }
    if out.success() {
        return Probe::KeyLogin;
    }
    if out.code.is_none() {
        return Probe::Failed(format!(
            "the login to {} was ended by a signal before it answered",
            host.name
        ));
    }
    match classify(host, out) {
        Some(SshError::HostKey { .. }) => Probe::UnknownHostKey,
        Some(SshError::AuthFailed { .. }) => Probe::NeedsPassword,
        Some(e) => Probe::Failed(e.to_string()),
        None if out.code == Some(255) => {
            Probe::Failed(SshError::failed(&host.name, out.code, out.stderr.trim()).to_string())
        }
        // `true` ran there but failed: the login itself worked.
        None => Probe::Failed(format!(
            "{} let this user in, but its login shell could not run `true` (exit {:?}); \
             agent-swarm needs a POSIX-like login shell there",
            host.name, out.code
        )),
    }
}

struct Setup<'a> {
    paths: &'a Paths,
    ssh: &'a Ssh,
    a: &'a HostSetupArgs,
    /// A person is at a terminal: logins may ask.
    terminal: bool,
    /// What is still wrong, said at the end.
    problems: Vec<String>,
}

fn step(n: u32, title: &str) {
    say(format_args!("\n[{n}/{STEPS}] {title}"));
}

fn ok(line: impl std::fmt::Display) {
    say(format_args!("  ok: {line}"));
}

fn note(line: impl std::fmt::Display) {
    say(format_args!("  note: {line}"));
}

impl Setup<'_> {
    fn run(&mut self, cfg: &Config, ask: &mut Ask<'_>) -> Result<ExitCode> {
        // 1. The machine.
        step(1, "The machine");
        let (name, host, exists) = self.machine(cfg, ask)?;
        let mut remote = Remote::new(&name, &host);
        ok(format_args!(
            "{name}: ssh {}, agent-swarm there: {}",
            remote.dest, remote.bin
        ));

        // 2. Login.
        step(2, "Logging in");
        if self.ssh.connected(&remote) && !exists {
            // It is found by the name only: one left open by an entry of
            // that name that was removed may lead to another machine than
            // this destination. Closed; this one is logged in to anew.
            note(format_args!(
                "a connection named {name} is open, but there is no entry of that name: closing it"
            ));
            self.ssh.disconnect(&remote).map_err(anyhow::Error::from)?;
        }
        if self.ssh.connected(&remote) {
            ok("a connection is open already");
        } else {
            self.login(&remote, ask)?;
        }

        // 3. The entry.
        step(3, "The entry in the config");
        let file = self.paths.config_file();
        if exists {
            let before = cfg.hosts.get(&name).map(|h| h.bin.as_str());
            if before == Some(host.bin.as_str()) {
                ok(format_args!(
                    "[hosts.{name}] is there already ({})",
                    file.display()
                ));
            } else {
                config::set_host_bin(&file, &self.paths.config_lock_file(), &name, &host.bin)?;
                ok(format_args!(
                    "[hosts.{name}] is there already; set bin = {:?}",
                    host.bin
                ));
            }
        } else {
            config::add_host(&file, &self.paths.config_lock_file(), &name, &host)?;
            ok(format_args!("added [hosts.{name}] to {}", file.display()));
        }

        // 4. The connection.
        step(4, "The shared connection");
        match self.ssh.connect(&remote, self.terminal) {
            Ok(crate::core::ssh::Connected::Opened) => ok(format_args!(
                "connected (it closes by itself after {} s without use; \
                 `agent-swarm host connect {name}` keeps it open)",
                self.config()?.ssh.idle_exit_s
            )),
            Ok(crate::core::ssh::Connected::AlreadyOpen) => ok("it was open already"),
            Err(e) => bail!("{e}"),
        }

        // 5. Tools there.
        step(5, "tmux and Claude Code there");
        self.tools(&remote)?;

        // 6. agent-swarm there.
        step(6, "agent-swarm there");
        let snap = self.agent_swarm(&mut remote, ask)?;

        // 7. Groups and connect.
        step(7, "What is shown here");
        self.groups(&name, snap.as_ref(), ask)?;
        self.connect_mode(&name, ask)?;

        // 8. The check.
        step(8, "Check");
        let cfg = self.config()?;
        let remote = Remote::from_config(&cfg, &name).unwrap_or(remote);
        let chosen = cfg.hosts.get(&name).and_then(|h| h.groups.as_ref());
        let mut r = CheckReport::new(&remote, chosen);
        check_connected(self.ssh, &remote, chosen, &mut r);
        r.ok = r.problems.is_empty();
        print!("{}", check_text(&r));

        let done = r.ok && self.problems.is_empty();
        say("");
        if done {
            say(format_args!("{name} is set up. Next:"));
        } else {
            say(format_args!("{name} is not fully set up:"));
            for p in &self.problems {
                say(format_args!("  - {p}"));
            }
            say(format_args!(
                "Fix these and run `agent-swarm host setup {name}` again. Meanwhile:"
            ));
        }
        say(format_args!(
            "  agent-swarm -H {name} launch '~/code/project' -t task -m \"what to do\""
        ));
        say(format_args!("  agent-swarm -H {name} list"));
        say("  agent-swarm                 (the TUI shows it with its sessions)");
        Ok(if done {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }

    fn config(&self) -> Result<Config> {
        Ok(Config::load(&self.paths.config_file())?)
    }

    /// The name, the entry (existing or to add) and whether it exists.
    fn machine(&self, cfg: &Config, ask: &mut Ask<'_>) -> Result<(String, HostConfig, bool)> {
        let a = self.a;
        let name = match &a.name {
            Some(n) => n.clone(),
            None => ask.line(
                "Name for this machine here (letters, digits, - and _)",
                None,
            )?,
        };
        if let Some(p) = host_name_problem(&name) {
            bail!("{p}");
        }
        if let Some(p) = cfg.this_machine_has(&name) {
            bail!("{p}");
        }
        if let Some(h) = cfg.hosts.get(&name) {
            if let Some(d) = &a.ssh
                && d != h.destination(&name)
            {
                bail!(
                    "{name} is set up with ssh {} already; remove it first (`agent-swarm host rm \
                     {name}`) or choose another name",
                    h.destination(&name)
                );
            }
            // A new `bin` is saved with the entry in step 3, not before the
            // login worked.
            let mut h = h.clone();
            if let Some(b) = &a.bin {
                h.bin = b.clone();
            }
            return Ok((name, h, true));
        }
        let dest = match &a.ssh {
            Some(d) => d.clone(),
            None => ask.line(
                "SSH destination (an alias from ~/.ssh/config, or user@host)",
                Some(&name),
            )?,
        };
        if let Some(p) = ssh_destination_problem(&dest) {
            bail!("{p}");
        }
        let d = HostConfig::default();
        let host = HostConfig {
            ssh: (dest != name).then_some(dest),
            bin: a.bin.clone().unwrap_or(d.bin),
            groups: None,
            connect: d.connect,
            interval_ms: d.interval_ms,
        };
        Ok((name, host, false))
    }

    /// Step 2: until a login works, or the person chose the password. An
    /// unknown host key is offered for accepting once; still unknown after
    /// that, it stops (so this ends after at most two probes and a key
    /// copy).
    fn login(&mut self, remote: &Remote, ask: &mut Ask<'_>) -> Result<()> {
        let dest = &remote.dest;
        let mut offered_host_key = false;
        // What ssh said in the login that only checked the host key.
        let mut host_key_said = String::new();
        loop {
            let out = self.probe(remote)?;
            match read_probe(remote, &out) {
                Probe::KeyLogin => {
                    ok(format_args!(
                        "{dest} lets you in with a key, without asking"
                    ));
                    return Ok(());
                }
                Probe::ChangedHostKey => bail!(
                    "the host key of {dest} is not the one known here. That happens when the \
                     machine was reinstalled, and also when someone is in between. Run `ssh \
                     {dest}` to see the warning; if the new key is right, remove the old one with \
                     `ssh-keygen -R <its host name>` and run the setup again"
                ),
                Probe::Failed(e) => bail!(
                    "{e}\n  hint: check the destination, the network and any VPN the machine \
                     needs; `ssh {dest}` shows ssh's own messages"
                ),
                Probe::UnknownHostKey if offered_host_key => bail!(
                    "{dest}'s host key is still not known here: it was not accepted at ssh's \
                     question, or ssh could not save it (a `UserKnownHostsFile /dev/null` or a \
                     known_hosts file it cannot write); `ssh {dest}` shows why{}",
                    said(&host_key_said)
                ),
                Probe::UnknownHostKey => {
                    offered_host_key = true;
                    say(format_args!(
                        "  {dest}'s host key is not known here yet. ssh shows its fingerprint \
                         and asks; compare it with the one the machine's admins publish. If ssh \
                         also says that keys of another type are known for this host already, \
                         answer no: the machine was reinstalled, or someone is in between."
                    ));
                    self.need_terminal(remote, "accepting a host key")?;
                    if !ask.yes_no(
                        "See its fingerprint now (a login that only checks the host key)?",
                        true,
                    )? {
                        bail!("stopped: the host key was not accepted");
                    }
                    // ssh asks on the terminal itself; nothing else is read
                    // from it or written to it.
                    let child = self
                        .interactive(remote, "true", &HOST_KEY_ONLY_OPTS)
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::piped())
                        .spawn()
                        .context("running ssh")?;
                    let (_, _, err) = wait_capped(child)?;
                    host_key_said = String::from_utf8_lossy(&err).into_owned();
                }
                Probe::NeedsPassword => {
                    say(format_args!(
                        "  {dest} does not let you in with a key without asking (none of your \
                         keys is accepted there, a key needs a passphrase no ssh-agent holds, \
                         or it wants a second factor)."
                    ));
                    self.need_terminal(remote, "a login with a password")?;
                    let put = ask.yes_no(
                        "Put your public key there now (asks for the password once)?",
                        true,
                    )?;
                    if !put {
                        ok("then every connect asks for the password (once per connection)");
                        return Ok(());
                    }
                    let (label, line) = self.public_key(ask)?;
                    self.copy_key(remote, &label, &line)?;
                    let out = self.probe(remote)?;
                    if read_probe(remote, &out) == Probe::KeyLogin {
                        ok(format_args!("{dest} lets you in with the key now"));
                    } else {
                        note(format_args!(
                            "the key is there, but a login that may ask nothing still fails: \
                             if the key has a passphrase, add it to an ssh-agent (`ssh-add`); \
                             a machine that wants a second factor asks at every connect"
                        ));
                    }
                    return Ok(());
                }
            }
        }
    }

    fn need_terminal(&self, remote: &Remote, what: &str) -> Result<()> {
        if !self.terminal {
            bail!(
                "{what} needs a person at a terminal; run `agent-swarm host setup {}` at one",
                remote.name
            );
        }
        Ok(())
    }

    /// An ssh client for a person at a terminal: a direct login that runs
    /// `line` there (ssh asks what it needs on the terminal), with
    /// `pinned` first (ssh keeps the first value of an option, so neither
    /// the user's ssh config nor `[ssh] args` can undo them).
    fn interactive(&self, remote: &Remote, line: &str, pinned: &[&str]) -> Command {
        let mut cmd = Command::new(self.ssh.binary());
        cmd.args(pinned)
            .args(self.ssh.direct_args(remote, line, false));
        cmd
    }

    /// [`Ssh::probe_login`]. Without a person at the terminal it runs in a
    /// process group of its own: a jump host's ssh (which gets none of the
    /// probe's options) that tries to ask on the terminal is stopped, and
    /// the whole group is killed at the time limit.
    fn probe(&self, remote: &Remote) -> Result<crate::core::ssh::Output> {
        let out = if self.terminal {
            self.ssh.probe_login(remote)
        } else {
            self.ssh
                .clone()
                .with_cancel(Arc::new(AtomicBool::new(false)))
                .probe_login(remote)
        };
        out.map_err(anyhow::Error::from)
    }

    /// The public key to put there, and what to call it: `--key`, a key
    /// pair's `.pub` in `~/.ssh`, the public half of a private key there
    /// that has none (`ssh-keygen -y`, which asks for its passphrase if it
    /// has one; it writes nothing), a `.pub` without its private key (only
    /// when the person says so), or a key made now ([`Setup::make_key`]).
    fn public_key(&self, ask: &mut Ask<'_>) -> Result<(String, String)> {
        if let Some(k) = &self.a.key {
            return read_public_key(k);
        }
        // (A relative `HOME` would be read against the current directory,
        // where a checkout could hold a `.ssh` of someone else's.)
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|h| h.is_absolute())
            .context("HOME is not set to an absolute path (it says where ~/.ssh is)")?;
        let dir = home.join(".ssh");
        match find_key(&dir) {
            Some(KeyFound::Public(p)) => read_public_key(&p),
            Some(KeyFound::PrivateOnly(p)) => {
                say(format_args!(
                    "  {} has no .pub file next to it; reading its public half (ssh-keygen -y; \
                     it asks for the key's passphrase if it has one)",
                    p.display()
                ));
                let out = Command::new("ssh-keygen")
                    .arg("-y")
                    .arg("-f")
                    .arg(&p)
                    .stdin(Stdio::inherit())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::inherit())
                    .output()
                    .context("running ssh-keygen")?;
                if !out.status.success() {
                    bail!("ssh-keygen -y -f {} ended with {}", p.display(), out.status);
                }
                let line = public_key_line(&String::from_utf8_lossy(&out.stdout))
                    .map_err(|e| anyhow::anyhow!("the public half of {}: {e}", p.display()))?;
                Ok((format!("the public half of {}", p.display()), line))
            }
            Some(KeyFound::LonePublic(p)) => {
                say(format_args!(
                    "  {} has no private key next to it: the key may be in an ssh-agent or on a \
                     security key, or it was deleted (then nobody should be let in with it).",
                    p.display()
                ));
                if ask.yes_no(&format!("Put {} there anyway?", p.display()), false)? {
                    read_public_key(&p)
                } else {
                    self.make_key(&dir, ask)
                }
            }
            None => {
                say("  You have no SSH key yet (~/.ssh/id_ed25519 and the like).");
                self.make_key(&dir, ask)
            }
        }
    }

    /// A key made now, when the person says so: `ssh-keygen -t ed25519`
    /// (it asks for a passphrase) into a directory of its own in `dir`
    /// (made first, 0700), then linked into place as `id_ed25519` and
    /// `id_ed25519.pub`. A link never replaces a file: one that appeared
    /// while ssh-keygen asked (another setup, a sync) stays as it is, where
    /// ssh-keygen itself would write over it.
    fn make_key(&self, dir: &Path, ask: &mut Ask<'_>) -> Result<(String, String)> {
        use std::os::unix::fs::DirBuilderExt;
        if !ask.yes_no(
            "Make a key now (ssh-keygen -t ed25519; it asks for a passphrase)?",
            true,
        )? {
            bail!("stopped: no key to put there (give one with --key)");
        }
        let private = dir.join("id_ed25519");
        let public = dir.join("id_ed25519.pub");
        let taken = |p: &Path| std::fs::symlink_metadata(p).is_ok();
        for p in [&private, &public] {
            if taken(p) {
                bail!(
                    "{} is there already, without the rest of a key pair; give a key with --key",
                    p.display()
                );
            }
        }
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        let work = dir.join(format!(
            ".agent-swarm-keygen-{}-{}",
            std::process::id(),
            crate::core::util::now_ms()
        ));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&work)
            .with_context(|| format!("creating {}", work.display()))?;
        let made = (|| -> Result<(String, String)> {
            let status = Command::new("ssh-keygen")
                .arg("-t")
                .arg("ed25519")
                .arg("-f")
                .arg(work.join("id_ed25519"))
                .status()
                .context("running ssh-keygen")?;
            if !status.success() {
                bail!("ssh-keygen ended with {status}");
            }
            let (_, line) = read_public_key(&work.join("id_ed25519.pub"))?;
            let place = |from: &str, to: &Path| -> Result<()> {
                let from = work.join(from);
                match std::fs::hard_link(&from, to) {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => bail!(
                        "{} appeared while the key was made; it was left as it is, and the new \
                         key is not used (give a key with --key)",
                        to.display()
                    ),
                    // a file system without hard links: a rename, after
                    // one more look
                    Err(_) if !taken(to) => std::fs::rename(&from, to)
                        .with_context(|| format!("moving the new key to {}", to.display())),
                    Err(e) => Err(e).with_context(|| format!("placing {}", to.display())),
                }
            };
            place("id_ed25519", &private)?;
            if let Err(e) = place("id_ed25519.pub", &public) {
                // the private key without its public half would be
                // offered next time as a key of its own: taken back
                let _ = std::fs::remove_file(&private);
                return Err(e);
            }
            Ok((public.display().to_string(), line))
        })();
        let _ = std::fs::remove_dir_all(&work);
        made
    }

    /// One interactive login that adds the key there ([`KEY_SCRIPT`]).
    fn copy_key(&self, remote: &Remote, label: &str, line: &str) -> Result<()> {
        say(format_args!(
            "  putting {label} into ~/.ssh/authorized_keys on {} (ssh asks for the password)",
            remote.dest
        ));
        let mut child = self
            .interactive(
                remote,
                &format!("sh -c {}", remote_quote(KEY_SCRIPT)),
                &KNOWN_HOST_KEY_OPTS,
            )
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("running ssh")?;
        if let Some(mut w) = child.stdin.take() {
            // ssh reads the password from the terminal, not from here
            let _ = writeln!(w, "{line}");
        }
        let (status, stdout, _) = wait_capped(child)?;
        let stdout = String::from_utf8_lossy(&stdout);
        let said = install::marked(&stdout)
            .into_iter()
            .rev()
            .find(|(k, _)| *k == "key")
            .map(|(_, v)| v.to_string());
        match said.as_deref() {
            Some("added") => ok("key added"),
            Some("present") => ok("the key was there already"),
            // (The line itself, not the file it came from: that may be a
            // private key's name.)
            _ => bail!(
                "putting the key there failed ({status}); add it by hand: append this line to \
                 ~/.ssh/authorized_keys on {}:\n  {line}",
                remote.dest
            ),
        }
        Ok(())
    }

    /// Step 5.
    fn tools(&mut self, remote: &Remote) -> Result<()> {
        let line = format!("sh -c {}", remote_quote(TOOLS_SCRIPT));
        let out = self.ssh.run_line(remote, &line, None, None)?;
        let (system, tmux, claude) = parse_tools(&out.stdout);
        match system {
            Some(s) => ok(format_args!("{} runs {s}", remote.name)),
            None => {
                self.problems.push(format!(
                    "{} gave no answer to `uname` (exit {:?}); agent-swarm needs `sh` and a \
                     POSIX-like login shell there",
                    remote.name, out.code
                ));
                return Ok(());
            }
        }
        match tmux {
            Some(v) => ok(v),
            None => self.problems.push(format!(
                "no tmux on {}'s PATH for commands over ssh: install it there (or make it found \
                 by a non-interactive login shell); sessions run in tmux",
                remote.name
            )),
        }
        match claude {
            Some(p) => ok(format_args!("claude at {p}")),
            None => note(format_args!(
                "no `claude` on {}'s PATH for commands over ssh: install Claude Code there and \
                 log in once (`ssh {}`, then `claude`); shell sessions work without it",
                remote.name, remote.dest
            )),
        }
        Ok(())
    }

    /// Step 6: agent-swarm answers through `bin` (found elsewhere,
    /// installed or replaced on the way). The snapshot of its groups, when
    /// it answers. Using the one found elsewhere and installing each
    /// happen at most once, so this ends after at most three answers; what
    /// was installed is checked once more and never installed again.
    fn agent_swarm(&mut self, remote: &mut Remote, ask: &mut Ask<'_>) -> Result<Option<Snapshot>> {
        let name = remote.name.clone();
        let mut looked_elsewhere = false;
        let mut installed = false;
        // An older version may replace the one there only when the person
        // said yes against the default.
        let mut allow_older = false;
        loop {
            match api::fetch(self.ssh, remote, &GroupSelection::Nothing) {
                Ok(s) => {
                    let answers = format!("agent-swarm {} answers there", clean(&s.version));
                    let Some(n) = install::version_note(&s.version) else {
                        ok(answers);
                        return Ok(Some(s));
                    };
                    note(&n);
                    if installed {
                        // what was installed answers: not replaced again
                        ok(answers);
                        return Ok(Some(s));
                    }
                    // `--from` another version: tried, and refused by the
                    // install when it is older than the one there.
                    let default = self.a.from.is_some() || older_than_this(&s.version);
                    if !default {
                        note("it is not older than this one: it is kept unless you say so");
                    }
                    if !ask.yes_no(&self.replace_question(), default)? {
                        ok(answers);
                        return Ok(Some(s));
                    }
                    allow_older = !default;
                }
                Err(SshError::RemoteMissing { bin, .. }) => {
                    if installed {
                        self.problems.push(format!(
                            "agent-swarm was installed on {name}, but nothing answers at {}; see \
                             `agent-swarm host check {name}`",
                            clean(&bin)
                        ));
                        return Ok(None);
                    }
                    say(format_args!("  no agent-swarm at {} there", clean(&bin)));
                    if !looked_elsewhere {
                        looked_elsewhere = true;
                        if let Some(found) = self.found_elsewhere(remote)?
                            && ask.yes_no(&format!("Use the one at {}?", clean(&found)), true)?
                        {
                            config::set_host_bin(
                                &self.paths.config_file(),
                                &self.paths.config_lock_file(),
                                &name,
                                &found,
                            )?;
                            ok(format_args!("set [hosts.{name}] bin = {:?}", clean(&found)));
                            remote.bin = found;
                            continue;
                        }
                    }
                    if !ask.yes_no("Install it there now?", true)? {
                        self.problems
                            .push(format!("agent-swarm is not installed on {name}"));
                        return Ok(None);
                    }
                }
                Err(e @ (SshError::RemoteTooOld { .. } | SshError::OtherProto { .. })) => {
                    if installed {
                        self.problems.push(e.to_string());
                        return Ok(None);
                    }
                    note(&e);
                    // A newer snapshot format there is a newer agent-swarm.
                    // (Not knowing `api` is an older one, or another
                    // program: the install replaces only agent-swarm.)
                    let default = match &e {
                        SshError::OtherProto { proto, ours, .. } => *proto < u64::from(*ours),
                        _ => true,
                    };
                    if !ask.yes_no(&self.replace_question(), default)? {
                        self.problems.push(e.to_string());
                        return Ok(None);
                    }
                    allow_older = !default;
                }
                Err(e) => bail!("{e}"),
            }
            let cfg = self.config()?;
            let careful = install::Careful {
                only_agent_swarm: true,
                no_older: !allow_older,
            };
            let r = install::install_one(
                self.paths,
                &cfg,
                self.ssh,
                remote,
                self.a.from.as_deref(),
                careful,
            );
            if !r.ok {
                self.problems.push(format!(
                    "installing agent-swarm on {name} failed: {}",
                    r.error.as_deref().unwrap_or("unknown error")
                ));
                return Ok(None);
            }
            installed = true;
            if let Some(b) = Remote::from_config(&self.config()?, &name).map(|r| r.bin) {
                remote.bin = b;
            }
        }
    }

    /// The question before an install over the agent-swarm there.
    fn replace_question(&self) -> String {
        match &self.a.from {
            Some(f) => format!("Replace it with {}?", f.display()),
            None => "Replace it with this version?".to_string(),
        }
    }

    /// Where `host check` would find agent-swarm there (the first place),
    /// when that is a plain path ([`plausible_path`]) and the program there
    /// answers `version` as agent-swarm: only then is it offered (and
    /// saved as `bin`).
    fn found_elsewhere(&self, remote: &Remote) -> Result<Option<String>> {
        let out = self.ssh.run_line(
            remote,
            &format!("sh -c {}", remote_quote(FIND_SCRIPT)),
            None,
            None,
        )?;
        let Some(found) = out
            .stdout
            .lines()
            .filter_map(|l| {
                l.find(super::FOUND_MARKER)
                    .map(|i| l[i + super::FOUND_MARKER.len()..].trim().to_string())
            })
            .find(|p| !p.is_empty() && p != &remote.bin)
        else {
            return Ok(None);
        };
        if !plausible_path(&found) {
            note("what was found there is not a plain path; not used");
            return Ok(None);
        }
        let there = Remote {
            bin: found.clone(),
            ..remote.clone()
        };
        let answers = self
            .ssh
            .run(&there, &["version".to_string()], None, None)
            .ok()
            .filter(|o| o.success())
            // (any line: a login shell's greeting may come first)
            .is_some_and(|o| o.stdout.lines().any(|l| l.starts_with("agent-swarm ")));
        if !answers {
            note(format_args!(
                "{} there does not answer as agent-swarm; not used",
                clean(&found)
            ));
            return Ok(None);
        }
        Ok(Some(found))
    }

    /// Step 7, the groups.
    fn groups(&mut self, name: &str, snap: Option<&Snapshot>, ask: &mut Ask<'_>) -> Result<()> {
        let cfg = self.config()?;
        let current = cfg.hosts.get(name).and_then(|h| h.groups.clone());
        let a = self.a;
        let chosen = if a.all_groups {
            Some(HostGroups::All)
        } else if !a.groups.is_empty() {
            Some(config::normalize_host_groups(&HostGroups::List(
                a.groups.clone(),
            )))
        } else if let Some(c) = &current {
            ok(format_args!(
                "showing {} (as chosen before)",
                selection_label(Some(c))
            ));
            None
        } else {
            let rows = snap
                .map(|s| super::group_rows(s, None).0)
                .unwrap_or_default();
            if rows.is_empty() {
                say("  it has no sessions or groups yet");
            } else {
                say("  its groups:");
                for g in &rows {
                    say(format_args!("    {}", super::group_line(g)));
                }
            }
            loop {
                let answer = ask.line(
                    "Which of its groups to show here: all (also later ones), or names \
                     separated by commas (- for the ungrouped)",
                    Some("all"),
                )?;
                match parse_groups(&answer) {
                    Some(g) => break Some(g),
                    None => say("  answer all, or one or more group names"),
                }
            }
        };
        if let Some(g) = chosen {
            if current.as_ref() != Some(&g) {
                config::set_host_groups(
                    &self.paths.config_file(),
                    &self.paths.config_lock_file(),
                    name,
                    Some(&g),
                )?;
            }
            let shown = match &g {
                HostGroups::List(l) => l
                    .iter()
                    .map(|x| group_label(x))
                    .collect::<Vec<_>>()
                    .join(", "),
                HostGroups::All => "all".into(),
            };
            ok(format_args!("showing {shown}"));
        }
        Ok(())
    }

    /// Step 7, connect at TUI start.
    fn connect_mode(&self, name: &str, ask: &mut Ask<'_>) -> Result<()> {
        let cfg = self.config()?;
        let current = cfg.hosts.get(name).map(|h| h.connect).unwrap_or_default();
        let wanted = match self.a.connect {
            Some(m) => m,
            None => {
                let auto = ask.yes_no(
                    "Connect to it whenever the TUI starts (a login that asks then asks at \
                     each start)?",
                    current == ConnectMode::Auto,
                )?;
                if auto {
                    ConnectMode::Auto
                } else {
                    ConnectMode::Manual
                }
            }
        };
        if wanted != current {
            // (Refused when the entry went meanwhile: a lone `connect`
            // would bring back an entry with only the name.)
            config::set_host_connect(
                &self.paths.config_file(),
                &self.paths.config_lock_file(),
                name,
                wanted,
            )?;
        }
        ok(format_args!("connect = {}", wanted.as_str()));
        Ok(())
    }
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;
