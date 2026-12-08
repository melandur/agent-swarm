//! `host install` and `host update`: put agent-swarm on another machine
//! over its shared connection (`docs/multi-machine.md` section 8.3), and
//! the version of agent-swarm there as `host list`, `host check` and
//! `doctor` show it.
//!
//! One machine at a time:
//!
//! 1. the connection: the open one; at a terminal one opened now (and left
//!    open, as `host check` does); otherwise "not connected" (never a
//!    login);
//! 2. what the machine is (`uname -s`, `uname -m`), its `$HOME` and, for a
//!    bare `bin`, where its shell finds that name (one call, marked lines);
//! 3. where it goes ([`destination`]) and what is there now (its POSIX
//!    `cksum`, whether it is executable, a symbolic link or a script). A
//!    symbolic link or a script (`#!`, a wrapper) there is refused:
//!    nothing is changed;
//! 4. the version of the file there, asked in a step of its own under a
//!    short limit ([`OLD_VERSION_TIMEOUT`]); no answer means "not known",
//!    never a failure;
//! 5. which local file is sent ([`choose_source`]); on a machine that is
//!    Linux x86_64 or aarch64 an ELF binary for another machine type is
//!    refused before anything is sent ([`elf_id`]); on other machines the
//!    run check there decides;
//! 6. the same file already there (equal [`cksum`]): nothing is sent; a
//!    file that is not executable is made executable; then step 9;
//! 7. otherwise the bytes go to a name of this run's own next to the target
//!    ([`temp_path`]: `<target>.agent-swarm-new.<unique>`), created with
//!    the shell's no-clobber option (nothing is written through a name
//!    that exists), up to ten minutes; leftovers of that target older than
//!    a day are removed first. Its checksum there is compared (there, and
//!    here); only then is it made executable (0755);
//! 8. it must answer `version --json` as agent-swarm there (run through
//!    `sh` in the C locale, so that the error is `sh`'s, in English); only
//!    then is it renamed over the target (`mv -f`, atomic). A rename whose
//!    call fails (not `mv`) is looked at afterwards: the target with the
//!    new checksum counts as installed. From the moment the send starts,
//!    every failure it sees removes the new file (best effort), and the
//!    message says what state the old file is in and whether a new file
//!    was removed, left, or never sent. A send cut off there leaves no
//!    partial file (its checksum there fails first); an install
//!    interrupted after the send (during `chmod`, the run check, before the
//!    rename) may leave the complete new file;
//! 9. agent-swarm must answer through the configured `bin`, the way `-H`
//!    runs it. A bare `bin` the machine's shell does not find (its `PATH`
//!    for commands run over ssh lacks `~/.local/bin`) is set to the path it
//!    is at.
//!
//! Running sessions there are not touched: a running program keeps the
//! file it was started from.
//!
//! Every remote script here contains no single quote and no backslash, so
//! it reads the same in a POSIX login shell and in fish (it is run as
//! `sh -c <script> agent-swarm <args>`, every word quoted with
//! [`remote_quote`]).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::Result;
use serde::Serialize;

use super::super::args::{HostInstallArgs, HostUpdateArgs};
use super::super::output::clean;
use super::super::print_json;
use super::{at_terminal, remote_of, remotes, say, use_connection};
use crate::core::config::{self, Config};
use crate::core::paths::Paths;
use crate::core::ssh::{Remote, Ssh, SshError, remote_quote};

/// Marks every line of the scripts here that counts: what a login shell
/// prints (a greeting) is never taken for an answer.
pub const MARKER: &str = "@agent-swarm-install@ ";

/// The suffix of the file written next to the target before it is renamed
/// over it (followed by `.<unique>`, see [`temp_path`]).
pub const NEW_SUFFIX: &str = ".agent-swarm-new";

/// How long sending the file may take (a slow link; not the ordinary
/// command timeout).
pub const SEND_TIMEOUT: Duration = Duration::from_secs(600);

/// How long `host list` waits for a machine's version.
pub const LIST_VERSION_TIMEOUT: Duration = Duration::from_secs(2);

/// What the machine is: one line each for `uname -s`, `uname -m`, `$HOME`
/// and, for a bare name in `$1`, where its shell finds it.
///
/// Values are printed with `printf "%s"`, never `echo`: the `echo` of dash
/// (Debian's `sh`) expands backslashes in them (`\c` cuts the rest).
const PROBE_SCRIPT: &str = "m=@agent-swarm-install@; \
     printf \"%s kernel %s\" \"$m\" \"$(uname -s)\"; echo; \
     printf \"%s machine %s\" \"$m\" \"$(uname -m)\"; echo; \
     printf \"%s home %s\" \"$m\" \"$HOME\"; echo; \
     case \"$1\" in */*) ;; *) p=$(command -v \"$1\" 2>/dev/null) && \
     { printf \"%s found %s\" \"$m\" \"$p\"; echo; } ;; esac; \
     exit 0";

/// What is at `$1` now: `none`, `notfile`, `link <where it points>`, or
/// its `cksum`, `script` when it starts with `#!` and `exec` when it is
/// executable. It runs nothing at `$1` (see [`OLD_VERSION_SCRIPT`]).
const STATE_SCRIPT: &str = "m=@agent-swarm-install@; \
     if [ -L \"$1\" ]; then t=$(readlink \"$1\" 2>/dev/null) || t=$(ls -ld \"$1\"); \
     printf \"%s link %s\" \"$m\" \"$t\"; echo; \
     elif [ -f \"$1\" ]; then s=$(cksum < \"$1\") || exit 1; echo \"$m sum $s\"; \
     h=$(dd if=\"$1\" bs=2 count=1 2>/dev/null); if [ \"$h\" = \"#!\" ]; then echo \"$m script\"; fi; \
     if [ -x \"$1\" ]; then echo \"$m exec\"; fi; \
     elif [ -e \"$1\" ]; then echo \"$m notfile\"; else echo \"$m none\"; fi; exit 0";

/// The first line of what `$1 version` prints. A program that does not end
/// is killed there after 2 s; no answer only means the version is not
/// known. The kill reaches that process only: a child it left behind that
/// holds its output without printing a line keeps the script waiting until
/// the call's own limit ([`OLD_VERSION_TIMEOUT`]) ends it here, and that
/// `sh`, its `head` and the child stay there until the child ends.
const OLD_VERSION_SCRIPT: &str = "m=@agent-swarm-install@; \
     v=$( ( \"$1\" version </dev/null 2>/dev/null & c=$!; \
     ( sleep 2; kill -s KILL $c ) >/dev/null 2>&1 & w=$!; \
     wait $c; kill $w ) 2>/dev/null | head -n 1 ); \
     printf \"%s old %s\" \"$m\" \"$v\"; echo; exit 0";

/// Write stdin to the new file `$1` (the directory `$2` created first
/// unless empty) and print its `cksum`. First, leftovers of the target `$4`
/// in its directory `$3` older than a day are removed (not below it; not
/// when `$4` holds a pattern character). The file is created with the
/// shell's no-clobber option: a name that exists (a file, a link) is
/// refused (exit 3) and nothing is written through it. When its checksum
/// is not `$5 $6` (cut off, changed), it is removed (exit 4); on any other
/// failure too (exit 1). It is not made executable here. The checksum is
/// compared before anything is printed: a send cut off on this side ends
/// `cat` there without an error, and the first write to the closed channel
/// would end the script (SIGPIPE) before it removed the partial file.
///
/// Accepted: when something creates this run's (random) name between the
/// existence check and the no-clobber open, the open fails and the `rm -f`
/// after it removes that other party's name (never writing through it).
/// Whoever can create it can write to that directory anyway; the
/// alternatives are worse (a separate exclusive create and a second open
/// could write through a link planted in between; `command exec 3>…` is
/// not dependable in older shells).
const SEND_SCRIPT: &str = "m=@agent-swarm-install@; \
     if [ -n \"$2\" ]; then mkdir -p \"$2\" || exit 1; fi; \
     case \"$4\" in *[*?[]*) ;; *) find \"$3\"/. ! -name . -prune -name \"$4.agent-swarm-new.*\" \
     -type f -mtime +0 -exec rm -f {} + 2>/dev/null ;; esac; \
     if [ -e \"$1\" ] || [ -L \"$1\" ]; then echo \"$m exists\"; exit 3; fi; \
     set -C; \
     cat > \"$1\" || { rm -f \"$1\"; exit 1; }; \
     s=$(cksum < \"$1\") || { rm -f \"$1\"; exit 1; }; \
     if echo \"$s\" | { read -r c n x; [ \"$c\" = \"$5\" ] && [ \"$n\" = \"$6\" ]; }; then \
     echo \"$m sum $s\"; exit 0; fi; \
     rm -f \"$1\"; echo \"$m sum $s\"; exit 4";

/// [`SEND_SCRIPT`]'s exit when the new file's name was taken.
const SEND_EXISTS: i32 = 3;
/// [`SEND_SCRIPT`]'s exit when the file arrived changed or cut off.
const SEND_CHANGED: i32 = 4;

const CHMOD_SCRIPT: &str = "chmod 755 \"$1\"";

/// Remove the new file `$1`: `removed` only when this call unlinked it
/// (then no `mv` still on its way can rename it any more). Plain `rm`, not
/// `rm -f`: `-f` is silent and successful also when the name vanished
/// between the test and the unlink (a late `mv` renamed it), and that must
/// not be read as removed. When `rm` fails, the name decides: gone is no
/// error (exit 0 without a word; `rm`'s text about it is dropped), still
/// there is exit 1 with `rm`'s text. Its stdin is `/dev/null`: `rm` asks
/// before removing a write-protected file only on a terminal.
const REMOVE_SCRIPT: &str = "m=@agent-swarm-install@; \
     if [ -e \"$1\" ] || [ -L \"$1\" ]; then \
     if e=$(rm \"$1\" 2>&1 </dev/null); then echo \"$m removed\"; exit 0; fi; \
     if [ -e \"$1\" ] || [ -L \"$1\" ]; then printf \"%s\" \"$e\" >&2; echo >&2; exit 1; fi; \
     fi; exit 0";

/// Run the new file `$1` with `version --json` through `sh`, in the C
/// locale: the error text and status are the machine's `sh`'s, in English,
/// whatever its login shell and language.
const RUN_CHECK_SCRIPT: &str = "LC_ALL=C; export LC_ALL; exec \"$1\" version --json";

/// After a rename whose call failed: `tmp` when the new file `$1` is still
/// there, and the `cksum` of the target `$2`.
const LOOK_SCRIPT: &str = "m=@agent-swarm-install@; \
     if [ -e \"$1\" ] || [ -L \"$1\" ]; then echo \"$m tmp\"; fi; \
     if [ -f \"$2\" ]; then s=$(cksum < \"$2\") || exit 1; echo \"$m sum $s\"; fi; exit 0";

const REPLACE_SCRIPT: &str = "mv -f \"$1\" \"$2\"";

/// How long asking the file at the target for its version may take.
pub const OLD_VERSION_TIMEOUT: Duration = Duration::from_secs(4);

/// `<target>.agent-swarm-new.<unique>`: the new file's name, this run's
/// own (process id, time and a random number), so that two installs at the
/// same time never write or rename each other's file.
pub fn temp_path(target: &str) -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u64(SEQ.fetch_add(1, Ordering::Relaxed));
    h.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    format!(
        "{target}{NEW_SUFFIX}.{}-{:016x}",
        std::process::id(),
        h.finish()
    )
}

/// The directory and the file name of an absolute path there.
fn split_path(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some(("", base)) => ("/", base),
        Some((dir, base)) => (dir, base),
        None => (".", path),
    }
}

// ---------------------------------------------------------------------------
// Pure parts

/// The POSIX `cksum` of `data`: the CRC-32 with polynomial 0x04C11DB7 (MSB
/// first, initial value 0) over the bytes and then the length (least
/// significant byte first, only as many bytes as it needs), complemented;
/// and the length. What `cksum < file` prints.
pub fn cksum(data: &[u8]) -> (u32, u64) {
    let mut crc: u32 = 0;
    for &b in data {
        crc = cksum_step(crc, b);
    }
    let len = data.len() as u64;
    let mut n = len;
    while n != 0 {
        crc = cksum_step(crc, (n & 0xff) as u8);
        n >>= 8;
    }
    (!crc, len)
}

const CKSUM_TABLE: [u32; 256] = cksum_table();

const fn cksum_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut k = 0;
        while k < 8 {
            c = if c & 0x8000_0000 != 0 {
                (c << 1) ^ 0x04C1_1DB7
            } else {
                c << 1
            };
            k += 1;
        }
        t[i] = c;
        i += 1;
    }
    t
}

fn cksum_step(crc: u32, b: u8) -> u32 {
    (crc << 8) ^ CKSUM_TABLE[usize::from((crc >> 24) as u8 ^ b)]
}

/// `cksum`'s output (`<crc> <size>`, a file name after them ignored).
pub fn parse_cksum(s: &str) -> Option<(u32, u64)> {
    let mut w = s.split_whitespace();
    let crc = w.next()?.parse().ok()?;
    let size = w.next()?.parse().ok()?;
    Some((crc, size))
}

/// What the ELF header at the start of a file says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ElfId {
    /// `ELFCLASS64` (else 32-bit).
    pub class64: bool,
    /// `e_machine`: 62 x86-64, 183 AArch64, ...
    pub machine: u16,
}

/// `e_machine` of x86-64.
pub const EM_X86_64: u16 = 62;
/// `e_machine` of AArch64.
pub const EM_AARCH64: u16 = 183;

/// The ELF header of `head` (the first bytes of a file): `None` when it is
/// not an ELF file (or too short or malformed to tell).
pub fn elf_id(head: &[u8]) -> Option<ElfId> {
    if head.len() < 20 || head[..4] != [0x7f, b'E', b'L', b'F'] {
        return None;
    }
    let class64 = match head[4] {
        1 => false,
        2 => true,
        _ => return None,
    };
    let m = [head[18], head[19]];
    let machine = match head[5] {
        1 => u16::from_le_bytes(m),
        2 => u16::from_be_bytes(m),
        _ => return None,
    };
    Some(ElfId { class64, machine })
}

/// A machine type in words, for an ELF `e_machine`.
pub fn elf_machine_name(id: ElfId) -> String {
    let name = match (id.machine, id.class64) {
        (3, _) => "x86 (32-bit)",
        (EM_X86_64, true) => "x86_64",
        (EM_X86_64, false) => "x86_64 (32-bit x32)",
        (40, _) => "arm (32-bit)",
        (EM_AARCH64, true) => "aarch64",
        (EM_AARCH64, false) => "aarch64 (32-bit ILP32)",
        (243, true) => "riscv64",
        (8, _) => "mips",
        (20, _) => "powerpc",
        (21, _) => "powerpc64",
        (22, _) => "s390x",
        _ => return format!("ELF machine {}", id.machine),
    };
    name.to_string()
}

/// A machine a static build exists for (the release workflow's names).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    X86_64,
    Aarch64,
}

impl Target {
    /// From `uname -s` and `uname -m`; `None` for any other machine.
    pub fn from_uname(kernel: &str, machine: &str) -> Option<Target> {
        if kernel != "Linux" {
            return None;
        }
        match normalize_machine(machine) {
            "x86_64" => Some(Target::X86_64),
            "aarch64" => Some(Target::Aarch64),
            _ => None,
        }
    }

    /// The Rust target triple of the static build.
    pub fn triple(self) -> &'static str {
        match self {
            Target::X86_64 => "x86_64-unknown-linux-musl",
            Target::Aarch64 => "aarch64-unknown-linux-musl",
        }
    }

    /// `agent-swarm-<triple>`: the file's name in a release (and in a
    /// `--from` directory).
    pub fn file_name(self) -> String {
        format!("agent-swarm-{}", self.triple())
    }

    /// The ELF `e_machine` of its binaries.
    pub fn elf_machine(self) -> u16 {
        match self {
            Target::X86_64 => EM_X86_64,
            Target::Aarch64 => EM_AARCH64,
        }
    }
}

/// `uname -m` names that mean the same machine type: `amd64` is `x86_64`,
/// `arm64` is `aarch64`.
pub fn normalize_machine(m: &str) -> &str {
    match m {
        "amd64" | "x64" => "x86_64",
        "arm64" => "aarch64",
        other => other,
    }
}

/// Whether `uname -s` names the operating system Rust calls `os`.
fn kernel_is(os: &str, kernel: &str) -> bool {
    let k = kernel.to_ascii_lowercase();
    match os {
        "macos" => k == "darwin",
        other => k == other,
    }
}

/// Whether a machine with this `uname -s` and `uname -m` is what this
/// build runs on (same operating system and machine type; the C library
/// is left to the run check).
pub fn same_as_this_build(kernel: &str, machine: &str) -> bool {
    kernel_is(std::env::consts::OS, kernel)
        && normalize_machine(machine) == normalize_machine(std::env::consts::ARCH)
}

/// What [`PROBE_SCRIPT`] found out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Platform {
    pub kernel: String,
    pub machine: String,
    pub home: String,
    /// Where its shell finds a bare `bin` (only an absolute path counts).
    pub found: Option<String>,
}

impl Platform {
    /// `Linux x86_64`.
    pub fn describe(&self) -> String {
        format!("{} {}", clean(&self.kernel), clean(&self.machine))
    }
}

/// The values of the lines marked with [`MARKER`]: `(key, rest)`, also
/// after text without a newline that came before the marker.
pub fn marked(out: &str) -> Vec<(&str, &str)> {
    out.lines()
        .filter_map(|l| l.find(MARKER).map(|i| &l[i + MARKER.len()..]))
        .map(|l| {
            let l = l.trim_end_matches('\r');
            match l.split_once(' ') {
                Some((k, v)) => (k, v.trim()),
                None => (l.trim(), ""),
            }
        })
        .collect()
}

/// The last value of `key` among the marked lines.
fn last<'a>(m: &[(&str, &'a str)], key: &str) -> Option<&'a str> {
    m.iter().rev().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// Read [`PROBE_SCRIPT`]'s answer.
pub fn parse_probe(out: &str) -> Result<Platform, String> {
    let m = marked(out);
    let kernel = last(&m, "kernel").unwrap_or("");
    let machine = last(&m, "machine").unwrap_or("");
    if kernel.is_empty() || machine.is_empty() {
        return Err(format!(
            "no answer to `uname -s; uname -m` there (got {:?})",
            short(out)
        ));
    }
    Ok(Platform {
        kernel: kernel.to_string(),
        machine: machine.to_string(),
        home: last(&m, "home").unwrap_or("").to_string(),
        found: last(&m, "found")
            .filter(|p| p.starts_with('/'))
            .map(str::to_string),
    })
}

/// At most 200 characters of `s`, cleaned, for a message.
fn short(s: &str) -> String {
    let s = s.trim();
    let mut out: String = s.chars().take(200).collect();
    if s.chars().count() > 200 {
        out.push('…');
    }
    clean(&out).into_owned()
}

/// How the target path was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Placed {
    /// `bin` is a path.
    Configured,
    /// `bin` is a bare name its shell finds there.
    Found,
    /// `bin` is a bare name its shell does not find: `~/.local/bin/<bin>`.
    Default,
}

/// Where agent-swarm goes on a machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Destination {
    /// Absolute path there.
    pub path: String,
    /// A directory to create first (`~/.local/bin` for [`Placed::Default`]).
    pub create_dir: Option<String>,
    pub placed: Placed,
}

/// Where agent-swarm goes, from `[hosts.<name>] bin`, the machine's
/// `$HOME` and where its shell finds a bare `bin`: a path with a `/` is
/// used as it is (`~/` is `home`; a relative one is relative to `home`,
/// where ssh starts commands); a bare name goes where its shell finds it,
/// else to `~/.local/bin/<bin>`. Pure.
pub fn destination(bin: &str, home: &str, found: Option<&str>) -> Result<Destination, String> {
    let bin = bin.trim();
    let in_home = |rest: &str| -> Result<String, String> {
        if !home.starts_with('/') {
            return Err(format!(
                "its home directory is not known (HOME is {:?} there)",
                clean(home)
            ));
        }
        Ok(format!("{}/{rest}", home.trim_end_matches('/')))
    };
    if bin.contains('/') {
        if bin.ends_with('/') {
            return Err(format!(
                "bin {:?} names a directory; give the file's path",
                clean(bin)
            ));
        }
        let path = if let Some(rest) = bin.strip_prefix("~/") {
            in_home(rest)?
        } else if bin.starts_with('/') {
            bin.to_string()
        } else if bin.starts_with('~') {
            return Err(format!(
                "bin {:?}: only `~/` (this user's home) is understood",
                clean(bin)
            ));
        } else {
            in_home(bin)?
        };
        return Ok(Destination {
            path,
            create_dir: None,
            placed: Placed::Configured,
        });
    }
    if bin.is_empty() || bin == "~" || bin == "." || bin == ".." {
        return Err(format!("bin {:?} is not a file name", clean(bin)));
    }
    if let Some(p) = found.filter(|p| p.starts_with('/')) {
        return Ok(Destination {
            path: p.to_string(),
            create_dir: None,
            placed: Placed::Found,
        });
    }
    Ok(Destination {
        path: in_home(&format!(".local/bin/{bin}"))?,
        create_dir: Some(in_home(".local/bin")?),
        placed: Placed::Default,
    })
}

/// `path` as shown and as written to `bin`: `~/…` when it is under `home`.
pub fn tilde(path: &str, home: &str) -> String {
    let h = home.trim_end_matches('/');
    if !h.is_empty() && home.starts_with('/') {
        if let Some(rest) = path.strip_prefix(h).and_then(|r| r.strip_prefix('/')) {
            if !rest.is_empty() {
                return format!("~/{rest}");
            }
        }
    }
    path.to_string()
}

/// The local file to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub path: PathBuf,
    /// This program's own executable.
    pub own: bool,
}

/// Which local file is sent to a machine of this kind: `--from <file>`
/// that file; `--from <directory>` its `agent-swarm-<target>`; without
/// `--from` this program's own executable, only when the machine is what
/// this build runs on. The error names the file needed.
pub fn choose_source(
    from: Option<&Path>,
    host: &str,
    kernel: &str,
    machine: &str,
) -> Result<Source, String> {
    let target = Target::from_uname(kernel, machine);
    let what = format!("{} {}", clean(kernel), clean(machine));
    match from {
        Some(p) if p.is_dir() => match target {
            Some(t) => {
                let f = p.join(t.file_name());
                if f.is_file() {
                    Ok(Source {
                        path: f,
                        own: false,
                    })
                } else {
                    Err(format!(
                        "{host} is {what}: {} has no {} (the release file for it)",
                        p.display(),
                        t.file_name()
                    ))
                }
            }
            None => Err(format!(
                "{host} is {what}: there is no release build for it; pass the file itself \
                 with --from <file>"
            )),
        },
        Some(p) => {
            if p.is_file() {
                Ok(Source {
                    path: p.to_path_buf(),
                    own: false,
                })
            } else if p.exists() {
                Err(format!("{} is not a file", p.display()))
            } else {
                Err(format!("{}: no such file or directory", p.display()))
            }
        }
        None => {
            if same_as_this_build(kernel, machine) {
                Ok(Source {
                    path: own_executable(),
                    own: true,
                })
            } else {
                let ours = format!(
                    "{} {}",
                    std::env::consts::OS,
                    normalize_machine(std::env::consts::ARCH)
                );
                Err(match target {
                    Some(t) => format!(
                        "{host} is {what}, this agent-swarm is built for {ours}: pass --from \
                         <file> with {} (or --from <directory> that holds it)",
                        t.file_name()
                    ),
                    None => format!(
                        "{host} is {what}, this agent-swarm is built for {ours}, and there is no \
                         release build for {what}: build one there and pass it with --from <file>"
                    ),
                })
            }
        }
    }
}

/// This program's executable: `/proc/self/exe` (it still reads the file
/// when the path was replaced meanwhile), else `current_exe`.
fn own_executable() -> PathBuf {
    let proc = PathBuf::from("/proc/self/exe");
    if proc.exists() {
        return proc;
    }
    std::env::current_exe().unwrap_or(proc)
}

/// Refuse an ELF binary for another machine type than `kernel`/`machine`,
/// when that machine is one a static build exists for (Linux x86_64 or
/// aarch64, [`Target`]). A file that is not ELF passes, and so does any
/// file for a machine of another kind (Linux armv7l, riscv64, macOS, ...):
/// there the run check decides, after the file was sent.
pub fn refuse_other_machine(
    head: &[u8],
    file: &Path,
    host: &str,
    kernel: &str,
    machine: &str,
) -> Result<(), String> {
    let (Some(id), Some(t)) = (elf_id(head), Target::from_uname(kernel, machine)) else {
        return Ok(());
    };
    if id.class64 && id.machine == t.elf_machine() {
        return Ok(());
    }
    Err(format!(
        "{} is a program for {}, but {host} is {} {}: nothing was sent (it needs {})",
        file.display(),
        elf_machine_name(id),
        clean(kernel),
        clean(machine),
        t.file_name()
    ))
}

/// What `version --json` printed: `(name, version)` from the last JSON
/// object in it (text before it, a login shell's greeting, is ignored).
pub fn parse_version_json(stdout: &str) -> Option<(String, String)> {
    let starts: Vec<usize> = stdout
        .match_indices('{')
        .map(|(i, _)| i)
        .filter(|&i| i == 0 || stdout.as_bytes()[i - 1] == b'\n')
        .collect();
    for &i in starts.iter().rev() {
        let mut de =
            serde_json::Deserializer::from_str(&stdout[i..]).into_iter::<serde_json::Value>();
        if let Some(Ok(v)) = de.next() {
            let name = v.get("name").and_then(|n| n.as_str());
            let version = v.get("version").and_then(|n| n.as_str());
            if let (Some(n), Some(ver)) = (name, version) {
                return Some((clean(n).into_owned(), clean(ver).into_owned()));
            }
        }
    }
    None
}

/// What `host check`, `host list` and `doctor` say when the other
/// machine's agent-swarm is another version than this one (`None` when it
/// is the same).
pub fn version_note(theirs: &str) -> Option<String> {
    let ours = env!("CARGO_PKG_VERSION");
    (theirs != ours).then(|| format!("it runs agent-swarm {}, this machine {ours}", clean(theirs)))
}

/// Why [`remote_version`] has no version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoVersion {
    /// Nothing at `bin` there (exit 127).
    Missing(String),
    /// Any other reason (not connected, no answer, not agent-swarm).
    Other(String),
}

impl std::fmt::Display for NoVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NoVersion::Missing(s) | NoVersion::Other(s) => f.write_str(s),
        }
    }
}

/// The version of agent-swarm at `host`'s `bin`, over the open connection
/// only (never a login), under `timeout`. The error says why there is
/// none.
pub fn remote_version(ssh: &Ssh, host: &Remote, timeout: Duration) -> Result<String, NoVersion> {
    let out = ssh
        .run(
            host,
            &["version".to_string(), "--json".to_string()],
            None,
            Some(timeout),
        )
        .map_err(|e| NoVersion::Other(e.to_string()))?;
    match parse_version_json(&out.stdout) {
        Some((n, v)) if out.success() && n == "agent-swarm" && !v.is_empty() => Ok(v),
        _ if out.code == Some(127) => Err(NoVersion::Missing(
            SshError::RemoteMissing {
                host: host.name.clone(),
                bin: host.bin.clone(),
            }
            .to_string(),
        )),
        _ => Err(NoVersion::Other(format!(
            "`{} version --json` did not answer as agent-swarm (exit {}){}",
            clean(&host.bin),
            exit_text(out.code),
            stderr_text(&out.stderr)
        ))),
    }
}

fn exit_text(code: Option<i32>) -> String {
    code.map_or_else(|| "by a signal".to_string(), |c| c.to_string())
}

fn stderr_text(stderr: &str) -> String {
    let s = stderr.trim();
    if s.is_empty() {
        String::new()
    } else {
        format!(": {}", crate::core::ssh::remote_text(s))
    }
}

// ---------------------------------------------------------------------------
// The report

/// Why the file that was at the target has no known version: the report
/// says only what is known of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OldUnknown {
    /// It is not executable: it was not asked.
    NotAsked,
    /// Asked, it printed nothing (in time), or the call failed.
    NoAnswer,
    /// It printed something that is not `agent-swarm <version>`.
    NotAgentSwarm,
}

/// How one machine ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Installed,
    /// The same file was there already: nothing sent.
    Same,
    /// `host update`: agent-swarm is not installed there.
    Skipped,
    Failed,
}

/// What `host install` / `host update` did on one machine (`--json`).
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub host: String,
    pub outcome: Outcome,
    /// Where it is (`~/…` under that machine's home).
    pub path: Option<String>,
    pub placed: Option<Placed>,
    /// `uname -s uname -m` there.
    pub platform: Option<String>,
    /// The local file sent (or compared).
    pub source: Option<PathBuf>,
    pub bytes: Option<u64>,
    /// The version there now.
    pub version: Option<String>,
    /// Whether a file was at `path` before.
    pub replaced: Option<bool>,
    /// What that file's `version` printed (`null`: nothing, or it did not
    /// answer).
    pub previous_version: Option<String>,
    /// Why a file that was there has no known version (for the text only).
    #[serde(skip)]
    pub previous_unknown: Option<OldUnknown>,
    /// The same file was there but not executable: it was made executable.
    pub made_executable: bool,
    /// The new `[hosts.<name>] bin`, when it was changed.
    pub bin_set: Option<String>,
    pub error: Option<String>,
    pub ok: bool,
}

impl Report {
    fn new(host: &str) -> Report {
        Report {
            host: host.to_string(),
            outcome: Outcome::Failed,
            path: None,
            placed: None,
            platform: None,
            source: None,
            bytes: None,
            version: None,
            replaced: None,
            previous_version: None,
            previous_unknown: None,
            made_executable: false,
            bin_set: None,
            error: None,
            ok: false,
        }
    }

    /// The lines printed for it.
    pub fn text(&self) -> String {
        let path = self.path.as_deref().map(|p| clean(p).into_owned());
        let path = path.as_deref().unwrap_or("?");
        let version = self.version.as_deref().unwrap_or("?");
        let mut s = match self.outcome {
            Outcome::Installed => {
                let before = match (self.replaced, &self.previous_version) {
                    (Some(true), Some(v)) => format!("was {v}"),
                    (Some(true), None) => match self.previous_unknown {
                        Some(OldUnknown::NotAsked) => {
                            "replaced a file that was not executable; its version was not asked"
                        }
                        Some(OldUnknown::NoAnswer) => "replaced a file that gave no version",
                        Some(OldUnknown::NotAgentSwarm) => {
                            "replaced a file that did not answer as agent-swarm"
                        }
                        None => "replaced a file whose version is not known",
                    }
                    .to_string(),
                    _ => "nothing was there before".to_string(),
                };
                format!(
                    "{}: installed agent-swarm {version} at {path} ({before})",
                    self.host
                )
            }
            Outcome::Same => format!(
                "{}: already the same file at {path} (agent-swarm {version}); nothing sent{}",
                self.host,
                if self.made_executable {
                    "; made it executable (it was not)"
                } else {
                    ""
                }
            ),
            Outcome::Skipped => format!(
                "{0}: skipped: agent-swarm is not installed there (nothing at {path}); install \
                 it with `agent-swarm host install {0}`",
                self.host
            ),
            Outcome::Failed => format!(
                "{}: failed: {}",
                self.host,
                self.error.as_deref().unwrap_or("unknown error")
            ),
        };
        if let Some(b) = &self.bin_set {
            s.push_str(&format!(
                "\n{0}: its shell does not find `{1}` on its PATH; set [hosts.{0}] bin = {2:?}",
                self.host,
                self.bin_before_set(),
                clean(b)
            ));
        }
        s
    }

    fn bin_before_set(&self) -> &str {
        self.path
            .as_deref()
            .and_then(|p| p.rsplit('/').next())
            .unwrap_or("agent-swarm")
    }
}

// ---------------------------------------------------------------------------
// Commands

/// Whether a machine without agent-swarm is skipped (`update`) or gets it
/// (`install`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Install,
    Update,
}

/// What an install leaves alone, for `host setup`, which installs when its
/// own look says so: `host install` and `host update` do what they are
/// told (the default refuses nothing).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Careful {
    /// Replace only a file that answers `version` as agent-swarm (checked
    /// before anything is sent; the same file as the one sent passes).
    pub only_agent_swarm: bool,
    /// Never put an older version over the one there (checked once the
    /// new file answered there, before it is renamed over the old one).
    pub no_older: bool,
}

pub fn install(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    a: &HostInstallArgs,
    json: bool,
) -> Result<ExitCode> {
    let host = remote_of(cfg, &a.name)?;
    let r = one(
        paths,
        cfg,
        ssh,
        &host,
        a.from.as_deref(),
        Mode::Install,
        Careful::default(),
        json,
    );
    finish(&[r], json)
}

pub fn update(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    a: &HostUpdateArgs,
    json: bool,
) -> Result<ExitCode> {
    let hosts = remotes(cfg, &a.names, a.all)?;
    let mut reports = Vec::with_capacity(hosts.len());
    for host in &hosts {
        reports.push(one(
            paths,
            cfg,
            ssh,
            host,
            a.from.as_deref(),
            Mode::Update,
            Careful::default(),
            json,
        ));
    }
    finish(&reports, json)
}

fn finish(reports: &[Report], json: bool) -> Result<ExitCode> {
    if json {
        print_json(&reports)?;
    }
    Ok(if reports.iter().all(|r| r.ok) {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `host install` of one machine for `host setup`: its line printed.
pub(super) fn install_one(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    host: &Remote,
    from: Option<&Path>,
    careful: Careful,
) -> Report {
    one(paths, cfg, ssh, host, from, Mode::Install, careful, false)
}

/// One machine, its line printed (unless `json`) when it is done.
#[allow(clippy::too_many_arguments)]
fn one(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    host: &Remote,
    from: Option<&Path>,
    mode: Mode,
    careful: Careful,
    json: bool,
) -> Report {
    let mut r = Report::new(&host.name);
    if let Err(e) = run(paths, cfg, ssh, host, from, mode, careful, json, &mut r) {
        log::warn!("host {}: {}: {e}", mode_word(mode), host.name);
        r.outcome = Outcome::Failed;
        r.error = Some(e);
    }
    r.ok = r.outcome != Outcome::Failed;
    if !json {
        say(r.text());
    }
    r
}

fn mode_word(m: Mode) -> &'static str {
    match m {
        Mode::Install => "install",
        Mode::Update => "update",
    }
}

/// `sh -c <script> agent-swarm <args>` for the remote login shell.
fn script_line(script: &str, args: &[&str]) -> String {
    let mut line = format!("sh -c {} agent-swarm", remote_quote(script));
    for a in args {
        line.push(' ');
        line.push_str(&remote_quote(a));
    }
    line
}

/// Run a script: its output, whatever its exit (an error only when the
/// call itself failed).
fn script_out(
    ssh: &Ssh,
    host: &Remote,
    script: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Option<Duration>,
) -> Result<crate::core::ssh::Output, SshError> {
    ssh.run_line(host, &script_line(script, args), stdin, timeout)
}

/// What a script's non-zero exit says.
fn exit_error(what: &str, out: &crate::core::ssh::Output) -> String {
    format!(
        "{what} failed there (exit {}){}",
        exit_text(out.code),
        stderr_text(&out.stderr)
    )
}

/// Run a script; a non-zero exit is an error with its stderr.
fn script(
    ssh: &Ssh,
    host: &Remote,
    what: &str,
    script: &str,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: Option<Duration>,
) -> Result<String, String> {
    let out = script_out(ssh, host, script, args, stdin, timeout).map_err(|e| e.to_string())?;
    if !out.success() {
        return Err(exit_error(what, &out));
    }
    Ok(out.stdout)
}

/// What is at the target now.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Present {
    Nothing,
    File {
        sum: (u32, u64),
        /// It starts with `#!`.
        script: bool,
        executable: bool,
    },
    /// A symbolic link, and where it points (as `readlink` or `ls -ld`
    /// said).
    Link(String),
}

#[allow(clippy::too_many_arguments)]
fn run(
    paths: &Paths,
    cfg: &Config,
    ssh: &Ssh,
    host: &Remote,
    from: Option<&Path>,
    mode: Mode,
    careful: Careful,
    json: bool,
    r: &mut Report,
) -> Result<(), String> {
    use_connection(ssh, host, at_terminal(), cfg.ssh.idle_exit_s, json)
        .map_err(|e| e.to_string())?;
    let plat = parse_probe(&script(
        ssh,
        host,
        "`uname`",
        PROBE_SCRIPT,
        &[&host.bin],
        None,
        None,
    )?)?;
    r.platform = Some(plat.describe());
    let dest = destination(&host.bin, &plat.home, plat.found.as_deref())?;
    let shown = tilde(&dest.path, &plat.home);
    r.path = Some(shown.clone());
    r.placed = Some(dest.placed);
    let present = present(ssh, host, &dest.path)?;
    refuse_link_or_script(&present, &shown, &host.name)?;
    r.replaced = Some(present != Present::Nothing);
    if mode == Mode::Update && present == Present::Nothing {
        r.outcome = Outcome::Skipped;
        return Ok(());
    }
    if let Present::File { executable, .. } = present {
        if !executable {
            r.previous_unknown = Some(OldUnknown::NotAsked);
        } else {
            match old_version(ssh, host, &dest.path) {
                Ok(v) => r.previous_version = Some(v),
                Err(u) => r.previous_unknown = Some(u),
            }
        }
    }
    let src = choose_source(from, &host.name, &plat.kernel, &plat.machine)?;
    r.source = Some(if src.own {
        std::env::current_exe().unwrap_or_else(|_| src.path.clone())
    } else {
        src.path.clone()
    });
    let shown_src = r.source.clone().unwrap_or_else(|| src.path.clone());
    let bytes =
        std::fs::read(&src.path).map_err(|e| format!("reading {}: {e}", shown_src.display()))?;
    refuse_key_file(&bytes, &shown_src)?;
    refuse_other_machine(&bytes, &shown_src, &host.name, &plat.kernel, &plat.machine)?;
    let sum = cksum(&bytes);
    r.bytes = Some(sum.1);
    if let Present::File {
        sum: there,
        executable,
        ..
    } = present
    {
        if there == sum {
            // Nothing is sent; the rest still happens.
            r.outcome = Outcome::Same;
            if !executable {
                script(
                    ssh,
                    host,
                    "making it executable",
                    CHMOD_SCRIPT,
                    &[&dest.path],
                    None,
                    None,
                )
                .map_err(|e| {
                    format!(
                        "the same file is at {} but is not executable, and {e}",
                        clean(&shown)
                    )
                })?;
                r.made_executable = true;
            }
            return after_replace(paths, ssh, host, &shown, "the same file is at", r);
        }
    }
    if careful.only_agent_swarm && present != Present::Nothing && r.previous_version.is_none() {
        let why = match r.previous_unknown {
            Some(OldUnknown::NotAsked) => "it is not executable",
            Some(OldUnknown::NotAgentSwarm) => "it answered as another program",
            Some(OldUnknown::NoAnswer) | None => "it gave no answer",
        };
        return Err(format!(
            "{} there does not answer `version` as agent-swarm ({why}): nothing was sent and it \
             is unchanged (`agent-swarm host install {}` replaces it)",
            clean(&shown),
            host.name
        ));
    }
    let not_older_than = if careful.no_older {
        r.previous_version.as_deref()
    } else {
        None
    };
    let tmp = temp_path(&dest.path);
    let version = match place(ssh, host, &tmp, &dest, &bytes, sum, not_older_than) {
        Ok(v) => v,
        Err(f) => {
            let what = shown_src.display().to_string();
            return Err(failed(ssh, host, &plat, &tmp, &shown, &present, &what, f));
        }
    };
    r.outcome = Outcome::Installed;
    r.version = Some(version);
    log::info!(
        "host {}: {}: agent-swarm installed at {}",
        mode_word(mode),
        host.name,
        clean(&dest.path)
    );
    after_replace(paths, ssh, host, &shown, "installed at", r)
}

/// Refuse a key file (PEM, `-----BEGIN …`, or PuTTY's) given by mistake
/// for the program: it is never sent. (An ELF file is a program.)
pub fn refuse_key_file(head: &[u8], file: &Path) -> Result<(), String> {
    if elf_id(head).is_some() {
        return Ok(());
    }
    let start = String::from_utf8_lossy(&head[..head.len().min(4096)]);
    let t = start.trim_start();
    if t.starts_with("-----BEGIN")
        || t.starts_with("PuTTY-User-Key-File")
        || start.contains("PRIVATE KEY-----")
    {
        return Err(format!(
            "{} is a key, not a program: nothing was sent",
            file.display()
        ));
    }
    Ok(())
}

/// A symbolic link or a script (a wrapper that sets `AGENT_SWARM_*` and
/// runs the real binary) at the target is not replaced.
fn refuse_link_or_script(present: &Present, shown: &str, name: &str) -> Result<(), String> {
    match present {
        Present::Link(to) => Err(format!(
            "{} there is a symbolic link to {}; nothing was changed. Point [hosts.{name}] bin \
             at the binary itself, or replace the link by hand",
            clean(shown),
            clean(to)
        )),
        Present::File { script: true, .. } => Err(format!(
            "{} there is a script (it starts with `#!`), not the agent-swarm binary (a \
             wrapper?); nothing was changed. Point [hosts.{name}] bin at the binary it runs, \
             or replace it by hand",
            clean(shown)
        )),
        _ => Ok(()),
    }
}

/// Read [`STATE_SCRIPT`]'s answer for the target.
fn present(ssh: &Ssh, host: &Remote, path: &str) -> Result<Present, String> {
    let out = script(
        ssh,
        host,
        "looking at the target",
        STATE_SCRIPT,
        &[path],
        None,
        None,
    )?;
    parse_present(&out, path)
}

fn parse_present(out: &str, path: &str) -> Result<Present, String> {
    let m = marked(out);
    if let Some(to) = last(&m, "link") {
        // `ls -ld` (no `readlink` there): what follows `<path> -> `
        let marker = format!("{path} -> ");
        let to = to.find(&marker).map_or(to, |i| &to[i + marker.len()..]);
        return Ok(Present::Link(to.to_string()));
    }
    if last(&m, "none").is_some() {
        return Ok(Present::Nothing);
    }
    if last(&m, "notfile").is_some() {
        return Err(format!("{} there is not a regular file", clean(path)));
    }
    let Some(sum) = last(&m, "sum").and_then(parse_cksum) else {
        return Err(format!(
            "no checksum of {} from there (got {:?})",
            clean(path),
            short(out)
        ));
    };
    Ok(Present::File {
        sum,
        script: last(&m, "script").is_some(),
        executable: last(&m, "exec").is_some(),
    })
}

/// What the file at the target says its version is, or why there is none
/// (no answer as agent-swarm within [`OLD_VERSION_TIMEOUT`] never fails
/// the install).
fn old_version(ssh: &Ssh, host: &Remote, path: &str) -> Result<String, OldUnknown> {
    let timeout = OLD_VERSION_TIMEOUT.min(ssh.command_timeout());
    match script_out(ssh, host, OLD_VERSION_SCRIPT, &[path], None, Some(timeout)) {
        Ok(out) => parse_old_version(&out.stdout),
        Err(e) => {
            log::debug!("host {}: version of {}: {e}", host.name, clean(path));
            Err(OldUnknown::NoAnswer)
        }
    }
}

/// Read [`OLD_VERSION_SCRIPT`]'s answer: `agent-swarm <version>`; no line,
/// or an empty one, is no answer.
fn parse_old_version(out: &str) -> Result<String, OldUnknown> {
    let v = last(&marked(out), "old").unwrap_or("");
    if v.is_empty() {
        return Err(OldUnknown::NoAnswer);
    }
    v.strip_prefix("agent-swarm ")
        .map(|v| clean(v.trim()).into_owned())
        .filter(|v| !v.is_empty())
        .ok_or(OldUnknown::NotAgentSwarm)
}

/// Why placing the new file failed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    why: String,
    /// The run check said why the file does not run (then `why` is empty).
    check: Option<RunCheckError>,
    /// The new file's name held something that was not this run's: it is
    /// left alone.
    not_ours: bool,
    /// The rename's call failed (not the command): the target may have
    /// been replaced.
    maybe_replaced: bool,
    /// The rename's call failed and the new file was still there when
    /// looked at: a `mv` there may still rename it (the call ended here
    /// before it ended there).
    rename_unsettled: bool,
    /// The send's ssh client never started: nothing was sent, there is no
    /// new file.
    unsent: bool,
    /// The new file answered an older version than the one there (new,
    /// there): it was not renamed over it ([`Careful::no_older`]).
    older: Option<(String, String)>,
}

impl Failure {
    fn new(why: String) -> Failure {
        Failure {
            why,
            check: None,
            not_ours: false,
            maybe_replaced: false,
            rename_unsettled: false,
            unsent: false,
            older: None,
        }
    }
}

/// Send the file to `tmp`, compare its checksum, make it executable, check
/// that it runs, rename it over the target: the version it answered. With
/// `not_older_than` (the version there), a new file of an older version is
/// not renamed.
fn place(
    ssh: &Ssh,
    host: &Remote,
    tmp: &str,
    dest: &Destination,
    bytes: &[u8],
    sum: (u32, u64),
    not_older_than: Option<&str>,
) -> Result<String, Failure> {
    send(ssh, host, tmp, dest, bytes, sum)?;
    script(
        ssh,
        host,
        "making the new file executable",
        CHMOD_SCRIPT,
        &[tmp],
        None,
        None,
    )
    .map_err(Failure::new)?;
    let version = run_check(ssh, host, tmp).map_err(|e| Failure {
        check: Some(e),
        ..Failure::new(String::new())
    })?;
    if let Some(there) = not_older_than {
        if super::setup::compare_versions(&version, there) == Some(std::cmp::Ordering::Less) {
            return Err(Failure {
                older: Some((version, there.to_string())),
                ..Failure::new(String::new())
            });
        }
    }
    let why = match script_out(ssh, host, REPLACE_SCRIPT, &[tmp, &dest.path], None, None) {
        Ok(out) if out.success() => return Ok(version),
        // 255 is ssh's own code: the call was cut off (the `sh` or `mv`
        // there perhaps ended by a signal after the rename), not `mv`'s
        Ok(out) if out.code == Some(255) => exit_error("renaming the new file", &out),
        // `mv` said it failed: nothing was renamed
        Ok(out) if out.code.is_some() => {
            return Err(Failure::new(exit_error("renaming the new file", &out)));
        }
        Ok(out) => format!(
            "renaming the new file: ssh ended by a signal{}",
            stderr_text(&out.stderr)
        ),
        Err(e) => format!("renaming the new file: {e}"),
    };
    // The call failed: the rename may or may not have happened. Look.
    match look(ssh, host, tmp, &dest.path) {
        Ok((tmp_there, Some(there))) if there == sum => {
            log::warn!(
                "host {}: {why}; but {} is the new file now",
                host.name,
                clean(&dest.path)
            );
            // The same bytes reached the target another way (another
            // install of the same file at the same time): this run's file
            // is not needed any more.
            if tmp_there {
                if let Err(e) = script(
                    ssh,
                    host,
                    "removing the new file",
                    REMOVE_SCRIPT,
                    &[tmp],
                    None,
                    None,
                ) {
                    log::warn!("host {}: {e}; {} may be left there", host.name, clean(tmp));
                }
            }
            Ok(version)
        }
        // The `mv` there may still be running (the call ended here first):
        // what the remove finds says whether it renamed in between.
        Ok((true, _)) => Err(Failure {
            rename_unsettled: true,
            ..Failure::new(why)
        }),
        Ok((false, _)) => Err(Failure {
            maybe_replaced: true,
            ..Failure::new(format!(
                "{why}; afterwards the new file was gone and the target is not it (another \
                 install at the same time?)"
            ))
        }),
        Err(e) => Err(Failure {
            maybe_replaced: true,
            ..Failure::new(format!("{why}; looking at it afterwards failed: {e}"))
        }),
    }
}

/// [`LOOK_SCRIPT`]: whether the new file is still there, and the target's
/// checksum.
fn look(
    ssh: &Ssh,
    host: &Remote,
    tmp: &str,
    target: &str,
) -> Result<(bool, Option<(u32, u64)>), String> {
    let out = script(
        ssh,
        host,
        "looking at the target",
        LOOK_SCRIPT,
        &[tmp, target],
        None,
        None,
    )?;
    Ok(parse_look(&out))
}

fn parse_look(out: &str) -> (bool, Option<(u32, u64)>) {
    let m = marked(out);
    (
        last(&m, "tmp").is_some(),
        last(&m, "sum").and_then(parse_cksum),
    )
}

/// The message of a failed [`place`]: why, what state the target is in,
/// and what became of the new file (removed here when it is this run's).
#[allow(clippy::too_many_arguments)]
fn failed(
    ssh: &Ssh,
    host: &Remote,
    plat: &Platform,
    tmp: &str,
    shown: &str,
    present: &Present,
    source: &str,
    f: Failure,
) -> String {
    let new_file = if f.not_ours {
        NewFile::NotOurs
    } else if f.unsent {
        NewFile::Unsent
    } else {
        new_file_after_remove(script(
            ssh,
            host,
            "removing the new file",
            REMOVE_SCRIPT,
            &[tmp],
            None,
            None,
        ))
    };
    failure_text(&host.name, plat, tmp, shown, present, source, f, new_file)
}

/// What [`REMOVE_SCRIPT`]'s answer (or its failed call) says became of the
/// new file.
fn new_file_after_remove(answer: Result<String, String>) -> NewFile {
    match answer {
        Ok(out) if last(&marked(&out), "removed").is_some() => NewFile::Removed,
        Ok(_) => NewFile::NoneLeft,
        Err(e) => NewFile::MaybeLeft(e),
    }
}

/// What became of the new file after a failed [`place`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum NewFile {
    /// Its name held something that was not this run's: left alone.
    NotOurs,
    /// Nothing was sent.
    Unsent,
    /// It was there and was removed now.
    Removed,
    /// Nothing was there to remove.
    NoneLeft,
    /// Removing it failed (why).
    MaybeLeft(String),
}

/// The message of a failed [`place`], once it is known what became of the
/// new file. Pure.
#[allow(clippy::too_many_arguments)]
fn failure_text(
    name: &str,
    plat: &Platform,
    tmp: &str,
    shown: &str,
    present: &Present,
    source: &str,
    f: Failure,
    new_file: NewFile,
) -> String {
    let tmp_shown = clean(&tilde(tmp, &plat.home)).into_owned();
    // Only a new file removed now can no longer be renamed by a `mv` still
    // on its way there.
    let removed = new_file == NewFile::Removed;
    let new_file = match new_file {
        NewFile::NotOurs => format!("{tmp_shown} there was left as it was"),
        NewFile::Unsent => "nothing was sent".to_string(),
        NewFile::Removed => format!("the new file {tmp_shown} was removed"),
        NewFile::NoneLeft => "no new file was left".to_string(),
        NewFile::MaybeLeft(e) => {
            format!("the new file may be left at {tmp_shown} (removing it failed: {e})")
        }
    };
    let old = if f.maybe_replaced || (f.rename_unsettled && !removed) {
        format!(
            "whether {} was replaced is not known (run the command again to see)",
            clean(shown)
        )
    } else if *present == Present::Nothing {
        "nothing was installed".to_string()
    } else {
        "the old file is unchanged".to_string()
    };
    let why = match f.check {
        _ if f.older.is_some() => {
            let (new, there) = f.older.unwrap_or_default();
            format!(
                "{source} is agent-swarm {}, older than the {} there, and is not put over it \
                 (`agent-swarm host install {name}` does that)",
                clean(&new),
                clean(&there)
            )
        }
        Some(RunCheckError::OtherMachine(why)) => {
            let hint = match Target::from_uname(&plat.kernel, &plat.machine) {
                Some(t) => format!("a static build ({}) with --from", t.file_name()),
                None => "a build for that machine with --from".to_string(),
            };
            format!("{source} does not run on {name} ({why}); use {hint}")
        }
        Some(RunCheckError::NoExec(why)) => format!(
            "the new file cannot be executed in that directory on {name} (a file system mounted \
             noexec, or its permissions): {why}"
        ),
        Some(RunCheckError::Unchecked(why)) => {
            format!("the check could not be made whether {source} runs on {name}: {why}")
        }
        None => f.why,
    };
    format!("{why}; {old}; {new_file}")
}

/// Send `bytes` to `tmp` there and compare its checksum.
fn send(
    ssh: &Ssh,
    host: &Remote,
    tmp: &str,
    dest: &Destination,
    bytes: &[u8],
    sum: (u32, u64),
) -> Result<(), Failure> {
    let (dir, base) = split_path(&dest.path);
    let (crc, size) = (sum.0.to_string(), sum.1.to_string());
    let line = script_line(
        SEND_SCRIPT,
        &[
            tmp,
            dest.create_dir.as_deref().unwrap_or(""),
            dir,
            base,
            &crc,
            &size,
        ],
    );
    // A client that never started (the connection was gone before the
    // send) sent nothing: there is no new file to remove or to report.
    let out = ssh
        .try_run_line(host, &line, Some(bytes), Some(SEND_TIMEOUT))
        .map_err(|e| Failure {
            unsent: !e.started,
            ..Failure::new(format!("sending the file: {}", e.error))
        })?;
    read_send(&out, tmp, sum)
}

/// Read [`SEND_SCRIPT`]'s answer: whether the file arrived whole. Pure.
fn read_send(out: &crate::core::ssh::Output, tmp: &str, sum: (u32, u64)) -> Result<(), Failure> {
    let there = last(&marked(&out.stdout), "sum").and_then(parse_cksum);
    let changed = |there: (u32, u64)| {
        format!(
            "the file arrived changed or cut off (checksum there {} {}, here {} {})",
            there.0, there.1, sum.0, sum.1
        )
    };
    match (out.code, there) {
        (Some(0), Some(t)) if t == sum => Ok(()),
        (Some(0) | Some(SEND_CHANGED), Some(t)) => Err(Failure::new(changed(t))),
        (Some(0), None) => Err(Failure::new(format!(
            "no checksum of the sent file from there (got {:?})",
            short(&out.stdout)
        ))),
        (Some(SEND_EXISTS), _) if last(&marked(&out.stdout), "exists").is_some() => Err(Failure {
            not_ours: true,
            ..Failure::new(format!(
                "something named {} is there already (not this run's); nothing was written \
                 through it",
                clean(tmp)
            ))
        }),
        _ => Err(Failure::new(exit_error("writing the new file", out))),
    }
}

/// Why the new file did not answer as agent-swarm.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RunCheckError {
    /// It ran and failed or answered as something else, or it is not a
    /// program for this machine (exec format error, a missing loader):
    /// another build is needed.
    OtherMachine(String),
    /// 126 with "permission denied" (any case): it may not be executed in that
    /// directory (a `noexec` file system, permissions).
    NoExec(String),
    /// The call itself failed (a time limit, a lost connection): nothing
    /// is known about the file.
    Unchecked(String),
}

/// Run the new file there with `version --json`: its version when it
/// answers as agent-swarm, else why not.
fn run_check(ssh: &Ssh, host: &Remote, tmp: &str) -> Result<String, RunCheckError> {
    let out = script_out(ssh, host, RUN_CHECK_SCRIPT, &[tmp], None, None)
        .map_err(|e| RunCheckError::Unchecked(e.to_string()))?;
    match parse_version_json(&out.stdout) {
        Some((n, v)) if out.success() && n == "agent-swarm" && !v.is_empty() => Ok(v),
        _ => Err(why_not_run(out.code, &out.stdout, &out.stderr)),
    }
}

/// Why a run check that did not answer as agent-swarm failed, from its
/// exit, stdout and stderr. Pure.
fn why_not_run(code: Option<i32>, stdout: &str, stderr: &str) -> RunCheckError {
    let said = if stderr.trim().is_empty() {
        short(stdout)
    } else {
        crate::core::ssh::remote_text(stderr.trim())
    };
    let text = if said.is_empty() {
        format!("exit {}, no answer", exit_text(code))
    } else {
        format!("exit {}: {said}", exit_text(code))
    };
    match code {
        None => RunCheckError::Unchecked(format!("ssh ended by a signal ({text})")),
        // zsh as `sh` says "permission denied", in lower case
        Some(126) if said.to_ascii_lowercase().contains("permission denied") => {
            RunCheckError::NoExec(text)
        }
        Some(_) => RunCheckError::OtherMachine(text),
    }
}

/// After the rename (or with the same file there): agent-swarm must answer
/// through the configured `bin` (as `-H` runs it). A bare `bin` its shell
/// does not find is set to the path it is at. `verb` says what happened
/// (`installed at`, `the same file is at`).
fn after_replace(
    paths: &Paths,
    ssh: &Ssh,
    host: &Remote,
    shown: &str,
    verb: &str,
    r: &mut Report,
) -> Result<(), String> {
    match remote_version(ssh, host, ssh.command_timeout()) {
        Ok(v) => {
            r.version = Some(v);
            return Ok(());
        }
        Err(NoVersion::Missing(_)) if !host.bin.contains('/') => {}
        Err(e) => {
            return Err(format!(
                "{verb} {}, but agent-swarm does not answer through [hosts.{}] bin = {:?}: {e}",
                clean(shown),
                host.name,
                clean(&host.bin)
            ));
        }
    }
    config::set_host_bin(
        &paths.config_file(),
        &paths.config_lock_file(),
        &host.name,
        shown,
    )
    .map_err(|e| {
        format!(
            "{verb} {}, but its shell does not find `{}`, and setting [hosts.{}] bin failed: {e}",
            clean(shown),
            clean(&host.bin),
            host.name
        )
    })?;
    r.bin_set = Some(shown.to_string());
    let fixed = Remote {
        bin: shown.to_string(),
        ..host.clone()
    };
    let v = remote_version(ssh, &fixed, ssh.command_timeout()).map_err(|e| {
        format!(
            "{verb} {} and set [hosts.{}] bin to it, but it does not answer there: {e}",
            clean(shown),
            host.name
        )
    })?;
    r.version = Some(v);
    Ok(())
}

#[cfg(test)]
mod tests;
