//! Works out what each host would have to build, fetch and receive.
use crate::{
    drv::Drv,
    exec::Remote,
    machines::{HEAVY, Machine, Req},
    nix::{self, Flake, PathInfo, Target},
    plan::{
        BIG_PARALLEL_CORE_SECS, HEAVY_CORE_SECS, MIN_POWER, Offload, REPACKAGE_SECS, TRIVIAL_SECS,
        Work,
    },
    prefetch::Memory,
    probe::Probe,
    receive,
    reuse::{Node, cache_wins, pick},
    timings::{TYPICAL_WIDTH, Timings, package},
    transfer::Link,
    types::{CacheUrl, HostName, StorePath},
};
use anyhow::{Context, Result, anyhow};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

/// Everything needed to build `root`, as it stands in the local store. Empty if
/// nothing will be sent anywhere.
#[derive(Default)]
pub struct Closure(BTreeMap<StorePath, PathInfo>);

impl Closure {
    pub fn infos(&self) -> impl Iterator<Item = &PathInfo> {
        self.0.values()
    }

    pub fn load(root: &StorePath) -> Result<Self> {
        Ok(Self(nix::path_infos(&nix::closure(root)?)?))
    }
}

struct Cached {
    download_size: u64,
    unpacked: u64,
    references: Vec<StorePath>,
}

/// Beyond this a guess is no longer worth sending.
const MAX_GUESS: usize = 20_000;

/// A host to compare with.
pub struct Asked<'a> {
    pub host: &'a Remote,
    pub caches: &'a [CacheUrl],
    /// What it said already.
    pub memory: &'a Memory,
}

/// The part of the build graph that some host would have to build.
pub struct Graph {
    root: StorePath,
    /// Derivations with an output that some host lacks and none of its caches has.
    uncached: HashMap<StorePath, Drv>,
    /// What each cache has of the outputs some host lacks, with download sizes.
    cached: HashMap<CacheUrl, HashMap<StorePath, Cached>>,
    /// Each host's caches, best first.
    caches: Vec<Vec<CacheUrl>>,
    /// derivation -> output name -> path, for everything visited.
    outputs: HashMap<StorePath, BTreeMap<String, StorePath>>,
    /// Outputs that Nix builds itself whatever the caches have.
    refused: HashSet<StorePath>,
    /// For each host, in the order given to `load`, the outputs it lacks.
    missing: Vec<Result<HashSet<StorePath>>>,
}

impl Graph {
    /// Guess, from this machine's store alone, what `load` will want to know
    /// about, and ask every host in one go. Otherwise each dependency level
    /// costs a round trip. A wrong guess only costs time.
    pub fn foresee(target: &Target, hosts: &[Asked]) -> Result<()> {
        let others = || hosts.iter().filter(|h| !matches!(h.host, Remote::Local));
        if others().next().is_none() {
            return Ok(());
        }
        let root = &target.drv_path;
        let mut guess: HashSet<StorePath> = HashSet::new();
        let mut valid: BTreeSet<StorePath> = BTreeSet::new();
        let mut seen: HashSet<StorePath> = HashSet::new();
        let mut level: HashMap<StorePath, BTreeSet<String>> = HashMap::new();
        level.insert(root.clone(), target.outputs.keys().cloned().collect());
        while !level.is_empty() {
            let mut drvs = Vec::new();
            for (d, outs) in std::mem::take(&mut level) {
                let drv = read_drv(&d)?;
                let paths: Vec<StorePath> = outs
                    .iter()
                    .filter_map(|o| Some(drv.outputs.get(o)?.path.clone()))
                    .collect();
                guess.extend(paths.iter().cloned());
                if seen.insert(d) {
                    drvs.push((drv, paths));
                }
            }
            let here = nix::path_infos(drvs.iter().flat_map(|(_, p)| p))?;
            valid.extend(here.keys().cloned());
            for (drv, paths) in &drvs {
                // What the public cache signed it also has, so nobody builds it.
                // What is missing here the cache has too, or it is new.
                let ends = paths
                    .iter()
                    .all(|p| here.get(p).is_some_and(PathInfo::is_public));
                if !ends || drv.refuses_cache() {
                    for (i, outs) in &drv.input_drvs {
                        level
                            .entry(i.clone())
                            .or_default()
                            .extend(outs.iter().cloned());
                    }
                }
            }
            if guess.len() > MAX_GUESS {
                break;
            }
        }
        // What cached paths need in turn will be asked about as well.
        guess.extend(nix::local_closure(&valid)?.into_keys());
        std::thread::scope(|s| {
            for h in others() {
                // Whatever fails here is asked again, and reported, later.
                s.spawn(|| h.memory.missing(h.host, &guess));
            }
        });
        Ok(())
    }

    /// Walks one dependency level at a time, so each level costs one batched
    /// query per host and cache. Only follows what some host lacks: walking as
    /// if nothing were present would descend into the whole bootstrap chain.
    pub fn load(
        target: &Target,
        hosts: &[Asked],
        able: impl Fn(usize, &Req) -> bool,
    ) -> Result<Self> {
        let root = &target.drv_path;
        let mut g = Self {
            root: root.clone(),
            uncached: HashMap::new(),
            cached: HashMap::new(),
            caches: hosts.iter().map(|h| h.caches.to_vec()).collect(),
            outputs: HashMap::new(),
            refused: HashSet::new(),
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
                    if parsed[&d].refuses_cache() {
                        let outs = parsed[&d].outputs.values();
                        g.refused.extend(outs.map(|o| o.path.clone()));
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
        g.follow_references(hosts);
        Ok(g)
    }

    /// Every package some host would have to build.
    pub fn packages(&self) -> HashSet<String> {
        self.uncached
            .keys()
            .map(|d| package_of(d).to_string())
            .collect()
    }

    /// Download size, if one of host `i`'s own caches has `path`.
    fn cached_for(&self, i: usize, path: &StorePath) -> Option<u64> {
        if self.refused.contains(path) {
            return None;
        }
        Some(self.in_cache(i, path)?.download_size)
    }

    fn in_cache(&self, i: usize, path: &StorePath) -> Option<&Cached> {
        self.caches[i]
            .iter()
            .find_map(|c| self.cached.get(c)?.get(path))
    }

    /// Find out about everything that cached paths need in turn.
    fn follow_references(&mut self, hosts: &[Asked]) {
        let mut seen: HashSet<StorePath> = self
            .cached
            .values()
            .flat_map(|m| m.keys().cloned())
            .collect();
        loop {
            let all = self
                .cached
                .values()
                .flat_map(|m| m.values())
                .flat_map(|c| &c.references);
            let next: BTreeSet<StorePath> = all.filter(|p| !seen.contains(*p)).cloned().collect();
            if next.is_empty() {
                return;
            }
            self.ask_hosts(hosts, &next);
            self.ask_caches(hosts, &next);
            seen.extend(next);
        }
    }

    /// Bytes host `i` downloads to get `paths` and all they need, and their
    /// size unpacked.
    fn download_bytes(&self, i: usize, paths: &[&StorePath]) -> (u64, u64) {
        let Ok(missing) = &self.missing[i] else {
            return (0, 0);
        };
        let total = |size: fn(&Cached) -> u64| {
            closure_bytes(paths.iter().copied(), |p| {
                let c = self.in_cache(i, p).filter(|_| missing.contains(p))?;
                Some((size(c), c.references.as_slice()))
            })
        };
        (total(|c| c.download_size), total(|c| c.unpacked))
    }

    /// Packages that would be compiled somewhere.
    pub fn compiled_packages(&self) -> BTreeSet<String> {
        self.uncached
            .iter()
            .filter(|(_, d)| !(d.is_trivial() || d.is_fixed_output() || d.is_repackaging()))
            .map(|(p, _)| package_of(p).to_string())
            .collect()
    }

    /// Ask each cache about what the hosts using it lack. From here if this
    /// machine uses it too, otherwise from a host that does.
    fn ask_caches(&mut self, hosts: &[Asked], asked: &BTreeSet<StorePath>) {
        let all: BTreeSet<CacheUrl> = self.caches.iter().flatten().cloned().collect();
        for cache in &all {
            let users = || (0..hosts.len()).filter(|i| hosts[*i].caches.contains(cache));
            let wanted: BTreeSet<StorePath> = asked
                .iter()
                .filter(|p| users().any(|i| self.missing[i].as_ref().is_ok_and(|m| m.contains(p))))
                .cloned()
                .collect();
            if wanted.is_empty() {
                continue;
            }
            let here = users().find(|i| matches!(hosts[*i].host, Remote::Local));
            // Nearly every host uses the public cache; we can always ask that.
            let public = cache.as_str() == PUBLIC_CACHE;
            let asker = match here.or_else(|| users().find(|i| self.missing[*i].is_ok())) {
                Some(i) if !public => hosts[i].host,
                _ => &Remote::Local,
            };
            match nix::cache_infos(asker, &wanted, cache) {
                Ok(found) => {
                    let known = self.cached.entry(cache.clone()).or_default();
                    known.extend(found.into_iter().map(|(p, i)| {
                        (
                            p,
                            Cached {
                                download_size: i.download_size,
                                unpacked: i.nar_size,
                                references: i.references,
                            },
                        )
                    }));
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
    fn ask_hosts(&mut self, hosts: &[Asked], asked: &BTreeSet<StorePath>) {
        let answers: Vec<_> = std::thread::scope(|s| {
            let jobs: Vec<_> = hosts
                .iter()
                .zip(&self.missing)
                .map(|(h, m)| {
                    m.is_ok()
                        .then(|| s.spawn(|| h.memory.missing(h.host, asked)))
                })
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

/// Total size of `start` and everything it refers to, each path once. `info`
/// gives size and references, or `None` for paths that need no download.
pub fn closure_bytes<'a>(
    start: impl IntoIterator<Item = &'a StorePath>,
    info: impl Fn(&StorePath) -> Option<(u64, &'a [StorePath])>,
) -> u64 {
    let mut seen: HashSet<&StorePath> = start.into_iter().collect();
    let mut todo: Vec<&StorePath> = seen.iter().copied().collect();
    let mut total = 0;
    while let Some(p) = todo.pop() {
        if let Some((size, references)) = info(p) {
            total += size;
            todo.extend(references.iter().filter(|r| seen.insert(r)));
        }
    }
    total
}

pub fn read_drv(p: &StorePath) -> Result<Drv> {
    let bytes = std::fs::read(p.as_str()).with_context(|| format!("reading {p}"))?;
    // Only environment values may be non-UTF-8, and those we use are ASCII.
    Drv::parse(&String::from_utf8_lossy(&bytes)).with_context(|| format!("parsing {p}"))
}

/// Assumed until a scan has measured it.
const UNKNOWN_CACHE_BPS: f64 = 10e6;

/// What is known about one host's speed.
pub struct Speed {
    pub up_bps: Option<f64>,
    /// From there to here.
    pub down_bps: Option<f64>,
    pub rtt: Option<f64>,
    pub cache_bps: Option<f64>,
    /// How fast it unpacks downloads.
    pub unpack_bps: f64,
    pub cores: f64,
    /// How much longer one of its cores takes than one of ours.
    pub slowness: f64,
    pub correction: f64,
}

impl Speed {
    /// Getting what `need` takes from caches.
    pub fn fetch_secs(&self, need: &Need) -> f64 {
        let link = self.cache_bps.unwrap_or(UNKNOWN_CACHE_BPS);
        receive::secs(need.fetch_bytes, need.fetch_unpacked, link, self.unpack_bps)
    }
    pub fn up(&self) -> Link {
        Link {
            bps: self.up_bps,
            rtt: self.rtt,
        }
    }
    pub fn down(&self) -> Link {
        Link {
            bps: self.down_bps,
            rtt: self.rtt,
        }
    }

    /// Its free cores, counted in cores of this machine.
    pub fn power(&self) -> f64 {
        self.cores / self.slowness
    }
}

fn package_of(drv: &StorePath) -> &str {
    package(drv.name().trim_end_matches(".drv"))
}

/// Earlier builds on this machine, to estimate the next ones by.
pub struct Past {
    pub timings: Timings,
    /// Cores here. All timings are in terms of this machine.
    pub cores: f64,
}

/// One build step a host would have to do.
#[derive(Debug)]
pub struct Step {
    pub drv: StorePath,
    pub req: Req,
    pub core_secs: f64,
    /// Cores it can make use of.
    width: f64,
    /// Worth mentioning by name.
    heavy: bool,
    /// Steps it waits for.
    pub inputs: Vec<usize>,
}

/// A second machine that could take some steps.
pub struct Helper<'a> {
    pub entry: &'a Machine,
    pub name: &'a HostName,
    pub remote: &'a Remote,
    pub probe: &'a Probe,
    pub speed: &'a Speed,
}

/// A build that takes this long is worth mentioning.
const NOTABLE_SECS: f64 = 20.0;

impl Step {
    fn new(path: &StorePath, drv: &Drv, past: &Past) -> Self {
        let req = Req::of(drv);
        let marked = req.features.contains(HEAVY);
        let compiles = !(drv.is_trivial() || drv.is_fixed_output() || drv.is_repackaging());
        // How many cores it keeps busy is a guess either way.
        let width = match (marked, compiles) {
            (true, _) => past.cores,
            (false, true) => past.cores.min(TYPICAL_WIDTH),
            (false, false) => 1.0,
        };
        // How long a download took before says little about the next one.
        let took = past
            .timings
            .secs(package_of(path))
            .filter(|_| !drv.is_fixed_output());
        let core_secs = match took {
            Some(secs) => secs * width,
            None if marked => BIG_PARALLEL_CORE_SECS,
            None if compiles => HEAVY_CORE_SECS,
            None if drv.is_trivial() || drv.is_fixed_output() => TRIVIAL_SECS,
            None => REPACKAGE_SECS,
        };
        let heavy = took.map_or(marked || compiles, |s| s >= NOTABLE_SECS);
        Self {
            drv: path.clone(),
            req,
            core_secs,
            width,
            heavy,
            inputs: Vec::new(),
        }
    }

    pub fn secs(&self, on: &Speed) -> f64 {
        self.core_secs * on.slowness / self.width.min(on.cores.max(1.0))
    }
}

/// The longest run of steps that wait for each other.
pub fn chain_secs(steps: &[Step], secs: impl Fn(usize) -> f64) -> f64 {
    let mut done: Vec<Option<f64>> = vec![None; steps.len()];
    let mut longest = 0.0;
    for start in 0..steps.len() {
        // Depth first without recursion; store graphs can be deep.
        let mut stack = vec![start];
        while let Some(&n) = stack.last() {
            let waiting: Vec<usize> = steps[n]
                .inputs
                .iter()
                .copied()
                .filter(|i| done[*i].is_none())
                .collect();
            if done[n].is_none() && waiting.is_empty() {
                let before = steps[n]
                    .inputs
                    .iter()
                    .filter_map(|i| done[*i])
                    .fold(0.0, f64::max);
                done[n] = Some(before + secs(n));
            }
            if done[n].is_some() {
                stack.pop();
            }
            stack.extend(waiting);
        }
        longest = f64::max(longest, done[start].unwrap_or(0.0));
    }
    longest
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
    pub fetch_unpacked: u64,
    /// Derivations plus the sources it cannot fetch by itself.
    pub drv_upload: u64,
    /// Locked inputs it can download instead of receiving.
    pub self_fetch: u64,
    /// The flake's own source.
    pub source_upload: u64,
    /// Results to send from here instead of building them there.
    pub reuse: Vec<StorePath>,
    pub reuse_bytes: u64,
    /// Store paths behind `drv_upload` and `reuse_bytes`.
    pub drv_paths: usize,
    pub reuse_paths: usize,
    pub steps: Vec<Step>,
    /// What this host cannot build itself.
    pub beyond: BTreeSet<Req>,
}

impl Need {
    /// What sending the plan to a host would take.
    pub fn transfer(
        host: &Remote,
        memory: &Memory,
        closure: &Closure,
        flake: &Flake,
    ) -> Result<Self> {
        if matches!(host, Remote::Local) {
            return Ok(Self::default());
        }
        let missing = memory.missing(host, closure.0.keys().chain([&flake.source]))?;
        let mut n = Self::default();

        for i in closure.0.values().filter(|i| missing.contains(&i.path)) {
            if !i.path.is_drv() && flake.fetchable.contains_key(&i.nar_hash) {
                n.self_fetch += i.nar_size;
            } else {
                n.drv_upload += i.nar_size;
                n.drv_paths += 1;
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
        past: &Past,
    ) -> Result<()> {
        let missing = g.missing[index].as_ref().map_err(|e| anyhow!("{e:#}"))?;

        // Number the derivations it lacks results of.
        let mut ids: HashMap<&StorePath, usize> = HashMap::new();
        let mut drvs: Vec<&StorePath> = Vec::new();
        let mut wanted: Vec<BTreeSet<&StorePath>> = Vec::new();
        let mut inputs: Vec<Vec<usize>> = Vec::new();
        let mut fetches: Vec<Vec<&StorePath>> = Vec::new();
        let mut roots = Vec::new();
        let mut root_fetches: Vec<&StorePath> = Vec::new();
        let mut todo: Vec<(Option<usize>, &StorePath, &String)> = g.outputs[&g.root]
            .keys()
            .map(|o| (None, &g.root, o))
            .collect();
        while let Some((parent, d, o)) = todo.pop() {
            let out = &g.outputs[d][o];
            if !missing.contains(out) {
                continue;
            }
            if g.cached_for(index, out).is_some() {
                match parent {
                    Some(p) => fetches[p].push(out),
                    None => root_fetches.push(out),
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
        let mut steps: Vec<Option<Step>> = drvs
            .iter()
            .map(|d| Some(Step::new(d, &g.uncached[*d], past)))
            .collect();
        let nodes: Vec<Node> = steps
            .iter()
            .flatten()
            .enumerate()
            .map(|(id, step)| Node {
                build_secs: step.core_secs / speed.power().max(MIN_POWER) * speed.correction,
                inputs: std::mem::take(&mut inputs[id]),
                upload: here.uploads(&wanted[id]),
            })
            .collect();
        let path_secs: Vec<f64> = here
            .sizes
            .iter()
            .map(|s| speed.up().path_secs(*s))
            .collect();
        let picked = pick(&nodes, &roots, &path_secs);

        let mut sent = BTreeSet::new();
        for id in picked.reuse {
            sent.extend(nodes[id].upload.iter().flatten().copied());
            self.reuse.extend(wanted[id].iter().map(|p| (*p).clone()));
        }
        let mut fetched = root_fetches;
        let order: HashMap<usize, usize> = picked
            .build
            .iter()
            .enumerate()
            .map(|(new, old)| (*old, new))
            .collect();
        for id in picked.build {
            fetched.extend(&fetches[id]);
            let mut step = steps[id].take().expect("each step is built once");
            step.inputs = nodes[id]
                .inputs
                .iter()
                .filter_map(|i| order.get(i).copied())
                .collect();
            self.add(&step, probe);
            self.steps.push(step);
        }
        (self.fetch_bytes, self.fetch_unpacked) = g.download_bytes(index, &fetched);
        self.work.chain_secs = chain_secs(&self.steps, |i| self.steps[i].secs(speed));
        self.reuse_paths = sent.len();
        self.reuse_bytes = sent.iter().map(|i| here.sizes[*i]).sum();
        self.heavy.sort();
        Ok(())
    }

    fn add(&mut self, step: &Step, probe: &Probe) {
        if !step.req.met_by(probe) {
            self.beyond.insert(step.req.clone());
        }
        if step.heavy {
            self.work.heavy += 1;
            let name = step.drv.name().trim_end_matches(".drv");
            self.heavy.push(name.to_string());
        } else {
            self.work.trivial += 1;
        }
        // `trivial` steps are charged a fixed time each; add what is above it.
        self.work.heavy_core_secs += if step.heavy {
            step.core_secs
        } else {
            (step.core_secs - TRIVIAL_SECS).max(0.0)
        };
    }

    /// What a result built elsewhere takes to bring back: paths and bytes.
    /// `running` names what the destination runs now, if known; build-only
    /// outputs stay behind.
    pub fn result_size(&self, running: Option<&HashSet<String>>) -> Result<(usize, u64)> {
        let stays = |p: &str| running.map_or(p.ends_with("-deps"), |r| !r.contains(p));
        let back: Vec<&Step> = self
            .steps
            .iter()
            .filter(|s| !stays(package_of(&s.drv)))
            .collect();
        let names = back.iter().map(|s| package_of(&s.drv).to_string());
        let sizes = nix::earlier_sizes(&names.collect())?;
        let size = |s: &&Step| {
            let unknown = if s.heavy {
                UNKNOWN_OUTPUT
            } else {
                SMALL_OUTPUT
            };
            sizes.get(package_of(&s.drv)).copied().unwrap_or(unknown)
        };
        Ok((back.len(), back.iter().map(size).sum()))
    }

    /// What it would take to have a helper build the steps its entry accepts.
    pub fn offload(&self, helper: &Helper, here: &Speed) -> Result<Option<Offload>> {
        let Helper {
            entry,
            name,
            remote: to,
            probe,
            speed: there,
        } = *helper;
        let moved: BTreeSet<usize> = (0..self.steps.len())
            .filter(|i| entry.covers(&self.steps[*i].req))
            .collect();
        if moved.is_empty() {
            return Ok(None);
        }
        // What they need that is already here. Nix has the helper use its own
        // caches first (builders-use-substitutes).
        let mut needs: BTreeSet<StorePath> = BTreeSet::new();
        for i in &moved {
            let drv = read_drv(&self.steps[*i].drv)?;
            needs.extend(drv.input_srcs.iter().cloned());
            for (d, outs) in &drv.input_drvs {
                let input = read_drv(d)?;
                needs.extend(
                    outs.iter()
                        .filter_map(|o| Some(input.outputs.get(o)?.path.clone())),
                );
            }
        }
        let up = Here::find(to, needs.iter(), &probe.caches, there)?.sizes;
        // What is not built yet, going by its predecessor.
        let between: BTreeSet<usize> = moved
            .iter()
            .flat_map(|i| &self.steps[*i].inputs)
            .filter(|i| !moved.contains(i))
            .copied()
            .collect();
        let names = moved
            .iter()
            .chain(&between)
            .map(|i| package_of(&self.steps[*i].drv));
        let sizes = nix::earlier_sizes(&names.map(String::from).collect())?;
        let size = |i: &usize| {
            sizes
                .get(package_of(&self.steps[*i].drv))
                .copied()
                .unwrap_or(UNKNOWN_OUTPUT) as f64
        };
        // The Nix daemon makes these copies, path by path.
        let down = |i: &usize| there.down().stepwise_secs(1, size(i));
        let up_bytes = up.iter().sum::<u64>() as f64 + between.iter().map(size).sum::<f64>();
        let up_secs = there.up().stepwise_secs(up.len() + between.len(), up_bytes);
        let chain = chain_secs(&self.steps, |i| {
            if moved.contains(&i) {
                self.steps[i].secs(there) + down(&i)
            } else {
                self.steps[i].secs(here)
            }
        });
        Ok(Some(Offload {
            to: name.clone(),
            core_secs: moved.iter().map(|i| self.steps[*i].core_secs).sum(),
            heavy: moved.iter().filter(|i| self.steps[**i].heavy).count(),
            cores: there.power(),
            transfer_secs: up_secs + moved.iter().map(down).sum::<f64>(),
            chain_secs: up_secs + chain,
        }))
    }
}

/// Assumed for a package with no earlier version here.
const UNKNOWN_OUTPUT: u64 = 50_000_000;
/// A config file, a unit, a tree of links.
const SMALL_OUTPUT: u64 = 4_000;
