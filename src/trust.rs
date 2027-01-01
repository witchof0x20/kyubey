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

/// What a host may build for a project.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "RawTrust", into = "RawTrust")]
pub enum Trust {
    No,
    /// Only its own system, while that is being switched.
    Own,
    Any,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum RawTrust {
    Flag(bool),
    Word(String),
}

impl TryFrom<RawTrust> for Trust {
    type Error = String;
    fn try_from(r: RawTrust) -> Result<Self, String> {
        match r {
            RawTrust::Flag(true) => Ok(Self::Any),
            RawTrust::Flag(false) => Ok(Self::No),
            RawTrust::Word(w) if w == "self" => Ok(Self::Own),
            RawTrust::Word(w) => Err(format!("trust is true, false or \"self\", not {w:?}")),
        }
    }
}

impl From<Trust> for RawTrust {
    fn from(t: Trust) -> Self {
        match t {
            Trust::No => Self::Flag(false),
            Trust::Own => Self::Word("self".into()),
            Trust::Any => Self::Flag(true),
        }
    }
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "Stored")]
struct Decisions(BTreeMap<HostName, Trust>);

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Answers(BTreeMap<HostName, Trust>),
    /// The first version stored only trusted hosts.
    Trusted(BTreeSet<HostName>),
}

impl From<Stored> for Decisions {
    fn from(s: Stored) -> Self {
        Self(match s {
            Stored::Answers(m) => m,
            Stored::Trusted(v) => v.into_iter().map(|h| (h, Trust::Any)).collect(),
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
    fn answer(&self, project: &str, host: &HostName) -> Option<Trust> {
        self.projects.get(project)?.0.get(host).copied()
    }
    /// Whether `host` may build anything in the project, so also help others.
    pub fn trusts(&self, project: &str, host: &HostName) -> bool {
        self.answer(project, host) == Some(Trust::Any)
    }
    /// Whether `host` may do this build: the system of `switching`, or
    /// something that is nobody's system.
    pub fn may_build(&self, project: &str, host: &HostName, switching: Option<&HostName>) -> bool {
        match self.answer(project, host) {
            Some(Trust::Any) => true,
            Some(Trust::Own) => switching == Some(host),
            Some(Trust::No) | None => false,
        }
    }
    pub fn decided(&self, project: &str, host: &HostName) -> bool {
        self.answer(project, host).is_some()
    }
    pub fn decide(&mut self, project: &str, answers: impl IntoIterator<Item = (HostName, Trust)>) {
        self.projects
            .entry(project.into())
            .or_default()
            .0
            .extend(answers);
    }
    /// Record a choice of general builders. A host that was not chosen keeps
    /// permission to build its own system if it had that.
    pub fn choose(&mut self, project: &str, chosen: impl IntoIterator<Item = (HostName, bool)>) {
        for (host, yes) in chosen {
            let trust = match self.answer(project, &host) {
                _ if yes => Trust::Any,
                Some(Trust::Own) => Trust::Own,
                _ => Trust::No,
            };
            self.decide(project, [(host, trust)]);
        }
    }
    pub fn with(&self, project: &str, trust: Trust) -> Vec<&HostName> {
        let all = self.projects.get(project).into_iter().flat_map(|d| &d.0);
        all.filter(|(_, t)| **t == trust).map(|(h, _)| h).collect()
    }
}

/// Answer about a host that is only being switched. Enter means its own system.
pub fn parse_own(input: &str) -> Result<Trust> {
    match input.trim() {
        "" | "self" => Ok(Trust::Own),
        "any" => Ok(Trust::Any),
        "no" => Ok(Trust::No),
        other => bail!("please answer self, any or no, not {other:?}"),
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
