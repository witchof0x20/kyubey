//! Core limits for hosts that are also used for other things.
use crate::{
    hosts::{Cores, Host},
    probe::Probe,
};

/// Whole idle cores, minus the reserve, but always at least one.
pub fn dynamic_limit(cpus: u32, idle_pct: f64, reserve: u32) -> u32 {
    let idle = (f64::from(cpus) * idle_pct / 100.0).floor() as u32;
    idle.saturating_sub(reserve).max(1)
}

/// The limit to pass to Nix, or `None` to leave it to the host.
pub fn limit(host: Option<&Host>, probe: &Probe) -> Option<u32> {
    let host = host?;
    match host.cores {
        Cores::Nix => None,
        Cores::Fixed(n) => Some(n.get()),
        Cores::Dynamic => Some(dynamic_limit(
            probe.cpus,
            probe.idle_pct,
            host.reserve_cores,
        )),
    }
}

/// Cores a build can realistically expect right now, for estimates.
pub fn expected(limit: Option<u32>, probe: &Probe) -> f64 {
    let idle = (f64::from(probe.cpus) * probe.idle_pct / 100.0).max(1.0);
    limit.map_or(idle, |l| idle.min(f64::from(l)))
}

/// Divide a limit into (jobs, cores per job) without exceeding it.
pub fn split(limit: u32, heavy: usize) -> (u32, u32) {
    let most = (limit / 4).max(1);
    let jobs = u32::try_from(heavy).unwrap_or(most).clamp(1, most);
    (jobs, (limit / jobs).max(1))
}
