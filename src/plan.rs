//! Scoring. Pure: everything measured arrives in a `Candidate`.
use crate::{config::Config, transfer::Link, types::HostName};

/// Guesses for packages that were never built here.
pub const HEAVY_CORE_SECS: f64 = 300.0;
pub const BIG_PARALLEL_CORE_SECS: f64 = 3600.0;
/// One core each.
pub const REPACKAGE_SECS: f64 = 10.0;
pub const TRIVIAL_SECS: f64 = 0.5;
/// A busy or slow machine still gets somewhere.
pub const MIN_POWER: f64 = 0.2;
/// Starting Nix and settling what to do, seen in every run.
pub const START_SECS: f64 = 3.0;
/// Plans this close, as a fraction, are equally good.
const SAME: f64 = 0.05;
/// Below this, answering a question takes longer than picking wrong.
pub const WORTH_ASKING_SECS: f64 = 60.0;

#[derive(Clone, Debug, Default)]
pub struct Work {
    pub heavy_core_secs: f64,
    pub heavy: usize,
    pub trivial: usize,
    /// The longest run of steps that wait for each other, on this builder.
    pub chain_secs: f64,
}

/// Packages marked as heavy, built on a second machine meanwhile.
#[derive(Clone, Debug)]
pub struct Offload {
    pub to: HostName,
    pub core_secs: f64,
    pub heavy: usize,
    pub cores: f64,
    /// Sending what they need and bringing their results back.
    pub transfer_secs: f64,
    /// As in `Work`, with those packages on the other machine.
    pub chain_secs: f64,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub builder: HostName,
    pub local: bool,
    /// Send the flake and evaluate there, instead of sending derivations.
    pub remote_eval: bool,
    pub on_battery: bool,
    pub upload_bytes: u64,
    pub upload_paths: usize,
    /// Bytes per second from here to the builder, if measured.
    pub upload_bps: Option<f64>,
    /// Seconds to the builder and back, if measured.
    pub rtt: Option<f64>,
    pub eval_secs: f64,
    /// Free cores, counted in cores of this machine.
    pub cores: f64,
    /// Actual over guessed build time on this builder so far.
    pub correction: f64,
    pub work: Work,
    /// Downloading from caches, on the builder.
    pub fetch_secs: f64,
    /// Getting the result from the builder to where it belongs.
    pub delivery_secs: f64,
    /// What of that has to be uploaded from here.
    pub delivery_bytes: u64,
    pub offload: Option<Offload>,
}

impl Candidate {
    /// What is left for the builder itself.
    fn own_secs(&self) -> f64 {
        let moved = self.offload.as_ref().map_or(0.0, |o| o.core_secs);
        let small = self.work.trivial as f64 * TRIVIAL_SECS;
        ((self.work.heavy_core_secs - moved).max(0.0) + small) / self.cores.max(MIN_POWER)
    }

    pub fn guessed_build_secs(&self) -> f64 {
        match &self.offload {
            None => self.own_secs().max(self.work.chain_secs),
            Some(o) => {
                let theirs = o.core_secs / o.cores.max(MIN_POWER) + o.transfer_secs;
                self.own_secs().max(theirs).max(o.chain_secs)
            }
        }
    }
}

#[derive(Debug)]
pub struct Plan {
    pub candidate: Candidate,
    pub upload_secs: f64,
    pub build_secs: f64,
    /// Estimated seconds, weighted by preferences.
    pub score: f64,
}

impl Plan {
    pub fn secs(&self) -> f64 {
        let c = &self.candidate;
        c.eval_secs
            + self.upload_secs
            + c.fetch_secs
            + self.build_secs
            + c.delivery_secs
            + START_SECS
    }
}

#[derive(Debug, PartialEq)]
pub enum Decision {
    Run,
    Ask(Vec<String>),
    Impossible,
}

/// Best plan first.
pub fn rank(candidates: Vec<Candidate>, cfg: &Config) -> Vec<Plan> {
    let mut plans: Vec<Plan> = candidates
        .into_iter()
        .map(|c| {
            let link = Link {
                bps: c.upload_bps,
                rtt: c.rtt,
            };
            let upload_secs = link.stream_secs(c.upload_paths, c.upload_bytes);
            let build_secs = c.guessed_build_secs() * c.correction;
            let penalty = if c.local && c.on_battery {
                cfg.battery_penalty
            } else {
                1.0
            };
            // Battery is spent on our own share, not while another machine works.
            let own = if c.offload.is_some() {
                c.own_secs() * c.correction
            } else {
                build_secs
            };
            let score = c.eval_secs
                + upload_secs
                + c.fetch_secs
                + build_secs
                + own * (penalty - 1.0)
                + c.delivery_secs;
            Plan {
                candidate: c,
                upload_secs,
                build_secs,
                score,
            }
        })
        .collect();
    plans.sort_by(|a, b| a.score.total_cmp(&b.score));
    // The estimates are not that precise, and staying here moves nothing.
    let limit = plans.first().map_or(0.0, |p| p.score * (1.0 + SAME));
    let stay = |p: &Plan| p.candidate.local && !p.candidate.on_battery && p.score <= limit;
    if let Some(i) = plans.iter().position(stay) {
        plans[..=i].rotate_right(1);
    }
    plans
}

/// Whether the best plan may run unattended.
pub fn decide(plans: &[Plan], cfg: &Config) -> Decision {
    let Some(best) = plans.first() else {
        return Decision::Impossible;
    };
    let c = &best.candidate;
    let mut why = Vec::new();
    // Two ways of using the same builder are not worth a question.
    if let Some(next) = plans.iter().find(|p| p.candidate.builder != c.builder)
        && next.score <= best.score * (1.0 + cfg.close_margin)
        && best.score > WORTH_ASKING_SECS
        // Staying here needs no trust or transfers, so it wins a near tie.
        && !(c.local && !c.on_battery)
    {
        why.push(format!("{} is about as good", next.candidate.builder));
    }
    if c.local && c.on_battery && c.work.heavy > c.offload.as_ref().map_or(0, |o| o.heavy) {
        why.push("it builds here on battery".into());
    }
    if c.upload_bytes + c.delivery_bytes > cfg.ask_upload_mb.saturating_mul(1_000_000) {
        why.push(format!("it uploads more than {} MB", cfg.ask_upload_mb));
    }
    if c.upload_bytes + c.delivery_bytes > 0 && c.upload_bps.is_none() {
        why.push("the link speed is unknown (run `kyubey scan`)".into());
    }
    if why.is_empty() {
        Decision::Run
    } else {
        Decision::Ask(why)
    }
}
