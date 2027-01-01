//! Copying between two other hosts with a key that stays on this machine.
//!
//! The source host gets a forwarded agent that holds only the target's key,
//! for two minutes, and that OpenSSH restricts to this one hop. It cannot use
//! the key to reach anything else, or from anywhere else.
use crate::{
    exec::{Endpoint, KEEPALIVE, REMOTE_PATH, endpoint, run},
    nix,
    run::{shell_quote, visible},
    types::{SshDest, StorePath},
};
use anyhow::{Context, Result, bail};
use std::{
    fmt::Write as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};

pub struct Hop {
    pub from: Endpoint,
    pub to: Endpoint,
}

/// The name known_hosts uses for an endpoint.
fn known_name(e: &Endpoint) -> String {
    if e.port == 22 {
        e.address.to_string()
    } else {
        format!("[{}]:{}", e.address, e.port)
    }
}

/// `ssh-add` restrictions: through `from`, and from there only to `to`.
pub fn hop_args(h: &Hop) -> Vec<String> {
    let from = known_name(&h.from);
    let to = format!("{from}>{}@{}", h.to.user, known_name(&h.to));
    vec!["-h".into(), from, "-h".into(), to]
}

/// ssh_config for the source host. `%d` stands for its temporary directory.
pub fn config(to: &Endpoint) -> String {
    format!(
        "Host target
  HostName {}
  Port {}
  User {}
  HostKeyAlias target
  UserKnownHostsFile %d/known_hosts
  GlobalKnownHostsFile /dev/null
  StrictHostKeyChecking yes
  ForwardAgent no
  BatchMode yes
  ConnectTimeout 8
  ServerAliveInterval 5
  ServerAliveCountMax 4
",
        to.address, to.port, to.user
    )
}

/// An ssh-agent of our own.
pub struct Agent {
    child: Child,
    pub socket: PathBuf,
}

impl Agent {
    pub fn start(dir: &Path) -> Result<Self> {
        let socket = dir.join("agent");
        let _ = std::fs::remove_file(&socket);
        // The agent ends with the command it runs, and `cat` ends when our end of
        // the pipe closes, so it cannot outlive us however we go.
        let child = Command::new("ssh-agent")
            .arg("-a")
            .arg(&socket)
            .arg("cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("starting ssh-agent")?;
        let agent = Self { child, socket };
        for _ in 0..100 {
            if agent.socket.exists() {
                return Ok(agent);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        bail!("ssh-agent did not start")
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
        let _ = std::fs::remove_file(&self.socket);
    }
}

fn settings(dest: &SshDest, key: &str) -> Result<Vec<String>> {
    let text = run(Command::new("ssh").args(["-G", "--", dest.as_str()]), b"")?;
    Ok(text
        .lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(k, _)| *k == key)
        .map(|(_, v)| v.to_string())
        .collect())
}

fn home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(h)) => PathBuf::from(h).join(rest),
        _ => path.into(),
    }
}

/// The target's host keys as this machine already knows them.
fn host_keys(dest: &SshDest, e: &Endpoint) -> Result<String> {
    let mut out = String::new();
    for setting in ["userknownhostsfile", "globalknownhostsfile"] {
        for file in settings(dest, setting)?
            .iter()
            .flat_map(|v| v.split(' '))
            .map(home)
        {
            let mut c = Command::new("ssh-keygen");
            c.arg("-F").arg(known_name(e)).arg("-f").arg(&file);
            let Ok(text) = run(&mut c, b"") else { continue };
            for line in text.lines() {
                let f: Vec<&str> = line.split_ascii_whitespace().collect();
                // Skips comments and @revoked/@cert-authority markers.
                if let [name, kind, key, ..] = f[..]
                    && !name.starts_with(['#', '@'])
                    && [kind, key].iter().all(|w| {
                        w.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"+/=-.@".contains(&b))
                    })
                {
                    writeln!(out, "target {kind} {key}")?;
                }
            }
        }
    }
    if out.is_empty() {
        bail!("no known host key for {}", e.address);
    }
    Ok(out)
}

/// Stream exactly `paths` from one host straight to another, into the command
/// `sink` there.
pub fn copy(
    dir: &Path,
    from: &SshDest,
    to: &SshDest,
    paths: &[&StorePath],
    sink: &str,
) -> Result<()> {
    let hop = Hop {
        from: endpoint(from)?,
        to: endpoint(to)?,
    };
    if hop.from.jumped || hop.to.jumped {
        bail!("one of them is only reachable through another host");
    }
    let known = host_keys(to, &hop.to)?;
    let key = settings(to, "identityfile")?
        .iter()
        .map(|f| home(f))
        .find(|f| f.is_file())
        .with_context(|| format!("no key file for {to}"))?;

    let agent = Agent::start(dir)?;
    let added = Command::new("ssh-add")
        .env("SSH_AUTH_SOCK", &agent.socket)
        .args(["-q", "-t", "120"])
        .args(hop_args(&hop))
        .arg(&key)
        .status()?;
    if !added.success() {
        bail!("could not prepare a restricted key for {to}");
    }

    // Everything on the source lives in one directory that its shell removes.
    // `ssh -n` and `</dev/null`, or they would read the rest of this script.
    let script = format!(
        r#"{path}
set -o pipefail
d=$(mktemp -d) || exit 1
trap 'rm -rf "$d"' EXIT
trap 'exit 1' HUP INT TERM
printf %s {known} > "$d/known_hosts"
printf %s {config} | sed "s|%d|$d|" > "$d/config"
ssh -n -F "$d/config" target true || exit 1
{export} </dev/null | ssh -F "$d/config" target {import}
"#,
        path = REMOTE_PATH.trim(),
        known = shell_quote(&known),
        config = shell_quote(&config(&hop.to)),
        export = nix::export_command(paths),
        import = shell_quote(&format!("{REMOTE_PATH}{sink}")),
    );
    // A connection of its own: the shared one has no agent forwarding.
    visible(
        Command::new("ssh")
            .args(["-T", "-o", "BatchMode=yes"])
            .args(KEEPALIVE)
            .args([
                "-o",
                "ControlMaster=no",
                "-o",
                "ControlPath=none",
                "-o",
                "RemoteCommand=none",
            ])
            .arg("-o")
            .arg(format!("ForwardAgent={}", agent.socket.display()))
            .args([
                "--",
                from.as_str(),
                &format!("bash -c {}", shell_quote(&script)),
            ])
            .stdin(Stdio::null()),
    )
}
