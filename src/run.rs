//! Carrying out a plan: send, build, collect, activate.
use crate::{
    exec::{Remote, run},
    gather::Closure,
    nix::{self, Flake},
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
pub fn activation(system: &StorePath, mode: Mode, as_root: bool) -> Vec<String> {
    let mut a = strings(&["nixos-rebuild", mode.nixos(), "--no-reexec", "--store-path"]);
    a.push(system.as_str().into());
    if !as_root {
        a.push("--sudo".into());
    }
    a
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

fn copy_closure(args: &[&str], paths: &[&StorePath], compress: bool) -> Result<()> {
    let mut c = Command::new("nix-copy-closure");
    c.args(args).args(paths.iter().map(|p| p.as_str()));
    let opts = if compress {
        "-T -o BatchMode=yes -o Compression=yes"
    } else {
        "-T -o BatchMode=yes"
    };
    c.env("NIX_SSHOPTS", opts);
    visible(&mut c)
}

fn visible(c: &mut Command) -> Result<()> {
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
    copy_closure(&["--to", d.as_str()], &[drv], compress)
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
    copy_closure(&["--to", d.as_str()], &[&flake.source], compress)?;
    eprintln!("evaluating on {d} ...");
    nix::eval(
        on,
        &format!("path:{}{}{attr}", flake.source, flake.dir_query()),
    )
}

/// Make `outputs` valid on `to`, which may be this machine.
pub fn deliver(from: &Remote, to: &Remote, outputs: &[&StorePath], compress: bool) -> Result<()> {
    if nix::missing(to, outputs.iter().copied())?.is_empty() {
        return Ok(());
    }
    match (dest(from), dest(to)) {
        (None, None) => bail!("the build did not produce its outputs"),
        (Some(f), None) => {
            eprintln!("fetching the result from {f} ...");
            copy_closure(
                &["--use-substitutes", "--from", f.as_str()],
                outputs,
                compress,
            )
        }
        (None, Some(t)) => {
            eprintln!("sending the result to {t} ...");
            copy_closure(
                &["--use-substitutes", "--to", t.as_str()],
                outputs,
                compress,
            )
        }
        (Some(f), Some(t)) => {
            // Streams through here without being stored here.
            eprintln!("relaying the result from {f} to {t} ...");
            let mut c = nix::nix();
            c.args(["copy", "--no-check-sigs", "--substitute-on-destination"])
                .args([
                    "--from",
                    &format!("ssh://{f}"),
                    "--to",
                    &format!("ssh://{t}"),
                ])
                .args(outputs.iter().map(|p| p.as_str()))
                .env("NIX_SSHOPTS", "-T -o BatchMode=yes");
            visible(&mut c)
        }
    }
}

pub fn is_root(r: &Remote) -> Result<bool> {
    Ok(match r {
        Remote::Local => run(Command::new("id").arg("-u"), b"")?,
        r => r.pipe("id -u", b"")?,
    }
    .trim()
        == "0")
}
