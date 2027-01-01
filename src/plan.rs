//! Scoring. Pure: everything measured arrives in a `Candidate`.
use crate::{config::Config, types::HostName};

/// Guesses until real build timings are recorded.
pub const HEAVY_CORE_SECS: f64 = 300.0;
pub const BIG_PARALLEL_CORE_SECS: f64 = 3600.0;
pub const TRIVIAL_SECS: f64 = 0.5;
/// Below this, answering a question takes longer than picking wrong.
const WORTH_ASKING_SECS: f64 = 60.0;
/// Assumed when a link has never been measured.
pub const UNKNOWN_BPS: f64 = 1e6;

#[derive(Clone, Debug, Default)]
pub struct Work {
    pub heavy_core_secs: f64,
    pub heavy: usize,
    pub trivial: usize,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub builder: HostName,
    pub local: bool,
    /// Send the flake and evaluate there, instead of sending derivations.
    pub remote_eval: bool,
    pub on_battery: bool,
    pub upload_bytes: u64,
    /// Bytes per second from here to the builder, if measured.
    pub upload_bps: Option<f64>,
    pub eval_secs: f64,
    pub cores: f64,
    /// Actual over guessed build time on this builder so far.
    pub correction: f64,
    pub work: Work,
}

impl Candidate {
    pub fn guessed_build_secs(&self) -> f64 {
        self.work.heavy_core_secs / self.cores.max(1.0) + self.work.trivial as f64 * TRIVIAL_SECS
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
        self.candidate.eval_secs + self.upload_secs + self.build_secs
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
            let upload_secs = c.upload_bytes as f64 / c.upload_bps.unwrap_or(UNKNOWN_BPS).max(1.0);
            let build_secs = c.guessed_build_secs() * c.correction;
            let penalty = if c.local && c.on_battery {
                cfg.battery_penalty
            } else {
                1.0
            };
            let score = c.eval_secs + upload_secs + build_secs * penalty;
            Plan {
                candidate: c,
                upload_secs,
                build_secs,
                score,
            }
        })
        .collect();
    plans.sort_by(|a, b| a.score.total_cmp(&b.score));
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
    {
        why.push(format!("{} is about as good", next.candidate.builder));
    }
    if c.local && c.on_battery && c.work.heavy > 0 {
        why.push("it builds here on battery".into());
    }
    if c.upload_bytes > cfg.ask_upload_mb.saturating_mul(1_000_000) {
        why.push(format!("it uploads more than {} MB", cfg.ask_upload_mb));
    }
    if c.upload_bytes > 0 && c.upload_bps.is_none() {
        why.push("the link speed is unknown (run `kyubey scan`)".into());
    }
    if why.is_empty() {
        Decision::Run
    } else {
        Decision::Ask(why)
    }
}
