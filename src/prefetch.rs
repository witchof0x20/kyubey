//! Comparing stores while Nix is still evaluating.
//!
//! Nix announces each derivation as it creates it, dependencies first, and
//! nearly all of them end up in the plan. So by the time evaluation is done,
//! hosts can already have been asked about most of them.
use crate::{
    exec::Remote,
    gather::{Asked, Closure, Graph, Need, read_drv},
    nix::{self, Target},
    timings::Timings,
    types::{HostName, StorePath},
};
use anyhow::{Context, Result, bail};
use std::{
    collections::{HashSet, VecDeque},
    io::{BufRead, BufReader, Read},
    os::unix::{fs::MetadataExt, process::CommandExt},
    process::{Child, Stdio},
    sync::{
        Mutex, OnceLock,
        mpsc::{Receiver, channel},
    },
    time::{SystemTime, UNIX_EPOCH},
};

/// What a host has said so far about which paths it lacks. Only for planning:
/// building and copying change the answers.
#[derive(Default)]
pub struct Memory(Mutex<Answers>);

#[derive(Default)]
struct Answers {
    asked: HashSet<StorePath>,
    missing: HashSet<StorePath>,
}

impl Memory {
    /// Like `nix::missing`, asking only about what is not known yet.
    pub fn missing<'a>(
        &self,
        host: &Remote,
        paths: impl IntoIterator<Item = &'a StorePath>,
    ) -> Result<HashSet<StorePath>> {
        self.missing_with(paths, |new| nix::missing(host, new.iter().copied()))
    }

    pub fn missing_with<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a StorePath>,
        ask: impl Fn(&[&'a StorePath]) -> Result<HashSet<StorePath>>,
    ) -> Result<HashSet<StorePath>> {
        let lock = || self.0.lock().unwrap_or_else(|e| e.into_inner());
        let paths: HashSet<&StorePath> = paths.into_iter().collect();
        let new: Vec<&StorePath> = {
            let known = lock();
            paths
                .iter()
                .filter(|p| !known.asked.contains(**p))
                .copied()
                .collect()
        };
        // Not while holding the lock: this can take seconds.
        let answer = if new.is_empty() {
            HashSet::new()
        } else {
            ask(&new)?
        };
        let mut known = lock();
        known.asked.extend(new.into_iter().cloned());
        known.missing.extend(answer);
        Ok(paths
            .into_iter()
            .filter(|p| known.missing.contains(*p))
            .cloned()
            .collect())
    }
}

/// A host to ask meanwhile, and what it answered.
#[derive(Default)]
pub struct Ahead {
    pub memory: Memory,
    /// Round trip and build times.
    pub about: OnceLock<(Option<f64>, Timings)>,
}

impl Ahead {
    pub fn about(&self, host: &Remote) -> (Option<f64>, Timings) {
        let ask = || match host {
            Remote::Local => (None, Timings::default()),
            r => (r.round_trip().ok(), Timings::of_host(r)),
        };
        self.about.get_or_init(ask).clone()
    }

    /// Nothing here may fail the evaluation; what goes wrong is asked again.
    fn work(
        &self,
        connect: &(dyn Fn() -> Option<Remote> + Sync),
        batches: Receiver<Vec<StorePath>>,
    ) {
        let Ok(first) = batches.recv() else { return };
        let Some(host) = connect() else { return };
        std::thread::scope(|s| {
            s.spawn(|| self.about(&host));
            let mut next = Some(first);
            while let Some(mut batch) = next {
                // Whatever piled up during the last question goes in the next.
                batch.extend(batches.try_iter().flatten());
                if self.memory.missing(&host, &batch).is_err() {
                    return;
                }
                next = batches.recv().ok();
            }
        });
    }
}

pub struct Helper<'a> {
    pub name: &'a HostName,
    pub ahead: &'a Ahead,
    pub connect: Box<dyn Fn() -> Option<Remote> + Sync + 'a>,
}

/// Derivations per question to other threads.
const BATCH: usize = 500;

/// The derivation in a line of Nix's log that announces one.
pub fn announced(line: &str) -> Option<StorePath> {
    let (_, path) = line
        .trim_end()
        .strip_prefix("instantiated '")?
        .split_once("' -> '")?;
    let path = StorePath::try_from(path.strip_suffix('\'')?.to_string()).ok()?;
    path.is_drv().then_some(path)
}

/// Kills the evaluation if we leave early.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Evaluate `installable` here. `local` finds out meanwhile what this machine
/// lacks. Once there is a sign of work to do, a derivation that is new or
/// `pending` work from last time, `others` are asked as well and `start_work`
/// is called.
pub fn evaluate(
    installable: &str,
    local: &Ahead,
    others: &[Helper],
    pending: bool,
    only_new: bool,
    start_work: impl FnOnce(),
) -> Result<Target> {
    let start = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let mut c = nix::eval_command(installable);
    c.arg0("nix")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut nix = Running(c.spawn().context("starting nix")?);
    let mut stdout = nix.0.stdout.take().expect("stdout is piped");
    let stderr = BufReader::new(nix.0.stderr.take().expect("stderr is piped"));

    let mut tail: VecDeque<String> = VecDeque::new();
    let text = std::thread::scope(|s| -> Result<String> {
        let output = s.spawn(move || {
            let mut text = String::new();
            stdout.read_to_string(&mut text).map(|_| text)
        });
        let (to_local, batches) = channel();
        s.spawn(move || local.work(&|| Some(Remote::Local), batches));
        let to_others: Vec<_> = others
            .iter()
            .map(|h| {
                let (tx, batches) = channel();
                s.spawn(move || h.ahead.work(&*h.connect, batches));
                tx
            })
            .collect();

        let mut seen: HashSet<StorePath> = HashSet::new();
        let (mut here, mut there) = (Vec::new(), Vec::new());
        let mut start_work = Some(start_work);
        let mut work_to_do = pending;
        if pending && let Some(f) = start_work.take() {
            f();
        }
        for line in stderr.split(b'\n') {
            let line = String::from_utf8_lossy(&line?).into_owned();
            let Some(drv) = announced(&line) else {
                // For the error message, if it comes to that.
                tail.push_back(line);
                if tail.len() > 400 {
                    tail.pop_front();
                }
                continue;
            };
            if !seen.insert(drv.clone()) {
                continue;
            }
            let new = std::fs::symlink_metadata(drv.as_str()).is_ok_and(|m| m.ctime() >= start);
            if new {
                work_to_do = true;
                if let Some(f) = start_work.take() {
                    f();
                }
            }
            if let Ok(d) = read_drv(&drv) {
                here.extend(d.outputs.into_values().map(|o| o.path));
                if new || !only_new {
                    there.extend(d.input_srcs);
                }
            }
            if new || !only_new {
                there.push(drv);
            }
            if here.len() >= BATCH {
                let _ = to_local.send(std::mem::take(&mut here));
            }
            if work_to_do && there.len() >= BATCH {
                for tx in &to_others {
                    let _ = tx.send(there.clone());
                }
                there.clear();
            }
        }
        let _ = to_local.send(here);
        if work_to_do {
            for tx in &to_others {
                let _ = tx.send(there.clone());
            }
        }
        // Dropping the senders lets the helpers finish.
        drop((to_local, to_others));
        Ok(output.join().expect("reading output panicked")?)
    })?;

    let status = nix.0.wait()?;
    if !status.success() {
        bail!(
            "nix failed ({status}): {}",
            error_text(tail.make_contiguous())
        );
    }
    nix::parse_target(&text, installable)
}

/// The error at the end of a log full of other things.
fn error_text(lines: &[String]) -> String {
    let start = lines.iter().rposition(|l| l.starts_with("error"));
    let lines = &lines[start.unwrap_or(0)..];
    // Nix puts the actual message last, after the trace.
    lines[lines.len().saturating_sub(12)..]
        .join("\n")
        .trim()
        .to_string()
}

/// Compare stores for last time's plan, whose paths are mostly the same. Only
/// fills in what is remembered; whatever fails is asked again later.
pub fn warm_up(target: &Target, flake: &nix::Flake, hosts: &[(&Ahead, Remote)]) {
    let cache = crate::gather::PUBLIC_CACHE.to_string();
    let Ok(cache) = crate::types::CacheUrl::try_from(cache) else {
        return;
    };
    let caches = [cache];
    let asked: Vec<Asked> = hosts
        .iter()
        .map(|(a, r)| Asked {
            host: r,
            caches: &caches,
            memory: &a.memory,
        })
        .collect();
    std::thread::scope(|s| {
        s.spawn(|| {
            let Ok(closure) = Closure::load(&target.drv_path) else {
                return;
            };
            std::thread::scope(|t| {
                for a in &asked {
                    let closure = &closure;
                    t.spawn(move || Need::transfer(a.host, a.memory, closure, flake));
                }
            });
        });
        let _ =
            Graph::foresee(target, &asked).and_then(|()| Graph::load(target, &asked, |_, _| true));
    });
}
