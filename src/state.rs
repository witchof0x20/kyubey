//! Files kyubey writes, under the XDG data dir. Private to the user.
use crate::{topology::Topology, trust::TrustDb};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
};

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    // The spec says to ignore relative values.
    match std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        Some(p) => Ok(p.join("kyubey")),
        None => {
            let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
            Ok(home.join(fallback).join("kyubey"))
        }
    }
}

pub fn config_path() -> Result<PathBuf> {
    Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml"))
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open() -> Result<Self> {
        Ok(Self {
            dir: xdg("XDG_DATA_HOME", ".local/share")?,
        })
    }

    fn read(&self, name: &str) -> Result<Option<String>> {
        match std::fs::read_to_string(self.dir.join(name)) {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.dir.join(name).display())),
        }
    }

    /// Replace atomically, so an interrupted write never leaves half a file.
    fn write(&self, name: &str, text: &str) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!("{name}.{}.tmp", std::process::id()));
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?
            .write_all(text.as_bytes())?;
        std::fs::rename(&tmp, self.dir.join(name))?;
        Ok(())
    }

    pub fn trust(&self) -> Result<TrustDb> {
        self.read("trust.toml")?
            .map_or_else(|| Ok(TrustDb::default()), |t| TrustDb::parse(&t))
    }
    pub fn save_trust(&self, db: &TrustDb) -> Result<()> {
        self.write("trust.toml", &db.to_toml()?)
    }

    pub fn topology(&self) -> Result<Topology> {
        match self.read("topology.json")? {
            Some(t) => serde_json::from_str(&t).context("in topology.json"),
            None => Ok(Topology::default()),
        }
    }
    pub fn save_topology(&self, t: &Topology) -> Result<()> {
        self.write("topology.json", &serde_json::to_string_pretty(t)?)
    }

    pub fn hosts_path(&self) -> Result<Option<PathBuf>> {
        let Some(t) = self.read("hosts-path")? else {
            return Ok(None);
        };
        let p = PathBuf::from(t.strip_suffix('\n').unwrap_or(&t));
        if !p.is_absolute() {
            bail!("recorded hosts file path is not absolute; run `kyubey init` again");
        }
        Ok(Some(p))
    }
    pub fn save_hosts_path(&self, p: &Path) -> Result<()> {
        self.write(
            "hosts-path",
            &format!("{}\n", p.to_str().context("path is not UTF-8")?),
        )
    }
}

/// Identifies the network by its default gateway, so that home, a train and a
/// plane keep separate measurements.
pub fn network_key() -> String {
    let ip = |args: &[&str]| -> Option<Value> {
        let out = Command::new("ip").arg("-j").args(args).output().ok()?;
        serde_json::from_slice(&out.stdout).ok()
    };
    let key = || {
        let routes = ip(&["route", "show", "default"])?;
        let r = routes
            .as_array()?
            .iter()
            .min_by_key(|r| r.get("metric").and_then(Value::as_u64).unwrap_or(0))?;
        let gateway = r.get("gateway")?.as_str()?;
        let dev = r.get("dev")?.as_str()?;
        let neigh = ip(&["neigh", "show", gateway, "dev", dev])?;
        let mac = neigh
            .get(0)
            .and_then(|n| n.get("lladdr"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        Some(format!("{dev} {gateway} {mac}"))
    };
    key().unwrap_or_else(|| "unknown".into())
}
