//! When to send a result we already have instead of building it elsewhere.

/// One derivation a host would have to build.
#[derive(Debug)]
pub struct Node {
    pub build_secs: f64,
    /// Other nodes it needs.
    pub inputs: Vec<usize>,
    /// If its results are here: which store paths would have to be sent.
    pub upload: Option<Vec<usize>>,
}

#[derive(Debug, Default)]
pub struct Picked {
    pub build: Vec<usize>,
    pub reuse: Vec<usize>,
}

/// Works down from `roots`. A result is sent when that takes less time than
/// building it and everything only it has asked for so far.
pub fn pick(nodes: &[Node], roots: &[usize], path_secs: &[f64]) -> Picked {
    let mut out = Picked::default();
    let mut settled = vec![false; nodes.len()];
    let mut sent = vec![false; path_secs.len()];
    let mut todo = std::collections::VecDeque::from(roots.to_vec());
    while let Some(n) = todo.pop_front() {
        if std::mem::replace(&mut settled[n], true) {
            continue;
        }
        if let Some(paths) = &nodes[n].upload {
            let send: f64 = paths
                .iter()
                .filter(|p| !sent[**p])
                .map(|p| path_secs[*p])
                .sum();
            if send < subtree_secs(nodes, n, &settled) {
                paths.iter().for_each(|p| sent[*p] = true);
                out.reuse.push(n);
                continue;
            }
        }
        out.build.push(n);
        todo.extend(&nodes[n].inputs);
    }
    out.build.sort_unstable();
    out.reuse.sort_unstable();
    out
}

fn subtree_secs(nodes: &[Node], root: usize, settled: &[bool]) -> f64 {
    let mut seen = vec![false; nodes.len()];
    seen[root] = true;
    let mut todo = vec![root];
    let mut total = 0.0;
    while let Some(n) = todo.pop() {
        total += nodes[n].build_secs;
        for &i in &nodes[n].inputs {
            if !settled[i] && !std::mem::replace(&mut seen[i], true) {
                todo.push(i);
            }
        }
    }
    total
}

/// Caches serve compressed files; we send paths unpacked.
const CACHE_COMPRESSION: f64 = 3.0;

/// Whether a host gets a path sooner from its cache than over `link_bps`.
/// Without measurements, prefer the cache, as Nix itself does.
pub fn cache_wins(link_bps: Option<f64>, cache_bps: Option<f64>) -> bool {
    match (link_bps, cache_bps) {
        (Some(link), Some(cache)) => cache * CACHE_COMPRESSION >= link,
        _ => true,
    }
}
