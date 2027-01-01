//! How long builds really took, compared with the guess.
use crate::types::HostName;
use serde::{Deserialize, Serialize};

const KEEP: usize = 200;
const RECENT: usize = 10;
/// Shorter builds mostly measure overhead.
const MIN_SECS: f64 = 20.0;

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct History {
    runs: Vec<Run>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Run {
    at: u64,
    builder: HostName,
    /// Before any correction, so corrections do not compound.
    guessed_secs: f64,
    actual_secs: f64,
}

impl History {
    pub fn record(&mut self, builder: HostName, guessed_secs: f64, actual_secs: f64, at: u64) {
        if actual_secs < MIN_SECS {
            return;
        }
        self.runs.push(Run {
            at,
            builder,
            guessed_secs,
            actual_secs,
        });
        let excess = self.runs.len().saturating_sub(KEEP);
        self.runs.drain(..excess);
    }

    /// Median of actual/guessed over this builder's recent runs.
    pub fn correction(&self, builder: &HostName) -> f64 {
        let mut r: Vec<f64> = self
            .runs
            .iter()
            .rev()
            .filter(|r| r.builder == *builder && r.guessed_secs > 0.0)
            .take(RECENT)
            .map(|r| (r.actual_secs / r.guessed_secs).clamp(0.05, 20.0))
            .collect();
        r.sort_by(f64::total_cmp);
        r.get(r.len() / 2).copied().unwrap_or(1.0)
    }
}
