//! Questions for the local `nix`, and recognizers for its answers.
use crate::{
    exec::{Remote, run},
    types::StorePath,
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    process::Command,
};

fn nix() -> Command {
    let mut c = Command::new("nix");
    c.args(["--extra-experimental-features", "nix-command flakes"]);
    c
}

pub struct Flake {
    /// Identifies the project for trust.
    pub url: String,
    pub source: StorePath,
    /// Hashes of locked inputs any host can fetch by itself.
    pub fetchable: BTreeSet<String>,
    /// Locked inputs that may need this machine's files or credentials.
    pub private_inputs: usize,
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
    let mut fetchable = BTreeSet::new();
    let mut private_inputs = 0;
    for locked in nodes.values().filter_map(|n| n.get("locked")) {
        let get = |k: &str| locked.get(k).and_then(Value::as_str);
        match (get("type"), get("narHash")) {
            (Some("github" | "gitlab" | "sourcehut" | "tarball"), Some(h)) => {
                fetchable.insert(h.to_string());
            }
            _ => private_inputs += 1,
        }
    }
    Ok(Flake {
        url: m.resolved_url,
        source: m.path,
        fetchable,
        private_inputs,
    })
}

/// Evaluate an installable to its derivation, without building.
pub fn eval(installable: &str) -> Result<StorePath> {
    let out = run(
        nix().args([
            "path-info",
            "--derivation",
            "--no-write-lock-file",
            "--",
            installable,
        ]),
        b"",
    )?;
    match out.lines().collect::<Vec<_>>()[..] {
        [one] => {
            let p = StorePath::try_from(one.to_string())?;
            if !p.is_drv() {
                bail!("{installable} is not a derivation");
            }
            Ok(p)
        }
        ref v => bail!("expected one derivation, got {}", v.len()),
    }
}

pub fn closure(drv: &StorePath) -> Result<Vec<StorePath>> {
    run(Command::new("nix-store").args(["-qR", drv.as_str()]), b"")?
        .lines()
        .map(|l| StorePath::try_from(l.to_string()))
        .collect()
}

pub fn substituters() -> Result<Vec<String>> {
    let text = run(nix().args(["config", "show"]), b"")?;
    let line = text
        .lines()
        .find_map(|l| l.strip_prefix("substituters = "))
        .context("nix reports no substituters setting")?;
    Ok(line.split_ascii_whitespace().map(String::from).collect())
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

/// Valid paths only. `store` is a cache URL, or `None` for the local store.
pub fn path_infos<'a>(
    paths: impl IntoIterator<Item = &'a StorePath>,
    store: Option<&str>,
) -> Result<BTreeMap<StorePath, PathInfo>> {
    let input = join(paths);
    if input.is_empty() {
        return Ok(BTreeMap::new());
    }
    let mut c = nix();
    c.args(["path-info", "--json", "--stdin"]);
    if let Some(s) = store {
        c.args(["--store", s]);
    }
    let text = run(&mut c, input.as_bytes())?;
    // Lix and older Nix print a list; newer CppNix prints a map keyed by path.
    let list: Vec<PathInfo> = match serde_json::from_str(&text).context("parsing path-info")? {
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
