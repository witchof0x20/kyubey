//! Moving store paths, and how long that takes.
//!
//! Nix's own copy commands wait for an answer after every path. With a round
//! trip of 150 ms, the 20 000 small files that describe a system take an hour
//! however fast the link is. `nix-store --export | nix-store --import` sends
//! them as one stream instead.
use crate::{
    exec::{KEEPALIVE, Remote, pipeline},
    nix,
    types::{CacheUrl, StorePath},
};
use anyhow::{Context, Result};
use std::collections::BTreeSet;

/// A connection as seen from one end.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Link {
    /// Bytes per second in the direction of the transfer, if measured.
    pub bps: Option<f64>,
    /// Round trip in seconds, if measured.
    pub rtt: Option<f64>,
}

/// Assumed for what has never been measured.
pub const UNKNOWN_BPS: f64 = 1e6;
const UNKNOWN_RTT: f64 = 0.1;
/// Registering a path in the receiving store.
const IMPORT_SECS: f64 = 0.002;
/// Round trips to set up ssh and ask what is missing.
const SETUP_TRIPS: f64 = 6.0;
/// Round trips Nix's copy protocol spends on each path. Measured.
const TRIPS_PER_PATH: f64 = 2.2;

impl Link {
    fn raw_secs(&self, bytes: f64) -> f64 {
        bytes / self.bps.unwrap_or(UNKNOWN_BPS).max(1.0)
    }
    fn trips(&self, n: f64) -> f64 {
        n * self.rtt.unwrap_or(UNKNOWN_RTT)
    }
    /// As kyubey sends: one stream.
    pub fn stream_secs(&self, paths: usize, bytes: u64) -> f64 {
        if paths == 0 {
            return 0.0;
        }
        self.trips(SETUP_TRIPS) + self.raw_secs(bytes as f64) + paths as f64 * IMPORT_SECS
    }
    /// As the Nix daemon sends to a builder: path by path.
    pub fn stepwise_secs(&self, paths: usize, bytes: f64) -> f64 {
        if paths == 0 {
            return 0.0;
        }
        self.trips(SETUP_TRIPS + paths as f64 * TRIPS_PER_PATH) + self.raw_secs(bytes)
    }
    /// What one more path in a stream costs.
    pub fn path_secs(&self, bytes: u64) -> f64 {
        self.raw_secs(bytes as f64) + IMPORT_SECS
    }
}

/// An import reads one export, and command lines have a length limit.
const PER_STREAM: usize = 800;

/// What `to` still lacks of `paths` and all they need, dependencies first.
/// What `to`'s own caches have, it downloads itself if `caches` is given.
fn outstanding(
    from: &Remote,
    to: &Remote,
    paths: &[&StorePath],
    caches: Option<&[CacheUrl]>,
) -> Result<Vec<StorePath>> {
    let mut closure = nix::closure_on(from, paths)?;
    let mut missing = nix::missing(to, &closure)?;
    // Build plans are never in a cache.
    let mut ask: BTreeSet<StorePath> = missing.iter().filter(|p| !p.is_drv()).cloned().collect();
    let mut cached = BTreeSet::new();
    for cache in caches.unwrap_or_default() {
        if ask.is_empty() {
            break;
        }
        let public = cache.as_str() == crate::gather::PUBLIC_CACHE;
        let asker = if public { &Remote::Local } else { to };
        for p in nix::cache_infos(asker, &ask, cache)
            .unwrap_or_default()
            .into_keys()
        {
            ask.remove(&p);
            cached.insert(p);
        }
    }
    if !cached.is_empty() {
        eprintln!("  {} paths come from a cache instead", cached.len());
        // Whatever this leaves out is sent after all.
        let _ = nix::substitute(to, &cached);
        missing = nix::missing(to, &closure)?;
    }
    closure.retain(|p| missing.contains(p));
    Ok(closure)
}

pub struct Options<'a> {
    pub compress: bool,
    /// The receiver's caches, if it should prefer them.
    pub caches: Option<&'a [CacheUrl]>,
    /// For trying a direct connection between two other hosts: a private
    /// directory for a socket.
    pub direct: Option<&'a std::path::Path>,
}

/// Make `paths` and all they need valid on `to`.
pub fn copy(from: &Remote, to: &Remote, paths: &[&StorePath], how: &Options) -> Result<()> {
    let todo = outstanding(from, to, paths, how.caches)?;
    let todo: Vec<&StorePath> = todo.iter().collect();
    let mut direct = how.direct;
    for (i, chunk) in todo.chunks(PER_STREAM).enumerate() {
        if todo.len() > PER_STREAM {
            eprintln!("  {} of {} paths", i * PER_STREAM, todo.len());
        }
        if let (Some(dir), Remote::Ssh { dest: f, .. }, Remote::Ssh { dest: t, .. }) =
            (direct, from, to)
        {
            match crate::direct::copy(dir, f, t, chunk) {
                Ok(()) => continue,
                Err(e) => {
                    eprintln!("{f} cannot send to {t} directly, so it goes through here: {e:#}");
                    direct = None;
                }
            }
        }
        let streamed = pipeline(
            &mut from.streaming(&nix::export_command(chunk), how.compress),
            &mut to.streaming("nix-store --import >/dev/null", how.compress),
        );
        if let Err(e) = streamed {
            if !(from.alive() && to.alive()) {
                return Err(e);
            }
            eprintln!("{e:#}; trying Nix's own way, which is slower");
            return copy_stepwise(from, to, paths, how.caches.is_some());
        }
    }
    Ok(())
}

/// Nix's own way, for hosts where our user may not import unsigned paths.
fn copy_stepwise(from: &Remote, to: &Remote, paths: &[&StorePath], use_cache: bool) -> Result<()> {
    let mut c = nix::nix();
    c.args(["copy", "--no-check-sigs"]);
    c.args(use_cache.then_some("--substitute-on-destination"));
    for (flag, r) in [("--from", from), ("--to", to)] {
        if let Remote::Ssh { dest, .. } = r {
            c.args([flag, &format!("ssh://{dest}")]);
        }
    }
    c.args(paths.iter().map(|p| p.as_str()));
    c.env(
        "NIX_SSHOPTS",
        format!("-T -o BatchMode=yes {}", KEEPALIVE.join(" ")),
    );
    crate::run::visible(&mut c).context("copying path by path")
}
