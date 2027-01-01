//! Preferences, normally written by the home-manager module.
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Absolute path of the hosts file. Unset: the one `kyubey init` created.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hosts_file: Option<PathBuf>,
    /// Ask before uploading more than this.
    pub ask_upload_mb: u64,
    /// Ask when the runner-up is within this fraction of the best plan.
    pub close_margin: f64,
    /// How much worse building here on battery counts than it would on AC.
    pub battery_penalty: f64,
    /// Look up build times on hydra.nixos.org for Nixpkgs packages that none of
    /// our machines have built. Hydra sees their names.
    pub hydra: bool,
    /// How long to keep trying to reconnect to a host before going on without it.
    pub reconnect_minutes: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            hosts_file: None,
            ask_upload_mb: 200,
            close_margin: 0.2,
            battery_penalty: 3.0,
            hydra: false,
            reconnect_minutes: 5,
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let c: Self = toml::from_str(text)?;
        if !(0.0..=10.0).contains(&c.close_margin) {
            bail!("close_margin must be between 0 and 10");
        }
        if !(1.0..=1000.0).contains(&c.battery_penalty) {
            bail!("battery_penalty must be between 1 and 1000");
        }
        if c.reconnect_minutes > 24 * 60 {
            bail!("reconnect_minutes must be at most a day");
        }
        if c.hosts_file.as_ref().is_some_and(|p| !p.is_absolute()) {
            bail!("hosts_file must be an absolute path");
        }
        Ok(c)
    }

    /// A missing file means defaults; an unreadable or invalid one is an error.
    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(t) => Self::parse(&t).with_context(|| format!("in {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }
}
