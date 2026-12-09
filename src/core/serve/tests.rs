//! The answering side of the channel, with `/bin/sh` scripts standing in
//! for the binary. Nothing here contacts a machine.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::{BufReader, Cursor};
use std::os::unix::fs::PermissionsExt;

use super::*;

/// An executable script in `dir`.
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// A writer whose bytes a test reads afterwards.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Sink {
    fn lines(&self) -> Vec<String> {
        String::from_utf8(self.0.lock().unwrap().clone())
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// The answers written so far, by id.
    fn answers(&self) -> Vec<Answer> {
        let mut a: Vec<Answer> = self
            .lines()
            .iter()
            .skip(1)
            .map(|l| serde_json::from_str(payload(l).unwrap()).unwrap())
            .collect();
        a.sort_by_key(|a| a.id);
        a
    }

    fn wait_for(&self, n: usize) -> Vec<Answer> {
        let until = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let a = self.answers();
            if a.len() >= n || std::time::Instant::now() > until {
                return a;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn request(id: u64, args: &[&str], stdin: Option<&str>) -> String {
    serde_json::to_string(&Request {
        id,
        args: args.iter().map(|s| s.to_string()).collect(),
        stdin: stdin.map(str::to_string),
    })
    .unwrap()
        + "\n"
}

/// Serve `input` to its end with `exe`; the sink then holds every answer
/// (the test waits for the expected number).
fn served(exe: &Path, input: &str) -> Sink {
    let sink = Sink::default();
    serve(
        BufReader::new(Cursor::new(input.as_bytes().to_vec())),
        sink.clone(),
        exe,
        &[],
        |_| None,
    );
    sink
}

#[test]
fn the_first_line_is_the_hello() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), "bin", "exit 0");
    let sink = served(&exe, "");
    let lines = sink.lines();
    assert_eq!(lines.len(), 1);
    let h: Hello = serde_json::from_str(payload(&lines[0]).unwrap()).unwrap();
    assert_eq!(h.serve, PROTO);
    assert_eq!(h.version, env!("CARGO_PKG_VERSION"));
}

#[test]
fn a_request_runs_the_binary_with_its_arguments_and_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(
        dir.path(),
        "bin",
        "printf '%s|' \"$@\"; cat; echo oops >&2; exit 7",
    );
    let sink = served(
        &exe,
        &request(4, &["a b", "--x", "", "it's"], Some("fed\n")),
    );
    let a = sink.wait_for(1);
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].id, 4);
    assert_eq!(a[0].code, Some(7));
    assert_eq!(a[0].stdout, "a b|--x||it's|fed\n");
    assert_eq!(a[0].stderr, "oops\n");
    assert_eq!(a[0].refused, None);
    assert_eq!(a[0].overflow, None);
}

#[test]
fn without_stdin_the_command_reads_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), "bin", "cat; echo end");
    let sink = served(&exe, &request(1, &[], None));
    let a = sink.wait_for(1);
    assert_eq!(a[0].stdout, "end\n");
    assert_eq!(a[0].code, Some(0));
}

#[test]
fn lines_that_are_no_request_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), "bin", "echo \"$1\"");
    let input = format!(
        "\nnot json\n{{\"id\":\"x\"}}\n{}{}",
        request(1, &["one"], None),
        request(2, &["two"], None)
    );
    let sink = served(&exe, &input);
    let a = sink.wait_for(2);
    assert_eq!(a.len(), 2);
    assert_eq!(a[0].stdout, "one\n");
    assert_eq!(a[1].stdout, "two\n");
}

#[test]
fn a_missing_binary_answers_127() {
    let dir = tempfile::tempdir().unwrap();
    let sink = served(&dir.path().join("none"), &request(1, &["x"], None));
    let a = sink.wait_for(1);
    assert_eq!(a[0].code, Some(127));
    assert!(a[0].stderr.contains("cannot run"), "{}", a[0].stderr);
}

#[test]
fn a_binary_that_cannot_be_run_answers_126() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("plain");
    std::fs::write(&p, "text").unwrap();
    let sink = served(&p, &request(1, &[], None));
    let a = sink.wait_for(1);
    assert_eq!(a[0].code, Some(126));
}

#[test]
fn requests_run_side_by_side() {
    let dir = tempfile::tempdir().unwrap();
    // The first waits for a file that only the second makes.
    let flag = dir.path().join("flag");
    let exe = script(
        dir.path(),
        "bin",
        &format!(
            "if [ \"$1\" = wait ]; then i=0; while [ ! -e {f} ] && [ $i -lt 200 ]; do sleep 0.05; i=$((i+1)); done; [ -e {f} ] && echo saw; else : > {f}; echo made; fi",
            f = flag.display()
        ),
    );
    let input = format!(
        "{}{}",
        request(1, &["wait"], None),
        request(2, &["make"], None)
    );
    let sink = served(&exe, &input);
    let a = sink.wait_for(2);
    assert_eq!(a.len(), 2);
    assert_eq!(a[0].stdout, "saw\n");
    assert_eq!(a[1].stdout, "made\n");
}

#[test]
fn one_more_than_the_limit_is_refused_and_not_run() {
    let dir = tempfile::tempdir().unwrap();
    let go = dir.path().join("go");
    let ran = dir.path().join("ran");
    let exe = script(
        dir.path(),
        "bin",
        &format!(
            "echo x >> {r}; i=0; while [ ! -e {g} ] && [ $i -lt 400 ]; do sleep 0.05; i=$((i+1)); done",
            r = ran.display(),
            g = go.display()
        ),
    );
    let mut input = String::new();
    for id in 0..=MAX_IN_FLIGHT as u64 {
        input.push_str(&request(id, &[], None));
    }
    let sink = served(&exe, &input);
    // (all were read before any could end: they wait for `go`)
    let refused = sink.wait_for(1);
    assert_eq!(refused.len(), 1);
    assert_eq!(refused[0].id, MAX_IN_FLIGHT as u64);
    assert_eq!(refused[0].refused.as_deref(), Some("busy"));
    assert_eq!(refused[0].code, None);
    std::fs::write(&go, "").unwrap();
    let all = sink.wait_for(MAX_IN_FLIGHT + 1);
    assert_eq!(all.len(), MAX_IN_FLIGHT + 1);
    assert_eq!(
        std::fs::read_to_string(&ran).unwrap().lines().count(),
        MAX_IN_FLIGHT
    );
}

#[test]
fn output_past_the_limit_is_cut_and_said() {
    let dir = tempfile::tempdir().unwrap();
    // 33 MiB of stdout.
    let exe = script(
        dir.path(),
        "bin",
        "head -c 34603008 /dev/zero | tr '\\0' a; echo done >&2",
    );
    let a = run(
        &exe,
        &Request {
            id: 9,
            args: vec![],
            stdin: None,
        },
    );
    assert_eq!(a.overflow.as_deref(), Some("stdout"));
    assert_eq!(a.stdout.len(), MAX_OUTPUT);
    assert_eq!(a.stderr, "done\n");
    assert_eq!(a.code, Some(0));
}

#[test]
fn a_child_left_holding_the_pipes_does_not_hold_the_answer() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), "bin", "echo first; (sleep 20) & exit 3");
    let start = std::time::Instant::now();
    let a = run(
        &exe,
        &Request {
            id: 1,
            args: vec![],
            stdin: None,
        },
    );
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(a.code, Some(3));
    assert_eq!(a.stdout, "first\n");
}

#[test]
fn once_the_binary_is_replaced_every_request_is_refused_and_none_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    // The binary replaces itself when asked to (as `host update` does: a
    // new file renamed over it).
    let exe = dir.path().join("bin");
    let next = script(dir.path(), "next", "echo new");
    script(
        dir.path(),
        "bin",
        &format!(
            "if [ \"$1\" = swap ]; then mv {} {}; echo swapped; else echo old; fi",
            next.display(),
            exe.display()
        ),
    );
    // One at a time: each is read only after the one before was answered.
    let (mut tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let sink = Sink::default();
    let serving = {
        let (sink, exe) = (sink.clone(), exe.clone());
        std::thread::spawn(move || serve(BufReader::new(rx), sink, &exe, &[], |_| None))
    };
    tx.write_all(request(1, &["x"], None).as_bytes()).unwrap();
    assert_eq!(sink.wait_for(1)[0].stdout, "old\n");
    tx.write_all(request(2, &["swap"], None).as_bytes())
        .unwrap();
    assert_eq!(sink.wait_for(2)[1].stdout, "swapped\n");
    for id in 3..6 {
        tx.write_all(request(id, &["x"], None).as_bytes()).unwrap();
    }
    let a = sink.wait_for(5);
    assert_eq!(a.len(), 5);
    for a in &a[2..] {
        assert_eq!(a.refused.as_deref(), Some(REPLACED), "{a:?}");
        assert_eq!(a.code, None);
        assert_eq!(a.stdout, "");
    }
    // it serves (refusing) until its input ends
    assert!(!serving.is_finished());
    drop(tx);
    serving.join().unwrap();
}

#[test]
fn a_binary_rewritten_in_place_or_a_link_pointed_elsewhere_counts_as_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let a = script(dir.path(), "a", "echo a");
    let b = script(dir.path(), "b", "echo bb");
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&a, &link).unwrap();
    let before = file_id(&link);
    assert!(before.is_some());
    assert_eq!(before, file_id(&a));
    std::fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink(&b, &link).unwrap();
    assert_ne!(file_id(&link), before);
    // rewritten in place: the same inode, another size
    let id = file_id(&a);
    std::fs::write(&a, "#!/bin/sh\necho longer\n").unwrap();
    assert_ne!(file_id(&a), id);
    // a bare name has no file to look at
    assert_eq!(file_id(Path::new("no-such-agent-swarm")), None);
}

#[test]
fn a_request_answered_inside_runs_no_program_and_keeps_its_id() {
    let dir = tempfile::tempdir().unwrap();
    let ran = dir.path().join("ran");
    let exe = script(
        dir.path(),
        "bin",
        &format!("echo x >> {}; echo outside", ran.display()),
    );
    let sink = Sink::default();
    let input = format!(
        "{}{}{}",
        request(1, &["inside"], None),
        request(2, &["other"], None),
        request(3, &["boom"], None)
    );
    serve(
        BufReader::new(Cursor::new(input.into_bytes())),
        sink.clone(),
        &exe,
        &[],
        |r| match r.args[0].as_str() {
            "inside" => Some(Answer {
                id: 99,
                code: Some(0),
                stdout: "from inside\n".into(),
                ..Answer::default()
            }),
            "boom" => panic!("inside failed"),
            _ => None,
        },
    );
    let a = sink.wait_for(3);
    assert_eq!(a.len(), 3);
    assert_eq!((a[0].id, a[0].stdout.as_str()), (1, "from inside\n"));
    assert_eq!(a[1].stdout, "outside\n");
    // a panic inside: the program is run for it
    assert_eq!(a[2].stdout, "outside\n");
    assert_eq!(std::fs::read_to_string(&ran).unwrap().lines().count(), 2);
}

#[test]
fn what_is_answered_inside_is_finished_before_serve_returns() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), "bin", "exit 0");
    let sink = Sink::default();
    let done = Arc::new(AtomicBool::new(false));
    let d = Arc::clone(&done);
    serve(
        BufReader::new(Cursor::new(request(1, &[], None).into_bytes())),
        sink.clone(),
        &exe,
        &[],
        move |_| {
            std::thread::sleep(Duration::from_millis(300));
            d.store(true, Ordering::SeqCst);
            Some(Answer::default())
        },
    );
    // the input ended at once; the request inside was still waited for
    assert!(done.load(Ordering::SeqCst));
    assert_eq!(sink.wait_for(1).len(), 1);
}

#[test]
fn another_watched_file_that_changes_counts_as_replaced_too() {
    let dir = tempfile::tempdir().unwrap();
    let exe = script(dir.path(), "wrapper", "echo ran");
    let real = dir.path().join("real");
    std::fs::write(&real, "one").unwrap();
    let (mut tx, rx) = std::os::unix::net::UnixStream::pair().unwrap();
    let sink = Sink::default();
    let serving = {
        let (sink, exe, real) = (sink.clone(), exe.clone(), real.clone());
        std::thread::spawn(move || serve(BufReader::new(rx), sink, &exe, &[real], |_| None))
    };
    tx.write_all(request(1, &[], None).as_bytes()).unwrap();
    assert_eq!(sink.wait_for(1)[0].stdout, "ran\n");
    // the program behind the wrapper is replaced; the wrapper is not
    let next = dir.path().join("real.new");
    std::fs::write(&next, "two").unwrap();
    std::fs::rename(&next, &real).unwrap();
    tx.write_all(request(2, &[], None).as_bytes()).unwrap();
    let a = sink.wait_for(2);
    assert_eq!(a[1].refused.as_deref(), Some(REPLACED));
    drop(tx);
    serving.join().unwrap();
}

#[test]
fn read_line_keeps_lines_up_to_the_limit_and_drops_longer_ones() {
    let mut r = BufReader::with_capacity(4, Cursor::new(b"abc\n12345\n123456\n\nlast".to_vec()));
    assert_eq!(read_line(&mut r, 5), Line::Text("abc".into()));
    assert_eq!(read_line(&mut r, 5), Line::Text("12345".into()));
    assert_eq!(read_line(&mut r, 5), Line::TooLong);
    assert_eq!(read_line(&mut r, 5), Line::Text(String::new()));
    assert_eq!(read_line(&mut r, 5), Line::Text("last".into()));
    assert_eq!(read_line(&mut r, 5), Line::Eof);
}

#[test]
fn payload_is_only_a_marker_line() {
    assert_eq!(payload("@agent-swarm-serve@ {}\r\n"), Some("{}"));
    assert_eq!(payload("motd @agent-swarm-serve@ {}"), None);
    assert_eq!(payload(""), None);
}

#[test]
fn answers_and_requests_round_trip_with_text_that_needs_escaping() {
    let a = Answer {
        id: u64::MAX,
        code: Some(-1),
        stdout: "line\n\u{1b}[31m\"q\"\u{0}\u{2028}".into(),
        stderr: "é\t".into(),
        refused: None,
        overflow: Some("stderr".into()),
    };
    let line = to_line(&a);
    assert_eq!(line.matches('\n').count(), 1);
    let back: Answer = serde_json::from_str(payload(&line).unwrap()).unwrap();
    assert_eq!(back, a);
    // An answer of a later version with more fields still reads.
    let more: Answer = serde_json::from_str("{\"id\":3,\"new\":1}").unwrap();
    assert_eq!(more.id, 3);
    assert_eq!(more.code, None);
}
