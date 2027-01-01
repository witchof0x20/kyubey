//! What each run was expected to take and what it took. One JSON object per
//! line in `runs.jsonl`, in the data dir; nothing is ever sent anywhere.
use crate::{
    plan::{Plan, START_SECS},
    transfer::Delivered,
    types::HostName,
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Phases {
    /// Sending the plan and finished results to the builder.
    pub send: f64,
    /// Building, including downloads from caches.
    pub build: f64,
    /// Getting the result to where it belongs.
    pub deliver: f64,
}

impl Phases {
    pub fn total(&self) -> f64 {
        self.send + self.build + self.deliver
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunLog {
    pub at: u64,
    pub project: String,
    pub what: String,
    pub network: String,
    pub builder: HostName,
    pub heavy_on: Option<HostName>,
    pub to_compile: usize,
    pub small: usize,
    pub upload_bytes: u64,
    pub fetch_bytes: u64,
    pub estimated: Phases,
    pub actual: Phases,
    /// How the delivery went in detail.
    #[serde(default)]
    pub delivered: Option<Delivered>,
    /// "done", or why it ended.
    pub outcome: String,
}

/// One line per activation in `activations.jsonl`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Activation {
    pub at: u64,
    pub project: String,
    pub host: HostName,
    pub mode: String,
    pub secs: f64,
    pub outcome: String,
}

/// The plan's estimate, split the way the clock will be.
pub fn estimate(p: &Plan) -> Phases {
    let c = &p.candidate;
    Phases {
        send: p.upload_secs + if c.remote_eval { c.eval_secs } else { 0.0 },
        build: c.fetch_secs + p.build_secs + START_SECS,
        deliver: c.delivery_secs,
    }
}

/// How long the building itself took, or `None` if downloading was most of it
/// and it says little about the builder.
pub fn build_only(build_secs: f64, fetch_secs: f64) -> Option<f64> {
    (fetch_secs < build_secs / 2.0).then_some(build_secs - fetch_secs)
}

/// Blend a measured transfer into a known speed. Small ones say too little.
pub fn learn_speed(known: Option<f64>, bytes: u64, secs: f64) -> Option<f64> {
    if bytes < 20_000_000 || secs < 2.0 {
        return known;
    }
    let seen = bytes as f64 / secs;
    Some(known.map_or(seen, |k| (k + seen) / 2.0))
}
