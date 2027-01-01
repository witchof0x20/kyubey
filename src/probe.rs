//! A read-only snapshot of one machine.
use crate::types::CacheUrl;
use anyhow::{Context, Result, bail};
use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

/// Runs under `sh -s` on Linux and macOS.
pub const SCRIPT: &str = r#"
PATH="$PATH:/run/current-system/sw/bin:/nix/var/nix/profiles/default/bin:/usr/bin:/bin:/usr/sbin:/sbin"
echo kyubey-probe=1
k=$(uname -s); echo "kernel=$k"
echo "cpus=$(getconf _NPROCESSORS_ONLN)"
echo "load=$(uptime | sed 's/.*load average[s]*: *//; s/[, ].*//')"
if [ "$k" = Darwin ]; then
  idle=$(top -l 2 -n 0 -s 3 | awk '/CPU usage/ {v=$7} END {sub("%","",v); print v}')
  bat=0; pmset -g batt 2>/dev/null | grep -q 'Battery Power' && bat=1
else
  # Long enough to average over short spikes.
  a=$(head -n 1 /proc/stat); sleep 3; b=$(head -n 1 /proc/stat)
  idle=$(printf '%s\n%s\n' "$a" "$b" | awk '{t=0; for(i=2;i<=9;i++) t+=$i; d=$5+$6; if(NR==1){t0=t;d0=d}} END {p=(t>t0)?100*(d-d0)/(t-t0):0; if(p<0)p=0; if(p>100)p=100; printf "%.1f", p}')
  bat=0
  for s in /sys/class/power_supply/*; do
    [ "$(cat "$s/type" 2>/dev/null)" = Battery ] || continue
    [ "$(cat "$s/scope" 2>/dev/null)" = Device ] && continue
    [ "$(cat "$s/status" 2>/dev/null)" = Discharging ] && bat=1
  done
fi
echo "idle_pct=$idle"
echo "disk_free_kb=$(df -Pk /nix/store | awk 'NR==2{print $4}')"
echo "battery=$bat"
n() { nix --extra-experimental-features nix-command "$@" 2>/dev/null; }
{ n config show || n show-config; } | sed -nE 's/^(system|extra-platforms|max-jobs|system-features) = ?/nix.\1=/p'
echo "trusted=$({ nix --extra-experimental-features nix-command store ping 2>&1; } | grep -q '^Trusted: 1' && echo 1 || echo 0)"
b=$({ n config show || n show-config; } | sed -nE 's/^builders = ?//p')
case "$b" in @*) b=$(sed 's/#.*//' "${b#@}" 2>/dev/null | tr '\n' ';') ;; esac
echo "builders=$b"
echo "substituters=$({ n config show || n show-config; } | sed -nE 's/^substituters = ?//p')"
echo "builds=$({ ps -A -o user:32= 2>/dev/null || ps -A -o user=; } | tr -d ' ' | grep -E '^_?nixbld' | sort -u | wc -l | tr -d ' ')"
echo end=1
"#;

#[derive(Clone, Debug)]
pub struct Probe {
    pub kernel: String,
    pub cpus: u32,
    pub load: f64,
    pub idle_pct: f64,
    pub disk_free_kb: u64,
    pub on_battery: bool,
    pub system: String,
    pub extra_platforms: BTreeSet<String>,
    pub max_jobs: u32,
    pub features: BTreeSet<String>,
    /// Whether our user may override that host's Nix settings.
    pub trusted_user: bool,
    /// Builders from that host's own Nix configuration.
    pub builders: String,
    /// Derivations being built there right now, by anyone.
    pub builds: u32,
    /// Binary caches in that host's own Nix configuration.
    pub caches: Vec<CacheUrl>,
}

impl Probe {
    pub fn parse(text: &str) -> Result<Self> {
        let mut body = text
            .strip_prefix("kyubey-probe=1\n")
            .and_then(|t| t.strip_suffix("end=1\n"))
            .context("incomplete probe output")?
            .lines()
            .map(|l| {
                l.split_once('=')
                    .with_context(|| format!("malformed probe line {l:?}"))
            })
            .try_fold(BTreeMap::new(), |mut m, kv| {
                let (k, v) = kv?;
                if m.insert(k, v).is_some() {
                    bail!("duplicate probe field {k}");
                }
                Ok(m)
            })?;
        let mut take = |k: &str| {
            body.remove(k)
                .with_context(|| format!("probe is missing {k}"))
        };
        let words = |s: &str| s.split_ascii_whitespace().map(String::from).collect();
        let p = Self {
            kernel: take("kernel")?.into(),
            cpus: num("cpus", take("cpus")?)?,
            load: num("load", take("load")?)?,
            idle_pct: num("idle_pct", take("idle_pct")?)?,
            disk_free_kb: num("disk_free_kb", take("disk_free_kb")?)?,
            on_battery: flag("battery", take("battery")?)?,
            system: take("nix.system")?.into(),
            extra_platforms: words(take("nix.extra-platforms")?),
            max_jobs: num("max-jobs", take("nix.max-jobs")?)?,
            features: words(take("nix.system-features")?),
            trusted_user: flag("trusted", take("trusted")?)?,
            builders: take("builders")?.into(),
            builds: num("builds", take("builds")?)?,
            caches: take("substituters")?
                .split_ascii_whitespace()
                .filter_map(|u| CacheUrl::try_from(u.trim_end_matches('/').to_string()).ok())
                .collect(),
        };
        if let Some(k) = body.keys().next() {
            bail!("unexpected probe field {k:?}");
        }
        if p.cpus == 0 || !(0.0..=100.0).contains(&p.idle_pct) || !(0.0..1e6).contains(&p.load) {
            bail!("probe values out of range");
        }
        Ok(p)
    }

    pub fn supports_system(&self, system: &str) -> bool {
        system == "builtin" || self.system == system || self.extra_platforms.contains(system)
    }
}

fn num<T: FromStr>(k: &str, v: &str) -> Result<T> {
    v.parse()
        .ok()
        .with_context(|| format!("probe field {k} is not a valid number: {v:?}"))
}

fn flag(k: &str, v: &str) -> Result<bool> {
    match v {
        "0" => Ok(false),
        "1" => Ok(true),
        _ => bail!("probe field {k} is not a flag: {v:?}"),
    }
}
