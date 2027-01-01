//! How long packages took to build, from the logs Nix keeps anyway.
use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

const LOGS: &str = "/nix/var/log/nix/drvs";
/// Builds of one package to consider, newest first.
const RECENT: usize = 9;
/// Rebuilding the same derivation overwrites its log but keeps the creation
/// date. Anything longer than this is taken to be such a leftover.
const MAX_SECS: f64 = 6.0 * 3600.0;
/// An empty bzip2 file. If that took long, it was overwritten too.
const EMPTY_LOG: u64 = 14;

/// A store name without its version, so that an update finds its predecessor.
pub fn package(name: &str) -> &str {
    let version = name
        .match_indices('-')
        .find(|(i, _)| name.as_bytes().get(i + 1).is_some_and(u8::is_ascii_digit));
    version.map_or(name, |(i, _)| &name[..i])
}

#[derive(Debug, Default)]
pub struct Timings(HashMap<String, f64>);

impl Timings {
    pub fn load(packages: &HashSet<String>) -> Self {
        Self::read(Path::new(LOGS), packages)
    }

    /// Nix creates a log when a build starts and last writes it at the end.
    /// Anything unreadable is skipped: this only improves estimates.
    pub fn read(dir: &Path, packages: &HashSet<String>) -> Self {
        let mut found: HashMap<String, Vec<(std::time::SystemTime, f64)>> = HashMap::new();
        let list = |p: &Path| std::fs::read_dir(p).into_iter().flatten().flatten();
        for log in list(dir).flat_map(|d| list(&d.path())) {
            let file = log.file_name();
            // The first two characters of the hash name the directory.
            let Some(name) = file
                .to_str()
                .and_then(|f| f.strip_suffix(".drv.bz2")?.get(31..))
            else {
                continue;
            };
            let Some(key) = packages.get(package(name)) else {
                continue;
            };
            let Ok(meta) = log.metadata() else { continue };
            if let (Ok(start), Ok(end)) = (meta.created(), meta.modified())
                && let Ok(took) = end.duration_since(start)
                && (meta.len() > EMPTY_LOG || took.as_secs() < 60)
            {
                found
                    .entry(key.clone())
                    .or_default()
                    .push((end, took.as_secs_f64()));
            }
        }
        Self(
            found
                .into_iter()
                .filter_map(|(k, mut v)| {
                    v.retain(|(_, s)| *s <= MAX_SECS);
                    v.sort_by_key(|(end, _)| std::cmp::Reverse(*end));
                    let recent = v.into_iter().take(RECENT).map(|(_, s)| s);
                    Some((k, median(recent.collect())?))
                })
                .collect(),
        )
    }

    pub fn from_samples<'a>(samples: impl IntoIterator<Item = (&'a str, f64)>) -> Self {
        let mut all: HashMap<String, Vec<f64>> = HashMap::new();
        for (k, s) in samples {
            all.entry(k.into()).or_default().push(s);
        }
        Self(
            all.into_iter()
                .filter_map(|(k, mut v)| {
                    v.retain(|s| *s <= MAX_SECS);
                    Some((k, median(v)?))
                })
                .collect(),
        )
    }

    pub fn secs(&self, package: &str) -> Option<f64> {
        self.0.get(package).copied()
    }
}

/// The lower of two middle values: leftovers are always too long, never short.
fn median(mut v: Vec<f64>) -> Option<f64> {
    v.sort_by(f64::total_cmp);
    v.get(v.len().checked_sub(1)? / 2).copied()
}
