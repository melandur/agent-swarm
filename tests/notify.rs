//! Notifications through the real binary: a hook's status change starts
//! the detached deliverer, which runs the configured sound player and
//! `notify-send` (fakes here that record their arguments, so no test ever
//! makes a sound or shows a popup).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Output, Stdio};
use std::time::Duration;

use common::{Env, secs, wait_until};
use serde_json::Value;

struct Fakes {
    dir: PathBuf,
    log: PathBuf,
    sound: PathBuf,
}

/// A fake `notify-send` and a fake player that append one line per call
/// to a log (`name [arg] [arg] ...`), and a sound file.
fn fakes(env: &Env) -> Fakes {
    let dir = env.root.path().join("fakebin");
    std::fs::create_dir_all(&dir).unwrap();
    let log = env.root.path().join("notify.log");
    for name in ["notify-send", "player"] {
        let p = dir.join(name);
        std::fs::write(
            &p,
            format!(
                // one write per call: the player and notify-send run at
                // the same time, and appends of one write never interleave
                "#!/bin/sh\nline='{name}'\nfor a in \"$@\"; do line=\"$line [$a]\"; done\nprintf '%s\\n' \"$line\" >> '{}'\n",
                log.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let sound = env.root.path().join("ding.wav");
    std::fs::write(&sound, b"RIFF").unwrap();
    Fakes { dir, log, sound }
}

/// Append a `[notify]` table to the test config.
fn configure(env: &Env, notify: &str) {
    let p = env.root.path().join("config/config.toml");
    let mut f = std::fs::OpenOptions::new().append(true).open(p).unwrap();
    writeln!(f, "\n[notify]\n{notify}").unwrap();
}

impl Fakes {
    fn config(&self, extra: &str) -> String {
        format!(
            "sound = \"{}\"\nplayer = [\"{}\"]\n{extra}",
            self.sound.display(),
            self.dir.join("player").display()
        )
    }

    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Wait for `n` logged calls in all.
    fn wait_for(&self, n: usize) -> Vec<String> {
        wait_until(&format!("{n} notify calls"), secs(10), || {
            self.lines().len() >= n
        });
        self.lines()
    }

    /// No more calls than `n` (the deliverer is detached: give a stray one
    /// time to show up).
    fn still(&self, n: usize) {
        std::thread::sleep(Duration::from_millis(600));
        assert_eq!(self.lines().len(), n, "{:#?}", self.lines());
    }
}

/// [`Env::hook`] with the fakes first in PATH.
fn hook(env: &Env, f: &Fakes, event: &str, id: &str, payload: &str) -> Output {
    let path = format!("{}:{}", f.dir.display(), std::env::var("PATH").unwrap());
    let mut child = env
        .cmd()
        .env("PATH", path)
        .args(["hook", event, "--session", id, "--data-dir"])
        .arg(env.data_dir())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(payload.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success() && o.stdout.is_empty(), "{o:?}");
    o
}

fn add_claude(env: &Env, title: &str, group: &str) -> String {
    let work = env.work.to_string_lossy().into_owned();
    let v: Value = env.json(&["add", &work, "-t", title, "-g", group, "-c", "claude"]);
    v["id"].as_str().unwrap().to_string()
}

#[test]
fn finished_turns_and_prompts_play_and_pop_up_once() {
    let env = Env::new();
    let f = fakes(&env);
    configure(&env, &f.config("desktop = true\ntimeout_ms = 2500\n"));
    let id = add_claude(&env, "api", "work");

    hook(&env, &f, "UserPromptSubmit", &id, "{}");
    f.still(0);

    hook(
        &env,
        &f,
        "Stop",
        &id,
        r#"{"last_assistant_message":"**Fixed** the <parser> & tests.\n\nDetails."}"#,
    );
    let mut lines = f.wait_for(2);
    lines.sort();
    assert_eq!(lines[1], format!("player [{}]", f.sound.display()));
    // the icon is agent-swarm's logo, written to the data dir
    let icon = env.data_dir().join("icon.png");
    assert_eq!(
        lines[0],
        format!(
            "notify-send [--app-name=agent-swarm] [--urgency=normal] [--expire-time=2500] \
             [--icon={}] \
             [--hint=string:x-canonical-private-synchronous:agent-swarm-{id}] [--] \
             [work/api finished] [Fixed the &lt;parser&gt; &amp; tests.]",
            icon.display()
        )
    );
    assert!(std::fs::read(&icon).unwrap().starts_with(b"\x89PNG"));
    // the same turn reported twice: once
    hook(&env, &f, "Stop", &id, "{}");
    f.still(2);

    // a permission prompt (two hooks for one prompt): once
    hook(&env, &f, "PreToolUse", &id, r#"{"tool_name":"Bash"}"#);
    hook(
        &env,
        &f,
        "PermissionRequest",
        &id,
        r#"{"tool_name":"Bash"}"#,
    );
    hook(
        &env,
        &f,
        "Notification",
        &id,
        r#"{"notification_type":"permission_prompt","message":"Claude needs your permission to use Bash"}"#,
    );
    let lines = f.wait_for(4);
    assert!(
        lines[2..]
            .iter()
            .any(|l| l.contains("[work/api needs input] [permission to use Bash]")),
        "{lines:#?}"
    );
    f.still(4);
    // a parallel tool call (or a subagent's) finishing between the two
    // hooks of the next prompt: still once
    hook(&env, &f, "PostToolUse", &id, r#"{"tool_name":"Bash"}"#);
    hook(
        &env,
        &f,
        "PermissionRequest",
        &id,
        r#"{"tool_name":"Edit"}"#,
    );
    hook(&env, &f, "PostToolUse", &id, r#"{"tool_name":"Read"}"#);
    hook(
        &env,
        &f,
        "PostToolUse",
        &id,
        r#"{"tool_name":"Read","agent_id":"sub-1"}"#,
    );
    hook(
        &env,
        &f,
        "Notification",
        &id,
        r#"{"notification_type":"permission_prompt","message":"Claude needs your permission to use Edit"}"#,
    );
    let lines = f.wait_for(6);
    assert!(
        lines[4..]
            .iter()
            .any(|l| l.contains("[work/api needs input] [permission to use Edit]")),
        "{lines:#?}"
    );
    f.still(6);

    // only the events asked for
    let p = env.root.path().join("config/config.toml");
    let text = std::fs::read_to_string(&p).unwrap();
    std::fs::write(
        &p,
        text.replace("desktop = true", "desktop = true\nevents = [\"error\"]"),
    )
    .unwrap();
    hook(&env, &f, "UserPromptSubmit", &id, "{}");
    hook(&env, &f, "Stop", &id, "{}");
    f.still(6);
    hook(&env, &f, "UserPromptSubmit", &id, "{}");
    hook(&env, &f, "StopFailure", &id, r#"{"error":"overloaded"}"#);
    let lines = f.wait_for(8);
    assert!(
        lines[6..]
            .iter()
            .any(|l| l.contains("[work/api failed] [API error: overloaded]")),
        "{lines:#?}"
    );
}

#[test]
fn nothing_happens_while_notify_is_off() {
    let env = Env::new();
    let f = fakes(&env);
    // a player but no sound, no popup
    configure(
        &env,
        &format!("player = [\"{}\"]", f.dir.join("player").display()),
    );
    let id = add_claude(&env, "api", "work");
    hook(&env, &f, "UserPromptSubmit", &id, "{}");
    hook(
        &env,
        &f,
        "Stop",
        &id,
        r#"{"last_assistant_message":"done"}"#,
    );
    f.still(0);
}

#[test]
fn the_cli_lists_plays_and_tests() {
    let env = Env::new();
    let f = fakes(&env);
    let path = format!("{}:{}", f.dir.display(), std::env::var("PATH").unwrap());
    let run = |args: &[&str]| env.cmd().env("PATH", &path).args(args).output().unwrap();

    // nothing set up: test says so
    let o = run(&["notify", "test"]);
    assert!(!o.status.success());
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(
        err.contains("no sound and shows no popup for done"),
        "{err}"
    );

    // own sounds in <config>/sounds/
    let own = env.root.path().join("config/sounds");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join("chime.oga"), b"x").unwrap();
    let v: Value = env.json(&["notify", "sounds"]);
    let names: Vec<&str> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    // the bundled ones too, the own chime replacing the bundled one
    for n in ["chime", "doorbell", "success"] {
        assert!(names.contains(&n), "{names:?}");
    }
    let chime = v.as_array().unwrap().iter().find(|s| s["name"] == "chime");
    assert_eq!(chime.unwrap()["builtin"], false);
    let o = run(&["notify", "sounds"]);
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(
        out.lines()
            .any(|l| l.starts_with("doorbell") && l.ends_with("built in")),
        "{out}"
    );

    configure(&env, &f.config("desktop = true\n"));
    let o = run(&["notify", "play", "chime"]);
    assert!(o.status.success(), "{o:?}");
    assert_eq!(
        f.lines(),
        [format!("player [{}]", own.join("chime.oga").display())]
    );
    // a bundled sound plays from the data dir, written there first
    let o = run(&["notify", "play", "doorbell"]);
    assert!(o.status.success(), "{o:?}");
    let doorbell = env.data_dir().join("sounds/doorbell.oga");
    assert_eq!(f.lines()[1], format!("player [{}]", doorbell.display()));
    assert!(std::fs::read(&doorbell).unwrap().starts_with(b"OggS"));
    let o = run(&["notify", "play", "no-such-sound"]);
    assert!(!o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("unknown sound 'no-such-sound'"));

    let o = run(&["notify", "test", "--event", "input"]);
    assert!(o.status.success(), "{o:?}");
    let lines = f.lines();
    assert_eq!(lines.len(), 4, "{lines:#?}");
    assert!(
        lines
            .iter()
            .any(|l| l.contains("[agent-swarm needs input] [a test input notification]")),
        "{lines:#?}"
    );
    let o = run(&["notify", "test", "--event", "nope"]);
    assert!(!o.status.success());
}

#[test]
fn the_volume_reaches_the_player_and_doctor_tells_when_it_cannot() {
    let env = Env::new();
    let f = fakes(&env);
    // a fake mpv (one of the players with a volume option)
    let mpv = f.dir.join("mpv");
    std::fs::copy(f.dir.join("player"), &mpv).unwrap();
    configure(
        &env,
        &format!(
            "player = [\"{}\", \"--really-quiet\"]\nvolume = 50\nsound = \"chime\"",
            mpv.display()
        ),
    );
    let o = env.cmd().args(["notify", "play"]).output().unwrap();
    assert!(o.status.success(), "{o:?}");
    // (the fake logs under the name it was written with)
    assert_eq!(
        f.lines(),
        [format!(
            "player [--volume=50] [--really-quiet] [{}]",
            env.data_dir().join("sounds/chime.oga").display()
        )]
    );
    let notify_checks = |env: &Env| -> Vec<(String, String)> {
        let doc = env.json(&["doctor"]);
        doc["checks"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|c| c["name"] == "notify")
            .map(|c| {
                (
                    c["level"].as_str().unwrap().to_string(),
                    c["message"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let checks = notify_checks(&env);
    assert!(
        checks
            .iter()
            .any(|(_, m)| m.contains("played with") && m.contains("mpv at 50 %")),
        "{checks:#?}"
    );
    assert!(checks.iter().all(|(l, _)| l != "warn"), "{checks:#?}");

    // a player without a volume option: doctor says it plays at full volume
    let env = Env::new();
    let f = fakes(&env);
    configure(&env, &f.config("volume = 50\n"));
    let checks = notify_checks(&env);
    assert!(
        checks.iter().any(|(l, m)| l == "warn"
            && m.contains("no volume option")
            && m.contains("volume = 50")),
        "{checks:#?}"
    );
}

/// Kills a helper tmux server on drop.
struct Server(String);

impl Server {
    /// Its socket file (`$TMUX_TMPDIR` or `/tmp`, then `tmux-<uid>/<name>`).
    fn socket_file(&self) -> std::path::PathBuf {
        let base = std::env::var_os("TMUX_TMPDIR")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
        base.join(format!("tmux-{}", agent_swarm::core::util::current_uid()))
            .join(&self.0)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::process::Command::new("tmux")
            .args(["-L", &self.0, "kill-server"])
            .output();
        // kill-server leaves the socket file
        let _ = std::fs::remove_file(self.socket_file());
    }
}

#[test]
fn a_session_with_an_attached_terminal_is_skipped() {
    let env = Env::new();
    let f = fakes(&env);
    configure(&env, &f.config(""));
    let o = env.tmux(&[
        "-f",
        "/dev/null",
        "new-session",
        "-d",
        "-s",
        "watched",
        "sleep 600",
    ]);
    assert!(o.status.success(), "{o:?}");
    let tmux = agent_swarm::core::Tmux::new("tmux", &env.socket, secs(5));
    assert!(!tmux.session_attached("watched").unwrap());
    assert!(!tmux.session_attached("no-such-session").unwrap());
    let path = format!("{}:{}", f.dir.display(), std::env::var("PATH").unwrap());
    let deliver = || {
        let o = env
            .cmd()
            .env("PATH", &path)
            .args([
                "notify",
                "deliver",
                "--event=done",
                "--session=x",
                "--name=api",
                "--tmux=watched",
                "--text=hi",
            ])
            .output()
            .unwrap();
        assert!(o.status.success(), "{o:?}");
    };
    deliver();
    assert_eq!(f.lines().len(), 1, "not attached: played");

    // a terminal attaches: a client of the test server running in a pane
    // of a second private server (it needs a tty)
    let outer = Server(format!("{}-outer", env.socket));
    let o = std::process::Command::new("tmux")
        .args([
            "-L",
            &outer.0,
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-x",
            "100",
            "-y",
            "30",
        ])
        .arg(format!(
            "env -u TMUX tmux -L {} attach -t =watched",
            env.socket
        ))
        .env_remove("TMUX")
        .output()
        .unwrap();
    assert!(o.status.success(), "{o:?}");
    wait_until("a client attached", secs(10), || {
        tmux.session_attached("watched").unwrap()
    });
    deliver();
    assert_eq!(f.lines().len(), 1, "attached: skipped");
    // ... unless asked for
    configure(&env, "when_attached = true");
    let p = env.root.path().join("config/config.toml");
    let text = std::fs::read_to_string(&p).unwrap();
    // (the second [notify] table would be a duplicate: merge it)
    let merged = text
        .replacen("\n[notify]\nwhen_attached = true\n", "", 1)
        .replacen("[notify]\n", "[notify]\nwhen_attached = true\n", 1);
    std::fs::write(&p, merged).unwrap();
    deliver();
    assert_eq!(f.lines().len(), 2, "when_attached: played");
    // the helper server leaves no socket file behind
    let socket = outer.socket_file();
    assert!(socket.exists(), "{}", socket.display());
    drop(outer);
    assert!(!socket.exists(), "{} left behind", socket.display());
}

#[test]
fn a_claude_without_permission_request_hooks_notifies_through_notification() {
    let env = Env::new();
    let f = fakes(&env);
    configure(&env, &f.config("desktop = true\n"));
    let id = add_claude(&env, "api", "work");
    hook(&env, &f, "PreToolUse", &id, r#"{"tool_name":"Bash"}"#);
    hook(
        &env,
        &f,
        "Notification",
        &id,
        r#"{"notification_type":"permission_prompt","message":"Claude needs your permission to use Bash"}"#,
    );
    let lines = f.wait_for(2);
    assert!(
        lines.iter().any(
            |l| l.contains("[work/api needs input] [Claude needs your permission to use Bash]")
        ),
        "{lines:#?}"
    );
    // a closing question while a background shell runs: input, not done
    hook(&env, &f, "UserPromptSubmit", &id, "{}");
    hook(
        &env,
        &f,
        "Stop",
        &id,
        r#"{"background_tasks":[{"type":"shell","status":"running"}],"last_assistant_message":"The server is up. Which port should it use?"}"#,
    );
    let lines = f.wait_for(4);
    assert!(
        lines[2..].iter().any(|l| l.contains(
            "[work/api needs input] [question: The server is up. Which port should it use?]"
        )),
        "{lines:#?}"
    );
}
