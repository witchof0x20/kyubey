//! Which flake inputs moved, and by how much.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Input {
    /// Anything that identifies the version.
    pub rev: String,
    /// Seconds since 1970, or 0 if unknown.
    pub date: u64,
}

/// A flake's direct inputs by name.
pub type Inputs = BTreeMap<String, Input>;

/// From the `locks` part of flake metadata, or a flake.lock.
pub fn direct(locks: &Value) -> Inputs {
    let node = |name: &str| locks.get("nodes")?.get(name);
    let root = locks.get("root").and_then(Value::as_str).unwrap_or("root");
    let Some(inputs) = node(root).and_then(|r| r.get("inputs")?.as_object()) else {
        return Inputs::new();
    };
    let read = |(name, target): (&String, &Value)| {
        // An input that follows another is a list, and moves with that one.
        let locked = node(target.as_str()?)?.get("locked")?;
        let text = |k: &str| locked.get(k).and_then(Value::as_str);
        Some((
            name.clone(),
            Input {
                rev: text("rev").or(text("narHash"))?.to_string(),
                date: locked
                    .get("lastModified")
                    .and_then(Value::as_u64)
                    .unwrap_or(0),
            },
        ))
    };
    inputs.iter().filter_map(read).collect()
}

/// Year, month and day of a time since 1970. From Howard Hinnant's
/// `civil_from_days`.
fn civil(secs: u64) -> (u64, u64, u64) {
    let z = secs / 86_400 + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        yoe + era * 400 + u64::from(month <= 2),
        month,
        doy - (153 * mp + 2) / 5 + 1,
    )
}

fn day(i: &Input) -> String {
    let (y, m, d) = civil(i.date);
    format!("{y}-{m:02}-{d:02}")
}

/// One line per input that differs.
pub fn changes(old: &Inputs, new: &Inputs) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, n) in new {
        let text = match old.get(name) {
            None => "added".into(),
            Some(o) if o.rev == n.rev => continue,
            Some(o) if o.date == 0 || n.date == 0 => "changed".into(),
            Some(o) if day(o) == day(n) => format!("newer commit from {}", day(n)),
            Some(o) => format!("{} -> {}", day(o), day(n)),
        };
        out.insert(name.clone(), text);
    }
    for name in old.keys().filter(|k| !new.contains_key(*k)) {
        out.insert(name.clone(), "removed".into());
    }
    out
}
