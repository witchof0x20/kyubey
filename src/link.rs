//! Carrying on when a connection drops.
use crate::types::HostName;
use anyhow::Error;
use std::time::{Duration, Instant};

/// The host stayed unreachable.
#[derive(Debug)]
pub struct Lost(pub HostName);

impl std::fmt::Display for Lost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lost the connection to {}", self.0)
    }
}
impl std::error::Error for Lost {}

/// The connection broke, as opposed to the command failing.
#[derive(Debug)]
pub struct Dropped;

impl std::fmt::Display for Dropped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the connection dropped")
    }
}
impl std::error::Error for Dropped {}

pub struct Patience {
    /// Between attempts to reconnect.
    pub poll: Duration,
    /// How long to keep trying after each drop.
    pub give_up: Duration,
}

impl Patience {
    pub fn minutes(minutes: u64) -> Self {
        Self {
            poll: Duration::from_secs(5),
            give_up: Duration::from_secs(minutes * 60),
        }
    }
}

/// However briefly each one lasts.
const MAX_DROPS: usize = 30;

#[derive(Debug)]
pub enum Failure {
    /// The work itself failed.
    Work(Error),
    Lost,
}

/// Do `work` over `link`, reconnecting and starting again when the link
/// breaks. `work` must be safe to repeat; Nix keeps what was finished.
/// `extra` is how often to also repeat a failure that left the link intact.
pub fn persist<L, T>(
    patience: &Patience,
    link: &mut L,
    mut extra: usize,
    alive: impl Fn(&L) -> bool,
    reconnect: impl Fn() -> Option<L>,
    mut work: impl FnMut(&L) -> anyhow::Result<T>,
) -> Result<T, Failure> {
    for _ in 0..MAX_DROPS {
        let e = match work(link) {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        if !e.is::<Dropped>() && alive(link) {
            if extra == 0 {
                return Err(Failure::Work(e));
            }
            extra -= 1;
            continue;
        }
        let since = Instant::now();
        *link = loop {
            if let Some(l) = reconnect() {
                break l;
            }
            if since.elapsed() >= patience.give_up {
                return Err(Failure::Lost);
            }
            std::thread::sleep(patience.poll);
        };
    }
    Err(Failure::Lost)
}
