use super::*;
use std::io::Write as _;
use std::os::unix::net::UnixStream;

fn sh(script: &str) -> Standby {
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c").arg(script);
    Standby::spawn(cmd).expect("spawn")
}

fn wait_ready(sb: &mut Standby) -> bool {
    let end = Instant::now() + Duration::from_secs(10);
    while Instant::now() < end && sb.state.load(Ordering::SeqCst) == WAITING {
        std::thread::sleep(Duration::from_millis(2));
    }
    sb.ready()
}

/// What came out of the joined pty until the client ended.
fn attach(sb: &mut Standby, id: &str, typed: &[u8]) -> (Ended, String) {
    let (mut ours_in, theirs_in) = UnixStream::pair().expect("pair");
    let (theirs_out, mut ours_out) = UnixStream::pair().expect("pair");
    ours_in.write_all(typed).expect("type");
    let end = sb
        .attach_with(id, &theirs_in, &theirs_out, false)
        .expect("attach");
    drop(theirs_out);
    let mut text = String::new();
    let _ = ours_out.read_to_string(&mut text);
    (end, text)
}

const READY_LINE: &str = "@agent-swarm-standby@ ready";

#[test]
fn what_a_login_shell_prints_before_the_ready_line_is_dropped() {
    let mut sb = sh(&format!(
        "echo 'Welcome to the machine'; echo '{READY_LINE}'; \
         read id; echo \"attached $id\"; exit 0"
    ));
    assert!(wait_ready(&mut sb));
    let (end, text) = attach(&mut sb, "abc123", b"");
    assert_eq!(end.code, Some(0));
    assert!(end.shown);
    assert!(text.contains("attached abc123"), "{text:?}");
    assert!(!text.contains("Welcome"), "{text:?}");
    assert!(!text.contains("standby"), "{text:?}");
}

#[test]
fn keys_go_to_the_other_side_and_its_exit_status_comes_back() {
    let mut sb = sh(&format!(
        "echo '{READY_LINE}'; read id; read key; echo \"key $key\"; exit 7"
    ));
    assert!(wait_ready(&mut sb));
    let (end, text) = attach(&mut sb, "s", b"x\n");
    assert_eq!(end.code, Some(7));
    assert!(text.contains("key x"), "{text:?}");
}

#[test]
fn a_client_that_ends_before_the_ready_line_is_never_ready() {
    let mut sb = sh("echo 'no such command'; exit 2");
    assert!(!wait_ready(&mut sb));
    assert!(!sb.alive());
}

#[test]
fn a_standby_that_died_while_waiting_shows_nothing() {
    let mut sb = sh(&format!("echo '{READY_LINE}'; exit 255"));
    assert!(wait_ready(&mut sb));
    let _ = sb.child.wait();
    let (end, _) = attach(&mut sb, "s", b"");
    assert_eq!(end.code, Some(255));
    assert!(!end.shown);
}

#[test]
fn dropping_a_standby_ends_its_client() {
    let mut sb = sh(&format!("echo '{READY_LINE}'; sleep 600"));
    assert!(wait_ready(&mut sb));
    let pid = sb.child.id();
    drop(sb);
    assert!(!std::path::Path::new(&format!("/proc/{pid}/stat")).exists());
}

#[test]
fn the_ready_line_is_found_whatever_surrounds_it() {
    assert!(contains(
        b"\x1b[0m@agent-swarm-standby@ ready\r",
        READY_LINE.as_bytes()
    ));
    assert!(!contains(
        b"@agent-swarm-standby@ read",
        READY_LINE.as_bytes()
    ));
    assert_eq!(READY_LINE, STANDBY_MARKER);
}

#[test]
fn input_that_ends_ends_the_client() {
    let mut sb = sh(&format!("echo '{READY_LINE}'; read id; sleep 600"));
    assert!(wait_ready(&mut sb));
    let (ours_in, theirs_in) = UnixStream::pair().expect("pair");
    let (theirs_out, _ours_out) = UnixStream::pair().expect("pair");
    drop(ours_in);
    let start = Instant::now();
    let end = sb
        .attach_with("s", &theirs_in, &theirs_out, false)
        .expect("attach");
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(end.code, None, "ended by a signal");
    assert!(end.broken.is_none());
}

#[test]
fn a_client_that_exited_ends_the_attach_though_its_side_of_the_pty_is_held() {
    // (like the shared connection, which keeps the client's terminal)
    let mut sb = sh(&format!(
        "echo '{READY_LINE}'; read id; echo last-words; sleep 600 & exit 3"
    ));
    assert!(wait_ready(&mut sb));
    let start = Instant::now();
    let (end, text) = attach(&mut sb, "s", b"");
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(end.code, Some(3));
    assert!(text.contains("last-words"), "{text:?}");
}

#[test]
fn after_close_all_no_standby_is_made() {
    let all = Standbys::new(
        Ssh::new(
            &crate::core::config::SshConfig::default(),
            std::path::Path::new("/nonexistent"),
        )
        .with_channel(),
    );
    all.close_all();
    assert!(all.closed.load(Ordering::SeqCst));
    assert!(all.take_ready("anything").is_none());
}
