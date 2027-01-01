use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use kyubey::{
    config::Config,
    cores,
    exec::{Remote, Session},
    gather::{Closure, Graph, Need},
    hosts::{self, HostsFile, Kind},
    nix,
    plan::{self, Candidate, Decision},
    probe::{self, Probe},
    state::{self, Network, Store},
    topology::{self, Link, Scan},
    trust::{TrustDb, parse_selection},
    types::HostName,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{IsTerminal, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

/// Decide where Nix should build, download and transfer.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Hosts file to use instead of the configured one.
    #[arg(long, global = true)]
    hosts: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a hosts file and keep it out of git.
    Init {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Show each host's load, idle cores, power and link speed.
    Hosts,
    /// Measure which hosts can reach each other, and our speed to them.
    Scan {
        /// Skip the speed test.
        #[arg(long)]
        no_speed: bool,
        /// Show the saved scan for this network.
        #[arg(long, conflicts_with = "no_speed")]
        cached: bool,
    },
    /// Choose which hosts may build for a project.
    Trust {
        #[arg(default_value = ".")]
        flake: String,
        /// Comma-separated hosts, or "none". Asks if omitted.
        #[arg(long)]
        set: Option<String>,
    },
    /// Show the options for a build. Builds and copies nothing.
    Plan {
        /// Only consider this builder. It must still be trusted.
        #[arg(long)]
        on: Option<HostArg>,
        #[command(subcommand)]
        what: What,
    },
    /// Print the effective configuration.
    Config,
}

#[derive(Subcommand)]
enum What {
    /// Like `nix build`.
    Build {
        #[arg(default_value = ".")]
        installable: String,
    },
    /// A system configuration; this machine's by default.
    Switch {
        host: Option<HostArg>,
        #[arg(long, default_value = ".")]
        flake: String,
    },
}

#[derive(Clone)]
struct HostArg(HostName);
impl std::str::FromStr for HostArg {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(Self(s.to_string().try_into()?))
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(&state::config_path()?)?;
    let store = Store::open()?;
    let load_hosts = || -> Result<HostsFile> {
        let path = match (&cli.hosts, &cfg.hosts_file) {
            (Some(p), _) | (None, Some(p)) => p.clone(),
            (None, None) => store
                .hosts_path()?
                .context("no hosts file yet; run `kyubey init`")?,
        };
        HostsFile::load(&path)
    };
    match cli.cmd {
        Cmd::Init { dir } => init(&dir, &store),
        Cmd::Hosts => show_hosts(&load_hosts()?, &store),
        Cmd::Scan { no_speed, cached } => scan(&load_hosts()?, &store, !no_speed, cached),
        Cmd::Trust { flake, set } => {
            let session = Session::new()?;
            let hosts = load_hosts()?;
            let url = nix::flake(&flake)?.url;
            let mut db = store.trust()?;
            let chosen = match set.as_deref() {
                None => ask_trust(&url, &hosts, session.local_name())?,
                Some("none") => BTreeSet::new(),
                Some(s) => s
                    .split(',')
                    .map(|w| {
                        let n = HostName::try_from(w.trim().to_string())?;
                        if !hosts.hosts.contains_key(&n) {
                            bail!("{n} is not in the hosts file");
                        }
                        Ok(n)
                    })
                    .collect::<Result<_>>()?,
            };
            db.set(&url, chosen);
            store.save_trust(&db)?;
            print_trust(&url, &db);
            Ok(())
        }
        Cmd::Plan { on, what } => make_plan(&load_hosts()?, &store, &cfg, on.map(|h| h.0), what),
        Cmd::Config => {
            print!("{}", toml::to_string(&cfg)?);
            Ok(())
        }
    }
}

fn init(dir: &Path, store: &Store) -> Result<()> {
    let dir = dir
        .canonicalize()
        .with_context(|| format!("{}", dir.display()))?;
    let path = dir.join(hosts::FILE_NAME);
    let git = |args: &[&str]| {
        Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(args)
            .output()
            .map(|o| o.status.success())
    };
    // Ignore it before it exists, so there is no moment it could be added.
    if git(&["rev-parse", "--is-inside-work-tree"]).unwrap_or(false) {
        if git(&["ls-files", "--error-unmatch", hosts::FILE_NAME])? {
            bail!(
                "{} is tracked by git; run `git rm --cached` on it first",
                path.display()
            );
        }
        if !git(&["check-ignore", "-q", hosts::FILE_NAME])? {
            let ignore = dir.join(".gitignore");
            let old = match std::fs::read_to_string(&ignore) {
                Ok(t) => t,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e).context("reading .gitignore"),
            };
            let sep = if old.is_empty() || old.ends_with('\n') {
                ""
            } else {
                "\n"
            };
            std::fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&ignore)?
                .write_all(format!("{sep}/{}\n", hosts::FILE_NAME).as_bytes())?;
            println!("added /{} to {}", hosts::FILE_NAME, ignore.display());
        }
    }
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut f) => {
            f.write_all(hosts::TEMPLATE.as_bytes())?;
            println!("created {}", path.display());
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            println!("keeping existing {}", path.display());
        }
        Err(e) => return Err(e.into()),
    }
    store.save_hosts_path(&path)
}

fn probe_all(session: &Session, hosts: &HostsFile) -> BTreeMap<HostName, Result<(Remote, Probe)>> {
    let mut remotes = session.connect_all(hosts);
    remotes.insert(session.local_name().clone(), Ok(Remote::Local));
    std::thread::scope(|s| {
        let jobs: Vec<_> = remotes
            .into_iter()
            .map(|(n, r)| {
                (
                    n,
                    s.spawn(move || {
                        let r = r?;
                        let p = Probe::parse(&r.script(probe::SCRIPT)?)?;
                        Ok((r, p))
                    }),
                )
            })
            .collect();
        jobs.into_iter()
            .map(|(n, j)| (n, j.join().expect("probe panicked")))
            .collect()
    })
}

fn show_hosts(hosts: &HostsFile, store: &Store) -> Result<()> {
    let session = Session::new()?;
    let scan = store.topology()?.adopt(&Network::current()).cloned();
    println!(
        "{:<18} {:<15} {:>5} {:>6} {:>5} {:>7} {:>8} {:>7} {:>9} {:>9}",
        "HOST", "SYSTEM", "CORES", "LOAD", "IDLE", "MAY USE", "DISK", "POWER", "UP", "DOWN"
    );
    for (n, r) in probe_all(&session, hosts) {
        let (_, p) = match r {
            Ok(x) => x,
            Err(e) => {
                println!("{n:<18} unreachable: {}", last_line(&e));
                continue;
            }
        };
        let limit = cores::limit(hosts.hosts.get(&n), &p);
        let reach = scan.as_ref().and_then(|s| s.reached.get(&n));
        println!(
            "{n:<18} {:<15} {:>5} {:>6.2} {:>4.0}% {:>7} {:>8} {:>7} {:>9} {:>9}",
            p.system,
            p.cpus,
            p.load,
            p.idle_pct,
            limit.map_or("nix".into(), |l| l.to_string()),
            bytes(p.disk_free_kb * 1024),
            if p.on_battery { "battery" } else { "ac" },
            speed(reach.and_then(|r| r.up_bps)),
            speed(reach.and_then(|r| r.down_bps)),
        );
    }
    Ok(())
}

fn scan(hosts: &HostsFile, store: &Store, speed_test: bool, cached: bool) -> Result<()> {
    let net = Network::current();
    let mut all = store.topology()?;
    if !cached {
        let session = Session::new()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        let mut new = topology::scan(&session, hosts, speed_test, now, &net);
        // Skipping the speed test should not forget earlier measurements.
        if let (false, Some(old)) = (speed_test, all.adopt(&net)) {
            for (n, r) in &mut new.reached {
                if let Some(o) = old.reached.get(n).filter(|o| o.via == r.via) {
                    (r.up_bps, r.down_bps) = (o.up_bps, o.down_bps);
                }
            }
        }
        all.networks.insert(net.key(), new);
        store.save_topology(&all)?;
    }
    let saved = all.adopt(&net).context("no saved scan for this network")?;
    println!("Network: {}", net.name());
    if saved.gateway.is_some() && saved.gateway != net.gateway {
        println!("Measured behind a different gateway; scan again if speeds look wrong.");
    }
    println!();
    print_scan(saved);
    Ok(())
}

fn print_scan(s: &Scan) {
    println!("From here:");
    for (n, r) in &s.reached {
        println!(
            "  {n:<18} via {:<28} up {:>9}  down {:>9}",
            r.via,
            speed(r.up_bps),
            speed(r.down_bps)
        );
    }
    println!("\nBetween hosts:");
    for (from, row) in &s.links {
        let of = |l: Link| {
            let v: Vec<_> = row
                .iter()
                .filter(|x| *x.1 == l)
                .map(|x| x.0.as_str())
                .collect();
            if v.is_empty() {
                "-".into()
            } else {
                v.join(", ")
            }
        };
        println!("  {from:<18} reaches {}", of(Link::Direct));
        for (l, what) in [
            (Link::Unverified, "answered, identity unknown"),
            (Link::Mismatch, "a different machine answered"),
            (Link::None, "no answer"),
        ] {
            if row.values().any(|x| *x == l) {
                println!("  {:<18}   {what}: {}", "", of(l));
            }
        }
    }
}

fn ask_trust(url: &str, hosts: &HostsFile, local: &HostName) -> Result<BTreeSet<HostName>> {
    let names: Vec<_> = hosts.hosts.keys().filter(|n| *n != local).collect();
    if !std::io::stdin().is_terminal() {
        bail!(
            "no builders chosen yet for {url}; run `kyubey trust`, or `kyubey trust --set HOST,...`"
        );
    }
    println!("Which hosts may build for {url}?");
    println!("A builder sees the project's sources and could tamper with the results.");
    for (i, n) in names.iter().enumerate() {
        println!("  {}) {n}", i + 1);
    }
    loop {
        print!("Numbers separated by commas, \"all\" or \"none\": ");
        std::io::stdout().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            bail!("no answer");
        }
        match parse_selection(&line, names.len()) {
            Ok(v) => return Ok(v.into_iter().map(|i| names[i].clone()).collect()),
            Err(e) => println!("{e}"),
        }
    }
}

fn print_trust(url: &str, db: &TrustDb) {
    let names: Vec<_> = db
        .get(url)
        .into_iter()
        .flatten()
        .map(HostName::as_str)
        .collect();
    let list = if names.is_empty() {
        "this machine only".into()
    } else {
        names.join(", ")
    };
    println!("{url}: {list}");
}

fn make_plan(
    hosts: &HostsFile,
    store: &Store,
    cfg: &Config,
    on: Option<HostName>,
    what: What,
) -> Result<()> {
    let session = Session::new()?;
    let local = session.local_name().clone();
    let (flake_ref, installable, target) = match what {
        What::Build { installable } => {
            let flake = installable.split('#').next().unwrap_or(".").to_string();
            (
                if flake.is_empty() { ".".into() } else { flake },
                installable,
                local.clone(),
            )
        }
        What::Switch { host, flake } => {
            let host = host.map_or_else(|| local.clone(), |h| h.0);
            let set = match hosts.hosts.get(&host).map(|h| h.kind).unwrap_or_default() {
                Kind::Nixos => "nixosConfigurations",
                Kind::Darwin => "darwinConfigurations",
                Kind::Builder => bail!("{host} is only a builder, not a switch target"),
            };
            let attr = format!("{flake}#{set}.\"{host}\".config.system.build.toplevel");
            (flake, attr, host)
        }
    };
    let flake = nix::flake(&flake_ref)?;

    let mut db = store.trust()?;
    if db.get(&flake.url).is_none() {
        let chosen = ask_trust(&flake.url, hosts, &local)?;
        db.set(&flake.url, chosen);
        store.save_trust(&db)?;
    }
    let trusted = db.get(&flake.url).context("trust was just saved")?;
    if let Some(h) = &on
        && *h != local
        && !trusted.contains(h)
    {
        bail!(
            "{h} is not trusted to build {}; see `kyubey trust`",
            flake.url
        );
    }
    let usable = HostsFile {
        hosts: hosts
            .hosts
            .iter()
            .filter(|(n, _)| trusted.contains(n) && on.as_ref().is_none_or(|o| o == *n))
            .map(|(n, h)| (n.clone(), h.clone()))
            .collect(),
    };

    eprintln!("evaluating {installable} ...");
    let (probes, evaluated) = std::thread::scope(|s| {
        let probes = s.spawn(|| probe_all(&session, &usable));
        let start = Instant::now();
        let root = nix::eval(&installable).map(|r| (r, start.elapsed().as_secs_f64()));
        (probes.join().expect("probe panicked"), root)
    });
    let (root, eval_secs) = evaluated?;
    eprintln!("comparing stores ...");

    let scan = store.topology()?.adopt(&Network::current()).cloned();
    let mut ruled_out: Vec<(HostName, String)> = Vec::new();
    let mut ready = Vec::new();
    for (n, r) in probes {
        if on.as_ref().is_some_and(|o| *o != n) {
            continue;
        }
        match r {
            Ok((r, p)) => ready.push((n, r, p)),
            Err(e) => ruled_out.push((n, format!("unreachable: {}", last_line(&e)))),
        }
    }
    let remotes: Vec<&Remote> = ready.iter().map(|(_, r, _)| r).collect();
    let (graph, transfers) = std::thread::scope(|s| {
        let graph = s.spawn(|| Graph::load(&root, &remotes));
        let transfers = Closure::load(&root).map(|closure| {
            std::thread::scope(|t| {
                let jobs: Vec<_> = remotes
                    .iter()
                    .map(|r| t.spawn(|| Need::transfer(r, &closure, &flake)))
                    .collect();
                jobs.into_iter()
                    .map(|j| j.join().expect("store comparison panicked"))
                    .collect::<Vec<_>>()
            })
        });
        (graph.join().expect("graph walk panicked"), transfers)
    });
    let graph = graph?;
    let needs = transfers?
        .into_iter()
        .zip(&ready)
        .enumerate()
        .map(|(i, (need, (_, _, p)))| {
            let mut need = need?;
            need.add_builds(i, p, &graph)?;
            anyhow::Ok(need)
        });

    let mut candidates = Vec::new();
    let mut details: BTreeMap<HostName, (Need, Option<u32>)> = BTreeMap::new();
    for ((n, _, p), need) in ready.iter().zip(needs) {
        let need = match need {
            Ok(x) => x,
            Err(e) => {
                ruled_out.push((
                    n.clone(),
                    format!("could not compare stores: {}", last_line(&e)),
                ));
                continue;
            }
        };
        if !need.blockers.is_empty() {
            let why: Vec<_> = need.blockers.iter().map(String::as_str).collect();
            ruled_out.push((n.clone(), why.join(", ")));
            continue;
        }
        let is_local = *n == local;
        let limit = cores::limit(hosts.hosts.get(n), p);
        let base = Candidate {
            builder: n.clone(),
            local: is_local,
            remote_eval: false,
            on_battery: p.on_battery,
            upload_bytes: if is_local { 0 } else { need.drv_upload },
            upload_bps: scan
                .as_ref()
                .and_then(|s| s.reached.get(n))
                .and_then(|r| r.up_bps),
            eval_secs: 0.0, // already evaluated here
            cores: cores::expected(limit, p),
            work: need.work.clone(),
        };
        if !is_local {
            candidates.push(Candidate {
                remote_eval: true,
                upload_bytes: need.source_upload,
                eval_secs,
                ..base.clone()
            });
        }
        candidates.push(base);
        details.insert(n.clone(), (need, limit));
    }

    let plans = plan::rank(candidates, cfg);
    println!("\n{installable}\n");
    for (i, p) in plans.iter().take(4).enumerate() {
        let c = &p.candidate;
        let (need, limit) = &details[&c.builder];
        let how = match (c.local, c.remote_eval) {
            (true, _) => "",
            (_, true) => ", sending the flake and evaluating there",
            (_, false) => ", sending derivations",
        };
        println!(
            "{}) build on {}{how}   ~{} (rough)",
            i + 1,
            c.builder,
            duration(p.secs())
        );
        println!(
            "     build   {} to compile, {} small{}",
            need.work.heavy,
            need.work.trivial,
            names(&need.heavy)
        );
        let cores = limit.map_or("host's nix.conf decides".into(), |l| {
            format!("limited to {l}")
        });
        println!("     cores   {cores}, about {:.0} idle now", c.cores);
        if !c.local {
            println!(
                "     upload  {} ({})",
                bytes(c.upload_bytes),
                duration(p.upload_secs)
            );
        }
        let inputs = match (c.local, c.remote_eval) {
            (true, _) => String::new(),
            (_, true) => ", plus any flake inputs it lacks".into(),
            (_, false) => format!(", {} of locked inputs", bytes(need.self_fetch)),
        };
        println!(
            "     fetch   at least {} from caches{inputs}",
            bytes(need.fetch_bytes)
        );
        if c.remote_eval && flake.private_inputs > 0 {
            println!(
                "     note    {} inputs may need files or credentials {} lacks",
                flake.private_inputs, c.builder
            );
        }
        if c.builder != target {
            let link = scan
                .as_ref()
                .and_then(|s| s.links.get(&c.builder)?.get(&target))
                .copied();
            let route = match link {
                _ if c.local => format!("{local} -> {target}"),
                _ if target == local => format!("{} -> {local}", c.builder),
                Some(Link::Direct) => {
                    format!("{} -> {target}, they can reach each other", c.builder)
                }
                _ => format!("{} -> {local} -> {target}, no known direct link", c.builder),
            };
            println!("     result  {route}");
        }
        println!();
    }
    for (n, why) in &ruled_out {
        println!("not {n}: {why}");
    }
    let skipped: Vec<_> = hosts
        .hosts
        .keys()
        .filter(|n| **n != local && !trusted.contains(n))
        .map(HostName::as_str)
        .collect();
    if !skipped.is_empty() {
        println!("not trusted for this project: {}", skipped.join(", "));
    }
    match plan::decide(&plans, cfg) {
        Decision::Run => println!("\nPlan 1 clearly wins; kyubey would run it without asking."),
        Decision::Ask(why) => println!("\nkyubey would ask first: {}.", why.join("; ")),
        Decision::Impossible => bail!("no usable builder"),
    }
    Ok(())
}

fn names(v: &[String]) -> String {
    match v.len() {
        0 => String::new(),
        n if n <= 4 => format!(": {}", v.join(", ")),
        n => format!(": {}, and {} more", v[..4].join(", "), n - 4),
    }
}

fn last_line(e: &anyhow::Error) -> String {
    format!("{e:#}")
        .lines()
        .last()
        .unwrap_or_default()
        .to_string()
}

fn bytes(n: u64) -> String {
    match n as f64 {
        n if n >= 1e9 => format!("{:.1} GB", n / 1e9),
        n if n >= 1e6 => format!("{:.1} MB", n / 1e6),
        n => format!("{:.0} kB", n / 1e3),
    }
}

fn speed(bps: Option<f64>) -> String {
    bps.map_or("?".into(), |b| format!("{}/s", bytes(b as u64)))
}

fn duration(secs: f64) -> String {
    match secs {
        s if s < 90.0 => format!("{s:.0} s"),
        s if s < 5400.0 => format!("{:.0} min", s / 60.0),
        s => format!("{:.1} h", s / 3600.0),
    }
}
