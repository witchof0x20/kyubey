//! Nothing may hang for ever, here or on the other side.
use kyubey::{
    exec::run_within,
    link::{Failure, Patience, persist},
    run::LEASE,
};
use std::{
    cell::Cell,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const QUICK: Patience = Patience {
    poll: Duration::from_millis(1),
    give_up: Duration::from_millis(50),
};

#[test]
fn commands_have_a_deadline() {
    let start = Instant::now();
    // The grandchild keeps the pipes open after its parent is killed.
    let e = run_within(
        Command::new("sh").args(["-c", "sleep 30 & sleep 30"]),
        b"",
        Duration::from_millis(200),
    )
    .unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(format!("{e:#}").contains("no answer"), "{e:#}");
    let ok = run_within(
        Command::new("cat").stdin(Stdio::piped()),
        &vec![b'x'; 1 << 20],
        Duration::from_secs(20),
    );
    assert_eq!(ok.unwrap().len(), 1 << 20);
}

#[test]
fn work_resumes_after_reconnecting() {
    let (tries, calls) = (Cell::new(0), Cell::new(0));
    let mut link = "lan";
    let r = persist(
        &QUICK,
        &mut link,
        0,
        |l| *l == "vpn",
        || {
            tries.set(tries.get() + 1);
            (tries.get() == 3).then_some("vpn")
        },
        |l| {
            calls.set(calls.get() + 1);
            if *l == "vpn" {
                Ok(7)
            } else {
                anyhow::bail!("reset")
            }
        },
    );
    assert!(matches!(r, Ok(7)));
    assert_eq!((link, tries.get(), calls.get()), ("vpn", 3, 2));
}

#[test]
fn a_real_failure_is_not_retried() {
    let calls = Cell::new(0);
    let fail = |_: &()| -> anyhow::Result<()> {
        calls.set(calls.get() + 1);
        anyhow::bail!("compile error")
    };
    let r = persist(&QUICK, &mut (), 0, |_| true, || Some(()), fail);
    assert!(matches!(r, Err(Failure::Work(_))));
    assert_eq!(calls.get(), 1);
    // Copies may be tried again, since a link can drop and come straight back.
    let _ = persist(&QUICK, &mut (), 1, |_| true, || Some(()), fail);
    assert_eq!(calls.get(), 3);
}

#[test]
fn a_lost_host_is_given_up_on() {
    let start = Instant::now();
    let r = persist(
        &QUICK,
        &mut (),
        0,
        |_| false,
        || None,
        |_| -> anyhow::Result<()> { anyhow::bail!("x") },
    );
    assert!(matches!(r, Err(Failure::Lost)));
    assert!(start.elapsed() < Duration::from_secs(2));
    // A link that keeps dropping must end too.
    let r = persist(
        &QUICK,
        &mut (),
        0,
        |_| false,
        || Some(()),
        |_| -> anyhow::Result<()> { anyhow::bail!("x") },
    );
    assert!(matches!(r, Err(Failure::Lost)));
}

fn lease(dir: &std::path::Path, minutes: &str, command: &str) -> Command {
    let mut c = Command::new("sh");
    c.env("XDG_RUNTIME_DIR", dir)
        .args([
            "-c", LEASE, "kyubey", "key", minutes, "1", "sh", "-c", command,
        ])
        .stdin(Stdio::null());
    c
}

#[test]
fn a_remote_build_ends_when_we_disappear() {
    let dir = tempfile::tempdir().unwrap();
    let start = Instant::now();
    // No lease is ever younger than zero minutes, so this one has run out.
    let status = lease(dir.path(), "0", "exec sleep 30").status().unwrap();
    assert!(!status.success());
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(
        std::fs::read_dir(dir.path()).unwrap().count(),
        0,
        "leaves nothing behind"
    );
}

#[test]
fn a_leased_command_behaves_normally() {
    let dir = tempfile::tempdir().unwrap();
    let out = lease(dir.path(), "2", "echo hi; exit 3").output().unwrap();
    assert_eq!(
        (out.stdout.as_slice(), out.status.code()),
        (&b"hi\n"[..], Some(3))
    );
    assert!(
        lease(dir.path(), "2", "sleep 2")
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn a_broken_pipeline_ends() {
    use kyubey::exec::pipeline;
    let sh = |c: &str| {
        let mut s = Command::new("sh");
        s.args(["-c", c]);
        s
    };
    assert!(pipeline(&mut sh("echo hi"), &mut sh("grep -q hi")).is_ok());
    assert!(pipeline(&mut sh("echo hi; exit 1"), &mut sh("cat >/dev/null")).is_err());
    let start = Instant::now();
    assert!(pipeline(&mut sh("exec sleep 30"), &mut sh("exit 1")).is_err());
    assert!(pipeline(&mut sh("exec yes"), &mut sh("exit 1")).is_err());
    assert!(start.elapsed() < Duration::from_secs(5));
}

#[test]
fn leftovers_of_killed_sessions_are_cleared() {
    let dir = tempfile::tempdir().unwrap();
    // Above the largest possible process id.
    let (dead, odd) = (
        dir.path().join("kyubey-4194999"),
        dir.path().join("kyubey-4194998"),
    );
    let alive = dir.path().join(format!("kyubey-{}", std::process::id()));
    for d in [&dead, &odd, &alive] {
        std::fs::create_dir(d).unwrap();
        drop(std::os::unix::net::UnixListener::bind(d.join("s")).unwrap());
    }
    std::fs::write(odd.join("notes"), "not ours").unwrap();
    kyubey::exec::remove_stale(dir.path());
    assert!(!dead.exists());
    assert!(odd.join("notes").exists() && alive.join("s").exists());
}

#[test]
fn the_key_agent_ends_with_us() {
    let dir = tempfile::tempdir().unwrap();
    let agent = kyubey::direct::Agent::start(dir.path()).unwrap();
    let socket = agent.socket.clone();
    assert!(std::os::unix::net::UnixStream::connect(&socket).is_ok());
    drop(agent);
    assert!(std::os::unix::net::UnixStream::connect(&socket).is_err());
}

#[test]
fn a_parking_place_disappears_with_us() {
    use kyubey::transfer::PARKING;
    use std::io::{BufRead, BufReader, Write};
    let dir = tempfile::tempdir().unwrap();
    let start = || {
        let mut c = Command::new("bash");
        c.env("KYUBEY_PARK", dir.path())
            .args(["-c", PARKING, "kyubey", "1"]);
        let mut c = c
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(c.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let place = std::path::PathBuf::from(line.trim());
        assert!(place.is_dir() && place.starts_with(dir.path()));
        std::fs::write(place.join("data"), "x").unwrap();
        (c, place)
    };
    // The connection closes.
    let (mut c, place) = start();
    drop(c.stdin.take());
    c.wait().unwrap();
    assert!(!place.exists());
    // It goes silent without closing.
    let (mut c, place) = start();
    for _ in 0..3 {
        c.stdin.as_mut().unwrap().write_all(b"\n").unwrap();
        std::thread::sleep(Duration::from_millis(500));
        assert!(place.exists(), "still in use");
    }
    let since = Instant::now();
    while place.exists() && since.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!place.exists());
    c.wait().unwrap();
}
