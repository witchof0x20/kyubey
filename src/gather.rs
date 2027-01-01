//! Works out what each host would have to build, fetch and receive.
use crate::{
    drv::Drv,
    exec::Remote,
    nix::{self, Flake, PathInfo},
    plan::{BIG_PARALLEL_CORE_SECS, HEAVY_CORE_SECS, Work},
    probe::Probe,
    types::StorePath,
};
use anyhow::{Context, Result};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// The part of the build graph that no binary cache can supply.
pub struct Graph {
    pub root: StorePath,
    /// Every derivation and source needed to build `root`.
    pub closure: BTreeMap<StorePath, PathInfo>,
    /// Derivations whose outputs no cache has.
    uncached: HashMap<StorePath, Drv>,
    /// Cached outputs directly needed by those, with their download size.
    cached: HashMap<StorePath, u64>,
    /// derivation -> output name -> path, for everything visited.
    outputs: HashMap<StorePath, BTreeMap<String, StorePath>>,
}

impl Graph {
    pub fn load(root: StorePath) -> Result<Self> {
        let paths = nix::closure(&root)?;
        let closure = nix::path_infos(&paths, None)?;
        let caches = nix::substituters()?;
        let mut g = Self {
            root: root.clone(),
            closure,
            uncached: HashMap::new(),
            cached: HashMap::new(),
            outputs: HashMap::new(),
        };
        // (derivation, output) pairs, one dependency level at a time so each
        // level is a single batched cache query.
        let mut seen: HashSet<(StorePath, String)> = HashSet::new();
        let first = read_drv(&root)?;
        let mut level: Vec<(StorePath, String)> = first
            .outputs
            .keys()
            .map(|o| (root.clone(), o.clone()))
            .collect();
        let mut parsed = HashMap::from([(root, first)]);
        while !level.is_empty() {
            let mut wanted = Vec::new();
            for (d, o) in level.drain(..) {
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
            let mut left: BTreeSet<StorePath> = wanted.iter().map(|w| w.1.clone()).collect();
            for cache in &caches {
                for (p, i) in nix::path_infos(&left, Some(cache))
                    .with_context(|| format!("asking {cache}"))?
                {
                    left.remove(&p);
                    g.cached.insert(p, i.download_size);
                }
            }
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

    fn outputs_to_check(&self) -> impl Iterator<Item = &StorePath> {
        self.outputs.values().flat_map(|m| m.values())
    }
}

fn read_drv(p: &StorePath) -> Result<Drv> {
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
    /// Reasons this host cannot do the build.
    pub blockers: BTreeSet<String>,
}

impl Need {
    pub fn on(host: &Remote, probe: &Probe, g: &Graph, flake: &Flake) -> Result<Self> {
        let mut ask: HashSet<&StorePath> = g.outputs_to_check().collect();
        ask.insert(&flake.source);
        if !matches!(host, Remote::Local) {
            ask.extend(g.closure.keys());
        }
        let missing = nix::missing(host, ask)?;
        let mut n = Self::default();

        for i in g.closure.values().filter(|i| missing.contains(&i.path)) {
            if !i.path.is_drv() && flake.fetchable.contains(&i.nar_hash) {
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
                    n.fetch_bytes += size;
                }
                continue;
            }
            if !seen.insert(d) {
                continue;
            }
            let drv = &g.uncached[d];
            n.add(d, drv, probe);
            todo.extend(
                drv.input_drvs
                    .iter()
                    .flat_map(|(i, os)| os.iter().map(move |o| (i, o))),
            );
        }
        n.heavy.sort();
        Ok(n)
    }

    fn add(&mut self, path: &StorePath, drv: &Drv, probe: &Probe) {
        if !probe.supports_system(&drv.system) {
            self.blockers.insert(format!("cannot build {}", drv.system));
        }
        let features = drv.features();
        for f in &features {
            if !probe.features.contains(*f) {
                self.blockers.insert(format!("lacks feature {f}"));
            }
        }
        if drv.is_trivial() || drv.is_fixed_output() {
            self.work.trivial += 1;
        } else {
            self.work.heavy += 1;
            self.work.heavy_core_secs += if features.contains(&"big-parallel") {
                BIG_PARALLEL_CORE_SECS
            } else {
                HEAVY_CORE_SECS
            };
            self.heavy
                .push(path.name().trim_end_matches(".drv").to_string());
        }
    }
}
