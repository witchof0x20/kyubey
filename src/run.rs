//! Carrying out a plan: send, build, collect, activate.
use crate::{
    exec::{Remote, run},
    gather::Closure,
    hosts::Kind,
    nix::{self, Flake},
    transfer::{self, Delivered, Options},
    types::{SshDest, StorePath},
};
use anyhow::{Context, Result, bail};
use std::{collections::BTreeMap, process::Command};

#[derive(Clone, Copy, Debug, PartialEq, clap::ValueEnum)]
pub enum Mode {
    Switch,
    Boot,
    Test,
    DryActivate,
}

impl Mode {
    fn nixos(self) -> &'static str {
        match self {
            Self::Switch => "switch",
            Self::Boot => "boot",
            Self::Test => "test",
            Self::DryActivate => "dry-activate",
        }
    }
    fn deploy(self) -> Option<&'static str> {
        match self {
            Self::Switch => None,
            Self::Boot => Some("--boot"),
            Self::Test => Some("--test"),
            Self::DryActivate => Some("--dry-activate"),
        }
    }
}

pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// Sets `$d` to a private directory on the other host.
pub const LEASE_DIR: &str = r#"d=${XDG_RUNTIME_DIR:-$HOME/.cache/kyubey}"#;

/// Runs a command that ends soon after we stop renewing its lease.
/// Arguments: key, minutes the lease lasts, seconds between checks, command...
/// The command stays in the foreground so that Ctrl-C reaches it.
pub const LEASE: &str = r#"
d=${XDG_RUNTIME_DIR:-$HOME/.cache/kyubey}
[ -d "$d" ] || mkdir -p -m 700 "$d" || exit 1
l=$d/kyubey-lease-$1; age=$2; tick=$3; shift 3
pid=$l.$$
touch "$l" || exit 1
(
  while sleep "$tick"; do
    # Another run with this key may have ended and removed it.
    [ -e "$l" ] || { touch "$l"; continue; }
    [ -n "$(find "$l" -mmin "-$age" 2>/dev/null)" ] && continue
    kill "$(cat "$pid")" 2>/dev/null
    break
  done
) </dev/null >/dev/null 2>&1 &
w=$!
trap 'kill "$w" 2>/dev/null; rm -f "$pid" "$l"' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
sh -c 'echo $$ > "$0"; exec "$@"' "$pid" "$@"
"#;

/// Always sets `--builders`, so the host's own builders never get work that
/// this project's trust list does not allow.
pub fn build_args<'a>(
    drv: &StorePath,
    outputs: impl IntoIterator<Item = &'a str>,
    limit: Option<(u32, u32)>,
    builders: &[String],
) -> Vec<String> {
    let mut a = strings(&["nix", "--extra-experimental-features", "nix-command flakes"]);
    a.extend(strings(&[
        "build",
        "--no-link",
        "--builders",
        &builders.join(" ; "),
    ]));
    // By default Nix waits five minutes for a download that has stopped.
    for (name, value) in [
        ("connect-timeout", "10"),
        ("stalled-download-timeout", "30"),
        ("download-attempts", "8"),
    ] {
        a.extend(strings(&["--option", name, value]));
    }
    if let Some((jobs, cores)) = limit {
        a.extend(strings(&[
            "--max-jobs",
            &jobs.to_string(),
            "--cores",
            &cores.to_string(),
        ]));
    }
    let mut outputs: Vec<&str> = outputs.into_iter().collect();
    outputs.sort_unstable();
    a.push(format!("{drv}^{}", outputs.join(",")));
    a
}

/// Runs on the machine being switched, where the system already is.
pub fn activation(
    system: &StorePath,
    kind: Kind,
    mode: Mode,
    as_root: bool,
) -> Result<Vec<String>> {
    let mut a = match (kind, mode) {
        (Kind::Builder, _) => bail!("a builder is not switched"),
        (Kind::Nixos, _) => {
            let mut a = strings(&["nixos-rebuild", mode.nixos(), "--no-reexec", "--store-path"]);
            a.push(system.as_str().into());
            if !as_root {
                a.push("--sudo".into());
            }
            return Ok(a);
        }
        // What `darwin-rebuild switch` and `darwin-rebuild check` do once built.
        (Kind::Darwin, Mode::Switch) => strings(&[
            "sh",
            "-c",
            r#"nix-env -p /nix/var/nix/profiles/system --set "$1" && "$1/activate""#,
        ]),
        (Kind::Darwin, Mode::DryActivate) => {
            strings(&["sh", "-c", r#"checkActivation=1 "$1/activate""#])
        }
        (Kind::Darwin, Mode::Boot | Mode::Test) => {
            bail!("a Mac only supports --mode switch and dry-activate")
        }
    };
    if !as_root {
        // macOS sudo resets PATH to one without Nix.
        let path = "PATH=/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/bin:/bin:/usr/sbin:/sbin";
        a.splice(0..0, strings(&["sudo", "env", path]));
    }
    a.extend([String::from("kyubey"), system.as_str().into()]);
    Ok(a)
}

/// deploy-rs keeps its own rollback protection, so nodes it manages use it.
pub fn deploy(flake_ref: &str, host: &str, mode: Mode) -> Vec<String> {
    let mut a = strings(&["deploy", "--skip-checks"]);
    a.extend(mode.deploy().map(String::from));
    a.push(format!("{flake_ref}#{host}"));
    a
}

fn dest(r: &Remote) -> Option<&SshDest> {
    match r {
        Remote::Local => None,
        Remote::Ssh { dest, .. } => Some(dest),
    }
}

pub fn visible(c: &mut Command) -> Result<()> {
    let status = c
        .status()
        .with_context(|| format!("starting {:?}", c.get_program()))?;
    if !status.success() {
        bail!("{} failed ({status})", c.get_program().to_string_lossy());
    }
    Ok(())
}

/// Get a derivation and everything needed to build it onto a host. Locked
/// inputs are downloaded there; whatever that misses is uploaded.
pub fn send_derivation(
    to: &Remote,
    drv: &StorePath,
    closure: &Closure,
    flake: &Flake,
    compress: bool,
) -> Result<()> {
    let Some(d) = dest(to) else { return Ok(()) };
    let inputs: BTreeMap<&StorePath, &serde_json::Value> = closure
        .infos()
        .filter(|i| !i.path.is_drv())
        .filter_map(|i| Some((&i.path, flake.fetchable.get(&i.nar_hash)?)))
        .collect();
    let missing: Vec<_> = nix::missing(to, inputs.keys().copied())?
        .into_iter()
        .collect();
    for batch in missing.chunks(4) {
        std::thread::scope(|s| {
            for path in batch {
                let locked = inputs[path];
                s.spawn(move || match nix::fetch_locked(to, locked) {
                    Ok(p) if p == *path => eprintln!("{d} downloaded {}", path.name()),
                    Ok(p) => eprintln!("{d} got {p} instead of {path}; uploading it"),
                    Err(e) => eprintln!("{d} could not download an input, uploading it: {e:#}"),
                });
            }
        });
    }
    eprintln!("sending derivations to {d} ...");
    transfer::copy(&Remote::Local, to, &[drv], &plain(compress)).map(drop)
}

/// Send only the flake's source and evaluate there.
pub fn eval_remotely(
    on: &Remote,
    flake: &Flake,
    attr: &str,
    compress: bool,
) -> Result<nix::Target> {
    let d = dest(on).context("remote evaluation needs a remote host")?;
    eprintln!("sending the flake to {d} ...");
    transfer::copy(&Remote::Local, on, &[&flake.source], &plain(compress))?;
    eprintln!("evaluating on {d} ...");
    nix::eval(
        on,
        &format!("path:{}{}{attr}", flake.source, flake.dir_query()),
    )
}

fn plain(compress: bool) -> Options<'static> {
    Options {
        compress,
        caches: None,
        direct: None,
        link_bps: None,
        unpack_bps: None,
    }
}

/// Results that are here and quicker to send than to build there.
pub fn send_results(to: &Remote, paths: &[StorePath], how: &Options) -> Result<()> {
    let Some(d) = dest(to).filter(|_| !paths.is_empty()) else {
        return Ok(());
    };
    eprintln!("sending {} finished results to {d} ...", paths.len());
    transfer::copy(&Remote::Local, to, &paths.iter().collect::<Vec<_>>(), how).map(drop)
}

/// Make `outputs` valid on `to`, which may be this machine.
pub fn deliver(
    from: &Remote,
    to: &Remote,
    outputs: &[&StorePath],
    how: &Options,
) -> Result<Delivered> {
    if nix::missing(to, outputs.iter().copied())?.is_empty() {
        return Ok(Delivered::default());
    }
    match (dest(from), dest(to)) {
        (None, None) => bail!("the build did not produce its outputs"),
        (Some(f), None) => eprintln!("fetching the result from {f} ..."),
        (None, Some(t)) => eprintln!("sending the result to {t} ..."),
        (Some(f), Some(t)) => eprintln!("copying the result from {f} to {t} ..."),
    }
    transfer::copy(from, to, outputs, how)
}

pub fn is_root(r: &Remote) -> Result<bool> {
    Ok(match r {
        Remote::Local => run(Command::new("id").arg("-u"), b"")?,
        r => r.pipe("id -u", b"")?,
    }
    .trim()
        == "0")
}
