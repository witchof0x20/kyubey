//! Works out what each host would have to build, fetch and receive.
use crate::{
    drv::Drv,
    exec::Remote,
    machines::Req,
    nix::{self, Flake, PathInfo, Target},
    plan::{BIG_PARALLEL_CORE_SECS, HEAVY_CORE_SECS, Work},
    probe::Probe,
    types::StorePath,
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
        Ok(Self(nix::path_infos(&nix::closure(root)?, None)?))
    }
}

/// The part of the build graph that some host would have to build.
pub struct Graph {
    root: StorePath,
    /// Derivations with an output that some host lacks and no cache has.
    uncached: HashMap<StorePath, Drv>,
    /// Outputs that some host lacks but a cache has, with their download size.
    cached: HashMap<StorePath, u64>,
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
        hosts: &[&Remote],
        able: impl Fn(usize, &Req) -> bool,
    ) -> Result<Self> {
        let root = &target.drv_path;
        let caches = nix::substituters()?;
        let mut g = Self {
            root: root.clone(),
            uncached: HashMap::new(),
            cached: HashMap::new(),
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
            let mut left = g.ask_hosts(hosts, &asked);
            for cache in &caches {
                for (p, i) in
                    nix::cache_infos(&left, cache).with_context(|| format!("asking {cache}"))?
                {
                    left.remove(&p);
                    g.cached.insert(p, i.download_size);
                }
            }
            // A host that would get stuck here must not make us look further on
            // its behalf: an ARM builder lacks everything an x86 system needs.
            for (d, out) in wanted.iter().filter(|w| left.contains(&w.1)) {
                let Some(req) = parsed.get(d).or_else(|| g.uncached.get(d)).map(Req::of) else {
                    continue;
                };
                for (i, slot) in g.missing.iter_mut().enumerate() {
                    if slot.as_ref().is_ok_and(|m| m.contains(out)) && !able(i, &req) {
                        *slot = Err(anyhow!("cannot build {req}"));
                    }
                }
            }
            // Keep only what the remaining hosts lack.
            left.retain(|p| g.missing.iter().flatten().any(|m| m.contains(p)));
            for (d, out) in wanted {
                if left.contains(&out)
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

    /// Record which of `asked` each host lacks; returns those any host lacks.
    /// A host that fails is not asked again.
    fn ask_hosts(&mut self, hosts: &[&Remote], asked: &BTreeSet<StorePath>) -> BTreeSet<StorePath> {
        let answers: Vec<_> = std::thread::scope(|s| {
            let jobs: Vec<_> = hosts
                .iter()
                .zip(&self.missing)
                .map(|(h, m)| m.is_ok().then(|| s.spawn(|| nix::missing(h, asked))))
                .collect();
            jobs.into_iter()
                .map(|j| j.map(|j| j.join().expect("store query panicked")))
                .collect()
        });
        let mut any = BTreeSet::new();
        for (slot, answer) in self.missing.iter_mut().zip(answers) {
            match (slot, answer) {
                (Ok(known), Some(Ok(new))) => {
                    any.extend(new.iter().cloned());
                    known.extend(new);
                }
                (slot, Some(Err(e))) => *slot = Err(e),
                (_, None) => {}
                (Err(_), Some(Ok(_))) => unreachable!("failed hosts are not asked"),
            }
        }
        any
    }
}

pub fn read_drv(p: &StorePath) -> Result<Drv> {
    let bytes = std::fs::read(p.as_str()).with_context(|| format!("reading {p}"))?;
    // Only environment values may be non-UTF-8, and those we use are ASCII.
    Drv::parse(&String::from_utf8_lossy(&bytes)).with_context(|| format!("parsing {p}"))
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
            n.source_upload = nix::path_infos([&flake.source], None)?
                .get(&flake.source)
                .context("the flake's source is not in the local store")?
                .nar_size;
        }

        Ok(n)
    }

    /// Add what host number `index` of the graph would build and fetch.
    pub fn add_builds(&mut self, index: usize, probe: &Probe, g: &Graph) -> Result<()> {
        let missing = g.missing[index].as_ref().map_err(|e| anyhow!("{e:#}"))?;
        let mut fetched = HashSet::new();
        let mut seen = HashSet::new();
        let mut todo: Vec<(&StorePath, &String)> =
            g.outputs[&g.root].keys().map(|o| (&g.root, o)).collect();
        while let Some((d, o)) = todo.pop() {
            let out = &g.outputs[d][o];
            if !missing.contains(out) {
                continue;
            }
            if let Some(size) = g.cached.get(out) {
                if fetched.insert(out) {
                    self.fetch_bytes += size;
                }
                continue;
            }
            if !seen.insert(d) {
                continue;
            }
            let drv = &g.uncached[d];
            self.add(d, drv, probe);
            todo.extend(
                drv.input_drvs
                    .iter()
                    .flat_map(|(i, os)| os.iter().map(move |o| (i, o))),
            );
        }
        self.heavy.sort();
        Ok(())
    }

    fn add(&mut self, path: &StorePath, drv: &Drv, probe: &Probe) {
        let req = Req::of(drv);
        let big = req.features.contains("big-parallel");
        if !req.met_by(probe) {
            self.beyond.insert(req);
        }
        if drv.is_trivial() || drv.is_fixed_output() {
            self.work.trivial += 1;
        } else {
            self.work.heavy += 1;
            self.work.heavy_core_secs += if big {
                BIG_PARALLEL_CORE_SECS
            } else {
                HEAVY_CORE_SECS
            };
            self.heavy
                .push(path.name().trim_end_matches(".drv").to_string());
        }
    }
}
