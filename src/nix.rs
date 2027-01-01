//! Questions for the local `nix`, and recognizers for its answers.
use crate::{
    exec::{Remote, run, run_within},
    inputs::{self, Inputs},
    run::shell_quote,
    timings::package,
    types::{CacheUrl, StorePath},
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::Path,
    process::Command,
};

pub fn nix() -> Command {
    let mut c = Command::new("nix");
    c.args(["--extra-experimental-features", "nix-command flakes"]);
    c
}

pub struct Flake {
    /// Identifies the project for trust.
    pub url: String,
    pub source: StorePath,
    /// Locked inputs any host can fetch by itself, by content hash.
    pub fetchable: BTreeMap<String, Value>,
    /// Locked inputs that may need this machine's files or credentials.
    pub private_inputs: usize,
    /// The newest Nixpkgs among the inputs.
    pub nixpkgs: Option<String>,
    pub inputs: Inputs,
}

pub fn flake(flake_ref: &str) -> Result<Flake> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Meta {
        resolved_url: String,
        path: StorePath,
        locks: Value,
    }
    let text = run(
        nix().args([
            "flake",
            "metadata",
            "--json",
            "--no-write-lock-file",
            "--",
            flake_ref,
        ]),
        b"",
    )?;
    let m: Meta = serde_json::from_str(&text).context("parsing flake metadata")?;
    let nodes = m
        .locks
        .get("nodes")
        .and_then(Value::as_object)
        .context("flake has no locks")?;
    let mut fetchable = BTreeMap::new();
    let mut private_inputs = 0;
    for locked in nodes.values().filter_map(|n| n.get("locked")) {
        let get = |k: &str| locked.get(k).and_then(Value::as_str);
        match (get("type"), get("narHash")) {
            (Some("github" | "gitlab" | "sourcehut" | "tarball"), Some(h)) => {
                fetchable.insert(h.to_string(), locked.clone());
            }
            _ => private_inputs += 1,
        }
    }
    let nixpkgs = nodes
        .values()
        .filter_map(|n| n.get("locked"))
        .filter(|l| {
            let is = |k: &str, want: &str| {
                l.get(k)
                    .and_then(Value::as_str)
                    .is_some_and(|v| v.eq_ignore_ascii_case(want))
            };
            is("type", "github") && is("owner", "nixos") && is("repo", "nixpkgs")
        })
        .max_by_key(|l| l.get("lastModified").and_then(Value::as_u64))
        .and_then(|l| l.get("rev")?.as_str())
        .filter(|r| r.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|r| format!("github:NixOS/nixpkgs/{r}"));
    Ok(Flake {
        inputs: inputs::direct(&m.locks),
        nixpkgs,
        url: m.resolved_url,
        source: m.path,
        fetchable,
        private_inputs,
    })
}

impl Flake {
    /// A flake in a subdirectory keeps its `dir` when referred to by store path.
    fn dir(&self) -> Option<&str> {
        let (_, query) = self.url.split_once('?')?;
        query.split('&').find_map(|p| p.strip_prefix("dir="))
    }
    pub fn dir_query(&self) -> String {
        self.dir().map(|d| format!("?dir={d}")).unwrap_or_default()
    }
}

/// A derivation and the outputs that were asked for.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Target {
    pub drv_path: StorePath,
    pub outputs: BTreeMap<String, StorePath>,
}

/// Write what the lock file `from` would be after updating `only` this input, or
/// all of them, to `to`. Leaves the flake itself alone.
pub fn updated_lock(
    flake_dir: &Path,
    from: &Path,
    only: Option<&str>,
    to: &Path,
) -> Result<Inputs> {
    let mut c = nix();
    c.current_dir(flake_dir)
        .args(["flake", "update"])
        .args(only);
    c.arg("--reference-lock-file").arg(from);
    c.arg("--output-lock-file").arg(to);
    run(&mut c, b"").context("looking for updates")?;
    let text = std::fs::read_to_string(to).context("reading the updated lock file")?;
    Ok(inputs::direct(&serde_json::from_str(&text)?))
}

/// Evaluate as if `lock` were the flake's lock file.
pub fn eval_with_lock(installable: &str, lock: &Path) -> Result<Target> {
    let mut c = nix();
    c.args([
        "build",
        "--dry-run",
        "--json",
        "--no-write-lock-file",
        "--reference-lock-file",
    ]);
    c.arg(lock).args(["--", installable]);
    parse_target(&run(&mut c, b"")?, installable)
}

/// Evaluate an installable without building it.
pub fn eval(on: &Remote, installable: &str) -> Result<Target> {
    let args = ["build", "--dry-run", "--json", "--no-write-lock-file", "--"];
    let text = match on {
        Remote::Local => run(nix().args(args).arg(installable), b"")?,
        r => r.pipe(
            &format!(
                "{REMOTE_NIX} {} {}",
                args.join(" "),
                shell_quote(installable)
            ),
            b"",
        )?,
    };
    parse_target(&text, installable)
}

fn parse_target(text: &str, installable: &str) -> Result<Target> {
    let list: Vec<Target> = serde_json::from_str(text).context("parsing evaluation result")?;
    let n = list.len();
    let Ok([t]) = <[Target; 1]>::try_from(list) else {
        bail!("expected one derivation, got {n}");
    };
    let name_ok = |n: &String| {
        n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+-._?=".contains(&b))
    };
    if !t.drv_path.is_drv() || t.outputs.is_empty() || !t.outputs.keys().all(name_ok) {
        bail!("{installable} is not a derivation");
    }
    Ok(t)
}

const REMOTE_NIX: &str = "nix --extra-experimental-features 'nix-command flakes'";

/// Have a host download a locked flake input; returns where it ended up.
pub fn fetch_locked(on: &Remote, locked: &Value) -> Result<StorePath> {
    let json = locked
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace("${", "\\${");
    let expr = format!("(builtins.fetchTree (builtins.fromJSON \"{json}\")).outPath");
    let out = on.pipe(
        &format!("{REMOTE_NIX} eval --raw --file -"),
        expr.as_bytes(),
    )?;
    StorePath::try_from(out.trim().to_string())
}

/// Names, without versions, of everything in the running system.
pub fn running_packages() -> Result<HashSet<String>> {
    let out = run(
        Command::new("nix-store").args(["-qR", "/run/current-system"]),
        b"",
    )?;
    let paths = out
        .lines()
        .filter_map(|l| StorePath::try_from(l.to_string()).ok());
    Ok(paths.map(|p| package(p.name()).to_string()).collect())
}

/// Whether the public cache answers. Asks it directly, since Nix remembers.
pub fn online() -> bool {
    let mut c = Command::new("curl");
    c.args(["-sf", "-o", "/dev/null", "--max-time", "10"])
        .arg(format!("{}/nix-cache-info", crate::gather::PUBLIC_CACHE));
    run(&mut c, b"").is_ok()
}

/// Hosts that deploy-rs manages in this flake.
pub fn deploy_nodes(flake_ref: &str) -> Result<BTreeSet<String>> {
    let attr = format!("{flake_ref}#deploy.nodes");
    let args = [
        "eval",
        "--json",
        "--no-write-lock-file",
        "--apply",
        "builtins.attrNames",
        "--",
    ];
    match run(nix().args(args).arg(&attr), b"") {
        Ok(t) => Ok(serde_json::from_str(&t)?),
        Err(e) if format!("{e:#}").contains("does not provide attribute") => Ok(BTreeSet::new()),
        Err(e) => Err(e).context("looking for deploy-rs nodes"),
    }
}

pub fn closure(drv: &StorePath) -> Result<Vec<StorePath>> {
    run(Command::new("nix-store").args(["-qR", drv.as_str()]), b"")?
        .lines()
        .map(|l| StorePath::try_from(l.to_string()))
        .collect()
}

/// What `paths` need at run time, or to be built for derivations. Every path
/// comes after the ones it refers to.
pub fn closure_on(host: &Remote, paths: &[&StorePath]) -> Result<Vec<StorePath>> {
    let out = host.pipe(
        "xargs nix-store -qR",
        join(paths.iter().map(|p| p.as_str())).as_bytes(),
    )?;
    let mut seen = HashSet::new();
    let all = out.lines().map(|l| StorePath::try_from(l.to_string()));
    all.filter(|p| !p.as_ref().is_ok_and(|p| !seen.insert(p.clone())))
        .collect()
}

/// Have a host download paths from its own caches.
pub fn substitute(host: &Remote, paths: &BTreeSet<StorePath>) -> Result<()> {
    host.pipe(
        "xargs nix-store --realise >/dev/null",
        join(paths).as_bytes(),
    )
    .map(drop)
}

pub fn export_command(paths: &[&StorePath]) -> String {
    let quoted: Vec<_> = paths.iter().map(|p| shell_quote(p.as_str())).collect();
    format!("nix-store --export {}", quoted.join(" "))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PathInfo {
    pub path: StorePath,
    #[serde(default = "yes")]
    valid: bool,
    #[serde(default)]
    pub nar_size: u64,
    #[serde(default)]
    pub nar_hash: String,
    #[serde(default)]
    pub download_size: u64,
    #[serde(default)]
    pub references: Vec<StorePath>,
    /// Where a cache keeps the file, relative to the cache.
    #[serde(default)]
    pub url: String,
}

fn yes() -> bool {
    true
}

fn join(paths: impl IntoIterator<Item = impl AsRef<str>>) -> String {
    paths
        .into_iter()
        .map(|p| p.as_ref().to_string() + "\n")
        .collect()
}

impl AsRef<str> for StorePath {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

/// Nix asks a cache about one path at a time, so split large questions.
const CACHE_QUERIES: usize = 16;
const CACHE_ANSWER: std::time::Duration = std::time::Duration::from_secs(300);

/// What a binary cache has, asked from `asker`, since a host may use caches
/// that only it can reach. In parallel, within ssh's default session limit.
pub fn cache_infos(
    asker: &Remote,
    paths: &BTreeSet<StorePath>,
    url: &CacheUrl,
) -> Result<BTreeMap<StorePath, PathInfo>> {
    let local = matches!(asker, Remote::Local);
    let all: Vec<_> = paths.iter().collect();
    let size = all
        .len()
        .div_ceil(if local { CACHE_QUERIES } else { 6 })
        .max(8);
    std::thread::scope(|s| {
        let jobs: Vec<_> = all
            .chunks(size)
            .map(|c| {
                s.spawn(move || {
                    let input = join(c);
                    let text = match asker {
                        Remote::Local => run_within(
                            nix().args(["path-info", "--json", "--stdin", "--store", url.as_str()]),
                            input.as_bytes(),
                            CACHE_ANSWER,
                        )?,
                        r => r.pipe(
                            &format!(
                                "{REMOTE_NIX} path-info --json --stdin --store {}",
                                shell_quote(url.as_str())
                            ),
                            input.as_bytes(),
                        )?,
                    };
                    parse_infos(&text)
                })
            })
            .collect();
        let mut found = BTreeMap::new();
        for j in jobs {
            found.extend(j.join().expect("cache query panicked")?);
        }
        Ok(found)
    })
}

/// Everything `paths` need at run time, themselves included. Skips paths that
/// are not in the local store.
pub fn local_closure<'a>(
    paths: impl IntoIterator<Item = &'a StorePath>,
) -> Result<BTreeMap<StorePath, PathInfo>> {
    let here = path_infos(paths)?;
    if here.is_empty() {
        return Ok(here);
    }
    let input = join(here.keys());
    parse_infos(&run(
        nix().args(["path-info", "--json", "--recursive", "--stdin"]),
        input.as_bytes(),
    )?)
}

/// The size of earlier versions of packages, from what is in the local store.
pub fn earlier_sizes(packages: &HashSet<String>) -> Result<std::collections::HashMap<String, u64>> {
    const SAMPLES: usize = 3;
    let mut found: BTreeMap<&str, Vec<StorePath>> = BTreeMap::new();
    for e in std::fs::read_dir("/nix/store")
        .context("listing the store")?
        .flatten()
    {
        let Some(name) = e.file_name().to_str().map(String::from) else {
            continue;
        };
        let Ok(path) = StorePath::try_from(format!("/nix/store/{name}")) else {
            continue;
        };
        if path.is_drv() {
            continue;
        }
        if let Some(key) = packages.get(package(path.name())) {
            let v = found.entry(key).or_default();
            if v.len() < SAMPLES {
                v.push(path);
            }
        }
    }
    let infos = path_infos(found.values().flatten())?;
    let size = |v: Vec<StorePath>| v.iter().filter_map(|p| Some(infos.get(p)?.nar_size)).max();
    Ok(found
        .into_iter()
        .filter_map(|(k, v)| Some((k.to_string(), size(v)?)))
        .collect())
}

/// Those of `paths` that are in the local store.
pub fn path_infos<'a>(
    paths: impl IntoIterator<Item = &'a StorePath>,
) -> Result<BTreeMap<StorePath, PathInfo>> {
    let input = join(paths);
    if input.is_empty() {
        return Ok(BTreeMap::new());
    }
    parse_infos(&run(
        nix().args(["path-info", "--json", "--stdin"]),
        input.as_bytes(),
    )?)
}

fn parse_infos(text: &str) -> Result<BTreeMap<StorePath, PathInfo>> {
    // Lix and older Nix print a list; newer CppNix prints a map keyed by path.
    let list: Vec<PathInfo> = match serde_json::from_str(text).context("parsing path-info")? {
        v @ Value::Array(_) => serde_json::from_value(v)?,
        Value::Object(m) => m
            .into_iter()
            .filter(|(_, v)| !v.is_null())
            .map(|(k, mut v)| {
                v.as_object_mut()
                    .context("path-info entry")?
                    .insert("path".into(), k.into());
                Ok(serde_json::from_value(v)?)
            })
            .collect::<Result<_>>()?,
        _ => bail!("unexpected path-info output"),
    };
    Ok(list
        .into_iter()
        .filter(|i| i.valid)
        .map(|i| (i.path.clone(), i))
        .collect())
}

/// Which of `paths` a host lacks.
pub fn missing<'a>(
    host: &Remote,
    paths: impl IntoIterator<Item = &'a StorePath>,
) -> Result<HashSet<StorePath>> {
    let asked: HashSet<&str> = paths.into_iter().map(StorePath::as_str).collect();
    if asked.is_empty() {
        return Ok(HashSet::new());
    }
    let out = host.pipe(
        "xargs -n 2000 nix-store --check-validity --print-invalid",
        join(&asked).as_bytes(),
    )?;
    out.lines()
        .map(|l| {
            if !asked.contains(l) {
                bail!("host reported a path it was not asked about: {l:?}");
            }
            StorePath::try_from(l.to_string())
        })
        .collect()
}
