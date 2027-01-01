//! What a scan looks like while it runs, and its result on a terminal.
use crate::{
    topology::{Link, Scan},
    types::HostName,
};
use console::{Emoji, style};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use std::{collections::BTreeMap, sync::Mutex, time::Duration};

pub enum Event {
    Connected {
        via: String,
    },
    Unreachable {
        why: String,
    },
    /// Found out which others it can reach.
    Peers {
        reached: usize,
        of: usize,
    },
    Cache {
        bps: f64,
    },
    /// Found out how fast it unpacks downloads.
    Unpack {
        bps: f64,
    },
    /// Part of a speed test.
    Transfer {
        up: bool,
        done: u64,
        total: u64,
    },
    /// A speed test's result.
    Speed {
        up: bool,
        bps: Option<f64>,
    },
    Done,
    /// Something worth telling that does not fit the above.
    Note(String),
}

pub trait Watch: Sync {
    fn event(&self, host: &HostName, e: Event);
}

/// For logs and pipes: only what went wrong.
pub struct Plain;

impl Watch for Plain {
    fn event(&self, host: &HostName, e: Event) {
        match e {
            Event::Unreachable { why } => eprintln!("{host}: unreachable: {why}"),
            Event::Note(text) => eprintln!("{host}: {text}"),
            _ => {}
        }
    }
}

const UP: Emoji = Emoji("↑", "up");
const DOWN: Emoji = Emoji("↓", "down");
const YES: Emoji = Emoji("✓", "ok");
const NO: Emoji = Emoji("✗", "x");

/// "5.3 MB/s", always as wide.
pub fn rate(bps: f64) -> String {
    match bps {
        b if b >= 1e9 => format!("{:>5.1} GB/s", b / 1e9),
        b if b >= 1e6 => format!("{:>5.1} MB/s", b / 1e6),
        b => format!("{:>5.0} kB/s", b / 1e3),
    }
}

/// Green when fast, red when painful.
fn graded(bps: f64) -> String {
    let text = style(rate(bps));
    match bps {
        b if b >= 20e6 => text.green().bold(),
        b if b >= 3e6 => text.green(),
        b if b >= 5e5 => text.yellow(),
        _ => text.red(),
    }
    .to_string()
}

#[derive(Default)]
struct Row {
    via: String,
    up: Option<f64>,
    down: Option<f64>,
    cache: Option<f64>,
    unpack: Option<f64>,
    peers: Option<(usize, usize)>,
    /// What happens next, while it is not done.
    stage: &'static str,
}

impl Row {
    fn text(&self) -> String {
        let mut parts = Vec::new();
        for (sign, bps) in [(UP, self.up), (DOWN, self.down)] {
            parts.extend(bps.map(|b| format!("{sign} {}", graded(b))));
        }
        parts.extend(self.cache.map(|b| format!("cache {}", graded(b))));
        parts.extend(self.unpack.map(|b| format!("unpacks {}", graded(b))));
        parts.extend(self.peers.map(|(n, of)| format!("reaches {n}/{of}")));
        for text in [self.via.as_str(), self.stage] {
            if !text.is_empty() {
                parts.push(style(text).dim().to_string());
            }
        }
        parts.join("  ")
    }
}

/// A line per host that fills in as results arrive.
pub struct Fancy {
    lines: MultiProgress,
    bars: BTreeMap<HostName, ProgressBar>,
    rows: Mutex<BTreeMap<HostName, Row>>,
}

impl Fancy {
    /// `here` is this machine, which needs no connection.
    pub fn new<'a>(hosts: impl IntoIterator<Item = &'a HostName>, here: &'a HostName) -> Self {
        let lines = MultiProgress::new();
        let others = hosts.into_iter().filter(|h| *h != here);
        let hosts: Vec<_> = others.chain([here]).collect();
        let width = hosts.iter().map(|h| h.as_str().len()).max().unwrap_or(0);
        let bars = hosts
            .into_iter()
            .map(|h| {
                let bar = lines.add(ProgressBar::new_spinner());
                bar.set_style(Self::waiting());
                bar.set_prefix(format!("{:<width$}", h.as_str()));
                bar.set_message(style("connecting ...").dim().to_string());
                if h == here {
                    bar.set_message(style("this machine").dim().to_string());
                }
                bar.enable_steady_tick(Duration::from_millis(90));
                (h.clone(), bar)
            })
            .collect();
        Self {
            lines,
            bars,
            rows: Mutex::default(),
        }
    }

    fn waiting() -> ProgressStyle {
        ProgressStyle::with_template("{spinner:.cyan} {prefix:.bold}  {wide_msg}")
            .expect("valid template")
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏", " "])
    }

    fn moving(up: bool) -> ProgressStyle {
        let (sign, color) = if up { (UP, "magenta") } else { (DOWN, "cyan") };
        let template = format!(
            "{{spinner:.cyan}} {{prefix:.bold}}  {sign} {{bar:24.{color}/black.bright}} {{decimal_bytes:>9}} {{decimal_bytes_per_sec}}"
        );
        ProgressStyle::with_template(&template)
            .expect("valid template")
            .progress_chars("━╸─")
    }

    fn finish(bar: &ProgressBar, mark: &str, text: String) {
        bar.set_style(
            ProgressStyle::with_template(&format!("{mark} {{prefix:.bold}}  {{wide_msg}}"))
                .expect("valid template"),
        );
        bar.finish_with_message(text);
    }
}

impl Watch for Fancy {
    fn event(&self, host: &HostName, e: Event) {
        let Some(bar) = self.bars.get(host) else {
            return;
        };
        let mut rows = self.rows.lock().unwrap_or_else(|e| e.into_inner());
        let row = rows.entry(host.clone()).or_default();
        match e {
            Event::Connected { via } => {
                row.via = format!("via {via}");
                row.stage = "asking whom it reaches ...";
            }
            Event::Unreachable { why } => {
                // The end of an ssh error says what matters.
                let why = why.rsplit(": ").next().unwrap_or(&why).trim();
                let text = style(format!("unreachable, {}", why.to_lowercase()))
                    .dim()
                    .to_string();
                return Self::finish(bar, &style(NO).red().to_string(), text);
            }
            Event::Peers { reached, of } => {
                row.peers = Some((reached, of));
                row.stage = "waiting for its turn ...";
            }
            Event::Cache { bps } => row.cache = Some(bps),
            Event::Unpack { bps } => row.unpack = Some(bps),
            Event::Transfer { up, done, total } => {
                if done == 0 {
                    bar.set_style(Self::moving(up));
                    bar.reset();
                    bar.set_length(total);
                }
                return bar.set_position(done);
            }
            Event::Speed { up, bps } => {
                *(if up { &mut row.up } else { &mut row.down }) = bps;
                bar.set_style(Self::waiting());
            }
            Event::Done => {
                row.stage = "";
                return Self::finish(bar, &style(YES).green().to_string(), row.text());
            }
            Event::Note(text) => {
                let _ = self.lines.println(format!("  {host}: {text}"));
                return;
            }
        }
        bar.set_message(row.text());
    }
}

/// Who reaches whom, as a grid. Hosts nobody reached and that we could not ask
/// are left out.
pub fn grid(s: &Scan) -> String {
    let asked: Vec<&HostName> = s.links.keys().collect();
    let width = asked.iter().map(|h| h.as_str().len()).max().unwrap_or(0) + 3;
    let mut out = format!("{:width$}", "");
    for i in 1..=asked.len() {
        out += &format!("{i:>3}");
    }
    out.push('\n');
    for (i, from) in asked.iter().enumerate() {
        out += &format!("{:>2} {:<w$}", i + 1, from.as_str(), w = width - 3);
        for to in &asked {
            let mark = match s.links[*from].get(*to) {
                _ if from == to => style("·").dim(),
                Some(Link::Direct) => style("●").green(),
                Some(Link::Unverified) => style("○").yellow(),
                Some(Link::Mismatch) => style("!").red().bold(),
                Some(Link::None) | None => style("─").dim(),
            };
            out += &format!("  {mark}");
        }
        out.push('\n');
    }
    out += "   row reaches column:  ● yes  ─ no";
    let any = |l: Link| s.links.values().flat_map(|r| r.values()).any(|x| *x == l);
    if any(Link::Unverified) {
        out += "  ○ answered, identity unknown";
    }
    if any(Link::Mismatch) {
        out += "  ! a different machine answered";
    }
    out
}
