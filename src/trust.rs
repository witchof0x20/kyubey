//! Which hosts may build for which project. Lives in the data dir rather than
//! the project, so a cloned repository cannot grant itself builders.
use crate::types::HostName;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustDb {
    #[serde(default)]
    projects: BTreeMap<String, BTreeSet<HostName>>,
}

impl TrustDb {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }
    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string(self)?)
    }
    /// `None` means the project has never been asked about.
    pub fn get(&self, project: &str) -> Option<&BTreeSet<HostName>> {
        self.projects.get(project)
    }
    pub fn set(&mut self, project: &str, hosts: BTreeSet<HostName>) {
        self.projects.insert(project.into(), hosts);
    }
}

/// `all`, `none`, or comma-separated 1-based numbers; returns 0-based indices.
pub fn parse_selection(input: &str, count: usize) -> Result<Vec<usize>> {
    match input.trim() {
        "all" => Ok((0..count).collect()),
        "none" => Ok(vec![]),
        s => s
            .split(',')
            .map(|w| {
                let n: usize = w
                    .trim()
                    .parse()
                    .with_context(|| format!("not a number: {w:?}"))?;
                if n == 0 || n > count {
                    bail!("{n} is not in the list");
                }
                Ok(n - 1)
            })
            .collect(),
    }
}
