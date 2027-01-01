//! Works out what each host would have to build, fetch and receive.
use crate::{
    drv::Drv,
    exec::Remote,
    machines::Req,
    nix::{self, Flake, PathInfo, Target},
    plan::{BIG_PARALLEL_CORE_SECS, HEAVY_CORE_SECS, TRIVIAL_SECS, UNKNOWN_BPS, Work},
    probe::Probe,
    reuse::{Node, cache_wins, pick},
    types::{CacheUrl, StorePath},
};
use anyhow::{Context, Result, anyhow};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Everything needed to build `root`, as it stands in the local store.
pub struct Closure(BTreeMap<StorePath, PathInfo>);

impl Closure {
    pub fn infos(&self) -> impl Iterator<Item = &PathInfo> {
        self.0.values()
    }

    pub fn load(root: &StorePath) -> Result<Self> {
        Ok(Self(nix::path_infos(&nix::closure(root)?)?))
    }
}

/// The part of the build graph that some host would have to build.
pub struct Graph {
    root: StorePath,
    /// Derivations with an output that some host lacks and none of its caches has.
    uncached: HashMap<StorePath, Drv>,
    /// What each cache has of the outputs some host lacks, with download sizes.
    cached: HashMap<CacheUrl, HashMap<StorePath, u64>>,
    /// Each host's caches, best first.
    caches: Vec<Vec<CacheUrl>>,
    /// derivation -> output name -> path, for everything visited.
    outputs: HashMap<StorePath, BTreeMap<String, StorePath>>,
    /// For each host, in the order given to `load`, the outputs it lacks.
    missing: Vec<Result<HashSet<StorePath>>>,
}

impl Graph {
    /// Walks one dependency level at a time, so each level costs one batched
    /// query per host and cache. Only follows what some host lacks: walking as
    /// if nothing were present would descend into the whole bootstrap chain.
    pub fn load(
        target: &Target,
        hosts: &[(&Remote, &[CacheUrl])],
        able: impl Fn(usize, &Req) -> bool,
    ) -> Result<Self> {
        let root = &target.drv_path;
        let mut g = Self {
            root: root.clone(),
            uncached: HashMap::new(),
            cached: HashMap::new(),
            caches: hosts.iter().map(|h| h.1.to_vec()).collect(),
            outputs: HashMap::new(),
            missing: hosts.iter().map(|_| Ok(HashSet::new())).collect(),
        };
        let mut seen: HashSet<(StorePath, String)> = HashSet::new();
        let mut parsed: HashMap<StorePath, Drv> = HashMap::new();
        let first = read_drv(root)?;
        let mut level: Vec<_> = target
            .outputs
            .keys()
            .map(|o| (root.clone(), o.clone()))
            .collect();
        parsed.insert(root.clone(), first);
        while !level.is_empty() {
            let mut wanted = Vec::new();
            for (d, o) in std::mem::take(&mut level) {
                if !seen.insert((d.clone(), o.clone())) {
                    continue;
                }
                if !g.outputs.contains_key(&d) {
                    if !parsed.contains_key(&d) {
                        parsed.insert(d.clone(), read_drv(&d)?);
                    }
                    let outs = parsed[&d].outputs.iter();
                    g.outputs.insert(
                        d.clone(),
                        outs.map(|(k, v)| (k.clone(), v.path.clone())).collect(),
                    );
                }
                let out = g.outputs[&d]
                    .get(&o)
                    .with_context(|| format!("{d} has no output {o}"))?
                    .clone();
                wanted.push((d, out));
            }
            let asked: BTreeSet<StorePath> = wanted.iter().map(|w| w.1.clone()).collect();
            g.ask_hosts(hosts, &asked);
            g.ask_caches(hosts, &asked);
            let stuck = |g: &Self, i: usize, p: &StorePath| {
                g.missing[i].as_ref().is_ok_and(|m| m.contains(p)) && g.cached_for(i, p).is_none()
            };
            // A host that would get stuck here must not make us look further on
            // its behalf: an ARM builder lacks everything an x86 system needs.
            for (d, out) in &wanted {
                let Some(req) = parsed.get(d).or_else(|| g.uncached.get(d)).map(Req::of) else {
                    continue;
                };
                for i in 0..hosts.len() {
                    if stuck(&g, i, out) && !able(i, &req) {
                        g.missing[i] = Err(anyhow!("cannot build {req}"));
                    }
                }
            }
            for (d, out) in wanted {
                if (0..hosts.len()).any(|i| stuck(&g, i, &out))
                    && let Some(drv) = parsed.remove(&d)
                {
                    for (i, outs) in &drv.input_drvs {
                        level.extend(outs.iter().map(|o| (i.clone(), o.clone())));
                    }
                    g.uncached.insert(d, drv);
                }
            }
        }
        Ok(g)
    }

    /// Download size, if one of host `i`'s own caches has `path`.
    fn cached_for(&self, i: usize, path: &StorePath) -> Option<u64> {
        self.caches[i]
            .iter()
            .find_map(|c| self.cached.get(c)?.get(path).copied())
    }

    /// Ask each cache about what the hosts using it lack. From here if this
    /// machine uses it too, otherwise from a host that does.
    fn ask_caches(&mut self, hosts: &[(&Remote, &[CacheUrl])], asked: &BTreeSet<StorePath>) {
        let all: BTreeSet<CacheUrl> = self.caches.iter().flatten().cloned().collect();
        for cache in &all {
            let users = || (0..hosts.len()).filter(|i| hosts[*i].1.contains(cache));
            let wanted: BTreeSet<StorePath> = asked
                .iter()
                .filter(|p| users().any(|i| self.missing[i].as_ref().is_ok_and(|m| m.contains(p))))
                .cloned()
                .collect();
            if wanted.is_empty() {
                continue;
            }
            let here = users().find(|i| matches!(hosts[*i].0, Remote::Local));
            // Nearly every host uses the public cache; we can always ask that.
            let public = cache.as_str() == PUBLIC_CACHE;
            let asker = match here.or_else(|| users().find(|i| self.missing[*i].is_ok())) {
                Some(i) if !public => hosts[i].0,
                _ => &Remote::Local,
            };
            match nix::cache_infos(asker, &wanted, cache) {
                Ok(found) => {
                    let known = self.cached.entry(cache.clone()).or_default();
                    known.extend(found.into_iter().map(|(p, i)| (p, i.download_size)));
                }
                // Nix would also carry on without it.
                Err(e) => {
                    eprintln!("ignoring {cache}, which did not answer: {e:#}");
                    for list in &mut self.caches {
                        list.retain(|c| c != cache);
                    }
                }
            }
        }
    }

    /// Record which of `asked` each host lacks. A host that fails is not asked
    /// again.
    fn ask_hosts(&mut self, hosts: &[(&Remote, &[CacheUrl])], asked: &BTreeSet<StorePath>) {
        let answers: Vec<_> = std::thread::scope(|s| {
            let jobs: Vec<_> = hosts
                .iter()
                .zip(&self.missing)
                .map(|(h, m)| m.is_ok().then(|| s.spawn(|| nix::missing(h.0, asked))))
                .collect();
            jobs.into_iter()
                .map(|j| j.map(|j| j.join().expect("store query panicked")))
                .collect()
        });
        for (slot, answer) in self.missing.iter_mut().zip(answers) {
            match (slot, answer) {
                (Ok(known), Some(Ok(new))) => known.extend(new),
                (slot, Some(Err(e))) => *slot = Err(e),
                _ => {}
            }
        }
    }
}

pub const PUBLIC_CACHE: &str = "https://cache.nixos.org";

pub fn read_drv(p: &StorePath) -> Result<Drv> {
    let bytes = std::fs::read(p.as_str()).with_context(|| format!("reading {p}"))?;
    // Only environment values may be non-UTF-8, and those we use are ASCII.
    Drv::parse(&String::from_utf8_lossy(&bytes)).with_context(|| format!("parsing {p}"))
}

/// What is known about one host's speed.
pub struct Speed {
    pub up_bps: Option<f64>,
    pub cache_bps: Option<f64>,
    pub cores: f64,
    pub correction: f64,
}

fn build_secs(drv: &Drv, speed: &Speed) -> f64 {
    let guess = match heavy_core_secs(drv) {
        Some(core_secs) => core_secs / speed.cores.max(1.0),
        None => TRIVIAL_SECS,
    };
    guess * speed.correction
}

/// `None` for work that is not worth counting cores for.
fn heavy_core_secs(drv: &Drv) -> Option<f64> {
    if drv.is_trivial() || drv.is_fixed_output() {
        None
    } else if drv.features().contains(&"big-parallel") {
        Some(BIG_PARALLEL_CORE_SECS)
    } else {
        Some(HEAVY_CORE_SECS)
    }
}

/// Results in the local store, and what sending them to one host involves.
#[derive(Default)]
struct Here {
    closure: BTreeMap<StorePath, PathInfo>,
    /// Paths that would have to come from us.
    send: HashMap<StorePath, usize>,
    sizes: Vec<u64>,
}

impl Here {
    fn find<'a>(
        host: &Remote,
        results: impl Iterator<Item = &'a StorePath>,
        caches: &[CacheUrl],
        speed: &Speed,
    ) -> Result<Self> {
        let closure = nix::local_closure(results)?;
        let mut lacks: BTreeSet<StorePath> =
            nix::missing(host, closure.keys())?.into_iter().collect();
        if cache_wins(speed.up_bps, speed.cache_bps) {
            // The host gets these from its caches while we send the rest.
            for cache in caches {
                let asker = if cache.as_str() == PUBLIC_CACHE {
                    &Remote::Local
                } else {
                    host
                };
                let found = nix::cache_infos(asker, &lacks, cache).unwrap_or_default();
                lacks.retain(|p| !found.contains_key(p));
            }
        }
        let sizes = lacks.iter().map(|p| closure[p].nar_size).collect();
        let send = lacks.into_iter().enumerate().map(|(i, p)| (p, i)).collect();
        Ok(Self {
            closure,
            send,
            sizes,
        })
    }

    /// Paths to send for these results, or `None` if we lack one of them.
    fn uploads(&self, results: &BTreeSet<&StorePath>) -> Option<Vec<usize>> {
        if !results.iter().all(|r| self.closure.contains_key(*r)) {
            return None;
        }
        let mut seen: BTreeSet<&StorePath> = results.clone();
        let mut todo: Vec<&StorePath> = results.iter().copied().collect();
        while let Some(p) = todo.pop() {
            todo.extend(self.closure[p].references.iter().filter(|r| seen.insert(r)));
        }
        Some(
            seen.into_iter()
                .filter_map(|p| self.send.get(p).copied())
                .collect(),
        )
    }
}

/// What one host would do.
#[derive(Debug, Default)]
pub struct Need {
    pub work: Work,
    /// Names of derivations that compile something.
    pub heavy: Vec<String>,
    pub fetch_bytes: u64,
    /// Derivations plus the sources it cannot fetch by itself.
    pub drv_upload: u64,
    /// Locked inputs it can download instead of receiving.
    pub self_fetch: u64,
    /// The flake's own source.
    pub source_upload: u64,
    /// Results to send from here instead of building them there.
    pub reuse: Vec<StorePath>,
    pub reuse_bytes: u64,
    /// What this host cannot build itself.
    pub beyond: BTreeSet<Req>,
}

impl Need {
    /// What sending the plan to a host would take.
    pub fn transfer(host: &Remote, closure: &Closure, flake: &Flake) -> Result<Self> {
        if matches!(host, Remote::Local) {
            return Ok(Self::default());
        }
        let missing = nix::missing(host, closure.0.keys().chain([&flake.source]))?;
        let mut n = Self::default();

        for i in closure.0.values().filter(|i| missing.contains(&i.path)) {
            if !i.path.is_drv() && flake.fetchable.contains_key(&i.nar_hash) {
                n.self_fetch += i.nar_size;
            } else {
                n.drv_upload += i.nar_size;
            }
        }
        if missing.contains(&flake.source) {
            n.source_upload = nix::path_infos([&flake.source])?
                .get(&flake.source)
                .context("the flake's source is not in the local store")?
                .nar_size;
        }

        Ok(n)
    }

    /// Add what host number `index` of the graph would build, fetch, or take
    /// ready-made from this machine.
    pub fn add_builds(
        &mut self,
        index: usize,
        host: &Remote,
        probe: &Probe,
        g: &Graph,
        speed: &Speed,
    ) -> Result<()> {
        let missing = g.missing[index].as_ref().map_err(|e| anyhow!("{e:#}"))?;

        // Number the derivations it lacks results of.
        let mut ids: HashMap<&StorePath, usize> = HashMap::new();
        let mut drvs: Vec<&StorePath> = Vec::new();
        let mut wanted: Vec<BTreeSet<&StorePath>> = Vec::new();
        let mut inputs: Vec<Vec<usize>> = Vec::new();
        let mut fetches: Vec<Vec<&StorePath>> = Vec::new();
        let mut roots = Vec::new();
        let mut todo: Vec<(Option<usize>, &StorePath, &String)> = g.outputs[&g.root]
            .keys()
            .map(|o| (None, &g.root, o))
            .collect();
        while let Some((parent, d, o)) = todo.pop() {
            let out = &g.outputs[d][o];
            if !missing.contains(out) {
                continue;
            }
            if let Some(size) = g.cached_for(index, out) {
                match parent {
                    Some(p) => fetches[p].push(out),
                    None => self.fetch_bytes += size,
                }
                continue;
            }
            let new = !ids.contains_key(d);
            let id = *ids.entry(d).or_insert(drvs.len());
            if new {
                drvs.push(d);
                wanted.push(BTreeSet::new());
                inputs.push(Vec::new());
                fetches.push(Vec::new());
                let needs = g.uncached[d].input_drvs.iter();
                todo.extend(needs.flat_map(|(i, os)| os.iter().map(move |o| (Some(id), i, o))));
            }
            wanted[id].insert(out);
            match parent {
                Some(p) => inputs[p].push(id),
                None => roots.push(id),
            }
        }

        let here = if matches!(host, Remote::Local) || !probe.trusted_user {
            Here::default()
        } else {
            Here::find(
                host,
                wanted.iter().flatten().copied(),
                &g.caches[index],
                speed,
            )?
        };
        let nodes: Vec<Node> = drvs
            .iter()
            .enumerate()
            .map(|(id, d)| Node {
                build_secs: build_secs(&g.uncached[*d], speed),
                inputs: std::mem::take(&mut inputs[id]),
                upload: here.uploads(&wanted[id]),
            })
            .collect();
        let bps = speed.up_bps.unwrap_or(UNKNOWN_BPS).max(1.0);
        let path_secs: Vec<f64> = here.sizes.iter().map(|s| *s as f64 / bps).collect();
        let picked = pick(&nodes, &roots, &path_secs);

        let mut sent = BTreeSet::new();
        for id in picked.reuse {
            sent.extend(nodes[id].upload.iter().flatten().copied());
            self.reuse.extend(wanted[id].iter().map(|p| (*p).clone()));
        }
        let mut fetched = HashSet::new();
        for id in picked.build {
            self.add(drvs[id], &g.uncached[drvs[id]], probe);
            for out in fetches[id].iter().filter(|o| fetched.insert(**o)) {
                self.fetch_bytes += g.cached_for(index, out).unwrap_or(0);
            }
        }
        self.reuse_bytes = sent.iter().map(|i| here.sizes[*i]).sum();
        self.heavy.sort();
        Ok(())
    }

    fn add(&mut self, path: &StorePath, drv: &Drv, probe: &Probe) {
        let req = Req::of(drv);
        if !req.met_by(probe) {
            self.beyond.insert(req);
        }
        match heavy_core_secs(drv) {
            None => self.work.trivial += 1,
            Some(core_secs) => {
                self.work.heavy += 1;
                self.work.heavy_core_secs += core_secs;
                self.heavy
                    .push(path.name().trim_end_matches(".drv").to_string());
            }
        }
    }
}
