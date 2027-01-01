//! Running things here and over ssh.
use crate::{
    hosts::HostsFile,
    run::shell_quote,
    types::{Address, HostName, SshDest, UserName},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, IsTerminal, Read, Write},
    path::PathBuf,
    process::{Command, Stdio},
    time::Instant,
};

/// Non-interactive shells on macOS lack the Nix profile.
const REMOTE_PATH: &str =
    r#"PATH="$PATH:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin"; "#;

/// Run to completion, feeding `input`, and return stdout.
pub fn run(cmd: &mut Command, input: &[u8]) -> Result<String> {
    let name = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {name}"))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let out = std::thread::scope(|s| {
        // A child that exits early closes the pipe; its exit status says why.
        s.spawn(move || stdin.write_all(input).ok());
        child.wait_with_output()
    })?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let lines: Vec<_> = err.trim().lines().collect();
        let tail = lines[lines.len().saturating_sub(5)..].join("\n");
        bail!("{name} failed ({}): {tail}", out.status);
    }
    String::from_utf8(out.stdout).with_context(|| format!("{name} printed invalid UTF-8"))
}

/// ssh connections shared for the life of one kyubey invocation.
pub struct Session {
    dir: PathBuf,
    local_name: HostName,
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
    pub fn connect_all(&self, hosts: &HostsFile) -> BTreeMap<HostName, Result<Remote>> {
        std::thread::scope(|s| {
            let jobs: Vec<_> = hosts
                .hosts
                .iter()
                .filter(|(n, _)| **n != self.local_name)
                .map(|(n, h)| (n.clone(), s.spawn(|| self.connect(&h.ssh))))
                .collect();
            jobs.into_iter()
                .map(|(n, j)| (n, j.join().expect("connect panicked")))
                .collect()
        })
    }

    pub fn connect(&self, dests: &[SshDest]) -> Result<Remote> {
        let mut last = None;
        for dest in dests {
            let r = Remote::Ssh {
                dest: dest.clone(),
                control: self.dir.join("%C"),
            };
            match run(&mut r.command("true"), b"") {
                Ok(_) => return Ok(r),
                Err(e) => last = Some(e),
            }
        }
        Err(last.context("no ssh destinations")?)
    }
}

/// Ctrl-C skips our cleanup and leaves an empty directory; sockets in it close
/// by themselves. `remove_dir` refuses anything that is not empty.
fn remove_stale(base: &std::path::Path) {
    for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let name = e.file_name();
        let pid = name
            .to_str()
            .and_then(|n| n.strip_prefix("kyubey-")?.parse::<u32>().ok());
        if pid.is_some_and(|p| !std::path::Path::new(&format!("/proc/{p}")).exists()) {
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
                c.args([tty, "-o", "BatchMode=yes", "-o", "ConnectTimeout=6"])
                    .args(["-o", "ServerAliveInterval=5", "-o", "ServerAliveCountMax=4"])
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
        run(&mut self.command("sh -s"), script.as_bytes())
    }

    /// Run a command attached to the terminal, so progress, password prompts
    /// and Ctrl-C work on the other side too.
    pub fn interactive(&self, args: &[String]) -> Result<()> {
        let mut c = match self {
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
        };
        let status = c
            .status()
            .with_context(|| format!("starting {}", args[0]))?;
        if !status.success() {
            bail!("{} failed ({status})", args[0]);
        }
        Ok(())
    }

    /// Run a command line (fixed, or built with `shell_quote`) with `input` on stdin.
    pub fn pipe(&self, command: &str, input: &[u8]) -> Result<String> {
        run(&mut self.command(&format!("{REMOTE_PATH}{command}")), input)
    }

    /// Bytes per second. Grows the sample so that slow links finish quickly.
    pub fn throughput(&self, up: bool) -> Result<f64> {
        let mut best = 0.0;
        for size in [256 << 10, 1 << 20, 4 << 20, 16 << 20] {
            let secs = self.transfer(up, size)?;
            best = f64::max(best, size as f64 / secs);
            // Small samples mostly measure latency and understate fast links,
            // so keep growing until one takes long enough to mean something.
            if secs > 1.5 {
                break;
            }
        }
        Ok(best)
    }

    fn transfer(&self, up: bool, size: usize) -> Result<f64> {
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
        let mut rest = Vec::new();
        if up {
            stdin.write_all(&vec![0; size])?;
        }
        drop(stdin);
        out.read_to_end(&mut rest)?;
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
