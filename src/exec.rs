//! Running things here and over ssh.
use crate::{
    hosts::HostsFile,
    link::Dropped,
    run::{LEASE, LEASE_DIR, shell_quote},
    types::{Address, HostName, SshDest, UserName},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    os::unix::{fs::FileTypeExt, process::CommandExt},
    path::PathBuf,
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::RecvTimeoutError,
    },
    time::{Duration, Instant},
};

/// Non-interactive shells on macOS lack the Nix profile.
pub const REMOTE_PATH: &str =
    r#"PATH="$PATH:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin"; "#;

/// Notice a dead connection within about 20 seconds.
pub const KEEPALIVE: [&str; 6] = [
    "-o",
    "ConnectTimeout=6",
    "-o",
    "ServerAliveInterval=5",
    "-o",
    "ServerAliveCountMax=4",
];

/// For questions to another host. Generous, since a slow answer is fine.
const ANSWER: Duration = Duration::from_secs(10 * 60);
/// For a command that does nothing.
const PING: Duration = Duration::from_secs(15);
/// Between signs of life during a long command.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// Missed in a row before a connection counts as dead.
const MISSES: u32 = 3;

/// Run to completion, feeding `input`, and return stdout. For local commands
/// that may take as long as they need.
pub fn run(cmd: &mut Command, input: &[u8]) -> Result<String> {
    run_until(cmd, input, None)
}

/// Like `run`, but killed after `limit`.
pub fn run_within(cmd: &mut Command, input: &[u8], limit: Duration) -> Result<String> {
    run_until(cmd, input, Some(limit))
}

fn run_until(cmd: &mut Command, input: &[u8], limit: Option<Duration>) -> Result<String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if limit.is_some() {
        // Its own group, so that the deadline also reaches its children.
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().with_context(|| format!("starting {name}"))?;
    let pid = child.id();
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let (done, finished) = std::sync::mpsc::channel::<()>();
    let (out, expired) = std::thread::scope(|s| {
        // A child that exits early closes the pipe; its exit status says why.
        s.spawn(move || stdin.write_all(input).ok());
        let guard = limit.map(|limit| {
            s.spawn(move || {
                let expired = finished.recv_timeout(limit).is_err();
                if expired {
                    signal("KILL", &format!("-{pid}"));
                }
                expired
            })
        });
        let out = child.wait_with_output();
        let _ = done.send(());
        (out, guard.is_some_and(|g| g.join().unwrap_or(false)))
    });
    let out = out?;
    if expired {
        bail!(
            "{name}: no answer within {} s",
            limit.unwrap_or_default().as_secs()
        );
    }
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let lines: Vec<_> = err.trim().lines().collect();
        let tail = lines[lines.len().saturating_sub(5)..].join("\n");
        bail!("{name} failed ({}): {tail}", out.status);
    }
    String::from_utf8(out.stdout).with_context(|| format!("{name} printed invalid UTF-8"))
}

/// Connect two commands with a pipe. Both must succeed.
pub fn pipeline(source: &mut Command, sink: &mut Command) -> Result<()> {
    let mut a = source
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .context("starting the sending side")?;
    let pipe = a.stdout.take().expect("stdout is piped");
    let b = sink
        .stdin(pipe)
        .spawn()
        .context("starting the receiving side");
    let mut b = match b {
        Ok(b) => b,
        Err(e) => {
            let _ = a.kill();
            let _ = a.wait();
            return Err(e);
        }
    };
    // The command still holds our copy of the pipe; without this the sender
    // would not notice that the receiver is gone.
    sink.stdin(Stdio::null());
    let received = b.wait()?;
    if !received.success() {
        let _ = a.kill();
    }
    let sent = a.wait()?;
    if !received.success() || !sent.success() {
        bail!("transfer failed (sending: {sent}, receiving: {received})");
    }
    Ok(())
}

/// `target` is a process, or a group with a leading `-`.
fn signal(name: &str, target: &str) {
    let _ = Command::new("kill")
        .args(["-s", name, "--", target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Terminal settings, to restore if a program is killed while it has the
/// terminal in raw mode.
struct Terminal(Option<String>);

impl Terminal {
    fn save() -> Self {
        let stty = || {
            Command::new("stty")
                .arg("-g")
                .stdin(Stdio::inherit())
                .output()
                .ok()
        };
        let out = std::io::stdin().is_terminal().then(stty).flatten();
        Self(out.and_then(|o| Some(String::from_utf8(o.stdout).ok()?.trim().to_string())))
    }
    fn restore(&self) {
        if let Some(s) = &self.0 {
            let _ = Command::new("stty").arg(s).status();
            eprintln!();
        }
    }
}

/// Wait for `child`, and stop it if `peer` stops answering meanwhile.
fn wait_watching(child: &mut Child, peer: &Remote, sign_of_life: &str) -> Result<ExitStatus> {
    let terminal = Terminal::save();
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let dead = AtomicBool::new(false);
    std::thread::scope(|s| {
        let dead = &dead;
        s.spawn(move || {
            let mut missed = 0;
            while stopped.recv_timeout(HEARTBEAT) == Err(RecvTimeoutError::Timeout) {
                match run_within(&mut peer.command(sign_of_life), b"", PING) {
                    Ok(_) => missed = 0,
                    Err(_) => missed += 1,
                }
                if missed >= MISSES {
                    dead.store(true, Ordering::Relaxed);
                    return;
                }
            }
        });
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if dead.load(Ordering::Relaxed) {
                signal("TERM", &child.id().to_string());
                std::thread::sleep(Duration::from_secs(3));
                let _ = child.kill();
                let _ = child.wait();
                terminal.restore();
                return Err(Dropped.into());
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        drop(stop);
        Ok(status)
    })
}

/// ssh connections shared for the life of one kyubey invocation.
pub struct Session {
    dir: PathBuf,
    local_name: HostName,
}

/// Makes connections that belong to a session.
#[derive(Clone)]
pub struct Connector {
    dir: PathBuf,
}

impl Connector {
    pub fn connect(&self, dests: &[SshDest]) -> Result<Remote> {
        let mut last = None;
        for dest in dests {
            let r = Remote::Ssh {
                dest: dest.clone(),
                control: self.dir.join("%C"),
            };
            match run_within(&mut r.command("true"), b"", PING) {
                Ok(_) => return Ok(r),
                Err(e) => last = Some(e),
            }
        }
        Err(last.context("no ssh destinations")?)
    }
}

#[derive(Clone)]
pub enum Remote {
    Local,
    Ssh { dest: SshDest, control: PathBuf },
}

impl Session {
    pub fn new() -> Result<Self> {
        let base =
            std::env::var_os("XDG_RUNTIME_DIR").map_or_else(std::env::temp_dir, PathBuf::from);
        let dir = base.join(format!("kyubey-{}", std::process::id()));
        remove_stale(&base);
        let mut b = std::fs::DirBuilder::new();
        std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
        b.create(&dir)
            .with_context(|| format!("creating {}", dir.display()))?;
        let name = run(Command::new("uname").arg("-n"), b"")?;
        let short = name
            .trim()
            .split('.')
            .next()
            .unwrap_or_default()
            .to_string();
        Ok(Self {
            dir,
            local_name: short.try_into()?,
        })
    }

    /// Private to us, for sockets.
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    pub fn local_name(&self) -> &HostName {
        &self.local_name
    }

    /// Connect to every host at once, trying each one's destinations in order.
    /// Calls `tell` as each one answers or fails.
    pub fn connect_all(
        &self,
        hosts: &HostsFile,
        tell: impl Fn(&HostName, &Result<Remote>) + Sync,
    ) -> BTreeMap<HostName, Result<Remote>> {
        std::thread::scope(|s| {
            let jobs: Vec<_> = hosts
                .hosts
                .iter()
                .filter(|(n, _)| **n != self.local_name)
                .map(|(n, h)| {
                    let tell = &tell;
                    let job = s.spawn(move || {
                        let r = self.connect(&h.ssh);
                        tell(n, &r);
                        r
                    });
                    (n.clone(), job)
                })
                .collect();
            jobs.into_iter()
                .map(|(n, j)| (n, j.join().expect("connect panicked")))
                .collect()
        })
    }

    pub fn connect(&self, dests: &[SshDest]) -> Result<Remote> {
        self.connector().connect(dests)
    }

    /// For threads that may outlive their usefulness.
    pub fn connector(&self) -> Connector {
        Connector {
            dir: self.dir.clone(),
        }
    }
}

/// Asks the system rather than /proc, which macOS does not have.
fn is_running(pid: u32) -> bool {
    let mut c = Command::new("kill");
    c.args(["-s", "0", "--", &pid.to_string()])
        .stdin(Stdio::null());
    // If we cannot tell, leave it alone.
    c.output().map_or(true, |o| o.status.success())
}

/// Being killed skips our cleanup. Clear out the sockets of sessions whose
/// process is gone, and nothing else: `remove_dir` needs an empty directory.
pub fn remove_stale(base: &std::path::Path) {
    for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let name = e.file_name();
        let pid = name
            .to_str()
            .and_then(|n| n.strip_prefix("kyubey-")?.parse::<u32>().ok());
        if pid.is_some_and(|p| !is_running(p)) {
            for f in std::fs::read_dir(e.path()).into_iter().flatten().flatten() {
                let own = f.path().extension().is_some_and(|x| x == "lock");
                if own || f.file_type().is_ok_and(|t| t.is_socket()) {
                    let _ = std::fs::remove_file(f.path());
                }
            }
            let _ = std::fs::remove_dir(e.path());
        }
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // Ask each master we started to exit, then remove the private directory.
        for sock in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            let _ = Command::new("ssh")
                .arg("-o")
                .arg(format!("ControlPath={}", sock.path().display()))
                .args(["-O", "exit", "kyubey"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Remote {
    /// `script` must be fixed or built with `shell_quote`.
    fn command(&self, script: &str) -> Command {
        self.ssh(script, "-T")
    }

    fn ssh(&self, script: &str, tty: &str) -> Command {
        match self {
            Self::Local => {
                let mut c = Command::new("sh");
                c.args(["-c", script]);
                c
            }
            Self::Ssh { dest, control } => {
                let mut c = Command::new("ssh");
                c.args([tty, "-o", "BatchMode=yes"])
                    .args(KEEPALIVE)
                    .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60"])
                    .arg("-o")
                    .arg(format!("ControlPath={}", control.display()))
                    .args(["-o", "RemoteCommand=none", "-o", "Compression=no"])
                    .args(["--", dest.as_str(), script]);
                c
            }
        }
    }

    /// Run a POSIX shell script.
    pub fn script(&self, script: &str) -> Result<String> {
        run_within(&mut self.command("sh -s"), script.as_bytes(), ANSWER)
    }

    pub fn alive(&self) -> bool {
        matches!(self, Self::Local) || run_within(&mut self.command("true"), b"", PING).is_ok()
    }

    fn attached(&self, args: &[String]) -> Command {
        match self {
            Self::Local => {
                let mut c = Command::new(&args[0]);
                c.args(&args[1..]);
                c
            }
            Self::Ssh { .. } => {
                let line: Vec<_> = args.iter().map(|a| shell_quote(a)).collect();
                let tty = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
                self.ssh(
                    &format!("{REMOTE_PATH}exec {}", line.join(" ")),
                    if tty { "-t" } else { "-T" },
                )
            }
        }
    }

    fn check(&self, name: &str, status: ExitStatus) -> Result<()> {
        // ssh's own failures, as opposed to the command's.
        if matches!(self, Self::Ssh { .. }) && status.code() == Some(255) {
            return Err(Dropped.into());
        }
        if !status.success() {
            bail!("{name} failed ({status})");
        }
        Ok(())
    }

    /// Run a command attached to the terminal, so progress, password prompts
    /// and Ctrl-C work on the other side too.
    pub fn interactive(&self, args: &[String]) -> Result<()> {
        let status = self
            .attached(args)
            .status()
            .with_context(|| format!("starting {}", args[0]))?;
        self.check(&args[0], status)
    }

    /// Like `interactive`, for a build that must neither outlive us by much on
    /// the other side, nor leave us waiting for a host that is gone. Two runs
    /// with the same `key` keep each other alive, so that reconnecting can pick
    /// up what the first one is still doing.
    pub fn leased(&self, key: &str, args: &[String]) -> Result<()> {
        if matches!(self, Self::Local) {
            return self.interactive(args);
        }
        let mut all = ["sh", "-c", LEASE, "kyubey", key, "2", "10"]
            .map(String::from)
            .to_vec();
        all.extend_from_slice(args);
        let mut child = self.attached(&all).spawn().context("starting ssh")?;
        let renew = format!("{LEASE_DIR}; touch -c \"$d/kyubey-lease-{key}\"");
        let status = wait_watching(&mut child, self, &renew)?;
        self.check("the build", status)
    }

    /// Run `command` (as for `pipe`) for as long as it needs, unless the host
    /// goes away. It ends over there soon after we do.
    pub fn patient(&self, key: &str, command: &str, input: &[u8]) -> Result<()> {
        let mut c = match self {
            Self::Local => self.command(command),
            Self::Ssh { .. } => {
                let words = [
                    "sh", "-c", LEASE, "kyubey", key, "2", "10", "sh", "-c", command,
                ];
                let line: Vec<_> = words.iter().map(|w| shell_quote(w)).collect();
                self.command(&format!("{REMOTE_PATH}exec {}", line.join(" ")))
            }
        };
        c.stdin(Stdio::piped()).stdout(Stdio::null());
        let mut child = c.spawn().context("starting ssh")?;
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let renew = format!("{LEASE_DIR}; touch -c \"$d/kyubey-lease-{key}\"");
        let status = std::thread::scope(|s| {
            s.spawn(move || stdin.write_all(input).ok());
            wait_watching(
                &mut child,
                self,
                if matches!(self, Self::Local) {
                    "true"
                } else {
                    &renew
                },
            )
        })?;
        self.check("the command", status)
    }

    /// Run a local command that depends on `helper`, whose connections are
    /// not ours to watch: the Nix daemon makes them.
    pub fn with_helper(helper: &Self, args: &[String]) -> Result<()> {
        let mut child = Self::Local
            .attached(args)
            .spawn()
            .with_context(|| format!("starting {}", args[0]))?;
        let status = wait_watching(&mut child, helper, "true")?;
        Self::Local.check(&args[0], status)
    }

    /// Run a command line (fixed, or built with `shell_quote`) with `input` on stdin.
    pub fn pipe(&self, command: &str, input: &[u8]) -> Result<String> {
        run_within(
            &mut self.command(&format!("{REMOTE_PATH}{command}")),
            input,
            ANSWER,
        )
    }

    /// For bulk data: a second shared connection, compressed if asked, that
    /// leaves the first one responsive. Logging in can take seconds, so batches
    /// must not each do it again. `command` as for `pipe`.
    pub fn streaming(&self, command: &str, compress: bool) -> Command {
        let command = format!("{REMOTE_PATH}{command}");
        match self {
            Self::Local => self.command(&command),
            Self::Ssh { dest, control } => {
                let control = control.with_file_name(if compress { "z%C" } else { "b%C" });
                let compression = if compress { "yes" } else { "no" };
                let mut c = Command::new("ssh");
                c.args(["-T", "-o", "BatchMode=yes"])
                    .args(KEEPALIVE)
                    .args(["-o", "ControlMaster=auto", "-o", "ControlPersist=60"])
                    .arg("-o")
                    .arg(format!("ControlPath={}", control.display()))
                    .args(["-o", "RemoteCommand=none", "-o"])
                    .arg(format!("Compression={compression}"))
                    .args(["--", dest.as_str(), &command]);
                c
            }
        }
    }

    /// Seconds for a byte to get there and back.
    pub fn round_trip(&self) -> Result<f64> {
        let mut child = self
            .command("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut out = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let mut times = Vec::new();
        for _ in 0..5 {
            let start = Instant::now();
            stdin.write_all(b"x\n")?;
            let mut line = String::new();
            if out.read_line(&mut line)? == 0 {
                bail!("no echo");
            }
            times.push(start.elapsed().as_secs_f64());
        }
        drop(stdin);
        child.wait()?;
        // The first one includes starting the command.
        times.sort_by(f64::total_cmp);
        Ok(times[1])
    }

    /// Bytes per second. Grows the sample so that slow links finish quickly.
    /// `progress` gets the bytes so far and in total.
    pub fn throughput(&self, up: bool, progress: &dyn Fn(u64, u64)) -> Result<f64> {
        let mut best = 0.0;
        for size in [256 << 10, 1 << 20, 4 << 20, 16 << 20] {
            let secs = self.transfer(up, size, progress)?;
            best = f64::max(best, size as f64 / secs);
            // Small samples mostly measure latency and understate fast links,
            // so keep growing until one takes long enough to mean something.
            if secs > 1.5 {
                break;
            }
        }
        Ok(best)
    }

    fn transfer(&self, up: bool, size: usize, progress: &dyn Fn(u64, u64)) -> Result<f64> {
        const PIECE: usize = 64 << 10;
        let told = |done: usize| progress(done as u64, size as u64);
        let script = if up {
            "echo ready; cat >/dev/null; echo done".to_string()
        } else {
            format!("echo ready; head -c {size} /dev/zero")
        };
        let mut child = self
            .command(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut out = BufReader::new(child.stdout.take().expect("stdout is piped"));
        let mut stdin = child.stdin.take().expect("stdin is piped");
        let mut line = String::new();
        out.read_line(&mut line)?;
        if line != "ready\n" {
            bail!("unexpected reply {line:?}");
        }
        let start = Instant::now();
        told(0);
        if up {
            for done in (0..size).step_by(PIECE) {
                let n = PIECE.min(size - done);
                stdin.write_all(&[0; PIECE][..n])?;
                told(done + n);
            }
        }
        drop(stdin);
        let mut rest = Vec::new();
        let mut piece = vec![0; PIECE];
        loop {
            let n = out.read(&mut piece)?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(&piece[..n]);
            if !up {
                told(rest.len());
            }
        }
        let secs = start.elapsed().as_secs_f64();
        let complete = if up {
            rest == b"done\n"
        } else {
            rest.len() == size
        };
        if !child.wait()?.success() || !complete {
            bail!("transfer was cut short");
        }
        Ok(secs.max(1e-6))
    }
}

/// Where ssh_config says a destination lives.
#[derive(Clone, Debug)]
pub struct Endpoint {
    pub address: Address,
    pub port: u16,
    pub user: UserName,
    /// Only reachable through another host or a local proxy, so the address
    /// means nothing to other machines.
    pub jumped: bool,
}

pub fn endpoint(dest: &SshDest) -> Result<Endpoint> {
    let text = run(Command::new("ssh").args(["-G", "--", dest.as_str()]), b"")?;
    let get = |k: &str| {
        text.lines()
            .filter_map(|l| l.split_once(' '))
            .find(|(key, _)| *key == k)
            .map(|(_, v)| v)
    };
    let address = Address::try_from(get("hostname").context("no hostname")?.to_string())?;
    let set = |k| get(k).is_some_and(|v| v != "none");
    let jumped = set("proxyjump") || set("proxycommand") || address.as_str() == "localhost";
    Ok(Endpoint {
        address,
        user: get("user").context("no user")?.to_string().try_into()?,
        port: get("port").context("no port")?.parse()?,
        jumped,
    })
}
