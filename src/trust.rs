//! Which hosts may build for which project. Lives in the data dir rather than
//! the project, so a cloned repository cannot grant itself builders.
use crate::types::HostName;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrustDb {
    /// Hosts that were asked about, and the answer.
    #[serde(default)]
    projects: BTreeMap<String, Decisions>,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "Stored")]
struct Decisions(BTreeMap<HostName, bool>);

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Answers(BTreeMap<HostName, bool>),
    /// The first version stored only trusted hosts.
    Trusted(BTreeSet<HostName>),
}

impl From<Stored> for Decisions {
    fn from(s: Stored) -> Self {
        Self(match s {
            Stored::Answers(m) => m,
            Stored::Trusted(v) => v.into_iter().map(|h| (h, true)).collect(),
        })
    }
}

impl TrustDb {
    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }
    pub fn to_toml(&self) -> Result<String> {
        Ok(toml::to_string(self)?)
    }
    fn answer(&self, project: &str, host: &HostName) -> Option<bool> {
        self.projects.get(project)?.0.get(host).copied()
    }
    pub fn trusts(&self, project: &str, host: &HostName) -> bool {
        self.answer(project, host) == Some(true)
    }
    pub fn decided(&self, project: &str, host: &HostName) -> bool {
        self.answer(project, host).is_some()
    }
    pub fn decide(&mut self, project: &str, answers: impl IntoIterator<Item = (HostName, bool)>) {
        self.projects
            .entry(project.into())
            .or_default()
            .0
            .extend(answers);
    }
    pub fn trusted(&self, project: &str) -> Vec<&HostName> {
        let all = self.projects.get(project).into_iter().flat_map(|d| &d.0);
        all.filter(|(_, yes)| **yes).map(|(h, _)| h).collect()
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
