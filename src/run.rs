//! Carrying out a plan: send, build, collect, activate.
use crate::{
    direct,
    exec::{Remote, run},
    gather::Closure,
    hosts::Kind,
    nix::{self, Flake},
    types::{SshDest, StorePath},
};
use anyhow::{Context, Result, bail};
use std::{collections::BTreeMap, path::Path, process::Command};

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

/// Results that are here and quicker to send than to build there.
pub fn send_results(
    to: &Remote,
    paths: &[StorePath],
    compress: bool,
    use_cache: bool,
) -> Result<()> {
    let Some(d) = dest(to).filter(|_| !paths.is_empty()) else {
        return Ok(());
    };
    eprintln!("sending {} finished results to {d} ...", paths.len());
    let paths: Vec<_> = paths.iter().collect();
    copy_closure(
        &[&["--to", d.as_str()][..], cache_flag(use_cache)].concat(),
        &paths,
        compress,
    )
}

fn cache_flag(use_cache: bool) -> &'static [&'static str] {
    if use_cache {
        &["--use-substitutes"]
    } else {
        &[]
    }
}

pub struct Delivery<'a> {
    pub compress: bool,
    /// Let the receiver prefer its own caches.
    pub use_cache: bool,
    /// Where to put a private socket; set if a direct copy is worth trying.
    pub direct: Option<&'a Path>,
}

/// Make `outputs` valid on `to`, which may be this machine.
pub fn deliver(from: &Remote, to: &Remote, outputs: &[&StorePath], how: &Delivery) -> Result<()> {
    if nix::missing(to, outputs.iter().copied())?.is_empty() {
        return Ok(());
    }
    let flag = cache_flag(how.use_cache);
    match (dest(from), dest(to)) {
        (None, None) => bail!("the build did not produce its outputs"),
        (Some(f), None) => {
            eprintln!("fetching the result from {f} ...");
            copy_closure(
                &[flag, &["--from", f.as_str()]].concat(),
                outputs,
                how.compress,
            )
        }
        (None, Some(t)) => {
            eprintln!("sending the result to {t} ...");
            copy_closure(
                &[flag, &["--to", t.as_str()]].concat(),
                outputs,
                how.compress,
            )
        }
        (Some(f), Some(t)) => {
            if let Some(dir) = how.direct {
                eprintln!("copying the result from {f} straight to {t} ...");
                match direct::copy(dir, f, t, outputs, how.use_cache) {
                    Ok(()) => return Ok(()),
                    Err(e) => eprintln!("that did not work: {e:#}"),
                }
            }
            // Streams through here without being stored here.
            eprintln!("relaying the result from {f} to {t} ...");
            let mut c = nix::nix();
            c.args(["copy", "--no-check-sigs"])
                .args(how.use_cache.then_some("--substitute-on-destination"))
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
