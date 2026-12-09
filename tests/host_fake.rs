//! `host` commands and `-H` end to end over the fake `ssh` (no network):
//! two private installations, a viewer and one playing the other machine
//! (`docs/multi-machine.md` sections 7.1 to 7.3).
#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;
#[path = "common/ssh.rs"]
mod ssh_fixture;

use std::io::Write;
use std::process::{Child, Output, Stdio};
use std::time::Instant;

use agent_swarm::core::ssh::{Remote, Ssh};
use common::{Env, secs, wait_until};
use serde_json::Value;
use ssh_fixture::{
    FakeSsh, KillOnDrop, Lines, ShortDir, Terminal, ssh_toml, wait_exit, write_script,
};

/// A remote with sessions in `herald` (two), `other` and one ungrouped;
/// `getaway` (herald) is running.
fn remote_env() -> Env {
    let r = Env::new();
    let w = r.work.to_string_lossy().into_owned();
    r.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
    r.run(&["add", &w, "-t", "shell", "-g", "herald"]);
    r.run(&["add", &w, "-t", "else", "-g", "other"]);
    r.run(&["add", &w, "-t", "loose"]);
    r.run(&["session", "start", "getaway"]);
    r
}

/// The viewer: `[ssh]` with the fake, its runtime dir short; `hosts`
/// (config text) after it.
struct Rig {
    remote: Env,
    fake: FakeSsh,
    viewer: Env,
    rt: ShortDir,
}

fn rig_with(remote: Env, idle_exit_s: u64, command_timeout_ms: u64, hosts: &str) -> Rig {
    let fake = FakeSsh::new(&remote);
    let mut cfg = fake.ssh_config(command_timeout_ms);
    cfg.idle_exit_s = idle_exit_s;
    let rt = ShortDir::new();
    let mut viewer = Env::with_config(&format!("{}{hosts}", ssh_toml(&cfg)));
    viewer.runtime = rt.path().to_path_buf();
    Rig {
        remote,
        fake,
        viewer,
        rt,
    }
}

const NUGGET: &str = "[hosts.nugget]\nbin = \"~/bin/agent-swarm\"\n";

fn rig() -> Rig {
    rig_with(remote_env(), 60, 10_000, NUGGET)
}

impl Rig {
    /// The viewer's ssh client (same config and runtime dir as its binary).
    fn ssh(&self) -> Ssh {
        let cfg = agent_swarm::core::Config::load(&self.viewer.paths().config_file()).unwrap();
        Ssh::new(&cfg.ssh, self.rt.path())
    }

    fn host(&self, name: &str) -> Remote {
        let cfg = agent_swarm::core::Config::load(&self.viewer.paths().config_file()).unwrap();
        Remote::from_config(&cfg, name).unwrap()
    }

    fn connected(&self, name: &str) -> bool {
        self.ssh().connected(&self.host(name))
    }

    fn config_text(&self) -> String {
        std::fs::read_to_string(self.viewer.paths().config_file()).unwrap()
    }

    /// Calls that ran a command (not `-O check|exit`, not an opener).
    fn runs(&self) -> Vec<String> {
        self.fake
            .calls()
            .into_iter()
            .filter(|c| !c.contains(" -O ") && !c.contains("ControlMaster=yes"))
            .collect()
    }
}

fn out(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

/// Run and require exit `code`.
fn code(env: &Env, args: &[&str], code: i32) -> Output {
    let o = env.output(args);
    assert_eq!(
        o.status.code(),
        Some(code),
        "agent-swarm {args:?}: expected exit {code}, got {}\nstdout: {}\nstderr: {}",
        o.status,
        out(&o),
        err(&o)
    );
    o
}

fn json_of(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap_or_else(|e| panic!("bad JSON: {e}\n{}", out(o)))
}

fn titles(v: &Value) -> Vec<String> {
    let mut t: Vec<String> = v
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["title"].as_str().unwrap().to_string())
        .collect();
    t.sort();
    t
}

#[test]
fn host_add_list_groups_and_rm() {
    let r = rig_with(remote_env(), 60, 10_000, "");
    let v = &r.viewer;
    assert!(v.run(&["host", "list"]).contains("no hosts"));
    assert_eq!(v.json(&["host", "list"]), serde_json::json!([]));

    let o = v.run(&["host", "add", "nugget", "--bin", "~/bin/agent-swarm"]);
    assert!(
        o.contains("added host nugget (ssh nugget, bin ~/bin/agent-swarm)"),
        "{o}"
    );
    assert!(o.contains("agent-swarm host connect nugget"), "{o}");
    assert!(
        r.config_text()
            .contains("[hosts.nugget]\nbin = \"~/bin/agent-swarm\"\n")
    );
    // refused: a taken name, the reserved name, bad names and destinations
    let e = err(&code(v, &["host", "add", "nugget"], 1));
    assert!(e.contains("already a host named 'nugget'"), "{e}");
    for (args, needle) in [
        (&["host", "add", "local"][..], "reserved"),
        (&["host", "add", "LOCAL"], "reserved"),
        (&["host", "add", "a.b"], "letters, digits"),
        (
            &["host", "add", "x", "--ssh=-oProxyCommand=x"],
            "must not start with '-'",
        ),
        (&["host", "add", "x", "--ssh", "a b"], "whitespace"),
        (&["host", "add", "x", "--bin", " "], "bin must not be empty"),
    ] {
        let e = err(&code(v, args, 1));
        assert!(e.contains(needle), "{args:?}: {e}");
    }
    code(v, &["host", "add", "x", "--connect", "sometimes"], 2);
    code(v, &["host", "add", "x", "--group", "a", "--all-groups"], 2);
    let added = v.json(&[
        "host",
        "add",
        "falcon",
        "--ssh",
        "me@fit",
        "--group",
        "herald",
        "--group",
        "",
        "--group",
        " herald ",
        "--connect",
        "auto",
    ]);
    assert_eq!(added["groups"], serde_json::json!(["herald", ""]));
    assert_eq!(added["ssh"], "me@fit");
    let text = r.config_text();
    assert!(
        !text.contains("[hosts.x]"),
        "nothing of a refused add: {text}"
    );

    let list = v.json(&["host", "list"]);
    assert_eq!(
        list,
        serde_json::json!([
            {"name": "falcon", "ssh": "me@fit", "bin": "agent-swarm", "connect": "auto",
             "interval_ms": 2000, "groups": ["herald", ""], "connected": false},
            {"name": "nugget", "ssh": "nugget", "bin": "~/bin/agent-swarm", "connect": "manual",
             "interval_ms": 2000, "groups": null, "connected": false},
        ])
    );
    let table = v.run(&["host", "list"]);
    assert!(table.starts_with("HOST "), "{table}");
    assert!(table.contains("herald, (ungrouped)"), "{table}");
    assert!(table.contains("not chosen yet"), "{table}");

    // viewing groups needs the connection; no terminal: no login attempt
    let o = code(v, &["host", "groups", "nugget"], 1);
    assert!(
        out(&o).contains("nugget: showing not chosen yet"),
        "{}",
        out(&o)
    );
    assert!(err(&o).contains("not connected to nugget"), "{}", err(&o));
    assert!(
        !r.fake
            .calls()
            .iter()
            .any(|c| c.contains("ControlMaster=yes")),
        "{:?}",
        r.fake.calls()
    );

    v.run(&["host", "connect", "nugget", "--no-hold"]);
    assert_eq!(v.json(&["host", "list"])[1]["connected"], true);
    let g = v.run(&["host", "groups", "nugget"]);
    assert_eq!(
        g,
        "nugget: showing not chosen yet\n    herald  2 sessions\n    other  1 session\n    \
         (ungrouped)  1 session\n"
    );
    // change the selection (no network)
    let calls = r.fake.calls().len();
    let o = v.run(&[
        "host", "groups", "nugget", "--group", "herald", "--group", "",
    ]);
    assert_eq!(o, "nugget: showing herald, (ungrouped)\n");
    assert!(
        r.config_text().contains("groups = [\"herald\", \"\"]"),
        "{}",
        r.config_text()
    );
    assert_eq!(r.fake.calls().len(), calls, "changing needs no ssh");
    let j = v.json(&["host", "groups", "nugget"]);
    assert_eq!(j["selection"], serde_json::json!(["herald", ""]));
    let shown: Vec<&str> = j["groups"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|g| g["shown"] == true)
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(shown, ["herald", ""]);
    let o = v.run(&[
        "host", "groups", "nugget", "--add", "other", "--remove", "herald",
    ]);
    assert_eq!(o, "nugget: showing (ungrouped), other\n");
    assert_eq!(
        v.json(&["host", "groups", "nugget", "--all-groups"])["groups"],
        "all"
    );
    let e = err(&code(
        v,
        &["host", "groups", "nugget", "--remove", "other"],
        1,
    ));
    assert!(e.contains("every group is shown"), "{e}");
    code(
        v,
        &["host", "groups", "nugget", "--all-groups", "--add", "x"],
        2,
    );
    v.run(&[
        "host", "groups", "nugget", "--group", "gone", "--group", "other",
    ]);
    let j = v.json(&["host", "groups", "nugget"]);
    assert_eq!(j["missing"], serde_json::json!(["gone"]));
    assert_eq!(j["error"], Value::Null);
    assert!(
        v.run(&["host", "groups", "nugget"])
            .contains("note: group gone is chosen here but does not exist there")
    );
    code(v, &["host", "groups", "ghost"], 1);
    // a chatty login shell does not matter
    r.fake.set("noise", true);
    assert_eq!(
        v.json(&["host", "groups", "nugget"])["groups"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    r.fake.set("noise", false);

    // rm: disconnects, removes the entry and the cached snapshot
    let cache = v.paths().host_cache_file("nugget");
    std::fs::create_dir_all(cache.parent().unwrap()).unwrap();
    std::fs::write(&cache, "{}").unwrap();
    let o = v.run(&["host", "rm", "nugget"]);
    assert_eq!(o, "disconnected and removed host nugget\n");
    assert!(!cache.exists());
    assert!(!r.rt.path().join("ssh/nugget.sock").exists());
    assert!(!r.config_text().contains("nugget"), "{}", r.config_text());
    let e = err(&code(v, &["host", "rm", "nugget"], 1));
    assert!(
        e.contains("no host named 'nugget' (configured: falcon)"),
        "{e}"
    );
    let j = v.json(&["host", "rm", "falcon"]);
    assert_eq!(
        j,
        serde_json::json!({"removed": "falcon", "disconnected": false, "cache_removed": false})
    );
    assert!(v.run(&["host", "list"]).contains("no hosts"));
}

#[test]
fn host_check_reports_what_is_there_and_what_is_wrong() {
    let remote = remote_env();
    // an agent-swarm the configured `bin` does not name
    let home = remote.root.path().join("home");
    ssh_fixture::remote_wrapper(&remote, &home.join(".local/bin/agent-swarm"));
    let hosts = format!(
        "{NUGGET}groups = [\"herald\", \"gone\"]\n[hosts.wrongbin]\nbin = \"/nonexistent/agent-swarm\"\n"
    );
    let r = rig_with(remote, 60, 10_000, &hosts);
    let v = &r.viewer;

    // not connected, no terminal: both fail, nothing logs in
    let o = code(v, &["host", "check"], 1);
    let text = out(&o);
    assert!(text.contains("nugget (ssh nugget): FAILED"), "{text}");
    assert!(text.contains("problem: not connected to nugget"), "{text}");
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());

    v.run(&["host", "connect", "--all", "--no-hold"]);
    let o = code(v, &["--json", "host", "check", "nugget"], 0);
    let j = json_of(&o);
    let c = &j[0];
    assert_eq!(c["ok"], true, "{c:#}");
    assert_eq!(c["reachable"], true);
    assert_eq!(c["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(c["proto"], 1);
    assert!(c["rtt_ms"].as_f64().unwrap() >= 0.0);
    assert!(c["clock_offset_ms"].as_i64().unwrap().abs() < 2_000);
    assert_eq!(c["missing_groups"], serde_json::json!(["gone"]));
    assert_eq!(c["selection"], serde_json::json!(["herald", "gone"]));
    let groups: Vec<(String, bool)> = c["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| (g["name"].as_str().unwrap().to_string(), g["shown"] == true))
        .collect();
    assert_eq!(
        groups,
        [
            ("herald".to_string(), true),
            ("other".to_string(), false),
            (String::new(), false)
        ]
    );
    let text = v.run(&["host", "check", "nugget"]);
    assert!(text.starts_with("nugget (ssh nugget): ok\n"), "{text}");
    assert!(
        text.contains("  groups        1 of 3 shown here\n"),
        "{text}"
    );
    assert!(text.contains("* herald  2 sessions"), "{text}");
    assert!(text.contains("note: group gone is chosen here"), "{text}");

    // no agent-swarm at `bin`: where it is instead (the fake's "remote"
    // has this process's PATH: keep any agent-swarm of this machine out).
    // The search also looks at `command -v` (here PATH=/usr/bin:/bin) and
    // /usr/local/bin, outside the remote home: an agent-swarm installed
    // there on this machine is found too, after any on that PATH and
    // before /usr/local/bin.
    let executable = |p: &str| {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let want_hint = |in_home: bool| {
        let mut finds: Vec<&str> = Vec::new();
        if let Some(p) = ["/usr/bin/agent-swarm", "/bin/agent-swarm"]
            .into_iter()
            .find(|p| executable(p))
        {
            finds.push(p);
        }
        if in_home {
            finds.push("~/.local/bin/agent-swarm");
        }
        if executable("/usr/local/bin/agent-swarm") {
            finds.push("/usr/local/bin/agent-swarm");
        }
        finds.dedup();
        match finds.first() {
            Some(first) => format!(
                "hint: agent-swarm is at {} there: set `bin = {first:?}` in [hosts.wrongbin]",
                finds.join(", ")
            ),
            None => "hint: no agent-swarm on its PATH or in ~/.local/bin, ~/.cargo/bin, \
                     /usr/local/bin there; install it on wrongbin or set `bin` in [hosts.wrongbin]"
                .to_string(),
        }
    };
    let o = v
        .cmd()
        .args(["host", "check", "wrongbin"])
        .env("PATH", "/usr/bin:/bin")
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    let text = out(&o);
    assert!(
        text.contains("no agent-swarm at '/nonexistent/agent-swarm'"),
        "{text}"
    );
    assert!(text.contains(&want_hint(true)), "{text}");
    // a login shell that greets is not a find (G7)
    r.fake.set("noise", true);
    let hint_of = || {
        let o = v
            .cmd()
            .args(["host", "check", "wrongbin"])
            .env("PATH", "/usr/bin:/bin")
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(1), "{}", err(&o));
        let text = out(&o);
        text.lines()
            .find(|l| l.trim_start().starts_with("hint:"))
            .unwrap_or_else(|| panic!("no hint: {text}"))
            .trim()
            .to_string()
    };
    assert_eq!(hint_of(), want_hint(true));
    std::fs::remove_file(home.join(".local/bin/agent-swarm")).unwrap();
    assert_eq!(hint_of(), want_hint(false));
    r.fake.set("noise", false);
    // the other machine's installation is broken: it says so
    std::fs::write(r.remote.root.path().join("config/config.toml"), "[tmux\n").unwrap();
    let o = code(v, &["host", "check", "nugget"], 1);
    assert!(
        out(&o).contains("problem: agent-swarm there reports: config error"),
        "{}",
        out(&o)
    );
    code(v, &["host", "check", "ghost"], 1);
}

#[test]
fn h_runs_commands_on_the_other_machine() {
    let remote = remote_env();
    let bins = tempfile::tempdir().unwrap();
    let sig = bins.path().join("sig");
    write_script(
        &sig,
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\nkill -TERM $$\n",
    );
    let hosts = format!(
        "{NUGGET}[hosts.sig]\nbin = {:?}\n[hosts.gone]\nbin = \"/nonexistent/agent-swarm\"\n",
        sig.to_string_lossy()
    );
    let r = rig_with(remote, 60, 10_000, &hosts);
    let v = &r.viewer;
    let rw = r.remote.work.to_string_lossy().into_owned();

    // not connected, no terminal: 255 and not a single ssh call
    let o = code(v, &["-H", "nugget", "list"], 255);
    assert!(err(&o).contains("not connected to nugget"), "{}", err(&o));
    assert!(out(&o).is_empty());
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());

    v.run(&["host", "connect", "--all", "--no-hold"]);
    let list = json_of(&code(v, &["-H", "nugget", "list", "--json"], 0));
    assert_eq!(titles(&list), ["else", "getaway", "loose", "shell"]);
    let list = json_of(&code(
        v,
        &["--json", "-H", "nugget", "list", "-g", "herald"],
        0,
    ));
    assert_eq!(titles(&list), ["getaway", "shell"]);
    let last = r.runs().last().unwrap().clone();
    assert!(
        last.contains("-T -- nugget sh -c '\"$@\"; exit $?' agent-swarm \"$HOME\"/bin/agent-swarm --json list -g herald"),
        "{last}"
    );
    assert!(
        last.contains("ControlMaster=no -o ProxyCommand=false"),
        "{last}"
    );

    // commands change the other machine, not this one
    let o = code(
        v,
        &["-H", "nugget", "add", &rw, "-t", "added", "-g", "new"],
        0,
    );
    assert!(out(&o).starts_with("added added ("), "{}", out(&o));
    assert!(titles(&r.remote.json(&["list"])).contains(&"added".to_string()));
    assert!(v.json(&["list"]).as_array().unwrap().is_empty());

    // the remote command's own errors and exit statuses
    let o = code(v, &["-H", "nugget", "session", "show", "nobody"], 1);
    assert!(
        err(&o).contains("no session matches 'nobody'"),
        "{}",
        err(&o)
    );
    let o = code(v, &["-H", "nugget", "list", "--bogus"], 2);
    assert!(
        err(&o).contains("unexpected argument '--bogus'"),
        "{}",
        err(&o)
    );
    let o = code(v, &["-H", "nugget", "--version"], 0);
    assert_eq!(
        out(&o).trim(),
        format!("agent-swarm {}", env!("CARGO_PKG_VERSION"))
    );
    assert!(out(&code(v, &["-H", "nugget", "--help"], 0)).contains("Usage: agent-swarm"));
    code(v, &["-H", "gone", "list"], 127);
    code(v, &["-H", "sig", "list"], 128 + 15);

    // refused here, before any ssh call
    let before = r.fake.calls().len();
    for (args, needle) in [
        (&["-H", "nugget"][..], "-H needs a command"),
        (&["-H", "nugget", "--json"], "-H needs a command"),
        (&["-H", "nugget", "-g", "herald"], "-H needs a command"),
        (&["-H", "nugget", "host", "list"], "host cannot run with -H"),
        (
            &["-H", "nugget", "completion", "bash"],
            "completion cannot run",
        ),
        (&["-H", "nugget", "api", "snapshot"], "api cannot run"),
        (&["-H", "nugget", "hook", "Stop"], "hook cannot run"),
    ] {
        let e = err(&code(v, args, 2));
        assert!(e.contains(needle), "{args:?}: {e}");
    }
    let e = err(&code(v, &["-H", "ghost", "list"], 1));
    assert!(e.contains("no host named 'ghost'"), "{e}");
    let e = err(&code(v, &["list", "-H", "nugget"], 2));
    assert!(e.contains("unexpected argument '-H'"), "{e}");
    assert_eq!(r.fake.calls().len(), before, "{:?}", r.fake.calls());

    // send and output
    code(
        v,
        &[
            "-H",
            "nugget",
            "session",
            "send",
            "getaway",
            "echo sent-$((6*7))",
        ],
        0,
    );
    r.remote.wait_output("getaway", "sent-42", secs(10));
    let o = code(
        v,
        &["-H", "nugget", "session", "output", "getaway", "-n", "30"],
        0,
    );
    assert!(out(&o).contains("sent-42"), "{}", out(&o));

    // --message-file names a file here: read here, sent on stdin
    let msg = v.root.path().join("message.txt");
    std::fs::write(&msg, "echo from-file-$((7*7))\n").unwrap();
    let m = msg.to_string_lossy().into_owned();
    code(
        v,
        &[
            "-H",
            "nugget",
            "session",
            "send",
            "getaway",
            "--message-file",
            &m,
        ],
        0,
    );
    r.remote.wait_output("getaway", "from-file-49", secs(10));
    let last = r.runs().last().unwrap().clone();
    assert!(last.contains("--message-file -"), "{last}");
    assert!(!last.contains(&m), "{last}");
    // a file that cannot be read here is a local error: no ssh call
    let before = r.fake.calls().len();
    let missing = v.root.path().join("missing.txt");
    let e = err(&code(
        v,
        &[
            "-H",
            "nugget",
            "session",
            "send",
            "getaway",
            "--message-file",
            &missing.to_string_lossy(),
        ],
        1,
    ));
    assert!(e.contains("reading ") && e.contains("missing.txt"), "{e}");
    assert_eq!(r.fake.calls().len(), before);
    // `-`: this process's stdin passes through
    let mut child = v
        .cmd()
        .args([
            "-H",
            "nugget",
            "session",
            "send",
            "getaway",
            "--message-file",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"echo piped-$((8*8))\n")
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{}", err(&o));
    r.remote.wait_output("getaway", "piped-64", secs(10));
    // launch with a message file and a path of the other machine
    let msg2 = v.root.path().join("first.md");
    std::fs::write(&msg2, "echo launched-$((2*3))\n").unwrap();
    code(
        v,
        &[
            "-H",
            "nugget",
            "launch",
            &rw,
            "-t",
            "fix",
            "--message-file",
            &msg2.to_string_lossy(),
        ],
        0,
    );
    r.remote.wait_output("fix", "launched-6", secs(10));
    // `~/` is the other machine's home, expanded there
    std::fs::create_dir_all(r.remote.root.path().join("home/code")).unwrap();
    let o = json_of(&code(
        v,
        &["-H", "nugget", "add", "~/code", "-t", "tilde", "--json"],
        0,
    ));
    assert_eq!(
        o["path"].as_str().unwrap(),
        r.remote
            .root
            .path()
            .join("home/code")
            .canonicalize()
            .unwrap()
            .to_string_lossy()
    );

    // several at once share the connection
    let threads: Vec<_> = (0..4)
        .map(|_| {
            let cmd = v.cmd();
            std::thread::spawn(move || {
                let mut cmd = cmd;
                cmd.args(["-H", "nugget", "list", "--json", "-g", "herald"])
                    .output()
                    .unwrap()
            })
        })
        .collect();
    for t in threads {
        let o = t.join().unwrap();
        assert!(o.status.success(), "{}", err(&o));
        assert_eq!(titles(&json_of(&o)), ["getaway", "shell"]);
    }
    assert_eq!(
        r.fake
            .calls()
            .iter()
            .filter(|c| c.contains("ControlMaster=yes"))
            .count(),
        3,
        "one opener per machine, none for the commands"
    );

    // a connection that is gone: 255 again
    v.run(&["host", "disconnect", "nugget"]);
    code(v, &["-H", "nugget", "list"], 255);

    // -H is in this machine's help and completions
    let help = v.run(&["--help"]);
    assert!(help.contains("-H, --host <NAME>"), "{help}");
    assert!(help.contains("  host "), "{help}");
    for (shell, form) in [
        ("bash", "--host"),
        ("zsh", "--host"),
        ("fish", "-s H -l host"),
    ] {
        let c = v.run(&["completion", shell]);
        assert!(c.contains(form), "{shell}");
    }
}

/// Read `child`'s stdout lines until one contains `needle` (they are
/// returned).
fn read_until(lines: &mut impl Iterator<Item = String>, needle: &str) -> Vec<String> {
    let mut seen = Vec::new();
    for l in lines.by_ref() {
        let hit = l.contains(needle);
        seen.push(l);
        if hit {
            return seen;
        }
    }
    panic!("never saw {needle:?}: {seen:?}");
}

/// Start `host connect` (or another command) with its output piped; the
/// child is killed when the guard is dropped (declare it after the rig),
/// and no read of its lines waits for ever.
fn spawn_hold(v: &Env, args: &[&str]) -> (KillOnDrop, Lines) {
    let mut child = v
        .cmd()
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let lines = Lines::new(child.stdout.take().unwrap());
    (KillOnDrop(child), lines)
}

fn signal(child: &Child, sig: &str) {
    let ok = std::process::Command::new("kill")
        .args([sig, &child.id().to_string()])
        .status()
        .unwrap()
        .success();
    assert!(ok);
}

#[test]
fn host_connect_holds_until_a_signal_and_closes_only_its_own() {
    let hosts = format!("{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n");
    let r = rig_with(remote_env(), 3, 10_000, &hosts);
    let v = &r.viewer;
    let checks = || {
        r.fake
            .calls()
            .iter()
            .filter(|c| c.contains("-O check"))
            .count()
    };

    // held: checked about every second (a third of idle_exit_s)
    let (mut child, mut lines) = spawn_hold(v, &["host", "connect", "nugget"]);
    let seen = read_until(&mut lines, "keeping nugget open");
    assert_eq!(seen[0], "connected to nugget");
    assert!(r.connected("nugget"));
    let before = checks();
    wait_until("two more keep-alive checks", secs(10), || {
        checks() >= before + 2
    });
    signal(&child, "-INT");
    assert_eq!(wait_exit(&mut child, secs(10)).code(), Some(0));
    assert_eq!(lines.collect::<Vec<_>>(), ["closed nugget"]);
    assert!(!r.rt.path().join("ssh/nugget.sock").exists());

    // one open before is left open; the one opened here is closed
    let ssh = r.ssh();
    ssh.connect(&r.host("nugget"), false).unwrap();
    let (mut child, mut lines) = spawn_hold(v, &["host", "connect", "--all"]);
    let seen = read_until(&mut lines, "keeping");
    assert_eq!(seen[0], "nugget was already connected");
    assert_eq!(seen[1], "connected to other");
    signal(&child, "-TERM");
    assert_eq!(wait_exit(&mut child, secs(10)).code(), Some(0));
    assert_eq!(
        lines.collect::<Vec<_>>(),
        ["left nugget open (it was open before)", "closed other"]
    );
    assert!(r.connected("nugget"));
    assert!(!r.connected("other"));
    // SIGHUP (the terminal went away) as well
    let (mut child, mut lines) = spawn_hold(v, &["host", "connect", "other"]);
    read_until(&mut lines, "keeping");
    signal(&child, "-HUP");
    assert_eq!(wait_exit(&mut child, secs(10)).code(), Some(0));
    assert!(!r.connected("other"));

    // a connection lost while held is reported; none left: exit 1
    let (mut child, mut lines) = spawn_hold(v, &["host", "connect", "nugget", "other"]);
    read_until(&mut lines, "keeping nugget, other open");
    ssh.disconnect(&r.host("other")).unwrap();
    ssh.disconnect(&r.host("nugget")).unwrap();
    let status = wait_exit(&mut child, secs(10));
    assert_eq!(status.code(), Some(1));
    let e = err_lines(&mut child).collect::<Vec<_>>().join("\n");
    assert!(e.contains("the connection to other was lost"), "{e}");
    assert!(e.contains("the connection to nugget was lost"), "{e}");
    assert!(e.contains("no connection left"), "{e}");

    // --no-hold: open and return
    let o = code(v, &["host", "connect", "nugget", "--no-hold"], 0);
    assert_eq!(out(&o), "connected to nugget\n");
    assert!(r.connected("nugget"));
    let j = json_of(&code(
        v,
        &["--json", "host", "connect", "--all", "--no-hold"],
        0,
    ));
    assert_eq!(
        j,
        serde_json::json!({
            "connected": [{"host": "nugget", "opened": false}, {"host": "other", "opened": true}],
            "failed": [], "skipped": [], "holding": false
        })
    );

    // disconnect
    let o = code(v, &["host", "disconnect", "nugget"], 0);
    assert_eq!(out(&o), "disconnected nugget\n");
    let o = code(v, &["host", "disconnect", "nugget"], 0);
    assert_eq!(out(&o), "nugget was not connected\n");
    let j = json_of(&code(v, &["--json", "host", "disconnect", "--all"], 0));
    assert_eq!(
        j[1],
        serde_json::json!({"host": "other", "was_connected": true, "error": null})
    );
    assert!(!r.connected("other"));

    // a login that fails: exit 1, also when holding (nothing to hold)
    r.fake.set("refuse", true);
    let e = err(&code(v, &["host", "connect", "nugget", "--no-hold"], 1));
    assert!(e.contains("login to nugget failed"), "{e}");
    let t = Instant::now();
    code(v, &["host", "connect", "nugget"], 1);
    assert!(t.elapsed() < secs(5));
    r.fake.set("refuse", false);
    // usage
    code(v, &["host", "connect"], 2);
    code(v, &["host", "connect", "nugget", "--all"], 2);
    code(v, &["host", "disconnect"], 2);
    code(v, &["host", "connect", "ghost", "--no-hold"], 1);
}

#[test]
fn a_hanging_ssh_is_killed_and_nothing_logs_in() {
    let r = rig_with(remote_env(), 60, 800, NUGGET);
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    let openers = || {
        r.fake
            .calls()
            .iter()
            .filter(|c| c.contains("ControlMaster=yes"))
            .count()
    };
    let opened = openers();
    r.fake.set("hang", true);
    for (args, want) in [
        (&["host", "groups", "nugget"][..], 1),
        (&["host", "check", "nugget"], 1),
        (&["-H", "nugget", "list"], 255),
    ] {
        let t = Instant::now();
        let o = code(v, args, want);
        assert!(t.elapsed() < secs(8), "{args:?}: {:?}", t.elapsed());
        // the check timed out: said as it is, not "not connected" (R1)
        let text = format!("{}{}", out(&o), err(&o));
        assert!(
            text.contains("ssh check to nugget timed out after 800 ms"),
            "{args:?}: {text}"
        );
        assert!(!text.contains("not connected"), "{args:?}: {text}");
    }
    let t = Instant::now();
    let o = code(v, &["host", "list", "--json"], 0);
    assert!(t.elapsed() < secs(8));
    assert_eq!(
        json_of(&o)[0]["connected"],
        Value::Null,
        "unknown, not open"
    );
    // nothing tried to log in meanwhile
    assert_eq!(openers(), opened, "{:?}", r.fake.calls());
    // no ssh of ours is left running (a hung fake keeps its command line,
    // so it would be found)
    wait_until("no fake ssh left", secs(5), || {
        ssh_fixture::processes_with(&r.fake.binary.to_string_lossy()).is_empty()
    });
    r.fake.set("hang", false);
}

/// At a terminal without an open connection, `-H` logs in directly for
/// its one command; `host check` opens the shared connection and leaves it
/// (it closes by itself after `idle_exit_s`), saying so once; `host groups`
/// then uses it (G3).
#[test]
fn at_a_terminal_commands_open_the_connection_themselves() {
    let r = rig();
    let shell = format!(
        "{bin} -H nugget list -g herald; echo \"RC1=$?\"\n\
         {bin} host check nugget; echo \"RC2=$?\"\n\
         {bin} host groups nugget; echo \"RC3=$?\"\n\
         {bin} host disconnect nugget >/dev/null\n\
         {bin} --json host check nugget >/dev/null; echo \"RC4=$?\"\n",
        bin = ssh_fixture::q(common::BIN)
    );
    let t = Terminal::run(&r.viewer, "xterm-256color", &shell);
    let s = t.wait_for("RC4=", secs(30));
    assert!(s.contains("nugget (ssh nugget): ok"), "{s}");
    assert!(
        s.contains("RC1=0") && s.contains("RC2=0") && s.contains("RC3=0") && s.contains("RC4=0"),
        "{s}"
    );
    assert!(s.contains("herald  2 sessions"), "{s}");
    assert!(s.contains("getaway"), "{s}");
    // said once, by the command that opened it (not with --json)
    assert_eq!(
        s.matches("opened the connection to nugget").count(),
        1,
        "{s}"
    );
    assert!(
        s.contains("closes by itself after 60 s without use")
            && s.contains("agent-swarm host disconnect nugget"),
        "{s}"
    );
    let calls = r.fake.calls();
    // -H: one direct login for the one command, no shared connection
    assert!(
        calls
            .iter()
            .any(|c| c.contains("ControlPath=none") && c.contains(" list -g herald")),
        "{calls:?}"
    );
    // check: an interactive opener (no BatchMode); groups uses that one;
    // the second check (--json) opens it again
    let openers: Vec<&String> = calls
        .iter()
        .filter(|c| c.contains("ControlMaster=yes"))
        .collect();
    assert_eq!(openers.len(), 2, "{calls:?}");
    assert!(
        openers.iter().all(|c| !c.contains("BatchMode")),
        "{openers:?}"
    );
    // nothing but `host disconnect` closes it: it is left to idle out
    assert_eq!(
        calls.iter().filter(|c| c.contains("-O exit")).count(),
        1,
        "{calls:?}"
    );
    assert!(r.connected("nugget"));
    r.ssh().disconnect(&r.host("nugget")).unwrap();
}

/// An sshd session usually has no `LANG`: tmux then replaces the unit
/// separator of `list-panes -F` with `_` unless told the client is UTF-8,
/// and every running session looked dead to a command run with `-H`.
#[test]
fn a_command_without_a_utf8_locale_still_sees_live_panes() {
    let env = Env::new();
    let w = env.work.to_string_lossy().into_owned();
    env.run(&["add", &w, "-t", "getaway"]);
    env.run(&["session", "start", "getaway"]);
    env.wait_status("getaway", "idle", secs(15));
    let o = env
        .cmd()
        .args(["--json", "session", "show", "getaway"])
        .env_remove("LC_ALL")
        .env_remove("LC_CTYPE")
        .env("LANG", "C")
        .output()
        .unwrap();
    assert!(o.status.success(), "{}", err(&o));
    let v = json_of(&o);
    assert_eq!(v["pane_live"], true, "{v:#}");
    assert_eq!(v["status"], "idle", "{v:#}");
}

/// `sh -c script` with `env`'s environment (`Env::cmd`'s).
fn sh_in(env: &Env, script: &str) -> Output {
    let model = env.cmd();
    let mut c = std::process::Command::new("/bin/sh");
    for (k, v) in model.get_envs() {
        match v {
            Some(v) => c.env(k, v),
            None => c.env_remove(k),
        };
    }
    c.arg("-c")
        .arg(script)
        .current_dir(&env.work)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

/// Read lines of `pipe` until one contains `needle` (they are returned).
fn read_err_until(lines: &mut impl Iterator<Item = String>, needle: &str) -> Vec<String> {
    read_until(lines, needle)
}

fn err_lines(child: &mut Child) -> Lines {
    Lines::new(child.stderr.take().unwrap())
}

/// G1: the reader of `host connect`'s output is gone (`host connect a b |
/// tee log`, and Ctrl-C ended `tee` too): every connection it opened is
/// still closed, and it exits with its own status.
#[test]
fn host_connect_closes_everything_when_its_output_is_gone() {
    let hosts = format!("{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n");
    let r = rig_with(remote_env(), 60, 10_000, &hosts);
    let v = &r.viewer;
    let (mut child, mut lines) = spawn_hold(v, &["host", "connect", "nugget", "other"]);
    read_until(&mut lines, "keeping nugget, other open");
    assert!(r.connected("nugget") && r.connected("other"));
    drop(lines);
    signal(&child, "-INT");
    let status = wait_exit(&mut child, secs(10));
    let e: Vec<String> = err_lines(&mut child).collect();
    assert_eq!(status.code(), Some(0), "{status} {e:?}");
    assert!(!r.connected("nugget"), "nugget left open");
    assert!(!r.connected("other"), "other left open");
}

/// G1: the terminal of `host connect` was closed (SIGHUP, then every write
/// to it fails): a connection opened there is closed even after one that
/// was open before was listed first.
#[test]
fn host_connect_closes_its_connections_when_its_terminal_is_closed() {
    let hosts = format!("{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n");
    let r = rig_with(remote_env(), 60, 10_000, &hosts);
    r.ssh().connect(&r.host("nugget"), false).unwrap();
    let rc = r.viewer.root.path().join("connect-rc");
    // The terminal's shell (the session leader) dies of the hangup; the
    // kernel then sends SIGHUP to the foreground process group, as when a
    // terminal window is closed. A shell in between, which outlives it,
    // records the exit status.
    let inner = r.viewer.root.path().join("connect.sh");
    std::fs::write(
        &inner,
        format!(
            "trap 'true' HUP\n{} host connect nugget other\necho \"$?\" > {}\n",
            ssh_fixture::q(common::BIN),
            ssh_fixture::q(&rc.to_string_lossy())
        ),
    )
    .unwrap();
    let body = format!("/bin/sh {}", ssh_fixture::q(&inner.to_string_lossy()));
    let t = Terminal::run(&r.viewer, "xterm-256color", &body);
    t.wait_for("keeping nugget, other open", secs(20));
    drop(t);
    wait_until("host connect to end", secs(10), || rc.exists());
    wait_until("the exit status", secs(2), || {
        std::fs::read_to_string(&rc).unwrap().ends_with('\n')
    });
    assert_eq!(std::fs::read_to_string(&rc).unwrap().trim(), "0");
    assert!(!r.connected("other"), "other left open");
    assert!(r.connected("nugget"), "nugget was open before");
}

/// G2: a `-O check` that died of the terminal's Ctrl-C is not a lost
/// connection: not while opening, not while holding; a check that keeps
/// failing is said once, and the connection is still closed at the end.
#[test]
fn a_check_killed_by_ctrl_c_is_not_a_lost_connection() {
    let hosts = format!("{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n");
    let r = rig_with(remote_env(), 3, 10_000, &hosts);
    let v = &r.viewer;
    // the check right after opening
    r.fake.set("check-sigint-once", true);
    let o = code(v, &["host", "connect", "nugget", "--no-hold"], 0);
    assert_eq!(out(&o), "connected to nugget\n");
    assert!(!r.fake.dir.path().join("check-sigint-once").exists());
    r.ssh().disconnect(&r.host("nugget")).unwrap();

    // while holding (a check about every second)
    let (mut child, mut lines) = spawn_hold(v, &["host", "connect", "nugget", "other"]);
    read_until(&mut lines, "keeping nugget, other open");
    r.fake.set("check-sigint-once", true);
    wait_until("the killed check", secs(10), || {
        !r.fake.dir.path().join("check-sigint-once").exists()
    });
    // checks that fail for a while: two rounds (each check of each machine
    // is run twice, then given up), then two rounds that answer again
    let checks = || {
        r.fake
            .calls()
            .iter()
            .filter(|c| c.contains("-O check"))
            .count()
    };
    r.fake.set("check-sigint", true);
    let before = checks();
    wait_until("two rounds of failing checks", secs(15), || {
        checks() >= before + 8
    });
    r.fake.set("check-sigint", false);
    let before = checks();
    wait_until("two rounds of answered checks", secs(15), || {
        checks() >= before + 4
    });
    signal(&child, "-INT");
    let status = wait_exit(&mut child, secs(10));
    let e: Vec<String> = err_lines(&mut child).collect();
    assert_eq!(status.code(), Some(0), "{e:?}");
    assert!(!e.iter().any(|l| l.contains("was lost")), "{e:?}");
    let silent: Vec<&String> = e.iter().filter(|l| l.contains("does not answer")).collect();
    assert!(
        !silent.is_empty() && silent.len() <= 2,
        "said once per machine: {e:?}"
    );
    assert_eq!(lines.collect::<Vec<_>>(), ["closed nugget", "closed other"]);
    assert!(!r.connected("nugget"), "nugget left open");
    assert!(!r.connected("other"), "other left open");
}

/// G6: a held connection lost during the hold makes the exit status 1, also
/// when Ctrl-C ends the hold.
#[test]
fn host_connect_exits_1_when_a_held_connection_was_lost() {
    let hosts = format!("{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n");
    let r = rig_with(remote_env(), 3, 10_000, &hosts);
    let v = &r.viewer;
    let (mut child, mut lines) = spawn_hold(v, &["host", "connect", "nugget", "other"]);
    read_until(&mut lines, "keeping nugget, other open");
    let mut errs = err_lines(&mut child);
    r.ssh().disconnect(&r.host("other")).unwrap();
    read_err_until(&mut errs, "the connection to other was lost");
    signal(&child, "-INT");
    assert_eq!(wait_exit(&mut child, secs(10)).code(), Some(1));
    assert_eq!(lines.collect::<Vec<_>>(), ["closed nugget"]);
    assert!(!r.connected("nugget"));
}

/// G5: `host rm` keeps the entry when the connection cannot be closed (no
/// agent-swarm command could close it once the name is gone).
#[test]
fn host_rm_keeps_the_entry_when_closing_fails() {
    let r = rig();
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    r.fake.set("exit-fails", true);
    let o = code(v, &["host", "rm", "nugget"], 1);
    let e = err(&o);
    assert!(
        e.contains("could not close the connection to nugget"),
        "{e}"
    );
    assert!(e.contains("kept"), "{e}");
    assert!(
        r.config_text().contains("[hosts.nugget]"),
        "{}",
        r.config_text()
    );
    assert!(r.connected("nugget"));
    r.fake.set("exit-fails", false);
    assert_eq!(
        v.run(&["host", "rm", "nugget"]),
        "disconnected and removed host nugget\n"
    );
    assert!(!r.rt.path().join("ssh/nugget.sock").exists());
}

/// A machine with `shell` in `home`, `build` in `work` and `notes`
/// without a group.
fn lab_env() -> Env {
    let r = Env::new();
    let w = r.work.to_string_lossy().into_owned();
    r.run(&["add", &w, "-t", "shell", "-g", "home"]);
    r.run(&["add", &w, "-t", "build", "-g", "work"]);
    r.run(&["add", &w, "-t", "notes"]);
    r
}

const LAB: &str = "[hosts.lab]\nbin = \"~/bin/agent-swarm\"\n";

/// What a machine holds, as that machine lists it: its sessions (id,
/// title, group) and its groups.
fn held(remote: &Env) -> (Vec<(String, String, String)>, Value) {
    let mut sessions: Vec<(String, String, String)> = remote
        .json(&["list"])
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            let f = |k: &str| s[k].as_str().unwrap_or("").to_string();
            (f("id"), f("title"), f("group"))
        })
        .collect();
    sessions.sort();
    (sessions, remote.json(&["group", "list"]))
}

/// `host rename`: what this machine keeps under the name (the entry, the
/// cached snapshot, the TUI's folds) goes to the new name; the connection,
/// found by the name, is closed first; that machine's own sessions and
/// groups do not change, and a refused rename changes nothing.
#[test]
fn host_rename_moves_what_is_kept_here_and_changes_nothing_there() {
    let hosts = format!(
        "{LAB}groups = [\"home\"]\n\n# the other one\n[hosts.cluster]\nssh = \"me@cluster\"\n"
    );
    let r = rig_with(lab_env(), 60, 10_000, &hosts);
    let v = &r.viewer;
    let there = held(&r.remote);
    assert_eq!(there.0.len(), 3, "{there:?}");
    v.run(&["host", "connect", "lab", "--no-hold"]);
    let listed = titles(&v.json(&["-H", "lab", "list"]));
    assert_eq!(listed, ["build", "notes", "shell"]);
    let cache = |n: &str| v.paths().host_cache_file(n);
    std::fs::create_dir_all(cache("lab").parent().unwrap()).unwrap();
    std::fs::write(cache("lab"), "cached").unwrap();
    let db = || agent_swarm::core::Db::open(&v.paths().db_file()).unwrap();
    let view = r#"{"collapsed":["home"],"folded":true}"#;
    db().set_meta("tui.host.lab", view).unwrap();

    // refused before anything is closed or written
    let text = r.config_text();
    for (args, needle) in [
        (
            &["host", "rename", "lab", "cluster"][..],
            "already a host named 'cluster'",
        ),
        (&["host", "rename", "lab", "lab"], "already called that"),
        (&["host", "rename", "lab", "local"], "reserved"),
        (&["host", "rename", "lab", "a.b"], "letters, digits"),
        (&["host", "rename", "ghost", "x"], "no host named 'ghost'"),
    ] {
        let e = err(&code(v, args, 1));
        assert!(e.contains(needle), "{args:?}: {e}");
    }
    code(v, &["host", "rename", "lab"], 2);
    assert_eq!(r.config_text(), text);
    assert!(r.connected("lab"));
    assert!(cache("lab").exists());

    let o = v.run(&["host", "rename", "lab", "office"]);
    assert_eq!(
        o,
        "disconnected and renamed host lab to office\n\
         connect it again with `agent-swarm host connect office`\n"
    );
    assert!(!r.rt.path().join("ssh/lab.sock").exists());
    let text = r.config_text();
    assert!(
        text.contains(
            "[hosts.office]\nbin = \"~/bin/agent-swarm\"\ngroups = [\"home\"]\n\n\
             # the other one\n[hosts.cluster]\nssh = \"me@cluster\"\n"
        ),
        "{text}"
    );
    assert!(!text.contains("lab"), "{text}");
    assert!(!cache("lab").exists());
    assert_eq!(std::fs::read_to_string(cache("office")).unwrap(), "cached");
    assert_eq!(db().get_meta("tui.host.lab").unwrap(), None);
    assert_eq!(
        db().get_meta("tui.host.office").unwrap().as_deref(),
        Some(view)
    );
    // the old name is gone; the new one reaches the same machine, which
    // holds what it held
    let e = err(&code(v, &["-H", "lab", "list"], 1));
    assert!(
        e.contains("no host named 'lab' (configured: cluster, office)"),
        "{e}"
    );
    v.run(&["host", "connect", "office", "--no-hold"]);
    assert_eq!(titles(&v.json(&["-H", "office", "list"])), listed);
    assert_eq!(held(&r.remote), there);

    // a name whose cache and folds were left by a removed machine: the
    // renamed one does not take them over
    std::fs::write(cache("spare"), "another machine's").unwrap();
    db().set_meta("tui.host.spare", r#"{"folded":true}"#)
        .unwrap();
    let j = v.json(&["host", "rename", "cluster", "spare"]);
    assert_eq!(
        j,
        serde_json::json!({"renamed": "cluster", "to": "spare", "disconnected": false,
                           "cache_moved": false, "view_moved": false})
    );
    assert!(!cache("spare").exists());
    assert_eq!(db().get_meta("tui.host.spare").unwrap(), None);
    // with --json, a connected one
    let j = v.json(&["host", "rename", "office", "lab"]);
    assert_eq!(
        j,
        serde_json::json!({"renamed": "office", "to": "lab", "disconnected": true,
                           "cache_moved": true, "view_moved": true})
    );
    assert!(!r.connected("lab"));
    assert_eq!(held(&r.remote), there);
    // this machine (`local`, or what it is called): only `[tui]
    // machine_name`; no other machine may have its name, nor it theirs
    let e = err(&code(v, &["host", "rename", "local", "lab"], 1));
    assert!(e.contains("there is already a host named 'lab'"), "{e}");
    assert_eq!(
        v.run(&["host", "rename", "local", "desk"]),
        "this machine is called desk in the TUI now (was local)\n"
    );
    assert!(r.config_text().contains("machine_name = \"desk\""));
    for args in [
        ["host", "rename", "lab", "desk"],
        ["host", "add", "Desk", "--all-groups"],
    ] {
        let e = err(&code(v, &args, 1));
        assert!(e.contains("this machine is called"), "{e}");
    }
    let j = v.json(&["host", "rename", "desk", "local"]);
    assert_eq!(
        j,
        serde_json::json!({"renamed": "desk", "to": "local", "this_machine": true})
    );
    assert!(!r.config_text().contains("machine_name"));
    assert_eq!(held(&r.remote), there);
}

/// A rename whose connection cannot be closed changes nothing: under the
/// new name nothing could close it any more.
#[test]
fn host_rename_keeps_the_name_when_closing_fails() {
    let r = rig_with(lab_env(), 60, 10_000, LAB);
    let v = &r.viewer;
    v.run(&["host", "connect", "lab", "--no-hold"]);
    let text = r.config_text();
    r.fake.set("exit-fails", true);
    let e = err(&code(v, &["host", "rename", "lab", "office"], 1));
    assert!(e.contains("could not close the connection to lab"), "{e}");
    assert!(
        e.contains("the entry was kept (try `agent-swarm host rename lab office` again)"),
        "{e}"
    );
    assert_eq!(r.config_text(), text);
    assert!(r.connected("lab"));
    r.fake.set("exit-fails", false);
    v.run(&["host", "rename", "lab", "office"]);
    assert!(!r.rt.path().join("ssh/lab.sock").exists());
    assert!(r.config_text().contains("[hosts.office]"));
}

/// G8: a `-H` command that does not read stdin leaves it alone, so a loop
/// that reads lines handles every one (ssh reads its stdin whether or not
/// the remote command does).
#[test]
fn h_in_a_read_loop_leaves_the_remaining_lines() {
    let r = rig();
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    let script = format!(
        "printf 'getaway\\nshell\\nelse\\n' | while read s; do {} -H nugget session show \"$s\" \
         >/dev/null; echo \"did $s rc=$?\"; done",
        ssh_fixture::q(common::BIN)
    );
    let o = sh_in(v, &script);
    assert_eq!(
        out(&o),
        "did getaway rc=0\ndid shell rc=0\ndid else rc=0\n",
        "{}",
        err(&o)
    );
    // a command that reads stdin still gets it
    let o = sh_in(
        v,
        &format!(
            "echo 'echo looped-$((5*5))' | {} -H nugget session send getaway --message-file -",
            ssh_fixture::q(common::BIN)
        ),
    );
    assert!(o.status.success(), "{}", err(&o));
    r.remote.wait_output("getaway", "looped-25", secs(10));
}

// ----- review fixes, round 3 ---------------------------------------------------------

/// R1: an error of the connection check (here: no ssh program) is
/// reported as it is, not as "not connected; run host connect".
#[test]
fn an_error_of_the_check_is_not_reported_as_not_connected() {
    let r = rig();
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    let file = v.paths().config_file();
    let good = r.config_text();
    let fake = format!("binary = {:?}", r.fake.binary.to_string_lossy());
    assert!(good.contains(&fake), "{good}");
    std::fs::write(&file, good.replace(&fake, "binary = \"/nonexistent/ssh\"")).unwrap();
    for (args, want) in [
        (&["host", "check", "nugget"][..], 1),
        (&["host", "groups", "nugget"], 1),
        (&["-H", "nugget", "list"], 255),
    ] {
        let o = code(v, args, want);
        let text = format!("{}{}", out(&o), err(&o));
        assert!(
            text.contains("ssh binary '/nonexistent/ssh' not found"),
            "{args:?}: {text}"
        );
        assert!(!text.contains("not connected"), "{args:?}: {text}");
    }
    std::fs::write(&file, good).unwrap();
    assert!(r.connected("nugget"));
    r.ssh().disconnect(&r.host("nugget")).unwrap();
}

/// R8: a `$XDG_RUNTIME_DIR` that is not UTF-8 is not used (the runtime dir
/// falls back to `/tmp/agent-swarm-<uid>`), and no command fails for it.
#[test]
fn a_runtime_dir_variable_that_is_not_utf8_is_ignored() {
    use std::os::unix::ffi::OsStrExt;
    let v = Env::new();
    for args in [&["list"][..], &["host", "list"]] {
        let o = v
            .cmd()
            .args(args)
            .env_remove("AGENT_SWARM_RUNTIME_DIR")
            .env(
                "XDG_RUNTIME_DIR",
                std::ffi::OsStr::from_bytes(b"/tmp/not-utf8-\xff"),
            )
            .output()
            .unwrap();
        assert!(o.status.success(), "{args:?}: {}", err(&o));
    }
    // the directory overrides are still refused
    let o = v
        .cmd()
        .arg("list")
        .env(
            "AGENT_SWARM_RUNTIME_DIR",
            std::ffi::OsStr::from_bytes(b"/tmp/not-utf8-\xff"),
        )
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(err(&o).contains("AGENT_SWARM_RUNTIME_DIR"), "{}", err(&o));
}

/// R11: with a runtime dir whose control path ssh would misread, no
/// connection can exist: `host rm` removes the entry.
#[test]
fn host_rm_removes_the_entry_when_no_connection_can_exist() {
    let mut r = rig();
    r.viewer.runtime = r.rt.path().join("my dir");
    let o = code(&r.viewer, &["host", "rm", "nugget"], 0);
    assert_eq!(out(&o), "removed host nugget\n", "{}", err(&o));
    assert!(!r.config_text().contains("nugget"), "{}", r.config_text());
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    assert!(!r.rt.path().join("my dir").exists());
}

/// The runtime's `ssh` directory open to others (0755), so no SSH
/// command uses it.
fn open_socket_dir(r: &Rig) -> std::path::PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let sd = r.rt.path().join("ssh");
    std::fs::create_dir(&sd).unwrap();
    std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o755)).unwrap();
    sd
}

/// With a runtime `ssh` directory that is not private and no socket file
/// of the machine in it, nothing can be open that `host rm` could close:
/// the entry is removed, and ssh is not asked about it.
#[test]
fn host_rm_removes_the_entry_when_the_socket_dir_is_open_but_holds_no_socket() {
    let r = rig();
    let sd = open_socket_dir(&r);
    // another machine's socket file does not count
    drop(std::os::unix::net::UnixListener::bind(sd.join("other.sock")).unwrap());
    let o = code(&r.viewer, &["host", "rm", "nugget"], 0);
    assert_eq!(out(&o), "removed host nugget\n", "{}", err(&o));
    assert!(!r.config_text().contains("nugget"), "{}", r.config_text());
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// With a runtime `ssh` directory that is not private and a socket file
/// of the machine in it (here a dead one), the entry is kept, and the
/// message says what is wrong with the directory and to fix that first:
/// running the same command again would not help.
#[test]
fn host_rm_keeps_the_entry_when_the_socket_dir_is_open_and_holds_its_socket() {
    let r = rig();
    let sd = open_socket_dir(&r);
    drop(std::os::unix::net::UnixListener::bind(sd.join("nugget.sock")).unwrap());
    let o = code(&r.viewer, &["host", "rm", "nugget"], 1);
    let e = err(&o);
    assert!(e.contains(&sd.display().to_string()), "{e}");
    assert!(e.contains("chmod 700"), "{e}");
    assert!(e.contains("the entry was kept"), "{e}");
    assert!(
        e.contains("fix that, then run `agent-swarm host rm nugget` again"),
        "{e}"
    );
    assert!(
        !e.contains("(try `agent-swarm host rm nugget` again)"),
        "{e}"
    );
    assert!(r.config_text().contains("[hosts.nugget]"));
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
    assert!(sd.join("nugget.sock").exists());
}

/// Q2: with a control path ssh cannot use (a space in it, or too long)
/// no shared connection can exist, so `-H` at a terminal logs in directly
/// for its one command, as it did before the check's errors were passed
/// on. Without a terminal the reason is said (exit 255).
#[test]
fn h_at_a_terminal_logs_in_directly_when_no_control_path_can_be_used() {
    let mut r = rig();
    for runtime in [
        r.rt.path().join("my dir"),
        r.rt.path().join("x".repeat(100)),
    ] {
        r.viewer.runtime = runtime.clone();
        let shell = format!(
            "{} -H nugget list -g herald; echo \"RC=$?\"",
            ssh_fixture::q(common::BIN)
        );
        let t = Terminal::run(&r.viewer, "xterm-256color", &shell);
        let s = t.wait_for("RC=", secs(30));
        assert!(s.contains("RC=0") && s.contains("getaway"), "{s}");
        assert!(!s.contains("control socket path"), "{s}");
        drop(t);
        let calls = r.fake.calls();
        assert!(
            calls
                .iter()
                .any(|c| c.contains("ControlPath=none") && c.contains(" list -g herald")),
            "{calls:?}"
        );
        assert!(
            !calls.iter().any(|c| c.contains("ControlMaster=yes")),
            "{calls:?}"
        );
        // no terminal: no login, and why
        let o = code(&r.viewer, &["-H", "nugget", "list"], 255);
        assert!(err(&o).contains("SSH control socket path"), "{}", err(&o));
        assert!(!runtime.join("ssh").exists());
    }
}

/// R12: `host connect a b c`: a machine not tried because a signal came is
/// named (stderr, `skipped` in `--json`), and the exit status is 1. S1: the
/// signal also ends the connect in progress at once (not at its time
/// limit); that machine counts as not tried too.
#[test]
fn host_connect_names_the_machines_a_signal_left_untried() {
    let hosts = format!(
        "{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n[hosts.third]\nbin = \"~/bin/agent-swarm\"\n"
    );
    for json in [false, true] {
        let r = rig_with(remote_env(), 60, 10_000, &hosts);
        // `other`'s opener hangs (until the signal ends it; the connect
        // timeout would only after 5 s)
        r.fake.set_to("hang", "other");
        let mut args = vec!["host", "connect", "nugget", "other", "third"];
        if json {
            args.insert(0, "--json");
        }
        let (mut child, mut lines) = spawn_hold(&r.viewer, &args);
        wait_until("the opener of other", secs(10), || {
            r.fake
                .calls()
                .iter()
                .any(|c| c.contains("ControlMaster=yes") && c.ends_with(" other"))
        });
        let start = Instant::now();
        signal(&child, "-INT");
        let status = wait_exit(&mut child, secs(20));
        let took = start.elapsed();
        let stdout: Vec<String> = lines.by_ref().collect();
        let e: Vec<String> = err_lines(&mut child).collect();
        assert_eq!(status.code(), Some(1), "{stdout:?} {e:?}");
        assert!(
            took < secs(3),
            "the signal took {took:?} to end the connect"
        );
        assert!(!r.connected("nugget"), "nugget left open");
        assert!(
            !r.fake.calls().iter().any(|c| c.ends_with(" third")),
            "{:?}",
            r.fake.calls()
        );
        if json {
            let j: Value = serde_json::from_str(&stdout.join("\n")).unwrap();
            assert_eq!(j["skipped"], serde_json::json!(["other", "third"]), "{j:#}");
            assert_eq!(j["connected"][0]["host"], "nugget", "{j:#}");
            assert_eq!(j["failed"], serde_json::json!([]), "{j:#}");
            assert_eq!(j["holding"], false, "{j:#}");
        } else {
            assert!(
                e.iter()
                    .any(|l| l.contains("not tried") && l.contains("other, third")),
                "{e:?}"
            );
            assert!(!e.iter().any(|l| l.contains("cancelled")), "{e:?}");
        }
        r.fake.set("hang", false);
    }
}

/// R3: a machine that refuses one more session on the open connection
/// (its `MaxSessions` used up by attaches) is reachable, but: `host check`
/// says why, and not "run host connect".
#[test]
fn a_refused_session_is_reachable_but_not_usable() {
    let r = rig();
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    r.fake.set("refuse-session", true);
    let j = json_of(&code(v, &["--json", "host", "check", "nugget"], 1));
    let c = &j[0];
    assert_eq!(c["reachable"], true, "{c:#}");
    let m = c["problems"][0]["message"].as_str().unwrap();
    assert!(m.contains("MaxSessions"), "{m}");
    assert!(!m.contains("host connect"), "{m}");
    let e = err(&code(v, &["host", "groups", "nugget"], 1));
    assert!(
        e.contains("MaxSessions") && !e.contains("not connected"),
        "{e}"
    );
    r.fake.set("refuse-session", false);
    r.ssh().disconnect(&r.host("nugget")).unwrap();
}

/// Hold the login lock (`<runtime>/connect.lock`) as `Ssh::connect` does
/// while its opener runs: another process's login waiting for a key touch.
fn hold_login_lock(r: &Rig) -> std::fs::File {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(r.rt.path().join(agent_swarm::core::ssh::LOGIN_LOCK))
        .unwrap();
    rustix::fs::flock(&f, rustix::fs::FlockOperation::NonBlockingLockExclusive).unwrap();
    f
}

/// `rig()` with another `[ssh] connect_timeout_ms`.
fn rig_with_connect_timeout(connect_timeout_ms: u64) -> Rig {
    let remote = remote_env();
    let fake = ssh_fixture::FakeSsh::new(&remote);
    let mut cfg = fake.ssh_config(10_000);
    cfg.connect_timeout_ms = connect_timeout_ms;
    let rt = ShortDir::new();
    let mut viewer = Env::with_config(&format!("{}{NUGGET}", ssh_toml(&cfg)));
    viewer.runtime = rt.path().to_path_buf();
    Rig {
        remote,
        fake,
        viewer,
        rt,
    }
}

/// S1: `host connect` that has to wait for another login (a TUI or another
/// terminal waiting for a key touch) says so, and a Ctrl-C ends the wait
/// at once, as at any other point: not tried, nothing opened, exit 1.
#[test]
fn host_connect_says_when_it_waits_for_another_login_and_ctrl_c_ends_the_wait() {
    let r = rig_with_connect_timeout(8_000);
    let v = &r.viewer;
    let login = hold_login_lock(&r);
    let err_file = v.root.path().join("connect.err");
    let child = v
        .cmd()
        .args(["host", "connect", "nugget"])
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&err_file).unwrap())
        .spawn()
        .unwrap();
    let mut child = KillOnDrop(child);
    let stderr = || std::fs::read_to_string(&err_file).unwrap_or_default();
    let until = Instant::now() + secs(5);
    while !stderr().contains("waiting for another login") && Instant::now() < until {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let said = stderr();
    let start = Instant::now();
    signal(&child, "-INT");
    let status = wait_exit(&mut child, secs(15));
    let took = start.elapsed();
    drop(login);
    let e = stderr();
    assert!(
        said.contains(
            "nugget: waiting for another login to finish (a key touch in another terminal or in \
             the TUI?); Ctrl-C stops waiting"
        ),
        "no waiting line before the signal: {said:?}"
    );
    assert!(took < secs(2), "Ctrl-C took {took:?} to end the wait: {e}");
    assert_eq!(status.code(), Some(1), "{e}");
    assert!(e.contains("not tried (stopped by a signal): nugget"), "{e}");
    assert!(!e.contains("agent-swarm is stopping"), "{e}");
    assert!(!r.connected("nugget"));
    assert!(
        !r.fake
            .calls()
            .iter()
            .any(|c| c.contains("ControlMaster=yes")),
        "an opener ran: {:#?}",
        r.fake.calls()
    );
}

/// S1: the cancel flag of the connect is not that of the release: after a
/// connect that succeeded, Ctrl-C (which sets the flag) still closes the
/// connection the command opened.
#[test]
fn host_connect_still_closes_its_connection_after_ctrl_c() {
    let r = rig_with_connect_timeout(8_000);
    let v = &r.viewer;
    let (mut child, mut lines) = spawn_hold(v, &["host", "connect", "nugget"]);
    read_until(&mut lines, "keeping nugget open");
    assert!(r.connected("nugget"));
    signal(&child, "-INT");
    assert_eq!(wait_exit(&mut child, secs(10)).code(), Some(0));
    assert_eq!(lines.collect::<Vec<_>>(), ["closed nugget"]);
    assert!(!r.rt.path().join("ssh/nugget.sock").exists());
    assert!(
        r.fake.calls().iter().any(|c| c.contains("-O exit")),
        "never closed: {:#?}",
        r.fake.calls()
    );
}

// ----- review fixes, final round ------------------------------------------------------

/// "(ungrouped)" is chosen here, and the machine has no session without a
/// group right now: that is not a group that does not exist there, neither
/// in `host check` nor in `host groups`, in text or JSON. A named group
/// that is gone is still reported.
#[test]
fn the_ungrouped_sessions_are_never_reported_missing() {
    for (groups, gone) in [
        ("[\"\", \"herald\"]", false),
        ("[\"herald\", \"\", \"gone\"]", true),
    ] {
        // a remote whose every session has a group
        let remote = Env::new();
        let w = remote.work.to_string_lossy().into_owned();
        remote.run(&["add", &w, "-t", "getaway", "-g", "herald"]);
        let r = rig_with(remote, 60, 10_000, &format!("{NUGGET}groups = {groups}\n"));
        let v = &r.viewer;
        v.run(&["host", "connect", "nugget", "--no-hold"]);
        let want = if gone {
            serde_json::json!(["gone"])
        } else {
            serde_json::json!([])
        };
        let note = "note: group gone is chosen here but does not exist there";

        let j = json_of(&code(v, &["--json", "host", "check", "nugget"], 0));
        assert_eq!(j[0]["missing_groups"], want, "{groups}: {:#}", j[0]);
        assert_eq!(j[0]["ok"], true, "{:#}", j[0]);
        let names: Vec<&str> = j[0]["groups"]
            .as_array()
            .unwrap()
            .iter()
            .map(|g| g["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["herald"], "{groups}");
        let text = out(&code(v, &["host", "check", "nugget"], 0));
        assert!(!text.contains("(ungrouped)"), "{groups}: {text}");
        assert_eq!(text.contains(note), gone, "{groups}: {text}");

        let j = json_of(&code(v, &["--json", "host", "groups", "nugget"], 0));
        assert_eq!(j["missing"], want, "{groups}: {j:#}");
        let text = out(&code(v, &["host", "groups", "nugget"], 0));
        assert!(
            !text.contains("group (ungrouped) is chosen here"),
            "{groups}: {text}"
        );
        assert_eq!(text.contains(note), gone, "{groups}: {text}");
        assert_eq!(
            text.matches("does not exist there").count(),
            usize::from(gone),
            "{groups}: {text}"
        );
        r.ssh().disconnect(&r.host("nugget")).unwrap();
    }
}

// ----- further tests of the command line for other machines ----------------------------

/// A program at `path` that plays agent-swarm there: `--probe` answers;
/// everything else runs `body` (sh) with the arguments in `$@`.
fn fake_remote_bin(path: &std::path::Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_script(
        path,
        &format!("#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\n{body}"),
    );
}

/// `host check` of a machine whose login shell cannot even run `true`:
/// reachable, one problem with a hint, nothing else asked there.
#[test]
fn host_check_reports_a_login_shell_that_cannot_run_true() {
    let r = rig();
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    let shell = r.fake.dir.path().join("broken-shell");
    write_script(
        &shell,
        "#!/bin/sh\n[ \"$1\" = \"--probe\" ] && exit 0\necho 'broken: no such builtin' >&2\nexit 3\n",
    );
    r.fake.set_to("login-shell", &shell.to_string_lossy());
    let runs_before = r.runs().len();
    let o = code(v, &["host", "check", "nugget"], 1);
    let text = out(&o);
    assert!(text.starts_with("nugget (ssh nugget): FAILED\n"), "{text}");
    assert!(
        text.contains("problem: the login shell there could not run `true` (exit Some(3)): broken: no such builtin"),
        "{text}"
    );
    assert!(
        text.contains("hint: agent-swarm needs a POSIX-like login shell there"),
        "{text}"
    );
    // nothing after the failed `true`: no snapshot was asked for
    assert_eq!(r.runs().len(), runs_before + 1, "{:?}", r.runs());
    let j = json_of(&code(v, &["--json", "host", "check", "nugget"], 1));
    assert_eq!(j[0]["reachable"], true, "{:#}", j[0]);
    assert_eq!(j[0]["rtt_ms"], Value::Null, "{:#}", j[0]);
    assert_eq!(j[0]["version"], Value::Null, "{:#}", j[0]);
    assert_eq!(j[0]["problems"].as_array().unwrap().len(), 1, "{:#}", j[0]);
    r.fake.set("login-shell", false);
    r.ssh().disconnect(&r.host("nugget")).unwrap();
}

/// A clock more than 2 s off is a note (ahead of or behind this one), not
/// a problem; one that agrees is not mentioned.
#[test]
fn host_check_notes_a_clock_that_is_off() {
    let remote = remote_env();
    let home = remote.root.path().join("home");
    // the real agent-swarm there, with its clock moved by `$SHIFT` ms
    let real = home.join("bin/real-agent-swarm");
    ssh_fixture::remote_wrapper(&remote, &real);
    for (name, shift) in [("ahead", "600000"), ("behind", "-600000")] {
        fake_remote_bin(
            &home.join(format!("bin/{name}")),
            &format!(
                "now=$(( $(date +%s) * 1000 + {shift} ))\n\
                 {} \"$@\" | sed \"s/\\\"now_ms\\\":[0-9]*/\\\"now_ms\\\":$now/\"\n",
                ssh_fixture::q(&real.to_string_lossy())
            ),
        );
    }
    let hosts = format!(
        "{NUGGET}[hosts.ahead]\nbin = \"~/bin/ahead\"\n[hosts.behind]\nbin = \"~/bin/behind\"\n"
    );
    let r = rig_with(remote, 60, 10_000, &hosts);
    let v = &r.viewer;
    v.run(&["host", "connect", "--all", "--no-hold"]);
    let j = json_of(&code(v, &["--json", "host", "check"], 0));
    let by_name = |n: &str| {
        j.as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == n)
            .unwrap()
            .clone()
    };
    let ahead = by_name("ahead");
    let off = ahead["clock_offset_ms"].as_i64().unwrap();
    assert!((595_000..=605_000).contains(&off), "{ahead:#}");
    assert_eq!(ahead["ok"], true, "{ahead:#}");
    let notes = ahead["notes"].to_string();
    assert!(
        notes.contains("its clock is 600 s ahead of this one")
            || notes.contains("its clock is 599 s ahead of this one"),
        "{notes}"
    );
    let behind = by_name("behind");
    let notes = behind["notes"].to_string();
    assert!(notes.contains("s behind this one"), "{notes}");
    assert!(
        behind["clock_offset_ms"].as_i64().unwrap() < -595_000,
        "{behind:#}"
    );
    let nugget = by_name("nugget");
    assert!(!nugget["notes"].to_string().contains("clock"), "{nugget:#}");
    let text = out(&code(v, &["host", "check", "ahead"], 0));
    assert!(text.contains("  note: its clock is "), "{text}");
    for n in ["nugget", "ahead", "behind"] {
        r.ssh().disconnect(&r.host(n)).unwrap();
    }
}

/// What answers at `bin` is not a usable agent-swarm: one too old for
/// `api`, or one that prints something else. Each is a problem of that
/// machine; `host groups` says the same and exits 1.
#[test]
fn host_check_reports_an_answer_that_is_not_a_snapshot() {
    let remote = remote_env();
    let home = remote.root.path().join("home");
    fake_remote_bin(
        &home.join("bin/old"),
        "echo \"error: unrecognized subcommand 'api'\" >&2\nexit 2\n",
    );
    fake_remote_bin(
        &home.join("bin/chatty"),
        "echo 'hello, I am something else'\n",
    );
    let hosts = "[hosts.old]\nbin = \"~/bin/old\"\n[hosts.chatty]\nbin = \"~/bin/chatty\"\n";
    let r = rig_with(remote, 60, 10_000, hosts);
    let v = &r.viewer;
    v.run(&["host", "connect", "--all", "--no-hold"]);
    let j = json_of(&code(v, &["--json", "host", "check"], 1));
    for c in j.as_array().unwrap() {
        assert_eq!(c["ok"], false, "{c:#}");
        assert_eq!(c["reachable"], true, "{c:#}");
        assert_eq!(c["version"], Value::Null, "{c:#}");
        assert_eq!(c["problems"].as_array().unwrap().len(), 1, "{c:#}");
    }
    let old = out(&code(v, &["host", "check", "old"], 1));
    assert!(old.contains("old (ssh old): FAILED"), "{old}");
    assert!(
        old.contains("problem: the agent-swarm on old is too old (it has no `api` command)"),
        "{old}"
    );
    let chatty = out(&code(v, &["host", "check", "chatty"], 1));
    assert!(
        chatty.contains("problem: no usable answer from chatty: ")
            && chatty.contains("hello, I am something else"),
        "{chatty}"
    );
    let o = code(v, &["host", "groups", "chatty"], 1);
    assert!(
        err(&o).contains("hello, I am something else"),
        "{}",
        err(&o)
    );
    assert_eq!(out(&o), "chatty: showing not chosen yet\n");
    let j = json_of(&code(v, &["--json", "host", "groups", "old"], 1));
    assert_eq!(j["groups"], Value::Null, "{j:#}");
    assert!(j["error"].is_string(), "{j:#}");
    for n in ["old", "chatty"] {
        r.ssh().disconnect(&r.host(n)).unwrap();
    }
}

/// `host groups` of a machine without any session or group, with and
/// without a choice, in text and JSON.
#[test]
fn host_groups_of_a_machine_without_sessions() {
    let r = rig_with(
        Env::new(),
        60,
        10_000,
        &format!("{NUGGET}[hosts.chosen]\nbin = \"~/bin/agent-swarm\"\ngroups = [\"a\", \"\"]\n"),
    );
    let v = &r.viewer;
    v.run(&["host", "connect", "--all", "--no-hold"]);
    assert_eq!(
        out(&code(v, &["host", "groups", "nugget"], 0)),
        "nugget: showing not chosen yet\n  it has no sessions and no groups\n"
    );
    assert_eq!(
        json_of(&code(v, &["--json", "host", "groups", "nugget"], 0)),
        serde_json::json!({"host": "nugget", "selection": null, "groups": [], "missing": [], "error": null})
    );
    // a chosen group is missing; the ungrouped sessions are not
    assert_eq!(
        out(&code(v, &["host", "groups", "chosen"], 0)),
        "chosen: showing a, (ungrouped)\n  it has no sessions and no groups\n  \
         note: group a is chosen here but does not exist there\n"
    );
    let j = json_of(&code(v, &["--json", "host", "groups", "chosen"], 0));
    assert_eq!(j["missing"], serde_json::json!(["a"]), "{j:#}");
    assert_eq!(j["selection"], serde_json::json!(["a", ""]), "{j:#}");
    // check: no group lines, a note for the missing one
    let text = out(&code(v, &["host", "check", "chosen"], 0));
    assert!(!text.contains("  groups "), "{text}");
    assert!(text.contains("note: group a is chosen here"), "{text}");
    for n in ["nugget", "chosen"] {
        r.ssh().disconnect(&r.host(n)).unwrap();
    }
}

/// The other machine's installation is broken: `host groups` prints what
/// it got, says the error on stderr and exits 1.
#[test]
fn host_groups_reports_the_error_of_the_other_machine() {
    let r = rig();
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    std::fs::write(r.remote.root.path().join("config/config.toml"), "[tmux\n").unwrap();
    let o = code(v, &["host", "groups", "nugget"], 1);
    assert!(
        out(&o).starts_with("nugget: showing not chosen yet\n"),
        "{}",
        out(&o)
    );
    assert!(err(&o).contains("agent-swarm: config error"), "{}", err(&o));
    let j = json_of(&code(v, &["--json", "host", "groups", "nugget"], 1));
    assert!(
        j["error"].as_str().unwrap().contains("config error"),
        "{j:#}"
    );
    assert!(j["groups"].is_array(), "{j:#}");
    r.ssh().disconnect(&r.host("nugget")).unwrap();
}

/// Changing the groups shown: every combination of `--group`, `--add`,
/// `--remove`, `--all-groups`, with names given twice, with spaces around
/// them and empty; text and JSON; an unknown machine changes nothing.
#[test]
fn host_groups_changes_at_their_edges() {
    let r = rig_with(remote_env(), 60, 10_000, NUGGET);
    let v = &r.viewer;
    let calls = r.fake.calls().len();
    let set = |args: &[&str]| -> Value {
        let mut a = vec!["--json", "host", "groups", "nugget"];
        a.extend_from_slice(args);
        json_of(&code(v, &a, 0))["groups"].clone()
    };
    // twice, with spaces, empty
    assert_eq!(
        set(&[
            "--group", "a", "--group", " a ", "--group", "", "--group", "  "
        ]),
        serde_json::json!(["a", ""])
    );
    // --group replaces; --add and --remove then apply, in that order
    assert_eq!(
        set(&["--group", "x", "--add", "y", "--add", " y", "--remove", "x"]),
        serde_json::json!(["y"])
    );
    // --add and --remove of one name: removed
    assert_eq!(
        set(&["--add", "z", "--remove", " z "]),
        serde_json::json!(["y"])
    );
    // the ungrouped sessions, added and removed by ""
    assert_eq!(set(&["--add", ""]), serde_json::json!(["y", ""]));
    assert_eq!(set(&["--remove", " "]), serde_json::json!(["y"]));
    // removing what is not there changes nothing; the last one: none
    assert_eq!(set(&["--remove", "nope"]), serde_json::json!(["y"]));
    assert_eq!(set(&["--remove", "y"]), serde_json::json!([]));
    assert_eq!(
        out(&code(v, &["host", "groups", "nugget", "--add", "a"], 0)),
        "nugget: showing a\n"
    );
    assert_eq!(
        out(&code(v, &["host", "groups", "nugget", "--remove", "a"], 0)),
        "nugget: showing none\n"
    );
    assert!(
        r.config_text().contains("groups = []"),
        "{}",
        r.config_text()
    );
    // all, then a list again
    assert_eq!(set(&["--all-groups"]), "all");
    assert_eq!(
        out(&code(v, &["host", "groups", "nugget", "--all-groups"], 0)),
        "nugget: showing all\n"
    );
    let e = err(&code(v, &["host", "groups", "nugget", "--remove", "a"], 1));
    assert!(e.contains("every group is shown (\"all\")"), "{e}");
    assert!(
        r.config_text().contains("groups = \"all\""),
        "{}",
        r.config_text()
    );
    assert_eq!(
        set(&["--group", "b", "--remove", "b", "--add", "c"]),
        serde_json::json!(["c"])
    );
    // refused by the parser: --all-groups with --group or --add
    for args in [
        &["host", "groups", "nugget", "--all-groups", "--group", "a"][..],
        &["host", "groups", "nugget", "--all-groups", "--add", "a"],
        &["host", "groups", "nugget", "--group"],
        &["host", "groups"],
    ] {
        code(v, args, 2);
    }
    // --all-groups with --remove: refused by the change itself
    let e = err(&code(
        v,
        &["host", "groups", "nugget", "--all-groups", "--remove", "c"],
        1,
    ));
    assert!(e.contains("every group is shown"), "{e}");
    assert!(
        r.config_text().contains("groups = [\"c\"]"),
        "{}",
        r.config_text()
    );
    // an unknown machine: nothing written
    let before = r.config_text();
    for args in [
        &["host", "groups", "ghost", "--group", "a"][..],
        &["host", "groups", "ghost", "--all-groups"],
        &["--json", "host", "groups", "ghost", "--remove", "a"],
        &["host", "groups", "ghost"],
    ] {
        let e = err(&code(v, args, 1));
        assert!(
            e.contains("no host named 'ghost' (configured: nugget)"),
            "{args:?}: {e}"
        );
    }
    assert_eq!(r.config_text(), before);
    assert!(!r.config_text().contains("ghost"));
    // none of it needed ssh
    assert_eq!(r.fake.calls().len(), calls, "{:?}", r.fake.calls());
}

/// `--remove` before anything was chosen is refused (there is nothing to
/// remove from), and `--remove` with `--add` starts from nothing.
#[test]
fn host_groups_remove_needs_a_choice_first() {
    let r = rig();
    let v = &r.viewer;
    let e = err(&code(v, &["host", "groups", "nugget", "--remove", "a"], 1));
    assert!(e.contains("no groups are chosen yet"), "{e}");
    assert!(!r.config_text().contains("groups"), "{}", r.config_text());
    assert_eq!(
        out(&code(
            v,
            &["host", "groups", "nugget", "--add", "b", "--remove", "a"],
            0
        )),
        "nugget: showing b\n"
    );
}

/// `host disconnect` whose close fails: said on stderr (text) or in the
/// row (JSON), the others are still closed, exit 1.
#[test]
fn host_disconnect_reports_a_close_that_fails() {
    let hosts = format!("{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n");
    let r = rig_with(remote_env(), 60, 10_000, &hosts);
    let v = &r.viewer;
    v.run(&["host", "connect", "--all", "--no-hold"]);
    r.fake.set("exit-fails", true);
    let o = code(v, &["host", "disconnect", "nugget"], 1);
    assert!(out(&o).is_empty(), "{}", out(&o));
    assert!(err(&o).starts_with("agent-swarm: "), "{}", err(&o));
    assert!(err(&o).contains("exit request failed"), "{}", err(&o));
    assert!(r.connected("nugget"));
    let j = json_of(&code(v, &["--json", "host", "disconnect", "--all"], 1));
    assert!(err(&code(v, &["--json", "host", "disconnect", "--all"], 1)).is_empty());
    let rows = j.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{j:#}");
    for row in rows {
        assert_eq!(row["was_connected"], Value::Null, "{row:#}");
        assert!(
            row["error"]
                .as_str()
                .unwrap()
                .contains("exit request failed"),
            "{row:#}"
        );
    }
    r.fake.set("exit-fails", false);
    // one that fails does not stop the next
    let j = json_of(&code(
        v,
        &["--json", "host", "disconnect", "nugget", "other"],
        0,
    ));
    assert_eq!(
        j,
        serde_json::json!([
            {"host": "nugget", "was_connected": true, "error": null},
            {"host": "other", "was_connected": true, "error": null},
        ])
    );
    // the same name twice is done once; an unknown one stops before any close
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    let e = err(&code(v, &["host", "disconnect", "nugget", "ghost"], 1));
    assert!(e.contains("no host named 'ghost'"), "{e}");
    assert!(r.connected("nugget"));
    let o = code(v, &["host", "disconnect", "nugget", "nugget"], 0);
    assert_eq!(out(&o), "disconnected nugget\n");
}

/// `host list` when the local check itself fails (here: the ssh program is
/// gone while a control socket is there): "unknown", not "not connected".
#[test]
fn host_list_says_unknown_when_the_check_fails() {
    let r = rig();
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    let file = v.paths().config_file();
    let good = r.config_text();
    let fake = format!("binary = {:?}", r.fake.binary.to_string_lossy());
    std::fs::write(&file, good.replace(&fake, "binary = \"/nonexistent/ssh\"")).unwrap();
    let table = out(&code(v, &["host", "list"], 0));
    let row = table.lines().find(|l| l.starts_with("nugget")).unwrap();
    assert!(row.contains("unknown"), "{table}");
    assert!(!row.contains("connected"), "{table}");
    std::fs::write(&file, good).unwrap();
    let table = out(&code(v, &["host", "list"], 0));
    assert!(table.contains("connected"), "{table}");
    r.ssh().disconnect(&r.host("nugget")).unwrap();
}

/// Review finding (third round) 3: when the check of machines fails,
/// `host list` says why on stderr, each reason once with the machines it
/// holds for (a runtime directory that is not private: the same for all,
/// with what to do); the rows say `unknown`, stdout (also `--json`) and
/// the exit stay as they are. With a private directory stderr is empty.
#[test]
fn host_list_says_once_why_the_check_of_machines_failed() {
    use std::os::unix::fs::PermissionsExt;
    let hosts = format!("{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n");
    let r = rig_with(remote_env(), 60, 10_000, &hosts);
    let v = &r.viewer;
    let sd = r.rt.path().join("ssh");
    std::fs::create_dir_all(&sd).unwrap();
    std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o755)).unwrap();
    let o = code(v, &["host", "list"], 0);
    let table = out(&o);
    for name in ["nugget", "other"] {
        let row = table.lines().find(|l| l.starts_with(name)).unwrap();
        assert!(row.contains("unknown"), "{table}");
    }
    let e = err(&o);
    let lines: Vec<&str> = e.lines().collect();
    assert_eq!(lines.len(), 1, "{e}");
    let line = lines[0];
    assert!(line.starts_with("agent-swarm: "), "{e}");
    assert!(line.contains("nugget, other"), "{e}");
    assert!(line.contains(&sd.display().to_string()), "{e}");
    assert!(line.contains("chmod 700"), "{e}");
    assert!(line.contains("AGENT_SWARM_RUNTIME_DIR"), "{e}");
    // --json: stdout is still only the JSON, the same line on stderr
    let o = code(v, &["--json", "host", "list"], 0);
    let j: Value = serde_json::from_slice(&o.stdout).unwrap();
    let connected: Vec<&Value> = j
        .as_array()
        .unwrap()
        .iter()
        .map(|h| &h["connected"])
        .collect();
    assert_eq!(connected, [&Value::Null, &Value::Null], "{j}");
    assert_eq!(err(&o), e);
    // private again: nothing on stderr, both not connected
    std::fs::set_permissions(&sd, std::fs::Permissions::from_mode(0o700)).unwrap();
    let o = code(v, &["host", "list"], 0);
    assert_eq!(err(&o), "");
    assert_eq!(out(&o).matches("not connected").count(), 2, "{}", out(&o));
    let o = code(v, &["--json", "host", "list"], 0);
    assert_eq!(err(&o), "");
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// `host rm` whose cached snapshot cannot be removed: a warning, the entry
/// is still removed, exit 0.
#[test]
fn host_rm_warns_when_the_cache_cannot_be_removed() {
    let r = rig();
    let v = &r.viewer;
    let cache = v.paths().host_cache_file("nugget");
    // a directory with something in it cannot be removed as a file
    std::fs::create_dir_all(cache.join("x")).unwrap();
    let o = code(v, &["host", "rm", "nugget"], 0);
    assert_eq!(out(&o), "removed host nugget\n");
    assert!(
        err(&o).starts_with(&format!(
            "agent-swarm: warning: could not remove {}: ",
            cache.display()
        )),
        "{}",
        err(&o)
    );
    assert!(!r.config_text().contains("nugget"), "{}", r.config_text());
    assert!(cache.is_dir());
    // JSON: the same, cache_removed false
    v.run(&["host", "add", "nugget"]);
    let j = json_of(&code(v, &["--json", "host", "rm", "nugget"], 0));
    assert_eq!(
        j,
        serde_json::json!({"removed": "nugget", "disconnected": false, "cache_removed": false})
    );
}

/// Host names at their edges, for `host add` (refused with the rule) and
/// for every other `host` command and `-H` (not configured: no host of
/// that name). Options may come before or after the subcommand; `--` ends
/// them.
#[test]
fn host_names_at_their_edges() {
    let r = rig_with(remote_env(), 60, 10_000, "");
    let v = &r.viewer;
    let n32 = "a".repeat(32);
    let n33 = "a".repeat(33);
    assert!(out(&code(v, &["host", "add", &n32], 0)).starts_with(&format!("added host {n32} ")));
    for (name, needle) in [
        (n33.as_str(), "too long (at most 32 characters)"),
        ("", "must not be empty"),
        ("local", "reserved"),
        ("Local", "reserved"),
        ("lOCAL", "reserved"),
        ("a b", "letters, digits"),
        ("a.b", "letters, digits"),
        ("a/b", "letters, digits"),
        ("ä", "letters, digits"),
        ("a\u{1b}", "letters, digits"),
        // read as an option on every command line that names it
        ("-x", "host name '-x' must not start with '-'"),
        ("-", "host name '-' must not start with '-'"),
        ("--", "host name '--' must not start with '-'"),
    ] {
        let o = v.cmd().args(["host", "add", "--", name]).output().unwrap();
        assert_eq!(o.status.code(), Some(1), "{name:?}: {}", err(&o));
        assert!(err(&o).contains(needle), "{name:?}: {}", err(&o));
    }
    // also with an ssh destination that is fine: refused, nothing written
    // (review finding, third round, 4); a `bin` starting with `-` too (5)
    let before = r.config_text();
    for args in [
        vec!["host", "add", "--ssh", "box", "--", "-x"],
        vec!["host", "add", "--ssh=box", "--", "-h"],
    ] {
        let e = err(&code(v, &args, 1));
        assert!(e.contains("must not start with '-'"), "{args:?}: {e}");
        assert!(e.contains("host name"), "{args:?}: {e}");
    }
    let e = err(&code(v, &["host", "add", "--bin=-x", "nb"], 1));
    assert!(e.contains("[hosts.nb] bin must not start with '-'"), "{e}");
    assert!(e.contains("./-x"), "{e}");
    // (a separate `-x` is an option to the parser)
    code(v, &["host", "add", "--bin", "-x", "nb"], 2);
    assert_eq!(r.config_text(), before, "nothing written");
    // `_` and `-` inside or last, digits first
    for name in ["a_b", "a-b", "9x", "x-", "_x", "0"] {
        code(v, &["host", "add", name], 0);
    }
    // a name starting with `-` without `--` is an option to the parser
    code(v, &["host", "add", "-x"], 2);
    // --json before and after the subcommand, and after `--` a name
    let j = json_of(&code(v, &["host", "add", "j1", "--json"], 0));
    assert_eq!(j["added"], "j1");
    let j = json_of(&code(v, &["--json", "host", "add", "j2"], 0));
    assert_eq!(j["added"], "j2");
    let e = err(&code(v, &["host", "add", "--", "--json"], 1));
    assert!(e.contains("must not start with '-'"), "{e}");
    let names: Vec<String> = v
        .json(&["host", "list"])
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap().to_string())
        .collect();
    let mut want = vec![
        "0".to_string(),
        "9x".into(),
        "_x".into(),
        "a-b".into(),
        "a_b".into(),
        n32.clone(),
        "j1".into(),
        "j2".into(),
        "x-".into(),
    ];
    want.sort();
    assert_eq!(names, want);
    // the other commands: such names are just not configured
    for name in [n33.as_str(), "", "LOCAL", "a.b", "-x"] {
        for args in [
            vec!["host", "rm", "--", name],
            vec!["host", "check", "--", name],
            vec!["host", "connect", "--no-hold", "--", name],
            vec!["host", "disconnect", "--", name],
            vec!["host", "groups", "--", name],
            vec!["host", "groups", "--group", "g", "--", name],
        ] {
            let o = v.cmd().args(&args).output().unwrap();
            assert_eq!(o.status.code(), Some(1), "{args:?}: {}", err(&o));
            assert!(
                err(&o).contains(&format!("no host named '{name}'")),
                "{args:?}: {}",
                err(&o)
            );
        }
        // (`--host=`: a separate `-x` would be an option to the parser)
        let o = v
            .cmd()
            .args([&format!("--host={name}"), "list"])
            .output()
            .unwrap();
        assert_eq!(o.status.code(), Some(1), "-H {name:?}: {}", err(&o));
        assert!(
            err(&o).contains(&format!("no host named '{name}'")),
            "{}",
            err(&o)
        );
    }
    code(v, &["-H", "-x", "list"], 2);
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// Run each of `commands` at the same moment (as far as threads can);
/// their outputs in the same order.
fn at_once(env: &Env, commands: &[Vec<String>]) -> Vec<Output> {
    let start = std::sync::Arc::new(std::sync::Barrier::new(commands.len()));
    let threads: Vec<_> = commands
        .iter()
        .map(|args| {
            let mut cmd = env.cmd();
            cmd.args(args);
            let start = std::sync::Arc::clone(&start);
            std::thread::spawn(move || {
                start.wait();
                cmd.output().unwrap()
            })
        })
        .collect();
    threads.into_iter().map(|t| t.join().unwrap()).collect()
}

fn words(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// `host` commands that change different settings at the same time keep
/// every change (README: the config is rewritten under a lock); the same
/// machine added or removed twice at once is added or removed once, and
/// the other command says why.
#[test]
fn host_commands_changing_the_config_at_once_keep_every_change() {
    let r = rig_with(remote_env(), 60, 10_000, "");
    let v = &r.viewer;
    // eight different machines at once
    let adds: Vec<Vec<String>> = (0..8)
        .map(|i| {
            words(&[
                "host",
                "add",
                &format!("m{i}"),
                "--ssh",
                &format!("me@m{i}"),
            ])
        })
        .collect();
    for o in at_once(v, &adds) {
        assert!(o.status.success(), "{}", err(&o));
    }
    let list = v.json(&["host", "list"]);
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["m0", "m1", "m2", "m3", "m4", "m5", "m6", "m7"]);
    // the groups of different machines at once, and an add next to them
    for round in 0..3 {
        let g = format!("g{round}");
        let cmds: Vec<Vec<String>> = (0..4)
            .map(|i| words(&["host", "groups", &format!("m{i}"), "--group", &g]))
            .chain([words(&["host", "add", &format!("n{round}")])])
            .collect();
        for o in at_once(v, &cmds) {
            assert!(o.status.success(), "{}", err(&o));
        }
        let list = v.json(&["host", "list"]);
        for i in 0..4 {
            let h = list
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["name"] == format!("m{i}"))
                .unwrap();
            assert_eq!(h["groups"], serde_json::json!([g]), "round {round}: {h:#}");
            assert_eq!(h["ssh"], format!("me@m{i}"), "{h:#}");
        }
        assert!(
            list.as_array()
                .unwrap()
                .iter()
                .any(|h| h["name"] == format!("n{round}")),
            "{list:#}"
        );
    }
    // one name added twice at once: once
    for round in 0..3 {
        let name = format!("twice{round}");
        let outs = at_once(
            v,
            &[
                words(&["host", "add", &name]),
                words(&["host", "add", &name]),
            ],
        );
        let ok = outs.iter().filter(|o| o.status.success()).count();
        assert_eq!(ok, 1, "{:?}", outs.iter().map(err).collect::<Vec<_>>());
        let failed = outs.iter().find(|o| !o.status.success()).unwrap();
        assert_eq!(failed.status.code(), Some(1));
        assert!(
            err(failed).contains(&format!("already a host named '{name}'")),
            "{}",
            err(failed)
        );
        assert_eq!(
            r.config_text().matches(&format!("[hosts.{name}]")).count(),
            1
        );
    }
    // one machine removed twice at once: once; the other is told it is gone
    for i in 0..8 {
        let name = format!("m{i}");
        let outs = at_once(
            v,
            &[words(&["host", "rm", &name]), words(&["host", "rm", &name])],
        );
        let ok = outs.iter().filter(|o| o.status.success()).count();
        assert_eq!(ok, 1, "{:?}", outs.iter().map(err).collect::<Vec<_>>());
        let failed = outs.iter().find(|o| !o.status.success()).unwrap();
        assert_eq!(failed.status.code(), Some(1));
        assert!(
            err(failed).contains(&format!("no host named '{name}'")),
            "{}",
            err(failed)
        );
        assert!(!r.config_text().contains(&format!("[hosts.{name}]")));
    }
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// With no machine configured, every `host` command that acts on machines
/// says so (exit 1) and `host list` lists none; with one and with several
/// the JSON of `list`, `connect --no-hold` and `disconnect` has one row
/// each, in name order.
#[test]
fn host_commands_with_no_one_and_several_machines() {
    let r = rig_with(remote_env(), 60, 10_000, "");
    let v = &r.viewer;
    assert_eq!(
        out(&code(v, &["host", "list"], 0)),
        "no hosts (add one with `agent-swarm host add <name>`)\n"
    );
    assert_eq!(
        json_of(&code(v, &["--json", "host", "list"], 0)),
        serde_json::json!([])
    );
    for args in [
        &["host", "check"][..],
        &["--json", "host", "check"],
        &["host", "connect", "--all", "--no-hold"],
        &["--json", "host", "connect", "--all"],
        &["host", "disconnect", "--all"],
        &["--json", "host", "disconnect", "--all"],
    ] {
        let o = code(v, args, 1);
        assert!(out(&o).is_empty(), "{args:?}: {}", out(&o));
        assert!(
            err(&o).contains(
                "no machines are configured (add one with `agent-swarm host add <name>`)"
            ),
            "{args:?}: {}",
            err(&o)
        );
    }
    let e = err(&code(v, &["host", "rm", "x"], 1));
    assert!(
        e.contains("no host named 'x': no machines are configured"),
        "{e}"
    );
    for (n, names) in [(1, &["b"][..]), (3, &["b", "c", "a"])] {
        for name in names {
            if !r.config_text().contains(&format!("[hosts.{name}]")) {
                v.run(&["host", "add", name, "--bin", "~/bin/agent-swarm"]);
            }
        }
        let mut want: Vec<&str> = names.to_vec();
        want.sort();
        let list = json_of(&code(v, &["--json", "host", "list"], 0));
        let got: Vec<&str> = list
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["name"].as_str().unwrap())
            .collect();
        assert_eq!(got, want, "{n}");
        let table = out(&code(v, &["host", "list"], 0));
        assert_eq!(table.lines().count(), n + 1, "{table}");
        let c = json_of(&code(
            v,
            &["--json", "host", "connect", "--all", "--no-hold"],
            0,
        ));
        let got: Vec<&str> = c["connected"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["host"].as_str().unwrap())
            .collect();
        assert_eq!(got, want, "{c:#}");
        let text = out(&code(v, &["host", "check"], 0));
        assert_eq!(text.matches("): ok\n").count(), n, "{text}");
        let d = json_of(&code(v, &["--json", "host", "disconnect", "--all"], 0));
        assert_eq!(d.as_array().unwrap().len(), n, "{d:#}");
        assert!(
            d.as_array()
                .unwrap()
                .iter()
                .all(|row| row["was_connected"] == true),
            "{d:#}"
        );
    }
}

/// `rig_with` and an `[ssh] connect_timeout_ms`.
fn rig_with_timeouts(connect_timeout_ms: u64, idle_exit_s: u64, hosts: &str) -> Rig {
    let remote = remote_env();
    let fake = FakeSsh::new(&remote);
    let mut cfg = fake.ssh_config(10_000);
    cfg.connect_timeout_ms = connect_timeout_ms;
    cfg.idle_exit_s = idle_exit_s;
    let rt = ShortDir::new();
    let mut viewer = Env::with_config(&format!("{}{hosts}", ssh_toml(&cfg)));
    viewer.runtime = rt.path().to_path_buf();
    Rig {
        remote,
        fake,
        viewer,
        rt,
    }
}

/// `host connect a b c` where `b` cannot be reached: `a` and `c` are held
/// anyway, the failure is said (stderr, `failed` in JSON), a signal then
/// closes what was opened here and leaves what was open before, and the
/// exit status is 1 (not everything asked for was done).
#[test]
fn host_connect_holds_the_others_when_one_fails() {
    let hosts = format!(
        "{NUGGET}[hosts.other]\nbin = \"~/bin/agent-swarm\"\n[hosts.third]\nbin = \"~/bin/agent-swarm\"\n"
    );
    for json in [false, true] {
        let r = rig_with_timeouts(1_500, 3, &hosts);
        let v = &r.viewer;
        // `third` was open before; `other`'s login never finishes
        r.ssh().connect(&r.host("third"), false).unwrap();
        r.fake.set_to("hang", "other");
        let mut args = vec!["host", "connect", "nugget", "other", "third"];
        if json {
            args.insert(0, "--json");
        }
        let (mut child, lines) = spawn_hold(v, &args);
        let mut errs = err_lines(&mut child);
        let mut lines = lines;
        if json {
            // the JSON comes before the hold
            let mut text = String::new();
            for l in lines.by_ref() {
                let end = l == "}";
                text.push_str(&l);
                text.push('\n');
                if end {
                    break;
                }
            }
            let j: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(
                j["connected"],
                serde_json::json!([{"host": "nugget", "opened": true}, {"host": "third", "opened": false}]),
                "{j:#}"
            );
            assert_eq!(j["failed"][0]["host"], "other", "{j:#}");
            assert!(
                j["failed"][0]["error"].as_str().unwrap().contains("other"),
                "{j:#}"
            );
            assert_eq!(j["skipped"], serde_json::json!([]), "{j:#}");
            assert_eq!(j["holding"], true, "{j:#}");
        } else {
            let seen = read_until(&mut lines, "keeping nugget, third open");
            assert_eq!(seen[0], "connected to nugget", "{seen:?}");
            assert_eq!(seen[1], "third was already connected", "{seen:?}");
            let e = read_err_until(&mut errs, "other");
            assert!(e.last().unwrap().starts_with("agent-swarm: "), "{e:?}");
        }
        assert!(r.connected("nugget") && r.connected("third"));
        // still held after the failure: a keep-alive check comes
        let checks = || {
            r.fake
                .calls()
                .iter()
                .filter(|c| c.contains("-O check"))
                .count()
        };
        let before = checks();
        wait_until("a keep-alive check", secs(15), || checks() > before);
        r.fake.set("hang", false);
        signal(&child, "-INT");
        let status = wait_exit(&mut child, secs(10));
        let rest: Vec<String> = lines.collect();
        assert_eq!(status.code(), Some(1), "{rest:?}");
        if json {
            assert!(rest.is_empty(), "nothing after the JSON: {rest:?}");
        } else {
            assert_eq!(
                rest,
                ["closed nugget", "left third open (it was open before)"]
            );
        }
        assert!(!r.connected("nugget"), "nugget left open");
        assert!(r.connected("third"), "third was open before");
        assert!(!r.connected("other"));
        r.ssh().disconnect(&r.host("third")).unwrap();
    }
}

/// A connection held by `host connect` that cannot be closed at the end is
/// said on stderr (also with `--json`), it is not claimed closed, and the
/// exit is 1 (review finding, third round, 2: it was 0 while the
/// connection stayed open). Every close working is exit 0
/// (`host_connect_still_closes_its_connection_after_ctrl_c`).
#[test]
fn host_connect_says_when_it_cannot_close_what_it_opened() {
    for json in [false, true] {
        let r = rig_with_timeouts(5_000, 60, NUGGET);
        let v = &r.viewer;
        let mut args = vec!["host", "connect", "nugget"];
        if json {
            args.insert(0, "--json");
        }
        let (mut child, mut lines) = spawn_hold(v, &args);
        if json {
            read_until(&mut lines, "\"holding\": true");
            read_until(&mut lines, "}");
        } else {
            read_until(&mut lines, "keeping nugget open");
        }
        r.fake.set("exit-fails", true);
        signal(&child, "-TERM");
        let status = wait_exit(&mut child, secs(10));
        let e: Vec<String> = err_lines(&mut child).collect();
        let rest: Vec<String> = lines.collect();
        assert_eq!(status.code(), Some(1), "{status}: {e:?}");
        assert!(rest.is_empty(), "not claimed closed: {rest:?}");
        assert!(
            e.iter()
                .any(|l| l.starts_with("agent-swarm: closing nugget: ")
                    && l.contains("exit request failed")),
            "{e:?}"
        );
        assert!(r.connected("nugget"));
        r.fake.set("exit-fails", false);
        r.ssh().disconnect(&r.host("nugget")).unwrap();
    }
}

/// `-H` stops here with exit 1 when this side's own settings cannot be
/// used: a config file that does not parse, a runtime directory variable
/// that is not UTF-8. Nothing runs ssh.
#[test]
fn h_with_settings_here_that_cannot_be_used_is_a_local_error() {
    use std::os::unix::ffi::OsStrExt;
    let r = rig();
    let v = &r.viewer;
    let file = v.paths().config_file();
    let good = r.config_text();
    std::fs::write(&file, format!("{good}\n[ssh\n")).unwrap();
    let o = code(v, &["-H", "nugget", "list"], 1);
    assert!(err(&o).starts_with("agent-swarm: "), "{}", err(&o));
    assert!(err(&o).contains("config"), "{}", err(&o));
    assert!(out(&o).is_empty());
    std::fs::write(&file, good).unwrap();
    let o = v
        .cmd()
        .args(["-H", "nugget", "list"])
        .env(
            "AGENT_SWARM_RUNTIME_DIR",
            std::ffi::OsStr::from_bytes(b"/tmp/not-utf8-\xff"),
        )
        .output()
        .unwrap();
    assert_eq!(o.status.code(), Some(1), "{}", err(&o));
    assert!(err(&o).contains("AGENT_SWARM_RUNTIME_DIR"), "{}", err(&o));
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// The top-level options of `-H` in their forms (`--host=`, `-Hname`,
/// before and after `-H`), and what is refused: `-H` twice, an option
/// before the command that is not a top-level one, `--` before the command.
#[test]
fn h_takes_its_options_in_every_form() {
    let r = rig();
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    for args in [
        &["--host=nugget", "list", "--json"][..],
        &["-Hnugget", "--json", "list"],
        &["--json", "--host", "nugget", "list"],
    ] {
        let o = code(v, args, 0);
        let t = titles(&json_of(&o));
        assert!(t.contains(&"getaway".to_string()), "{args:?}: {t:?}");
    }
    // `-g` before the command goes there in front of it, where it is
    // refused as it would be here (it is the TUI's)
    for args in [
        &["-g", "herald", "-H", "nugget", "--json", "list"][..],
        &["-H", "nugget", "--group=herald", "list", "--json"],
    ] {
        let e = err(&code(v, args, 1));
        assert!(
            e.contains("-g/--group before a subcommand only applies to the TUI"),
            "{args:?}: {e}"
        );
    }
    let last = r.runs().last().unwrap().clone();
    assert!(last.contains("agent-swarm -g herald list --json"), "{last}");
    let e = err(&code(v, &["-g", "herald", "list"], 1));
    assert!(
        e.contains("-g/--group before a subcommand only applies to the TUI"),
        "{e}"
    );
    let before = r.fake.calls().len();
    for (args, want) in [
        (&["-H", "nugget", "-H", "nugget", "list"][..], 2),
        (&["-H", "nugget", "--all", "list"], 2),
        (&["-H"], 2),
    ] {
        code(v, args, want);
    }
    // `--` ends the top-level options: what follows is the command
    let o = code(v, &["-H", "nugget", "--", "list", "--json"], 0);
    assert!(titles(&json_of(&o)).contains(&"getaway".to_string()));
    assert_eq!(r.fake.calls().len(), before + 2, "{:?}", r.fake.calls());
    r.ssh().disconnect(&r.host("nugget")).unwrap();
}

/// At a terminal with a control path ssh cannot use, `-H` logs in directly
/// without a check: an ssh program that is missing or cannot be run is
/// then said as such (exit 255), also for a command whose message file
/// goes to its stdin.
#[test]
fn h_says_when_ssh_cannot_be_started() {
    let mut r = rig();
    r.viewer.runtime = r.rt.path().join("my dir");
    let file = r.viewer.paths().config_file();
    let good = r.config_text();
    let fake = format!("binary = {:?}", r.fake.binary.to_string_lossy());
    let plain = r.viewer.root.path().join("not-executable");
    std::fs::write(&plain, "#!/bin/sh\nexit 0\n").unwrap();
    let msg = r.viewer.root.path().join("msg.txt");
    std::fs::write(&msg, "hello\n").unwrap();
    for (binary, needle) in [
        (
            "/nonexistent/ssh".to_string(),
            "ssh binary '/nonexistent/ssh' not found".to_string(),
        ),
        (
            plain.to_string_lossy().into_owned(),
            "failed to run ssh: ".to_string(),
        ),
    ] {
        std::fs::write(&file, good.replace(&fake, &format!("binary = {binary:?}"))).unwrap();
        let shell = format!(
            "{bin} -H nugget list; echo \"RC1=$?\"\n\
             {bin} -H nugget session send getaway --message-file {m}; echo \"RC2=$?\"\n",
            bin = ssh_fixture::q(common::BIN),
            m = ssh_fixture::q(&msg.to_string_lossy())
        );
        let t = Terminal::run(&r.viewer, "xterm-256color", &shell);
        let s = t.wait_for("RC2=", secs(30));
        assert!(s.contains("RC1=255") && s.contains("RC2=255"), "{s}");
        assert_eq!(s.matches(needle.as_str()).count(), 2, "{s}");
        assert!(!s.contains("not connected"), "{s}");
    }
    assert!(r.fake.calls().is_empty(), "{:?}", r.fake.calls());
}

/// `-H` with a `recover` that will ask, at a terminal: ssh gets a terminal
/// (`-tt`), the plan of the chosen groups is shown, and the answer typed
/// here decides there. Without a terminal it is refused there (no
/// `--yes`), exit 1.
#[test]
fn h_recover_asks_at_this_terminal() {
    let remote = Env::new();
    let w = remote.work.to_string_lossy().into_owned();
    remote.run(&["add", &w, "-t", "w1", "-g", "work"]);
    remote.run(&["add", &w, "-t", "o1", "-g", "other"]);
    remote.run(&["add", &w, "-t", "loose"]);
    for t in ["w1", "o1", "loose"] {
        remote.run(&["session", "start", t]);
    }
    assert!(remote.tmux(&["kill-server"]).status.success());
    remote.run(&["list"]);
    let r = rig_with(remote, 60, 10_000, NUGGET);
    let v = &r.viewer;
    v.run(&["host", "connect", "nugget", "--no-hold"]);
    let e = err(&code(v, &["-H", "nugget", "recover", "-g", "work"], 1));
    assert!(
        e.contains("recover would restart 1 session(s); pass --yes"),
        "{e}"
    );
    let shell = format!(
        "{} -H nugget recover -g work -g '' --spacing 0; echo \"RC=$?\"\n",
        ssh_fixture::q(common::BIN)
    );
    let t = Terminal::run(v, "xterm-256color", &shell);
    let s = t.wait_for("Restart 2 session(s)", secs(30));
    assert!(
        s.contains("w1") && s.contains("loose") && !s.contains("o1"),
        "{s}"
    );
    t.keys(&["y", "Enter"], false);
    let s = t.wait_for("RC=", secs(30));
    assert!(s.contains("RC=0"), "{s}");
    let last = r.runs().last().unwrap().clone();
    assert!(last.contains(" -tt "), "{last}");
    for title in ["w1", "loose"] {
        let s = r.remote.show(title);
        assert!(
            r.remote.tmux_has(s["tmux_session"].as_str().unwrap()),
            "{title}"
        );
    }
    assert_eq!(r.remote.show("o1")["status"], "stopped");
    drop(t);
    r.ssh().disconnect(&r.host("nugget")).unwrap();
}
