//! Builders defined in a host's own Nix configuration. kyubey always overrides
//! them, and passes back only the entries a build needs and the project trusts.
use crate::{
    drv::Drv,
    probe::Probe,
    types::{Address, HostName},
};
use anyhow::{Context, Result, bail};
use std::collections::BTreeSet;

#[derive(Clone, Debug)]
pub struct Machine {
    /// The entry as Nix wrote it, including the key path on that host.
    pub line: String,
    pub host: String,
    systems: BTreeSet<String>,
    features: BTreeSet<String>,
    mandatory: BTreeSet<String>,
}

/// What a derivation needs from the machine that builds it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Req {
    pub system: String,
    pub features: BTreeSet<String>,
}

impl Req {
    pub fn of(drv: &Drv) -> Self {
        Self {
            system: drv.system.clone(),
            features: drv.features().into_iter().map(String::from).collect(),
        }
    }
    /// Whether a host can do this without help.
    pub fn met_by(&self, p: &Probe) -> bool {
        p.supports_system(&self.system) && self.features.is_subset(&p.features)
    }
}

impl std::fmt::Display for Req {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.system)?;
        if !self.features.is_empty() {
            let v: Vec<_> = self.features.iter().map(String::as_str).collect();
            write!(f, " needing {}", v.join(", "))?;
        }
        Ok(())
    }
}

impl Machine {
    pub fn parse(line: &str) -> Result<Self> {
        let line = line.trim();
        // `;` and newlines separate entries, so an entry must not contain them.
        if line
            .chars()
            .any(|c| c == ';' || (c.is_control() && c != '\t'))
        {
            bail!("separator inside builder entry");
        }
        let f: Vec<&str> = line.split_ascii_whitespace().collect();
        if !(2..=8).contains(&f.len()) {
            bail!("builder entry has {} fields", f.len());
        }
        let rest = ["ssh://", "ssh-ng://"]
            .iter()
            .find_map(|p| f[0].strip_prefix(p))
            .context("builder is not an ssh store")?;
        let rest = rest.split(['?', '/']).next().unwrap_or_default();
        let host = rest.rsplit('@').next().unwrap_or_default();
        let set = |i: usize| -> BTreeSet<String> {
            f.get(i)
                .filter(|v| **v != "-")
                .map(|v| {
                    v.split(',')
                        .filter(|w| !w.is_empty())
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default()
        };
        Ok(Self {
            line: line.into(),
            host: Address::try_from(host.to_string())?.into(),
            systems: set(1),
            features: set(5),
            mandatory: set(6),
        })
    }

    pub fn covers(&self, r: &Req) -> bool {
        self.systems.contains(&r.system)
            && r.features
                .iter()
                .all(|f| self.features.contains(f) || self.mandatory.contains(f))
            && self.mandatory.is_subset(&r.features)
    }
}

/// Entries we cannot read are dropped, so they are never used.
pub fn parse_list(text: &str) -> Vec<Machine> {
    text.split([';', '\n'])
        .filter_map(|l| Machine::parse(l).ok())
        .collect()
}

/// The entries that can do what the building host cannot, or why none can.
pub fn choose(
    reqs: &BTreeSet<Req>,
    allowed: &[(HostName, Machine)],
) -> Result<Vec<(HostName, Machine)>, Vec<String>> {
    let missing: Vec<_> = reqs
        .iter()
        .filter(|r| !allowed.iter().any(|(_, m)| m.covers(r)))
        .map(|r| format!("cannot build {r}"))
        .collect();
    if !missing.is_empty() {
        return Err(missing);
    }
    Ok(allowed
        .iter()
        .filter(|(_, m)| reqs.iter().any(|r| m.covers(r)))
        .cloned()
        .collect())
}
