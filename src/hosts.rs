//! `.kyubey-hosts.toml`: the machines, kept out of version control.
use crate::types::{HostName, SshDest};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::{collections::BTreeMap, num::NonZeroU32, path::Path};

pub const FILE_NAME: &str = ".kyubey-hosts.toml";

pub const TEMPLATE: &str = r#"# Machines kyubey may use. This file describes your network: keep it out of git.
#
# Listing a host here does not make it a builder. Builders are this machine, the
# machine being switched, and hosts that an active nix.buildMachines mentions.
#
# [hosts.NAME]            NAME should match the host's nixosConfigurations name.
# ssh = ["a", "b"]        ssh destinations, tried in order.
# kind = "nixos"          "nixos" (default), "darwin", or "builder" (never a switch target).
# cores = "nix"           "nix" (default): the host's own nix.conf decides.
#                         "dynamic": only cores that are idle when the build starts.
#                         a number: that many cores.
# reserve_cores = 4       with "dynamic", always leave this many idle cores alone.
"#;

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostsFile {
    #[serde(default)]
    pub hosts: BTreeMap<HostName, Host>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub ssh: Vec<SshDest>,
    #[serde(default)]
    pub kind: Kind,
    #[serde(default)]
    pub cores: Cores,
    #[serde(default)]
    pub reserve_cores: u32,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    #[default]
    Nixos,
    Darwin,
    Builder,
}

/// How many cores a build may use on a host.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(try_from = "RawCores")]
pub enum Cores {
    /// Pass nothing; the host's nix.conf decides.
    #[default]
    Nix,
    Dynamic,
    Fixed(NonZeroU32),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum RawCores {
    Count(NonZeroU32),
    Word(String),
}

impl TryFrom<RawCores> for Cores {
    type Error = String;
    fn try_from(r: RawCores) -> Result<Self, String> {
        match r {
            RawCores::Count(n) => Ok(Self::Fixed(n)),
            RawCores::Word(w) if w == "nix" => Ok(Self::Nix),
            RawCores::Word(w) if w == "dynamic" => Ok(Self::Dynamic),
            RawCores::Word(w) => Err(format!(
                "cores must be \"nix\", \"dynamic\" or a positive number, not {w:?}"
            )),
        }
    }
}

impl HostsFile {
    pub fn parse(text: &str) -> Result<Self> {
        let f: Self = toml::from_str(text)?;
        for (name, h) in &f.hosts {
            if h.ssh.is_empty() {
                bail!("host {name}: ssh needs at least one destination");
            }
            if h.reserve_cores > 0 && h.cores != Cores::Dynamic {
                bail!("host {name}: reserve_cores only applies with cores = \"dynamic\"");
            }
        }
        Ok(f)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading hosts file {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in {}", path.display()))
    }
}
