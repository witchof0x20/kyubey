//! How long packages took to build, from the logs Nix keeps anyway.
use crate::exec::Remote;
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

/// Shorter builds mostly measure overhead.
const COMPARABLE_SECS: f64 = 5.0;
/// Cores a typical package keeps busy.
pub const TYPICAL_WIDTH: f64 = 4.0;

/// How much slower one core there is, given that builds take `ratio` times as
/// long there. Having fewer cores than packages can use explains part of it.
pub fn slowness(ratio: f64, cores_there: f64, cores_here: f64) -> f64 {
    let used = |cores: f64| cores.min(TYPICAL_WIDTH);
    (ratio * used(cores_there) / used(cores_here)).clamp(0.2, 5.0)
}

#[derive(Clone, Debug, Default)]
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

    /// Every build worth comparing in a host's own logs.
    pub fn of_host(host: &Remote) -> Self {
        // Nothing here is essential, so failing (stat differs on macOS) is fine.
        let text = host.pipe(
            "find /nix/var/log/nix/drvs -name '*.drv.bz2' -size +14c 2>/dev/null \
             | tr '\\n' '\\0' | xargs -0 -n 4000 stat -c '%W %Y %n' 2>/dev/null \
             | awk '$1 > 0 && $2 - $1 >= 5 && $2 - $1 <= 21600'",
            b"",
        );
        Self::from_listing(&text.unwrap_or_default())
    }

    /// Lines of "created written path", in seconds since 1970.
    pub fn from_listing(text: &str) -> Self {
        let samples = text.lines().filter_map(|l| {
            let mut f = l.splitn(3, ' ');
            let (start, end): (u64, u64) = (f.next()?.parse().ok()?, f.next()?.parse().ok()?);
            let file = f.next()?.rsplit('/').next()?;
            let name = file.strip_suffix(".drv.bz2")?.get(31..)?;
            let secs = end.checked_sub(start).filter(|_| start > 0)?;
            Some((package(name), secs as f64))
        });
        Self::from_samples(samples)
    }

    /// How much longer builds take there than here, going by packages that both
    /// have built.
    pub fn ratio_to(&self, here: &Self) -> Option<f64> {
        let ratios: Vec<f64> = self
            .0
            .iter()
            .filter_map(|(k, there)| Some((*there, here.secs(k)?)))
            .filter(|(there, here)| *there >= COMPARABLE_SECS && *here >= COMPARABLE_SECS)
            .map(|(there, here)| there / here)
            .collect();
        if ratios.len() < 3 {
            return None;
        }
        median(ratios)
    }

    /// Add packages we have no time for, from a place where builds take
    /// `ratio` times as long.
    pub fn fill_in(&mut self, other: &Self, ratio: f64) {
        for (k, secs) in &other.0 {
            self.0.entry(k.clone()).or_insert(secs / ratio);
        }
    }

    pub fn packages(&self) -> HashSet<String> {
        self.0.keys().cloned().collect()
    }

    /// Packages that took long enough to compare, longest first.
    pub fn longest(&self) -> Vec<&str> {
        let mut v: Vec<_> = self
            .0
            .iter()
            .filter(|(_, s)| **s >= COMPARABLE_SECS)
            .collect();
        v.sort_by(|a, b| b.1.total_cmp(a.1).then(a.0.cmp(b.0)));
        v.into_iter().map(|(k, _)| k.as_str()).collect()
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
