//! How fast a machine takes in store paths, going by its own records.
//!
//! A server may have a very fast link and still unpack at a few MB/s.

/// Prints "second bytes paths" for what the running system got from the public
/// cache. Nix's JSON has its keys in alphabetical order, so within each path
/// the size comes first, then the time, then the signatures.
pub const SCRIPT: &str = r#"nix --extra-experimental-features nix-command path-info --json -r /run/current-system 2>/dev/null | tr ',' '\n' | awk '
/"narSize":/ { n = $0; gsub(/[^0-9]/, "", n) }
/"registrationTime":/ { t = $0; gsub(/[^0-9]/, "", t) }
/cache\.nixos\.org-1:/ { if (t != "") { b[t] += n; c[t]++; t = "" } }
END { for (k in b) printf "%d %.0f %d\n", k, b[k], c[k] }'"#;

/// A longer pause was spent waiting for something else.
const GAP_SECS: u64 = 30;
/// Less than this says little.
const MIN_BYTES: f64 = 200e6;
const MIN_SECS: u64 = 5;

/// Unpacked bytes per second while downloads were arriving.
pub fn speed(records: &str) -> Option<f64> {
    let mut all: Vec<(u64, f64)> = records
        .lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            Some((f.next()?.parse().ok()?, f.next()?.parse().ok()?))
        })
        .collect();
    all.sort_by_key(|(t, _)| *t);
    let stretches = all.chunk_by(|a, b| b.0 - a.0 <= GAP_SECS).map(|c| {
        let secs = c[c.len() - 1].0 - c[0].0;
        (secs, c.iter().map(|(_, bytes)| bytes).sum::<f64>())
    });
    let (secs, bytes) = stretches
        .filter(|(secs, bytes)| *secs >= MIN_SECS && *bytes >= MIN_BYTES)
        .fold((0, 0.0), |(s, b), (secs, bytes)| (s + secs, b + bytes));
    (secs > 0).then_some(bytes / secs as f64)
}

/// What to expect of a machine: what its records say, unless they only show how
/// slow its connection was.
pub fn expect(recorded: Option<f64>, cache_bps: Option<f64>, cpus: u32) -> f64 {
    const COMPRESSION: f64 = 3.0;
    let by_link = |r: f64| cache_bps.is_some_and(|c| r / COMPRESSION > c / 2.0);
    recorded.filter(|r| !by_link(*r)).unwrap_or(guess(cpus))
}

/// Assumed for a machine whose records say nothing.
const UNKNOWN_PER_CORE: f64 = 20e6;

pub fn guess(cpus: u32) -> f64 {
    (UNKNOWN_PER_CORE * f64::from(cpus)).min(200e6)
}

/// Seconds to get cached paths: downloading or unpacking, whichever is slower.
pub fn secs(download: u64, unpacked: u64, link_bps: f64, unpack_bps: f64) -> f64 {
    (download as f64 / link_bps.max(1.0)).max(unpacked as f64 / unpack_bps.max(1.0))
}

/// Blend in what a delivery showed.
pub fn learn(known: Option<f64>, unpacked: u64, secs: f64) -> Option<f64> {
    if (unpacked as f64) < MIN_BYTES || secs < MIN_SECS as f64 {
        return known;
    }
    let seen = unpacked as f64 / secs;
    Some(known.map_or(seen, |k| (k + seen) / 2.0))
}
