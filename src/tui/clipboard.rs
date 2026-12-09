//! Copying text to the clipboard.
//!
//! The desktop's own tool when there is one (`wl-copy` under Wayland,
//! `xclip` or `xsel` under X11, `pbcopy` on macOS); otherwise the OSC 52
//! escape sequence, which asks the terminal to set its clipboard and so
//! also works over SSH (most terminals accept it; tmux needs
//! `set-clipboard on`).

use std::io::{self, Write};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::core::util;

/// How a text got to the clipboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// A clipboard tool took it.
    Tool,
    /// The terminal was asked (OSC 52): it does not answer, so whether it
    /// took the text is not known.
    Terminal,
}

/// The clipboard tools to try, in order: the program, its arguments and the
/// environment variable that must be set for it to be of use.
const TOOLS: [(&str, &[&str], Option<&str>); 4] = [
    ("wl-copy", &[], Some("WAYLAND_DISPLAY")),
    ("xclip", &["-selection", "clipboard"], Some("DISPLAY")),
    ("xsel", &["--clipboard", "--input"], Some("DISPLAY")),
    ("pbcopy", &[], None),
];

/// How long a clipboard tool may take (it runs on the UI thread): one that
/// hangs, on a display that does not answer, is killed and the next way is
/// tried.
const TOOL_TIMEOUT: Duration = Duration::from_secs(2);

/// Copy `text` to the clipboard: with the first tool that takes it, else by
/// writing the OSC 52 sequence to `term`.
pub fn copy(text: &str, term: &mut impl Write) -> Result<Via, String> {
    let usable = TOOLS.iter().filter(|(prog, _, env)| {
        env.is_none_or(|v| std::env::var_os(v).is_some_and(|v| !v.is_empty()))
            && util::which(prog).is_some()
    });
    for (prog, args, _) in usable {
        match pipe_to(prog, args, text) {
            Ok(()) => return Ok(Via::Tool),
            Err(e) => log::warn!("clipboard: {prog}: {e}"),
        }
    }
    term.write_all(osc52(text).as_bytes())
        .and_then(|()| term.flush())
        .map(|()| Via::Terminal)
        .map_err(|e| e.to_string())
}

/// Run the tool with `text` on its stdin, for at most [`TOOL_TIMEOUT`]. Its
/// output is discarded: these tools leave a process behind that holds the
/// selection, and that would keep a pipe open.
fn pipe_to(prog: &str, args: &[&str], text: &str) -> io::Result<()> {
    let mut child = Command::new(prog)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let written = match child.stdin.take() {
        Some(mut stdin) => stdin.write_all(text.as_bytes()),
        None => Ok(()),
    };
    // (the text is in the pipe by now, or the tool is gone: a small text
    // never waits for a reader)
    let deadline = Instant::now() + TOOL_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::other(format!(
                "no answer in {} ms",
                TOOL_TIMEOUT.as_millis()
            )));
        }
        thread::sleep(Duration::from_millis(5));
    };
    written?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("{status}")))
    }
}

/// The OSC 52 sequence that sets the clipboard to `text`.
fn osc52(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", base64(text.as_bytes()))
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = u32::from(b[0]) << 16 | u32::from(b[1]) << 8 | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                let idx = (n >> (18 - 6 * i)) & 63;
                out.push(char::from(ALPHABET[idx as usize]));
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_pads() {
        for (plain, encoded) in [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
            ("é ✓", "w6kg4pyT"),
        ] {
            assert_eq!(base64(plain.as_bytes()), encoded, "{plain:?}");
        }
    }

    #[test]
    fn a_tool_gets_the_text_and_its_failure_is_an_error() {
        let dir = std::env::temp_dir().join(format!("as-clip-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let out = dir.join("out");
        let script = format!("cat > {}", util::sh_quote(&out.to_string_lossy()));
        pipe_to("sh", &["-c", &script], "pr 9").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "pr 9");
        let e = pipe_to("sh", &["-c", "cat > /dev/null; exit 3"], "pr 9").unwrap_err();
        assert!(e.to_string().contains('3'), "{e}");
        assert!(pipe_to("/nonexistent/clipboard-tool", &[], "pr 9").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_tool_that_hangs_is_killed() {
        let t = Instant::now();
        let e = pipe_to("sleep", &["60"], "pr 9").unwrap_err();
        assert!(e.to_string().contains("no answer"), "{e}");
        assert!(t.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn osc52_sets_the_clipboard() {
        assert_eq!(osc52("pr 9"), "\x1b]52;c;cHIgOQ==\x07");
    }
}
