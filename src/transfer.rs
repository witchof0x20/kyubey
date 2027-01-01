//! Moving store paths, and how long that takes.
//!
//! Nix's own copy commands wait for an answer after every path. With a round
//! trip of 150 ms, the 20 000 small files that describe a system take an hour
//! however fast the link is. `nix-store --export | nix-store --import` sends
//! them as one stream instead.
use crate::{
    exec::{KEEPALIVE, Remote, pipeline},
    nix, receive,
    run::shell_quote,
    types::{CacheUrl, StorePath},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, Write},
    process::{Child, Stdio},
    sync::mpsc::{RecvTimeoutError, Sender, channel},
    time::{Duration, Instant},
};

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

/// The receiving end of a stream.
pub const IMPORT: &str = "nix-store --import >/dev/null";

/// What has to happen to get some paths to a host.
struct Survey {
    /// Everything, dependencies first.
    closure: Vec<StorePath>,
    /// What the receiver gets from its own caches, and its unpacked size.
    cached: BTreeSet<StorePath>,
    cached_bytes: (u64, u64),
    /// What has to be sent.
    send: Vec<StorePath>,
}

fn survey(
    from: &Remote,
    to: &Remote,
    paths: &[&StorePath],
    caches: Option<&[CacheUrl]>,
) -> Result<Survey> {
    let closure = nix::closure_on(from, paths)?;
    let missing = nix::missing(to, &closure)?;
    // Build plans are never in a cache.
    let mut ask: BTreeSet<StorePath> = missing.iter().filter(|p| !p.is_drv()).cloned().collect();
    let mut cached = BTreeSet::new();
    let (mut download, mut unpacked) = (0, 0);
    for cache in caches.unwrap_or_default() {
        if ask.is_empty() {
            break;
        }
        let public = cache.as_str() == crate::gather::PUBLIC_CACHE;
        let asker = if public { &Remote::Local } else { to };
        for (p, i) in nix::cache_infos(asker, &ask, cache).unwrap_or_default() {
            download += i.download_size;
            unpacked += i.nar_size;
            ask.remove(&p);
            cached.insert(p);
        }
    }
    let send = closure
        .iter()
        .filter(|p| missing.contains(p) && !cached.contains(p))
        .cloned();
    Ok(Survey {
        send: send.collect(),
        closure,
        cached,
        cached_bytes: (download, unpacked),
    })
}

pub struct Options<'a> {
    pub compress: bool,
    /// The receiver's caches, if it should prefer them.
    pub caches: Option<&'a [CacheUrl]>,
    /// For trying a direct connection between two other hosts: a private
    /// directory for a socket.
    pub direct: Option<&'a std::path::Path>,
    /// From sender to receiver, if known.
    pub link_bps: Option<f64>,
    /// How fast the receiver unpacks, if known.
    pub unpack_bps: Option<f64>,
}

/// Seconds a delivery's parts take by themselves.
#[derive(Clone, Copy, Debug)]
pub struct Parts {
    /// The receiver downloading from its caches.
    pub cached: f64,
    /// Sending the rest to it.
    pub sent: f64,
    /// Unpacking what was sent.
    pub unpack: f64,
}

/// Overlapping takes some setting up.
const WORTH_SECS: f64 = 10.0;

pub fn worth_overlapping(p: &Parts) -> bool {
    p.cached > WORTH_SECS && p.sent > WORTH_SECS
}

pub fn delivery_secs(p: &Parts) -> f64 {
    if worth_overlapping(p) {
        p.cached.max(p.sent) + p.unpack
    } else {
        // Unpacking a stream happens while it arrives.
        p.cached + p.sent.max(p.unpack)
    }
}

/// What a delivery turned out to involve.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Delivered {
    pub cached_paths: usize,
    /// Unpacked.
    pub cached_bytes: u64,
    pub cached_secs: f64,
    pub sent_paths: usize,
    pub sent_bytes: u64,
    pub sent_secs: f64,
    /// Both happened at once.
    pub overlapped: bool,
}

/// Keeps a private directory on the other host for as long as it hears from
/// us. Argument: seconds of silence it tolerates.
pub const PARKING: &str = r#"umask 077
d=$(mktemp -d "${KYUBEY_PARK:-/var/tmp}/kyubey.XXXXXX") || exit 1
trap 'rm -rf "$d"' EXIT
trap 'exit 1' HUP INT TERM
echo "$d"
while read -r -t "$1" _; do :; done
"#;

struct Parking {
    place: String,
    holder: Child,
    /// Dropping this ends the signs of life, and with them the directory.
    alive: Option<Sender<()>>,
}

impl Parking {
    fn new(on: &Remote) -> Result<Self> {
        let command = format!("exec bash -c {} kyubey 60", shell_quote(PARKING));
        let mut holder = on
            .streaming(&command, false)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("starting ssh")?;
        let mut stdin = holder.stdin.take().expect("stdin is piped");
        let mut line = String::new();
        BufReader::new(holder.stdout.take().expect("stdout is piped")).read_line(&mut line)?;
        let (alive, gone) = channel::<()>();
        std::thread::spawn(move || {
            while gone.recv_timeout(Duration::from_secs(15)) == Err(RecvTimeoutError::Timeout) {
                if stdin.write_all(b"\n").is_err() {
                    break;
                }
            }
        });
        let parking = Self {
            place: line.trim().into(),
            holder,
            alive: Some(alive),
        };
        let name = parking.place.strip_prefix("/var/tmp/kyubey.");
        if !name.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_alphanumeric())) {
            bail!("no temporary directory on the other side");
        }
        Ok(parking)
    }
}

impl Drop for Parking {
    fn drop(&mut self) {
        drop(self.alive.take());
        // Cleaning up over there is quick; if we are cut off it happens anyway.
        let _ = self.holder.wait();
    }
}

/// Make `paths` and all they need valid on `to`.
pub fn copy(from: &Remote, to: &Remote, paths: &[&StorePath], how: &Options) -> Result<Delivered> {
    let plan = survey(from, to, paths, how.caches)?;
    let mut done = Delivered {
        cached_paths: plan.cached.len(),
        cached_bytes: plan.cached_bytes.1,
        ..Delivered::default()
    };
    if !plan.cached.is_empty() {
        eprintln!("  {} paths come from a cache instead", plan.cached.len());
        // At the same time only if that is two different links.
        if let Remote::Ssh { .. } = to
            && !plan.send.is_empty()
        {
            let send: Vec<_> = plan.send.iter().collect();
            done.sent_bytes = nix::total_size(from, &send)?;
            let unpack = how.unpack_bps.unwrap_or(receive::guess(2));
            let (download, unpacked) = plan.cached_bytes;
            let parts = Parts {
                cached: receive::secs(download, unpacked, f64::MAX, unpack),
                sent: done.sent_bytes as f64 / how.link_bps.unwrap_or(UNKNOWN_BPS),
                unpack: done.sent_bytes as f64 / unpack,
            };
            if worth_overlapping(&parts) {
                return overlap(from, to, &plan, how, done);
            }
        }
        let clock = Instant::now();
        // Whatever this leaves out is sent after all.
        if let Err(e) = nix::substitute(to, &plan.cached)
            && !to.alive()
        {
            return Err(e);
        }
        done.cached_secs = clock.elapsed().as_secs_f64();
    }
    let missing = nix::missing(to, &plan.closure)?;
    let todo: Vec<&StorePath> = plan
        .closure
        .iter()
        .filter(|p| missing.contains(p))
        .collect();
    let clock = Instant::now();
    if let Err(e) = send(from, to, &todo, how, |_| IMPORT.into()) {
        if !(from.alive() && to.alive()) {
            return Err(e);
        }
        eprintln!("{e:#}; trying Nix's own way, which is slower");
        copy_stepwise(from, to, paths, how.caches.is_some())?;
    }
    done.sent_paths = todo.len();
    done.sent_secs = clock.elapsed().as_secs_f64();
    Ok(done)
}

/// Stream `todo` in batches, each into the command `sink` gives for it.
fn send(
    from: &Remote,
    to: &Remote,
    todo: &[&StorePath],
    how: &Options,
    sink: impl Fn(usize) -> String,
) -> Result<()> {
    let mut direct = how.direct;
    for (i, chunk) in todo.chunks(PER_STREAM).enumerate() {
        if todo.len() > PER_STREAM {
            eprintln!("  {} of {} paths", i * PER_STREAM, todo.len());
        }
        let sink = sink(i);
        if let (Some(dir), Remote::Ssh { dest: f, .. }, Remote::Ssh { dest: t, .. }) =
            (direct, from, to)
        {
            match crate::direct::copy(dir, f, t, chunk, &sink) {
                Ok(()) => continue,
                Err(e) => {
                    eprintln!("{f} cannot send to {t} directly, so it goes through here: {e:#}");
                    direct = None;
                }
            }
        }
        pipeline(
            &mut from.streaming(&nix::export_command(chunk), how.compress),
            &mut to.streaming(&sink, how.compress),
        )?;
    }
    Ok(())
}

/// The receiver downloads while we send. What we send mostly refers to what it
/// downloads, so it can only be imported afterwards, and waits in files.
fn overlap(
    from: &Remote,
    to: &Remote,
    plan: &Survey,
    how: &Options,
    mut done: Delivered,
) -> Result<Delivered> {
    eprintln!("  sending the other {} meanwhile", plan.send.len());
    let parking = Parking::new(to)?;
    let place = &parking.place;
    let todo: Vec<&StorePath> = plan.send.iter().collect();
    let (sent, cached) = std::thread::scope(|s| {
        let cached = s.spawn(|| {
            let clock = Instant::now();
            (
                nix::substitute(to, &plan.cached),
                clock.elapsed().as_secs_f64(),
            )
        });
        let clock = Instant::now();
        let sent = send(from, to, &todo, how, |i| format!("cat > {place}/{i}"));
        let sent = sent.map(|()| clock.elapsed().as_secs_f64());
        (sent, cached.join().expect("downloading panicked"))
    });
    done.sent_secs = sent?;
    if let (Err(e), _) = &cached
        && !to.alive()
    {
        bail!("{e:#}");
    }
    done.cached_secs = cached.1;
    // What the caches did not have after all has to come first.
    let missing = nix::missing(to, &plan.cached)?;
    let late: Vec<&StorePath> = plan
        .closure
        .iter()
        .filter(|p| missing.contains(p))
        .collect();
    send(from, to, &late, how, |_| IMPORT.into())?;
    let batches: Vec<String> = (0..todo.len().div_ceil(PER_STREAM))
        .map(|i| format!("{place}/{i}"))
        .collect();
    let import = format!(
        "for f in {}; do nix-store --import < $f >/dev/null || exit 1; rm $f; done",
        batches.join(" ")
    );
    to.patient("import", &import, b"")?;
    done.sent_paths = todo.len();
    done.overlapped = true;
    Ok(done)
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
