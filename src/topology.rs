//! Which hosts can reach which, and how fast, per network we were on.
use crate::{
    exec::{Endpoint, Remote, Session, endpoint},
    gather,
    hosts::HostsFile,
    nix, receive,
    run::shell_quote,
    state::Network,
    types::{CacheUrl, HostName, SshDest},
    ui::{Event, Watch},
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Topology {
    /// Keyed by `Network::key`.
    pub networks: BTreeMap<String, Scan>,
}

/// What we know about the current network.
pub struct Found {
    pub scan: Scan,
    /// Measured on this very access point or gateway, rather than on another
    /// access point of the same Wi-Fi network.
    pub exact: bool,
}

impl Topology {
    pub fn save(&mut self, net: &Network, scan: Scan) {
        self.networks.insert(net.key(), scan);
    }

    /// The most specific scan for `net`. Speeds it lacks are filled in from
    /// other access points with the same SSID, newest first.
    pub fn find(&self, net: &Network) -> Option<Found> {
        let key = net.key();
        let exact = self.networks.get(&key);
        let mut others: Vec<&Scan> = Vec::new();
        if let Some(ssid) = &net.ssid {
            // Earlier versions keyed scans by SSID alone, or by gateway.
            let old = [Some(format!("wifi {ssid}")), net.gateway.clone()];
            others = self
                .networks
                .iter()
                .filter(|(k, s)| {
                    **k != key
                        && (s.ssid.as_ref() == Some(ssid) || old.contains(&Some((*k).clone())))
                })
                .map(|(_, s)| s)
                .collect();
            others.sort_by_key(|s| std::cmp::Reverse(s.scanned_at));
        }
        let mut found = exact.into_iter().chain(others);
        let mut scan = found.next()?.clone();
        for other in found {
            for (n, bps) in &other.cache_bps {
                scan.cache_bps.entry(n.clone()).or_insert(*bps);
            }
            for (n, bps) in &other.unpack_bps {
                scan.unpack_bps.entry(n.clone()).or_insert(*bps);
            }
            for (n, r) in &mut scan.reached {
                if let Some(o) = other.reached.get(n).filter(|o| o.via == r.via) {
                    r.up_bps = r.up_bps.or(o.up_bps);
                    r.down_bps = r.down_bps.or(o.down_bps);
                }
            }
        }
        Some(Found {
            scan,
            exact: exact.is_some(),
        })
    }
}

impl Scan {
    pub fn measured_on(&mut self, net: &Network) {
        self.ssid = net.ssid.clone();
        self.bssid = net.bssid.clone();
        self.gateway = net.gateway.clone();
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scan {
    pub scanned_at: u64,
    #[serde(default)]
    pub ssid: Option<String>,
    #[serde(default)]
    pub bssid: Option<String>,
    #[serde(default)]
    pub gateway: Option<String>,
    /// Hosts this machine reached.
    pub reached: BTreeMap<HostName, Reach>,
    /// How fast each host downloads from a binary cache.
    #[serde(default)]
    pub cache_bps: BTreeMap<HostName, f64>,
    /// How fast each one unpacks what it downloads.
    #[serde(default)]
    pub unpack_bps: BTreeMap<HostName, f64>,
    /// from -> to
    pub links: BTreeMap<HostName, BTreeMap<HostName, Link>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reach {
    pub via: SshDest,
    pub up_bps: Option<f64>,
    pub down_bps: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Link {
    /// ssh answered with the target's own host key.
    Direct,
    /// Something answered, but we could not learn the target's key to compare.
    Unverified,
    /// A different machine answered at that address.
    Mismatch,
    None,
}

#[derive(Debug)]
pub struct Peers {
    pub own_keys: Vec<String>,
    pub peers: Vec<Option<String>>,
}

/// Output of `peer_script`: `self KEY`*, then one `peer N KEY|-` each, then `end`.
pub fn parse_peers(text: &str, count: usize) -> Result<Peers> {
    let body = text.strip_suffix("end\n").context("incomplete peer scan")?;
    let key_ok = |k: &str| {
        !k.is_empty()
            && k.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"+/=".contains(&b))
    };
    let mut own_keys = Vec::new();
    let mut found: Vec<Option<Option<String>>> = vec![None; count];
    for line in body.lines() {
        match line.split(' ').collect::<Vec<_>>()[..] {
            ["self", k] if key_ok(k) => own_keys.push(k.into()),
            ["peer", i, k] if k == "-" || key_ok(k) => {
                let i: usize = i.parse().context("peer index")?;
                let slot = found.get_mut(i).context("peer index out of range")?;
                if slot.replace((k != "-").then(|| k.into())).is_some() {
                    bail!("peer {i} reported twice");
                }
            }
            _ => bail!("malformed peer line {line:?}"),
        }
    }
    let peers = found
        .into_iter()
        .collect::<Option<_>>()
        .context("peer scan is missing hosts")?;
    Ok(Peers { own_keys, peers })
}

/// Asks for ssh host keys only; never logs in to a peer. Every interpolated
/// value is an `Address` or a number.
fn peer_script(own_port: u16, peers: &[Option<Endpoint>]) -> String {
    let mut s = String::from(
        r#"PATH="$PATH:/run/current-system/sw/bin:/usr/bin:/bin"
key() { ssh-keyscan -T 4 -t ed25519 -p "$1" "$2" 2>/dev/null | awk '$2=="ssh-ed25519"{print $3; exit}'; }
me() { k=$(key "$1" 127.0.0.1); [ -n "$k" ] && echo "self $k"; }
# An overlay network may still be setting up its first connection: try twice.
peer() { k=$(key "$2" "$3"); [ -n "$k" ] || k=$(key "$2" "$3"); echo "peer $1 ${k:--}"; }
me 22
"#,
    );
    if own_port != 22 {
        s += &format!("me {own_port}\n");
    }
    for (i, p) in peers.iter().enumerate() {
        match p {
            Some(e) => s += &format!("peer {i} {} {} &\n", e.port, e.address),
            None => s += &format!("echo 'peer {i} -'\n"),
        }
    }
    s + "wait\necho end\n"
}

pub fn scan(
    session: &Session,
    hosts: &HostsFile,
    speed: bool,
    now: u64,
    net: &Network,
    watch: &dyn Watch,
) -> Scan {
    let remotes = session.connect_all(hosts, |n, r| {
        watch.event(
            n,
            match r {
                Ok(Remote::Ssh { dest, .. }) => Event::Connected {
                    via: dest.to_string(),
                },
                Ok(Remote::Local) => return,
                Err(e) => Event::Unreachable { why: last_line(e) },
            },
        );
    });
    // One row per address, since a host may have a LAN and an overlay name.
    let targets: Vec<(HostName, Option<Endpoint>)> = hosts
        .hosts
        .iter()
        .flat_map(|(n, h)| h.ssh.iter().map(move |d| (n.clone(), d)))
        .map(|(n, d)| (n, endpoint(d).ok().filter(|e| !e.jumped)))
        .collect();
    let endpoints: Vec<_> = targets.iter().map(|t| t.1.clone()).collect();

    let answers: BTreeMap<HostName, Peers> = std::thread::scope(|s| {
        let jobs: Vec<_> = remotes
            .iter()
            .filter_map(|(n, r)| Some((n, r.as_ref().ok()?)))
            .map(|(n, r)| {
                let endpoints = &endpoints;
                (
                    n,
                    s.spawn(move || -> Result<Peers> {
                        let Remote::Ssh { dest, .. } = r else {
                            bail!("not an ssh host")
                        };
                        let port = endpoint(dest)?.port;
                        parse_peers(&r.script(&peer_script(port, endpoints))?, endpoints.len())
                    }),
                )
            })
            .collect();
        jobs.into_iter()
            .filter_map(|(n, j)| match j.join().expect("peer scan panicked") {
                Ok(p) => Some((n.clone(), p)),
                Err(e) => {
                    watch.event(
                        n,
                        Event::Note(format!("could not ask what it reaches: {e:#}")),
                    );
                    None
                }
            })
            .collect()
    });

    let mut links = BTreeMap::new();
    for (from, ans) in &answers {
        let row: &mut BTreeMap<HostName, Link> = links.entry(from.clone()).or_default();
        for ((to, _), key) in targets.iter().zip(&ans.peers) {
            if to == from {
                continue;
            }
            let own = answers
                .get(to)
                .map(|a| &a.own_keys)
                .filter(|k| !k.is_empty());
            let link = match (key, own) {
                (None, _) => Link::None,
                (Some(_), None) => Link::Unverified,
                (Some(k), Some(own)) if own.contains(k) => Link::Direct,
                _ => Link::Mismatch,
            };
            let best = row.entry(to.clone()).or_insert(Link::None);
            let strength = |l: Link| match l {
                Link::Direct => 3,
                Link::Unverified => 2,
                Link::Mismatch => 1,
                Link::None => 0,
            };
            if strength(link) > strength(*best) {
                *best = link;
            }
        }
    }

    for (n, row) in &links {
        let others = row.keys().filter(|h| answers.contains_key(*h)).count();
        let reached = row.values().filter(|l| **l == Link::Direct).count();
        watch.event(
            n,
            Event::Peers {
                reached,
                of: others,
            },
        );
    }

    let unpack_bps = unpack_speeds(session, &remotes, watch);
    let cache_bps = if speed {
        cache_speeds(session, &remotes, watch)
    } else {
        BTreeMap::new()
    };

    // One host at a time: parallel transfers would compete for our own uplink.
    let mut reached = BTreeMap::new();
    for (n, r) in &remotes {
        let Ok(r @ Remote::Ssh { dest, .. }) = r else {
            continue;
        };
        let measure = |up| {
            if !speed {
                return None;
            }
            let bps = r.throughput(up, &|done, total| {
                watch.event(n, Event::Transfer { up, done, total });
            });
            let bps = bps
                .map_err(|e| watch.event(n, Event::Note(format!("speed test failed: {e:#}"))))
                .ok();
            watch.event(n, Event::Speed { up, bps });
            bps
        };
        reached.insert(
            n.clone(),
            Reach {
                via: dest.clone(),
                up_bps: measure(true),
                down_bps: measure(false),
            },
        );
        watch.event(n, Event::Done);
    }
    Scan {
        scanned_at: now,
        ssid: net.ssid.clone(),
        bssid: net.bssid.clone(),
        gateway: net.gateway.clone(),
        cache_bps,
        unpack_bps,
        reached,
        links,
    }
}

fn last_line(e: &anyhow::Error) -> String {
    format!("{e:#}")
        .lines()
        .last()
        .unwrap_or_default()
        .to_string()
}

/// From each host's own records, so this transfers next to nothing.
fn unpack_speeds(
    session: &Session,
    remotes: &BTreeMap<HostName, Result<Remote>>,
    watch: &dyn Watch,
) -> BTreeMap<HostName, f64> {
    let others = remotes
        .iter()
        .filter_map(|(n, r)| Some((n, r.as_ref().ok()?)));
    std::thread::scope(|s| {
        let jobs: Vec<_> = others
            .chain([(session.local_name(), &Remote::Local)])
            .map(|(n, r)| {
                let job = s.spawn(move || {
                    let bps = receive::speed(&r.pipe(receive::SCRIPT, b"").ok()?)?;
                    watch.event(n, Event::Unpack { bps });
                    Some(bps)
                });
                (n, job)
            })
            .collect();
        jobs.into_iter()
            .filter_map(|(n, j)| Some((n.clone(), j.join().expect("reading records panicked")?)))
            .collect()
    })
}

/// Downloads part of one large file from the public cache on every host.
fn cache_speeds(
    session: &Session,
    remotes: &BTreeMap<HostName, Result<Remote>>,
    watch: &dyn Watch,
) -> BTreeMap<HostName, f64> {
    let url = match test_file() {
        Ok(u) => u,
        Err(e) => {
            watch.event(
                session.local_name(),
                Event::Note(format!("not measuring cache speed: {e:#}")),
            );
            return BTreeMap::new();
        }
    };
    // curl reports the speed even when the time limit stops it.
    let command = format!(
        "curl -s -o /dev/null --max-time 5 -w '%{{http_code}} %{{speed_download}}' {} || true",
        shell_quote(&url)
    );
    let measure = |r: &Remote| -> Option<f64> {
        let out = r.pipe(&command, b"").ok()?;
        let (code, bps) = out.trim().split_once(' ')?;
        let bps: f64 = bps.parse().ok()?;
        (code == "200" && bps.is_finite() && bps > 0.0).then_some(bps)
    };
    let local = (session.local_name(), &Remote::Local);
    let all = remotes
        .iter()
        .filter_map(|(n, r)| Some((n, r.as_ref().ok()?)));
    std::thread::scope(|s| {
        let jobs: Vec<_> = all
            .chain([local])
            .map(|(n, r)| {
                let measure = &measure;
                let job = s.spawn(move || {
                    let bps = measure(r)?;
                    watch.event(n, Event::Cache { bps });
                    Some(bps)
                });
                (n, job)
            })
            .collect();
        jobs.into_iter()
            .filter_map(|(n, j)| Some((n.clone(), j.join().expect("speed test panicked")?)))
            .collect()
    })
}

/// A file of at least 20 MB, taken from what this system already uses.
fn test_file() -> Result<String> {
    let system = std::fs::canonicalize("/run/current-system/sw").context("finding a test file")?;
    let system = system.to_str().context("odd system path")?.to_string();
    let big: std::collections::BTreeSet<_> = nix::local_closure([&system.try_into()?])?
        .into_values()
        .filter(|i| (100_000_000..1_000_000_000).contains(&i.nar_size))
        .map(|i| i.path)
        .take(16)
        .collect();
    let cache: CacheUrl = gather::PUBLIC_CACHE.to_string().try_into()?;
    nix::cache_infos(&Remote::Local, &big, &cache)?
        .into_values()
        .find(|i| i.download_size > 20_000_000 && !i.url.is_empty())
        .map(|i| format!("{cache}/{}", i.url))
        .context("no large cached file to test with")
}
