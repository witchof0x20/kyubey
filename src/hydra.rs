//! Build times from hydra.nixos.org, for packages none of our machines built.
//!
//! Only if the user turned it on, since it reveals what is being built, and
//! only for names that Nixpkgs itself has.
use crate::{
    exec::run,
    nix::{self, nix},
    timings::Timings,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    process::Command,
};

/// Answers to keep asking about only now and then.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answers {
    /// "system package"
    known: BTreeMap<String, Answer>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    secs: Option<f64>,
    at: u64,
}

const KEEP_SECS: u64 = 30 * 24 * 3600;
/// Lookups take a second or so each, and Hydra is a shared service.
const MAX_LOOKUPS: usize = 12;
const AT_ONCE: usize = 4;

/// Safe to put in a URL and in a Nix string.
pub fn askable(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
}

/// How long a build took, if the answer is about one that really ran.
pub fn build_secs(json: &str) -> Option<f64> {
    #[derive(Deserialize)]
    struct Build {
        finished: u8,
        buildstatus: Option<u32>,
        starttime: u64,
        stoptime: u64,
    }
    let b: Build = serde_json::from_str(json).ok()?;
    let secs = b.stoptime.checked_sub(b.starttime)?;
    (b.finished == 1 && b.buildstatus == Some(0) && secs > 0).then_some(secs as f64)
}

/// Those of `names` that are packages in Nixpkgs, which makes them public.
fn public(names: &BTreeSet<String>, nixpkgs: &str, system: &str) -> Result<Vec<String>> {
    let list: Vec<_> = names
        .iter()
        .filter(|n| askable(n))
        .map(|n| format!("\"{n}\""))
        .collect();
    if list.is_empty() {
        return Ok(Vec::new());
    }
    let filter = format!("p: builtins.filter (n: p ? ${{n}}) [ {} ]", list.join(" "));
    let attr = format!("{nixpkgs}#legacyPackages.{system}");
    let text = run(
        nix().args(["eval", "--json", "--apply", &filter, "--", &attr]),
        b"",
    )?;
    serde_json::from_str(&text).context("parsing package names")
}

impl Answers {
    /// Times for `names` from earlier answers.
    pub fn saved(&self, names: &BTreeSet<String>, system: &str) -> Timings {
        Timings::from_samples(names.iter().filter_map(|n| {
            let answer = self.known.get(&format!("{system} {n}"))?;
            Some((n.as_str(), answer.secs?))
        }))
    }

    /// Times for `names`, asking Hydra about those without a recent answer.
    pub fn lookup(
        &mut self,
        names: &BTreeSet<String>,
        flake: &nix::Flake,
        system: &str,
        now: u64,
    ) -> Result<Timings> {
        let key = |n: &str| format!("{system} {n}");
        let fresh = |a: &Answer| now.saturating_sub(a.at) < KEEP_SECS;
        let new: BTreeSet<String> = names
            .iter()
            .filter(|n| !self.known.get(&key(n)).is_some_and(fresh))
            .cloned()
            .collect();
        if let Some(nixpkgs) = flake.nixpkgs.as_ref().filter(|_| !new.is_empty()) {
            let ask = public(&new, nixpkgs, system)?;
            // Remember which names are not Nixpkgs's, so as not to check again.
            for n in new.iter().filter(|n| !ask.contains(n)) {
                self.known.insert(
                    key(n),
                    Answer {
                        secs: None,
                        at: now,
                    },
                );
            }
            let ask = &ask[..ask.len().min(MAX_LOOKUPS)];
            for batch in ask.chunks(AT_ONCE) {
                let answers: Vec<_> = std::thread::scope(|s| {
                    let jobs: Vec<_> = batch
                        .iter()
                        .map(|n| (n, s.spawn(move || fetch(n, system))))
                        .collect();
                    jobs.into_iter()
                        .map(|(n, j)| (n, j.join().expect("lookup panicked")))
                        .collect()
                });
                for (n, a) in answers {
                    // No answer at all is worth another try next time.
                    if let Ok(text) = a {
                        self.known.insert(
                            key(n),
                            Answer {
                                secs: build_secs(&text),
                                at: now,
                            },
                        );
                    }
                }
            }
        }
        Ok(self.saved(names, system))
    }
}

fn fetch(name: &str, system: &str) -> Result<String> {
    let url = format!("https://hydra.nixos.org/job/nixpkgs/trunk/{name}.{system}/latest");
    let mut c = Command::new("curl");
    // A 404 is an answer: Hydra does not build it.
    c.args([
        "-sL",
        "--max-time",
        "10",
        "--max-filesize",
        "1000000",
        "-A",
        "kyubey",
    ])
    .args(["-H", "Accept: application/json", "--", &url]);
    run(&mut c, b"")
}
