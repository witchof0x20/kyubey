use anyhow::{Context, Error, Result, bail};
use clap::{Parser, Subcommand};
use kyubey::{
    config::Config,
    cores,
    exec::{Remote, Session, endpoint, run as command_output},
    gather::{self, Asked, Closure, Graph, Helper, Need, Past, Speed},
    hosts::{self, Cores, HostsFile, Kind},
    inputs,
    link::{self, Dropped, Failure, Lost, Patience},
    machines::{self, Configured, Machine, Req},
    nix::{self, Flake, Target},
    plan::{self, Candidate, Decision, Plan},
    prefetch::{self, Ahead, Memory},
    probe::{self, Probe},
    receive,
    reuse::cache_wins,
    run::{self, Mode},
    runlog::{self, Activation, Phases, RunLog},
    state::{self, Network, Planned, Store},
    timings::{Timings, slowness},
    topology::{self, Link, Scan},
    transfer::{self, Options, Parts},
    trust::{Trust, TrustDb, parse_own, parse_selection},
    types::{CacheUrl, HostName, StorePath},
    ui,
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, BTreeSet},
    io::{IsTerminal, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::Mutex,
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
        /// Comma-separated hosts that may build only their own system when it
        /// is switched. Without --set, leaves all other hosts as they are.
        #[arg(long = "self", value_name = "HOSTS")]
        own: Option<String>,
    },
    /// Show the options for a build. Builds and copies nothing.
    Plan {
        /// Only consider this builder. It must still be trusted.
        #[arg(long)]
        on: Option<HostArg>,
        #[command(subcommand)]
        what: What,
    },
    /// Build on the best host and bring the result here.
    Build {
        #[arg(default_value = ".")]
        installable: String,
        /// Do not create a `result` link.
        #[arg(long)]
        no_link: bool,
        #[command(flatten)]
        opts: RunOpts,
    },
    /// Build systems on the best hosts, then activate them where they belong.
    Switch {
        /// This machine by default. With several, all are built before any is
        /// activated, and this machine comes last.
        #[arg(value_name = "HOST")]
        targets: Vec<HostArg>,
        #[arg(long, default_value = ".")]
        flake: String,
        #[arg(long, value_enum, default_value = "switch")]
        mode: Mode,
        #[command(flatten)]
        opts: RunOpts,
    },
    /// Print the effective configuration.
    Config,
}

#[derive(clap::Args)]
struct RunOpts {
    /// Build on this host. It must still be trusted.
    #[arg(long)]
    on: Option<HostArg>,
    /// Run the best plan without asking. Trust still applies.
    #[arg(long, short)]
    yes: bool,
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
    /// What updating flake inputs would cost. Leaves flake.lock alone.
    Update {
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
        Cmd::Trust { flake, set, own } => {
            let hosts = load_hosts()?;
            let url = nix::flake(&flake)?.url;
            let mut db = store.trust()?;
            match (set.as_deref(), own.as_deref()) {
                (None, None) => {
                    let session = Session::new()?;
                    let known = Builders::find(&hosts, &probe_all(&session, &hosts));
                    let mut offer: BTreeMap<_, _> = known
                        .configured
                        .iter()
                        .map(|(h, c)| (h.clone(), Builders::describe(c)))
                        .collect();
                    for h in db.with(&url, Trust::Any) {
                        offer.entry(h.clone()).or_insert("trusted earlier".into());
                    }
                    offer.remove(session.local_name());
                    if offer.is_empty() {
                        println!(
                            "no reachable machine has a builder configured that is in the hosts file"
                        );
                    } else {
                        ask_trust(&url, &offer, &mut db)?;
                    }
                }
                (set, own) => {
                    let list = |s: Option<&str>| -> Result<BTreeSet<HostName>> {
                        let words = s
                            .into_iter()
                            .filter(|s| *s != "none")
                            .flat_map(|s| s.split(','));
                        words
                            .map(|w| {
                                let n = HostName::try_from(w.trim().to_string())?;
                                if !hosts.hosts.contains_key(&n) {
                                    bail!("{n} is not in the hosts file");
                                }
                                Ok(n)
                            })
                            .collect()
                    };
                    let (any, own) = (list(set)?, list(own)?);
                    if let Some(h) = any.intersection(&own).next() {
                        bail!("{h} is in both --set and --self");
                    }
                    if set.is_some() {
                        db.decide(&url, hosts.hosts.keys().map(|h| (h.clone(), Trust::No)));
                    }
                    db.decide(&url, any.into_iter().map(|h| (h, Trust::Any)));
                    db.decide(&url, own.into_iter().map(|h| (h, Trust::Own)));
                }
            }
            store.save_trust(&db)?;
            print_trust(&url, &db);
            Ok(())
        }
        Cmd::Plan {
            on: None,
            what: What::Update { host, flake },
        } => plan_update(&load_hosts()?, &store, host.map(|h| h.0), &flake),
        Cmd::Plan { on, what } => {
            let session = Session::new()?;
            let p = prepare(
                &session,
                &load_hosts()?,
                &store,
                &cfg,
                on.map(|h| h.0),
                &what,
                None,
            )?;
            if let What::Switch { .. } = what {
                show_changes(&store, &p.flake, &p.destination)?;
            }
            p.show();
            match plan::decide(&p.plans, &cfg) {
                Decision::Run => println!(
                    "
Plan 1 clearly wins; kyubey would run it without asking."
                ),
                Decision::Ask(why) => println!(
                    "
kyubey would ask first: {}.",
                    why.join("; ")
                ),
                Decision::Impossible => bail!("no usable builder"),
            }
            Ok(())
        }
        Cmd::Build {
            installable,
            no_link,
            opts,
        } => {
            let hosts = load_hosts()?;
            build(&hosts, &store, &cfg, opts, installable, no_link)
        }
        Cmd::Switch {
            targets: which,
            flake,
            mode,
            opts,
        } => switch(&load_hosts()?, &store, &cfg, opts, which, flake, mode),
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

/// Probes under way, one thread per host. Unreachable hosts take a while to
/// turn out so, and often nobody needs to know.
struct Probing {
    answers: std::sync::mpsc::Receiver<(HostName, Result<(Remote, Probe)>)>,
    got: Probes,
}

impl Probing {
    fn start(session: &Session, hosts: &HostsFile) -> Self {
        let (tx, answers) = std::sync::mpsc::channel();
        let local = session.local_name();
        let others = hosts.hosts.iter().filter(|(h, _)| *h != local);
        let all = others.map(|(h, host)| (h.clone(), Some(host.ssh.clone())));
        for (name, ssh) in all.chain([(local.clone(), None)]) {
            let (tx, connector) = (tx.clone(), session.connector());
            std::thread::spawn(move || {
                let probe = || {
                    let r = ssh.map_or(Ok(Remote::Local), |ssh| connector.connect(&ssh))?;
                    let p = Probe::parse(&r.script(probe::SCRIPT)?)?;
                    Ok((r, p))
                };
                // Nobody listening means nobody needed it.
                let _ = tx.send((name, probe()));
            });
        }
        Self {
            answers,
            got: BTreeMap::new(),
        }
    }

    fn wait_for(&mut self, host: &HostName) -> Result<&Result<(Remote, Probe)>> {
        while !self.got.contains_key(host) {
            let (n, r) = self
                .answers
                .recv()
                .with_context(|| format!("{host} was not probed"))?;
            self.got.insert(n, r);
        }
        Ok(&self.got[host])
    }

    fn all(mut self) -> Probes {
        self.got.extend(self.answers);
        self.got
    }
}

fn probe_all(session: &Session, hosts: &HostsFile) -> Probes {
    Probing::start(session, hosts).all()
}

fn show_hosts(hosts: &HostsFile, store: &Store) -> Result<()> {
    let session = Session::new()?;
    let scan = store.topology()?.find(&Network::current()).map(|f| f.scan);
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
        let now = now()?;
        let fancy = std::io::stderr().is_terminal() && std::io::stdout().is_terminal();
        let fancy = fancy.then(|| {
            let title = format!("Scanning from {} on {}", session.local_name(), net.name());
            eprintln!("{}\n", console::style(title).bold());
            ui::Fancy::new(hosts.hosts.keys(), session.local_name())
        });
        let watch: &dyn ui::Watch = fancy.as_ref().map_or(&ui::Plain, |f| f);
        let mut new = topology::scan(&session, hosts, speed_test, now, &net, watch);
        watch.event(session.local_name(), ui::Event::Done);
        // Skipping the speed test should not forget earlier measurements.
        if let (false, Some(old)) = (speed_test, all.networks.get(&net.key())) {
            for (n, r) in &mut new.reached {
                if let Some(o) = old.reached.get(n).filter(|o| o.via == r.via) {
                    (r.up_bps, r.down_bps) = (o.up_bps, o.down_bps);
                }
            }
        }
        all.save(&net, new);
        store.save_topology(&all)?;
        if fancy.is_some()
            && let Some(found) = all.find(&net)
        {
            println!("\n{}", ui::grid(&found.scan));
            return Ok(());
        }
    }
    let saved = all.find(&net).context("no saved scan for this network")?;
    println!("Network: {}", net.name());
    if !saved.exact {
        println!(
            "This access point has not been scanned; using the latest scan for the same Wi-Fi."
        );
    }
    println!();
    print_scan(&saved.scan);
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
    println!("\nDownloading from the public cache:");
    if s.cache_bps.is_empty() {
        println!("  not measured; scan again");
    }
    for (n, bps) in &s.cache_bps {
        println!("  {n:<18} {:>9}", speed(Some(*bps)));
    }
    for (n, bps) in &s.unpack_bps {
        println!("  {n:<18} unpacks at {:>9}", speed(Some(*bps)));
    }
    println!("\nBetween hosts:");
    if std::io::stdout().is_terminal() {
        println!("{}", ui::grid(s));
        return;
    }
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

type Probes = BTreeMap<HostName, Result<(Remote, Probe)>>;

/// Builders as Nix is configured to use them, on every machine we can reach.
struct Builders {
    /// What each host is called in builder entries.
    names: BTreeMap<HostName, BTreeSet<String>>,
    configured: BTreeMap<HostName, Configured>,
}

impl Builders {
    fn find(hosts: &HostsFile, probes: &Probes) -> Self {
        let names = hosts
            .hosts
            .iter()
            .map(|(n, h)| {
                let addresses = h
                    .ssh
                    .iter()
                    .filter_map(|d| endpoint(d).ok())
                    .filter(|e| !e.jumped);
                let aliases = h.ssh.iter().map(|d| d.as_str().to_string());
                (
                    n.clone(),
                    aliases.chain(addresses.map(|e| e.address.into())).collect(),
                )
            })
            .collect();
        let lists: Vec<_> = probes
            .iter()
            .filter_map(|(n, r)| {
                Some((
                    n.clone(),
                    machines::parse_list(&r.as_ref().ok()?.1.builders),
                ))
            })
            .collect();
        Self {
            configured: machines::configured(&names, &lists),
            names,
        }
    }

    fn describe(c: &Configured) -> String {
        let on: Vec<_> = c.on.iter().map(HostName::as_str).collect();
        let systems: Vec<_> = c.systems.iter().map(String::as_str).collect();
        format!("{}; builder for {}", systems.join(", "), on.join(", "))
    }
}

/// Ask about `offer` (host, why it is a candidate) and record every answer.
fn ask_trust(url: &str, offer: &BTreeMap<HostName, String>, db: &mut TrustDb) -> Result<()> {
    let names: Vec<_> = offer.keys().map(HostName::as_str).collect();
    if !std::io::stdin().is_terminal() {
        bail!(
            "not decided whether {} may build for {url}; run `kyubey trust`, or `kyubey trust --set HOST,...`",
            names.join(", ")
        );
    }
    println!("Which hosts may build for {url}?");
    println!("A builder sees the project's sources and could tamper with the results.");
    for (i, (n, why)) in offer.iter().enumerate() {
        println!("  {}) {n}  ({why})", i + 1);
    }
    loop {
        let line = ask("Numbers separated by commas, \"all\" or \"none\": ")?;
        match parse_selection(&line, offer.len()) {
            Ok(v) => {
                let chosen = offer.keys().enumerate();
                db.choose(url, chosen.map(|(i, n)| (n.clone(), v.contains(&i))));
                return Ok(());
            }
            Err(e) => println!("{e}"),
        }
    }
}

/// Ask about the machine being switched, which need not be a builder at all.
fn ask_own(url: &str, host: &HostName, db: &mut TrustDb) -> Result<()> {
    if !std::io::stdin().is_terminal() {
        bail!(
            "not decided whether {host} may build its own system from {url}; run `kyubey trust --self {host}`, or `kyubey trust --set HOST,...`"
        );
    }
    println!("May {host}, the machine being switched, build for {url}?");
    println!("  self  only its own system (default)");
    println!("  any   anything in this project");
    println!("  no    nothing; only send it finished systems");
    loop {
        match parse_own(&ask("[self/any/no]: ")?) {
            Ok(t) => {
                db.decide(url, [(host.clone(), t)]);
                return Ok(());
            }
            Err(e) => println!("{e}"),
        }
    }
}

fn print_trust(url: &str, db: &TrustDb) {
    let names = |t| {
        let v: Vec<_> = db.with(url, t).into_iter().map(HostName::as_str).collect();
        v.join(", ")
    };
    let (any, own) = (names(Trust::Any), names(Trust::Own));
    println!(
        "{url}: {}",
        if any.is_empty() {
            "this machine only"
        } else {
            &any
        }
    );
    if !own.is_empty() {
        println!("  only their own system: {own}");
    }
}

struct Detail {
    need: Need,
    limit: Option<u32>,
    helpers: Vec<(HostName, Machine)>,
    /// Its caches are quicker than our uplink.
    use_cache: bool,
    idle: f64,
    slowness: f64,
    builds: u32,
}

/// Everything known after planning, and the connections to act on it.
struct Prepared<'a> {
    session: &'a Session,
    hosts: HostsFile,
    patience: Patience,
    local: HostName,
    destination: HostName,
    flake_ref: String,
    installable: String,
    flake: Flake,
    target: Target,
    closure: Closure,
    plans: Vec<Plan>,
    details: BTreeMap<HostName, Detail>,
    remotes: BTreeMap<HostName, RefCell<Remote>>,
    caches: BTreeMap<HostName, Vec<CacheUrl>>,
    /// Builder entries for taking only heavy packages.
    offloads: BTreeMap<HostName, Machine>,
    scan: Option<Scan>,
    ruled_out: Vec<(HostName, String)>,
    untrusted: Vec<HostName>,
    /// Untrusted builders that could do something the others cannot.
    could_help: BTreeSet<(HostName, String)>,
}

fn prepare<'a>(
    session: &'a Session,
    hosts: &HostsFile,
    store: &Store,
    cfg: &Config,
    on: Option<HostName>,
    what: &What,
    evaluated: Option<&(Target, f64)>,
) -> Result<Prepared<'a>> {
    let local = session.local_name().clone();
    let (flake_ref, installable, destination) = match what {
        What::Build { installable } => {
            let flake = installable.split('#').next().unwrap_or(".").to_string();
            (
                if flake.is_empty() { ".".into() } else { flake },
                installable.clone(),
                local.clone(),
            )
        }
        What::Switch { host, flake } => {
            let host = host.as_ref().map_or_else(|| local.clone(), |h| h.0.clone());
            (flake.clone(), system_attr(hosts, &host, flake)?, host)
        }
        What::Update { .. } => bail!("`plan update` does not take --on"),
    };
    let flake = nix::flake(&flake_ref)?;

    if evaluated.is_none() {
        eprintln!("evaluating {installable} ...");
    }
    // Hosts worth asking before evaluation is done: those already trusted with
    // this build.
    let mut db = store.trust()?;
    let switching = matches!(what, What::Switch { .. }).then_some(&destination);
    let ahead: BTreeMap<HostName, Ahead> = hosts
        .hosts
        .keys()
        .chain([&local])
        .map(|h| (h.clone(), Ahead::default()))
        .collect();
    let helpers: Vec<prefetch::Helper> = hosts
        .hosts
        .iter()
        .filter(|(h, _)| **h != local && db.may_build(&flake.url, h, switching))
        .filter(|(h, _)| on.as_ref().is_none_or(|o| o == *h))
        .map(|(h, host)| prefetch::Helper {
            name: h,
            ahead: &ahead[h],
            connect: Box::new(|| session.connect(&host.ssh).ok()),
        })
        .collect();
    let planned_key = format!("{} {installable}", flake.url);
    let last = store
        .planned()
        .remove(&planned_key)
        .filter(|l| Path::new(l.target.drv_path.as_str()).exists());
    let done = |l: &Planned| {
        l.target
            .outputs
            .values()
            .all(|o| Path::new(o.as_str()).exists())
    };
    let pending = last.as_ref().is_some_and(|l| !done(l));
    let mut probing = Probing::start(session, hosts);
    let evaluated = std::thread::scope(|s| match evaluated {
        Some(done) => Ok(done.clone()),
        None => {
            let (work, started) = std::sync::mpsc::channel::<()>();
            if let Some(last) = &last {
                let (helpers, flake) = (&helpers, &flake);
                let here = (&ahead[&local], Remote::Local);
                s.spawn(move || {
                    // Dropped unused if there turns out to be no work.
                    if started.recv().is_err() {
                        return;
                    }
                    let others = helpers.iter().filter(|h| last.hosts.contains(h.name));
                    let others = others.filter_map(|h| Some((h.ahead, (h.connect)()?)));
                    let all: Vec<_> = others.chain([here]).collect();
                    prefetch::warm_up(&last.target, flake, &all);
                });
            }
            let start = Instant::now();
            let (pending, warm) = (pending, last.is_some());
            prefetch::evaluate(
                &installable,
                &ahead[&local],
                &helpers,
                pending,
                warm,
                || {
                    let _ = work.send(());
                },
            )
            .map(|t| (t, start.elapsed().as_secs_f64()))
        }
    });
    drop(helpers);
    let (target, eval_secs) = evaluated?;
    let system = gather::read_drv(&target.drv_path)?.system;

    // Look here first. If this machine has everything, or can do the little that
    // is missing itself, other hosts need not be asked at all.
    let enough_here = on.is_none()
        && quick_here(
            store,
            &local,
            probing.wait_for(&local)?,
            &target,
            &ahead[&local].memory,
        )?;

    let probes = if enough_here {
        if hosts.hosts.contains_key(&destination) {
            probing.wait_for(&destination)?;
        }
        probing.got
    } else {
        probing.all()
    };

    // Nix's own configuration says what is a builder; we only choose among
    // those, this machine and the machine being switched.
    let builders = Builders::find(hosts, &probes);
    let mut offer: BTreeMap<HostName, String> = BTreeMap::new();
    for (h, c) in &builders.configured {
        offer.insert(h.clone(), Builders::describe(c));
    }
    if hosts.hosts.contains_key(&destination) {
        offer
            .entry(destination.clone())
            .or_insert("the machine being switched".into());
    }
    offer.remove(&local);
    if let Some(h) = &on
        && *h != local
        && !offer.contains_key(h)
    {
        bail!("{h} is not a builder: no reachable machine has it in nix.buildMachines");
    }
    if enough_here {
        offer.retain(|h, _| *h == destination);
    }
    // Leave out other architectures, unless it was asked for by name.
    offer.retain(|h, _| {
        on.as_ref() == Some(h)
            || match &probes[h] {
                Ok((_, p)) => p.supports_system(&system),
                Err(_) => builders
                    .configured
                    .get(h)
                    .is_none_or(|c| c.systems.contains(&system)),
            }
    });
    let mut undecided: BTreeMap<_, _> = offer
        .iter()
        .filter(|(h, _)| !db.decided(&flake.url, h))
        .map(|(h, w)| (h.clone(), w.clone()))
        .collect();
    let ask_destination = undecided.contains_key(&destination);
    // The general question is only about what Nix uses as a builder.
    undecided.retain(|h, _| builders.configured.contains_key(h));
    if !undecided.is_empty() {
        ask_trust(&flake.url, &undecided, &mut db)?;
    }
    if ask_destination && !db.trusts(&flake.url, &destination) {
        ask_own(&flake.url, &destination, &mut db)?;
    }
    if ask_destination || !undecided.is_empty() {
        store.save_trust(&db)?;
    }
    // Helping another builder takes general trust; doing this build may not.
    let helps = |h: &HostName| *h == local || db.trusts(&flake.url, h);
    let trusts = |h: &HostName| *h == local || db.may_build(&flake.url, h, switching);
    if let Some(h) = &on
        && !trusts(h)
    {
        bail!(
            "{h} is not trusted to build this for {}; see `kyubey trust`",
            flake.url
        );
    }
    eprintln!("comparing stores ...");

    let scan = store.topology()?.find(&Network::current()).map(|f| f.scan);
    let mut ruled_out: Vec<(HostName, String)> = Vec::new();
    let mut ready = Vec::new();
    for (n, r) in probes {
        if (n != local && !offer.contains_key(&n))
            || !trusts(&n)
            || on.as_ref().is_some_and(|o| *o != n)
        {
            continue;
        }
        match r {
            Ok((r, p)) => ready.push((n, r, p)),
            Err(e) => ruled_out.push((n, format!("unreachable: {}", last_line(&e)))),
        }
    }
    ready.retain(|(n, _, p)| {
        let ok = p.trusted_user || p.builders.is_empty();
        if !ok {
            let why = "your user there may not turn off its system builders";
            ruled_out.push((n.clone(), why.into()));
        }
        ok
    });
    // A second machine can only help through an entry in the builder's own Nix
    // configuration, which is where its keys are. Nix cannot pass a core limit
    // along to it, so hosts with one are left out.
    let entries: Vec<Vec<(HostName, Machine)>> = ready
        .iter()
        .map(|(n, _, p)| {
            machines::parse_list(&p.builders)
                .into_iter()
                .filter_map(|m| {
                    let (h, _) = builders.names.iter().find(|(_, a)| a.contains(&m.host))?;
                    (h != n && hosts.hosts[h].cores == Cores::Nix).then(|| (h.clone(), m))
                })
                .collect()
        })
        .collect();
    // Split off entries the project does not trust, to name them if needed.
    let (entries, withheld): (Vec<Vec<_>>, Vec<Vec<_>>) = entries
        .into_iter()
        .map(|v| {
            v.into_iter()
                .partition(|(h, _): &(HostName, Machine)| helps(h))
        })
        .unzip();
    let could_help = Mutex::new(BTreeSet::new());
    let able = |i: usize, r: &Req| {
        let covers = |v: &[(HostName, Machine)]| v.iter().any(|(_, m)| m.covers(r));
        let ok = r.met_by(&ready[i].2) || covers(&entries[i]);
        if !ok {
            let others = withheld[i].iter().filter(|(_, m)| m.covers(r));
            let mut found = could_help.lock().expect("graph walk panicked");
            found.extend(others.map(|(h, _)| (h.clone(), r.to_string())));
        }
        ok
    };
    let compared = Planned {
        target: target.clone(),
        hosts: ready.iter().map(|(n, _, _)| n.clone()).collect(),
    };
    store.save_planned(&planned_key, compared)?;
    let asked: Vec<Asked> = ready
        .iter()
        .map(|(n, r, p)| Asked {
            host: r,
            caches: &p.caches,
            memory: &ahead[n].memory,
        })
        .collect();
    let (graph, transfers, (rtts, logs)) = std::thread::scope(|s| {
        let logs: Vec<_> = ready
            .iter()
            .map(|(n, r, _)| {
                let ahead = &ahead[n];
                s.spawn(move || ahead.about(r))
            })
            .collect();
        let graph = s.spawn(|| {
            Graph::foresee(&target, &asked)?;
            Graph::load(&target, &asked, able)
        });
        // Only needed to send things; see `Closure::default`.
        let stays = destination == local && ready.iter().all(|(n, _, _)| *n == local);
        let closure = if stays {
            Ok(Closure::default())
        } else {
            Closure::load(&target.drv_path)
        };
        let transfers = closure.map(|closure| {
            let needs = std::thread::scope(|t| {
                let jobs: Vec<_> = asked
                    .iter()
                    .map(|a| t.spawn(|| Need::transfer(a.host, a.memory, &closure, &flake)))
                    .collect();
                jobs.into_iter()
                    .map(|j| j.join().expect("store comparison panicked"))
                    .collect::<Vec<_>>()
            });
            (closure, needs)
        });
        let (rtts, logs): (Vec<_>, Vec<_>) = logs
            .into_iter()
            .map(|j| j.join().expect("log reading panicked"))
            .unzip();
        (
            graph.join().expect("graph walk panicked"),
            transfers,
            (rtts, logs),
        )
    });
    let graph = graph?;
    let (closure, transfers) = transfers?;
    let history = store.history()?;
    // How long packages take, in terms of this machine: from our own logs, then
    // the other machines', then Hydra's.
    let our_cores = std::thread::available_parallelism().map_or(1.0, |n| n.get() as f64);
    let wanted = graph.packages();
    let mut comparable = wanted.clone();
    comparable.extend(logs.iter().flat_map(Timings::packages));
    let ours = Timings::load(&comparable);
    let ratios: Vec<Option<f64>> = logs.iter().map(|l| l.ratio_to(&ours)).collect();
    let mut timings = ours.clone();
    for (log, ratio) in logs.iter().zip(&ratios) {
        timings.fill_in(log, ratio.unwrap_or(1.0));
    }
    if cfg.hydra {
        let unknown: BTreeSet<String> = graph
            .compiled_packages()
            .into_iter()
            .filter(|p| timings.secs(p).is_none())
            .collect();
        if !unknown.is_empty()
            && let Err(e) = ask_hydra(store, &flake, &system, unknown, &ours, &mut timings)
        {
            eprintln!("no build times from Hydra: {}", last_line(&e));
        }
    }
    let past = Past {
        timings,
        cores: our_cores,
    };
    let speeds: Vec<Speed> = ready
        .iter()
        .zip(&ratios)
        .zip(&rtts)
        .map(|(((n, _, p), ratio), rtt)| Speed {
            slowness: ratio.map_or(1.0, |r| slowness(r, f64::from(p.cpus), our_cores)),
            up_bps: scan.as_ref().and_then(|s| s.reached.get(n)?.up_bps),
            down_bps: scan.as_ref().and_then(|s| s.reached.get(n)?.down_bps),
            rtt: *rtt,
            cache_bps: scan.as_ref().and_then(|s| s.cache_bps.get(n).copied()),
            unpack_bps: receive::expect(
                scan.as_ref().and_then(|s| s.unpack_bps.get(n).copied()),
                scan.as_ref().and_then(|s| s.cache_bps.get(n).copied()),
                p.cpus,
            ),
            cores: cores::expected(cores::limit(hosts.hosts.get(n), p), p),
            correction: history.correction(n),
        })
        .collect();
    let needs: Vec<Result<Need>> = std::thread::scope(|s| {
        let jobs: Vec<_> = transfers
            .into_iter()
            .enumerate()
            .map(|(i, need)| {
                let (graph, (_, r, p), speed) = (&graph, &ready[i], &speeds[i]);
                let past = &past;
                s.spawn(move || {
                    let mut need = need?;
                    need.add_builds(i, r, p, graph, speed, past)?;
                    Ok(need)
                })
            })
            .collect();
        jobs.into_iter()
            .map(|j| j.join().expect("planning panicked"))
            .collect()
    });

    let mut candidates = Vec::new();
    let mut details = BTreeMap::new();
    let mut offloads = BTreeMap::new();
    // Evaluating elsewhere can give a system that differs in its revision
    // metadata, which deploy-rs would then build again.
    let deployed = matches!(what, What::Switch { .. })
        && nix::deploy_nodes(&flake_ref)?.contains(destination.as_str());
    for ((((n, _, p), entries), need), speed) in ready.iter().zip(&entries).zip(needs).zip(&speeds)
    {
        let need = match need {
            Ok(x) => x,
            Err(e) => {
                ruled_out.push((n.clone(), last_line(&e)));
                continue;
            }
        };
        let helpers = match machines::choose(&need.beyond, entries) {
            Ok(h) => h,
            Err(why) => {
                ruled_out.push((n.clone(), why.join(", ")));
                continue;
            }
        };
        let is_local = *n == local;
        let limit = cores::limit(hosts.hosts.get(n), p);
        let base = Candidate {
            builder: n.clone(),
            local: is_local,
            remote_eval: false,
            on_battery: p.on_battery,
            upload_bytes: if is_local {
                0
            } else {
                need.drv_upload + need.reuse_bytes
            },
            upload_paths: if is_local {
                0
            } else {
                need.drv_paths + need.reuse_paths
            },
            upload_bps: speed.up_bps,
            rtt: speed.rtt,
            eval_secs: 0.0, // already evaluated here
            cores: speed.power(),
            work: need.work.clone(),
            correction: speed.correction,
            fetch_secs: speed.fetch_secs(&need),
            delivery_secs: 0.0,
            delivery_bytes: 0,
            offload: None,
        };
        if !is_local && !deployed {
            candidates.push(Candidate {
                remote_eval: true,
                upload_bytes: need.source_upload + need.reuse_bytes,
                upload_paths: 1 + need.reuse_paths,
                eval_secs,
                ..base.clone()
            });
        }
        // Build here, but have a second machine take the heavy packages. Not
        // when one host was asked for by name.
        for (h, m) in entries.iter().filter(|_| is_local && on.is_none()) {
            let Some(m) = m.heavy_only() else { continue };
            let Some(at) = ready.iter().position(|(r, _, _)| r == h) else {
                continue;
            };
            let (_, remote, probe) = &ready[at];
            let helper = Helper {
                entry: &m,
                name: h,
                remote,
                probe,
                speed: &speeds[at],
            };
            match need.offload(&helper, speed) {
                Ok(None) => {}
                Ok(Some(o)) => {
                    offloads.insert(h.clone(), m);
                    candidates.push(Candidate {
                        offload: Some(o),
                        ..base.clone()
                    });
                }
                Err(e) => eprintln!("not considering {h} for heavy packages: {}", last_line(&e)),
            }
        }
        candidates.push(base);
        details.insert(
            n.clone(),
            Detail {
                need,
                limit,
                helpers,
                use_cache: cache_wins(speed.up_bps, speed.cache_bps),
                idle: speed.cores,
                slowness: speed.slowness,
                builds: p.builds,
            },
        );
    }

    let running = (destination == local && matches!(what, What::Switch { .. }))
        .then(nix::running_packages)
        .transpose()?;
    // A result built elsewhere still has to get there. What the destination
    // would do to build it is the best guess at what that takes: download the
    // same things, and be sent what it would have been sent or have built.
    let speed_of = |h: &HostName| {
        let all = ready.iter().zip(&speeds);
        all.filter(|(r, _)| r.0 == *h).map(|(_, s)| s).next()
    };
    for c in candidates.iter_mut().filter(|c| c.builder != destination) {
        let there = details.get(&destination).map(|d| &d.need);
        let need = there.unwrap_or(&details[&c.builder].need);
        let (mut paths, mut bytes) = need.result_size(running.as_ref())?;
        if destination != local && there.is_some() {
            paths += need.reuse_paths;
            bytes += need.reuse_bytes;
        }
        // Between two other hosts the speed is unknown; assume ours.
        let link = match c.local {
            true => speed_of(&destination).map(Speed::up),
            false => speed_of(&c.builder).map(Speed::down),
        };
        let receiver = speed_of(&destination);
        c.delivery_secs = transfer::delivery_secs(&Parts {
            cached: receiver.zip(there).map_or(0.0, |(s, n)| s.fetch_secs(n)),
            sent: link.unwrap_or_default().stream_secs(paths, bytes),
            unpack: receiver.map_or(0.0, |s| bytes as f64 / s.unpack_bps),
        });
        if c.local {
            c.delivery_bytes = bytes;
            c.upload_bps = receiver.and_then(|s| s.up_bps);
            c.rtt = receiver.and_then(|s| s.rtt);
        }
    }

    let caches = ready
        .iter()
        .map(|(n, _, p)| (n.clone(), p.caches.clone()))
        .collect();
    let remotes = ready
        .into_iter()
        .map(|(n, r, _)| (n, RefCell::new(r)))
        .collect();
    let untrusted = offer.into_keys().filter(|n| !trusts(n)).collect();
    Ok(Prepared {
        plans: plan::rank(candidates, cfg),
        scan,
        session,
        hosts: hosts.clone(),
        patience: Patience::minutes(cfg.reconnect_minutes),
        local,
        destination,
        flake_ref,
        installable,
        flake,
        target,
        closure,
        details,
        remotes,
        caches,
        offloads,
        ruled_out,
        untrusted,
        could_help: could_help.into_inner().expect("graph walk panicked"),
    })
}

fn timed_eval(installable: &str) -> Result<(Target, f64)> {
    let start = Instant::now();
    let target = nix::eval(&Remote::Local, installable)?;
    Ok((target, start.elapsed().as_secs_f64()))
}

/// The installable for a host's system.
fn system_attr(hosts: &HostsFile, host: &HostName, flake: &str) -> Result<String> {
    let set = match hosts.hosts.get(host).map(|h| h.kind).unwrap_or_default() {
        Kind::Nixos => "nixosConfigurations",
        Kind::Darwin => "darwinConfigurations",
        Kind::Builder => bail!("{host} is only a builder, not a switch target"),
    };
    Ok(format!(
        "{flake}#{set}.\"{host}\".config.system.build.toplevel"
    ))
}

/// Tell what moved since the last switch, so that a big plan is no surprise.
fn show_changes(store: &Store, flake: &Flake, host: &HostName) -> Result<()> {
    let (since, old) = match store
        .switched()?
        .remove(&state::switched_key(&flake.url, host))
    {
        Some(old) => ("last switch", old),
        None => match committed_inputs(&flake.url) {
            Some(old) => ("last commit", old),
            None => return Ok(()),
        },
    };
    let changes = inputs::changes(&old, &flake.inputs);
    if !changes.is_empty() {
        eprintln!("inputs changed since the {since}:");
        // Nixpkgs matters most by far.
        let (first, rest): (Vec<_>, Vec<_>) = changes
            .iter()
            .partition(|(n, _)| n.contains("nixpkgs") || n.contains("nixos"));
        for (name, what) in first.iter().chain(&rest).take(12) {
            eprintln!("  {name:<24} {what}");
        }
        if changes.len() > 12 {
            eprintln!("  and {} more", changes.len() - 12);
        }
    }
    Ok(())
}

fn committed_inputs(url: &str) -> Option<inputs::Inputs> {
    let dir = url.strip_prefix("git+file://")?.split('?').next()?;
    let mut c = Command::new("git");
    c.args(["-C", dir, "show", "HEAD:./flake.lock"]);
    Some(inputs::direct(
        &serde_json::from_str(&command_output(&mut c, b"").ok()?).ok()?,
    ))
}

/// What one machine, this one, would do for a target.
fn cost_here(
    store: &Store,
    local: &HostName,
    here: &Remote,
    probe: &Probe,
    target: &Target,
    memory: &Memory,
) -> Result<(Need, f64)> {
    let asked = [Asked {
        host: here,
        caches: &probe.caches,
        memory,
    }];
    let graph = Graph::load(target, &asked, |_, r| r.met_by(probe))?;
    let scan = store.topology()?.find(&Network::current()).map(|f| f.scan);
    let speed = Speed {
        up_bps: None,
        down_bps: None,
        rtt: None,
        cache_bps: (scan.as_ref()).and_then(|s| s.cache_bps.get(local).copied()),
        unpack_bps: receive::expect(
            scan.as_ref().and_then(|s| s.unpack_bps.get(local).copied()),
            scan.as_ref().and_then(|s| s.cache_bps.get(local).copied()),
            probe.cpus,
        ),
        cores: cores::expected(None, probe),
        slowness: 1.0,
        correction: 1.0,
    };
    let past = Past {
        timings: Timings::load(&graph.packages()),
        cores: f64::from(probe.cpus),
    };
    let mut need = Need::default();
    need.add_builds(0, here, probe, &graph, &speed, &past)?;
    let fetch = speed.fetch_secs(&need);
    let build = need
        .work
        .chain_secs
        .max(need.work.heavy_core_secs / speed.power());
    Ok((need, fetch + build))
}

/// Compare updating each input by itself with updating everything.
fn plan_update(
    hosts: &HostsFile,
    store: &Store,
    host: Option<HostName>,
    flake_ref: &str,
) -> Result<()> {
    let session = Session::new()?;
    let local = session.local_name().clone();
    let host = host.unwrap_or_else(|| local.clone());
    let dir = Path::new(flake_ref);
    if !dir.is_dir() {
        bail!("`plan update` needs a flake in a local directory");
    }
    let attr = system_attr(hosts, &host, flake_ref)?;
    let now = nix::flake(flake_ref)?;
    eprintln!("looking for updates ...");
    // Work from a copy, so that editing the real one meanwhile changes nothing.
    let before = session.dir().join("before.lock");
    std::fs::copy(dir.join("flake.lock"), &before).context("reading flake.lock")?;
    let lock = |name: &str| session.dir().join(format!("{name}.lock"));
    let all = nix::updated_lock(dir, &before, None, &lock("everything"))?;
    let changes = inputs::changes(&now.inputs, &all);
    if changes.is_empty() {
        println!("all inputs are up to date");
        return Ok(());
    }
    let probe = Probe::parse(&Remote::Local.script(probe::SCRIPT)?)?;
    let cost = |t: &Target| cost_here(store, &local, &Remote::Local, &probe, t, &Memory::default());
    eprintln!(
        "evaluating {host} with {} updates, one at a time; this takes a while ...",
        changes.len()
    );
    let current = nix::eval_with_lock(&attr, &before)?;
    let (base, _) = cost(&current)?;

    // Each evaluation takes gigabytes of memory, so only two at once.
    let mut names: Vec<Option<&String>> = vec![None];
    names.extend(changes.keys().map(Some));
    let mut rows = Vec::new();
    for pair in names.chunks(2) {
        let done: Vec<Result<_>> = std::thread::scope(|s| {
            let jobs: Vec<_> = pair
                .iter()
                .map(|name| {
                    let (attr, current, lock, cost) = (&attr, &current, &lock, &cost);
                    let before = &before;
                    s.spawn(move || {
                        let file = match name {
                            None => lock("everything"),
                            Some(n) => {
                                let file = lock(&format!("{:?}", std::thread::current().id()));
                                nix::updated_lock(dir, before, Some(n), &file)?;
                                file
                            }
                        };
                        let target = nix::eval_with_lock(attr, &file)?;
                        if target.drv_path == current.drv_path {
                            return Ok(None);
                        }
                        cost(&target).map(Some)
                    })
                })
                .collect();
            jobs.into_iter()
                .map(|j| j.join().expect("evaluation panicked"))
                .collect()
        });
        for (name, result) in pair.iter().copied().zip(done) {
            let text = match &result {
                Ok(None) => "no effect on this system".into(),
                Ok(Some((n, _))) => format!("{} builds", n.steps.len()),
                Err(_) => "failed".into(),
            };
            eprintln!("  {}: {text}", name.map_or("everything", String::as_str));
            rows.push((name, result));
        }
    }

    println!(
        "\nUpdating for {host}, building here ({} builds are pending already):\n",
        base.steps.len()
    );
    println!(
        "{:<26} {:<26} {:>7} {:>10} {:>9} {:>8}",
        "INPUT", "CHANGE", "BUILDS", "COMPILES", "DOWNLOAD", "TIME"
    );
    let secs = |r: &Result<Option<(Need, f64)>>| match r {
        Ok(None) => 0.0,
        Ok(Some((_, s))) => *s,
        Err(_) => f64::MAX,
    };
    rows.sort_by(|a, b| {
        a.0.is_none()
            .cmp(&b.0.is_none())
            .then(secs(&a.1).total_cmp(&secs(&b.1)))
    });
    for (name, result) in &rows {
        let change = name.map_or("", |n| changes[n].as_str());
        let name = name.map_or("everything", String::as_str);
        match result {
            Ok(None) => println!("{name:<26} {change:<26} no effect on this system"),
            Ok(Some((n, secs))) => println!(
                "{name:<26} {change:<26} {:>7} {:>10} {:>9} {:>8}",
                n.steps.len(),
                n.work.heavy,
                bytes(n.fetch_bytes),
                duration(*secs)
            ),
            Err(e) => println!("{name:<26} {change:<26} failed: {}", last_line(e)),
        }
    }
    let quick: Vec<_> = rows
        .iter()
        .filter(|(_, r)| matches!(r, Ok(Some(_))) && secs(r) < QUICK_UPDATE_SECS)
        .filter_map(|(n, _)| n.map(String::as_str))
        .collect();
    if !quick.is_empty() && quick.len() < changes.len() {
        println!(
            "\nOnly the quick ones:  nix flake update {}",
            quick.join(" ")
        );
    }
    Ok(())
}

const QUICK_UPDATE_SECS: f64 = 5.0 * 60.0;

/// Whether this machine would be done sooner than other hosts are worth asking.
/// Only goes to the network, and then only to caches, for what is missing here.
fn quick_here(
    store: &Store,
    local: &HostName,
    probe: &Result<(Remote, Probe)>,
    target: &Target,
    memory: &Memory,
) -> Result<bool> {
    let Ok((here, probe)) = probe else {
        return Ok(false);
    };
    let Ok((need, secs)) = cost_here(store, local, here, probe, target, memory) else {
        return Ok(false);
    };
    let spare_battery = probe.on_battery && need.work.heavy > 0;
    Ok(!spare_battery && secs < plan::WORTH_ASKING_SECS)
}

/// Fill in times for `unknown` packages, converted using packages that both we
/// and Hydra have built.
fn ask_hydra(
    store: &Store,
    flake: &Flake,
    system: &str,
    unknown: BTreeSet<String>,
    ours: &Timings,
    timings: &mut Timings,
) -> Result<()> {
    let now = now()?;
    let mut answers = store.hydra()?;
    let found = answers.lookup(&unknown, flake, system, now)?;
    // Our longest builds make the best comparison. Many are not in Nixpkgs.
    let compare = ours
        .longest()
        .into_iter()
        .take(200)
        .map(String::from)
        .collect();
    let mut ratio = answers.saved(&compare, system).ratio_to(ours);
    if ratio.is_none() {
        ratio = answers.lookup(&compare, flake, system, now)?.ratio_to(ours);
    }
    store.save_hydra(&answers)?;
    timings.fill_in(&found, ratio.unwrap_or(1.0));
    Ok(())
}

const SHOWN: usize = 4;

impl Prepared<'_> {
    fn show(&self) {
        println!("\n{}\n", self.installable);
        for (i, p) in self.plans.iter().take(SHOWN).enumerate() {
            let c = &p.candidate;
            let Detail {
                need,
                limit,
                helpers,
                idle,
                slowness,
                builds,
                ..
            } = &self.details[&c.builder];
            let how = match (c.local, c.remote_eval, &c.offload) {
                (true, _, Some(o)) => format!(", heavy packages on {}", o.to),
                (true, _, None) => String::new(),
                (_, true, _) => ", sending the flake and evaluating there".into(),
                (_, false, _) => ", sending derivations".into(),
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
            let pace = match slowness {
                s if *s > 1.15 => format!(", each {s:.1}x slower than here"),
                s if *s < 0.87 => format!(", each {:.1}x faster than here", 1.0 / s),
                _ => String::new(),
            };
            let busy = match builds {
                0 => String::new(),
                1 => "; 1 build is already running there".into(),
                n => format!("; {n} builds are already running there"),
            };
            println!("     cores   {cores}, about {idle:.0} idle now{pace}{busy}");
            if let Some(o) = &c.offload {
                println!(
                    "     there   {} of them on {}, {} to move them and their results",
                    o.heavy,
                    o.to,
                    duration(o.transfer_secs)
                );
            }
            if !helpers.is_empty() {
                let names: Vec<_> = helpers.iter().map(|h| h.0.as_str()).collect();
                let reqs: Vec<_> = need.beyond.iter().map(|r| r.to_string()).collect();
                println!("     helper  {} for {}", names.join(", "), reqs.join("; "));
            }
            if !need.reuse.is_empty() {
                println!(
                    "     reuse   {} small or finished results from here, quicker than building them",
                    need.reuse.len()
                );
            }
            if !c.local || c.upload_bytes > 0 {
                println!(
                    "     upload  {} in {} paths ({})",
                    bytes(c.upload_bytes),
                    c.upload_paths,
                    duration(p.upload_secs)
                );
            }
            let inputs = match (c.local, c.remote_eval) {
                (true, _) => String::new(),
                (_, true) => ", plus any flake inputs it lacks".into(),
                (_, false) => format!(", {} of locked inputs", bytes(need.self_fetch)),
            };
            println!(
                "     fetch   {} downloads {} from its caches ({}){inputs}",
                c.builder,
                bytes(need.fetch_bytes),
                duration(c.fetch_secs)
            );
            if c.delivery_secs >= 1.0 {
                let from_here = match c.delivery_bytes {
                    0 => String::new(),
                    n => format!(", {} of it from here", bytes(n)),
                };
                println!(
                    "     return  {} to get the result there{from_here}",
                    duration(c.delivery_secs)
                );
            }
            if c.remote_eval && self.flake.private_inputs > 0 {
                println!(
                    "     note    {} inputs may need files or credentials {} lacks",
                    self.flake.private_inputs, c.builder
                );
            }
            if c.builder != self.destination {
                let (local, to) = (&self.local, &self.destination);
                if c.local || to == local {
                    println!("     result  {} -> {to}", c.builder);
                } else if self.direct(&c.builder) {
                    println!("     result  {} -> {to}, directly", c.builder);
                } else {
                    println!("     result  {} -> {local} -> {to}", c.builder);
                }
            }
            println!();
        }
        for (n, why) in &self.ruled_out {
            println!("not {n}: {why}");
        }
        if !self.untrusted.is_empty() {
            let v: Vec<_> = self.untrusted.iter().map(HostName::as_str).collect();
            println!("not trusted for this project: {}", v.join(", "));
        }
        for (h, what) in &self.could_help {
            println!("{h} could build the {what} parts; allow it with `kyubey trust`");
        }
    }

    fn caches(&self, h: &HostName) -> &[CacheUrl] {
        self.caches.get(h).map_or(&[], Vec::as_slice)
    }

    fn direct(&self, from: &HostName) -> bool {
        let row = self.scan.as_ref().and_then(|s| s.links.get(from));
        row.and_then(|l| l.get(&self.destination)) == Some(&Link::Direct)
    }

    /// How to get the result from `plan`'s builder to where it belongs.
    fn delivery(&self, plan: &Plan) -> Options<'_> {
        let c = &plan.candidate;
        let scan = self.scan.as_ref();
        let reach = |h| scan.and_then(|s| s.reached.get(h));
        let link = if self.destination == self.local {
            reach(&c.builder).and_then(|r| r.down_bps)
        } else if c.local {
            reach(&self.destination).and_then(|r| r.up_bps)
        } else {
            None
        };
        let cache = scan.and_then(|s| s.cache_bps.get(&self.destination).copied());
        Options {
            compress: slow(link),
            caches: cache_wins(link, cache).then(|| self.caches(&self.destination)),
            direct: self.direct(&c.builder).then(|| self.session.dir()),
            link_bps: link,
            unpack_bps: scan.and_then(|s| s.unpack_bps.get(&self.destination).copied()),
        }
    }

    /// Settle on a plan, asking when it is not clear-cut.
    fn pick(&self, cfg: &Config, opts: &RunOpts) -> Result<&Plan> {
        let why = match plan::decide(&self.plans, cfg) {
            Decision::Impossible => {
                self.show();
                bail!("no usable builder");
            }
            Decision::Ask(why) if !opts.yes && opts.on.is_none() => why,
            _ => return Ok(&self.plans[0]),
        };
        self.show();
        println!("\nAsking because: {}.", why.join("; "));
        if !std::io::stdin().is_terminal() {
            bail!("not running without an answer; pass --yes or --on HOST");
        }
        let count = self.plans.len().min(SHOWN);
        loop {
            let line = ask(&format!("Run which plan? [1-{count}, or q]: "))?;
            match line.trim() {
                "q" => bail!("nothing was run"),
                l => match l.parse::<usize>() {
                    Ok(i) if (1..=count).contains(&i) => return Ok(&self.plans[i - 1]),
                    _ => println!("please answer 1-{count} or q"),
                },
            }
        }
    }

    /// Do `work` on host `h`, reconnecting as often as it takes. `extra` is how
    /// often to repeat a failure that was not the connection's fault.
    fn on_host<T>(
        &self,
        h: &HostName,
        extra: usize,
        work: impl FnMut(&Remote) -> Result<T>,
    ) -> Result<T> {
        let mut link = self
            .remotes
            .get(h)
            .map_or(Remote::Local, |r| r.borrow().clone());
        let told = Cell::new(false);
        let reconnect = || {
            if !told.replace(true) {
                eprintln!("lost the connection to {h}, reconnecting ...");
            }
            let link = self.session.connect(&self.hosts.hosts.get(h)?.ssh).ok()?;
            eprintln!("back on {h}, carrying on");
            told.set(false);
            Some(link)
        };
        let result = link::persist(
            &self.patience,
            &mut link,
            extra,
            Remote::alive,
            reconnect,
            work,
        );
        if let Some(r) = self.remotes.get(h) {
            r.replace(link);
        }
        result.map_err(|e| match e {
            Failure::Work(e) => e,
            Failure::Lost => Lost(h.clone()).into(),
        })
    }

    /// Get what `plan` needs onto its builder.
    fn send(&self, plan: &Plan) -> Result<Target> {
        let c = &plan.candidate;
        let compress = slow(c.upload_bps);
        let mut target = self.target.clone();
        if c.local {
            return Ok(target);
        }
        let mut sent = false;
        if c.remote_eval {
            let attr = self
                .installable
                .find('#')
                .map_or("", |i| &self.installable[i..]);
            match self.on_host(&c.builder, 0, |r| {
                run::eval_remotely(r, &self.flake, attr, compress)
            }) {
                Ok(t) => {
                    if t.outputs != target.outputs {
                        eprintln!(
                            "note: evaluating from a plain copy drops the git revision, so the result's path differs"
                        );
                    }
                    target = t;
                    sent = true;
                }
                Err(e) if e.is::<Lost>() => return Err(e),
                Err(e) => eprintln!(
                    "{} could not evaluate it, sending derivations instead: {e:#}",
                    c.builder
                ),
            }
        }
        let detail = &self.details[&c.builder];
        self.on_host(&c.builder, 1, |r| {
            if !sent {
                run::send_derivation(r, &target.drv_path, &self.closure, &self.flake, compress)?;
            }
            let how = Options {
                compress,
                caches: detail.use_cache.then(|| self.caches(&c.builder)),
                direct: None,
                link_bps: c.upload_bps,
                unpack_bps: None,
            };
            run::send_results(r, &detail.need.reuse, &how)
        })?;
        Ok(target)
    }

    fn build_on(&self, plan: &Plan, target: &Target) -> Result<()> {
        let c = &plan.candidate;
        let detail = &self.details[&c.builder];
        let limit = detail
            .limit
            .map(|l| cores::split(l, detail.need.work.heavy));
        let args = |offload: Option<&Machine>| {
            let needed = detail.helpers.iter().map(|h| &h.1);
            let lines: Vec<_> = needed.chain(offload).map(|m| m.line.clone()).collect();
            let outputs = target.outputs.keys().map(String::as_str);
            run::build_args(&target.drv_path, outputs, limit, &lines)
        };
        eprintln!("building on {} ...", c.builder);
        if !c.local {
            let key = target.drv_path.hash();
            let args = args(None);
            return self.on_host(&c.builder, 0, |r| r.leased(key, &args));
        }
        if let Some(o) = &c.offload {
            let helper = self.remotes[&o.to].borrow().clone();
            match Remote::with_helper(&helper, &args(Some(&self.offloads[&o.to]))) {
                Err(e) if e.is::<Dropped>() => {
                    eprintln!(
                        "lost the connection to {}, building the rest here ...",
                        o.to
                    );
                }
                done => return done,
            }
        }
        let args = args(None);
        if let Some((h, _)) = detail.helpers.first() {
            return self.on_host(h, 0, |r| Remote::with_helper(r, &args));
        }
        // Our own downloads need the network too.
        let downloads = detail.need.fetch_bytes > 0;
        let reconnect = || {
            eprintln!("offline, waiting for the network ...");
            nix::online().then_some(())
        };
        let build = |_: &()| Remote::Local.interactive(&args);
        let online = |_: &()| !downloads || nix::online();
        match link::persist(&self.patience, &mut (), 0, online, reconnect, build) {
            Ok(()) => Ok(()),
            Err(Failure::Work(e)) => Err(e),
            Err(Failure::Lost) => bail!("still offline; run it again later to continue"),
        }
    }

    /// One try at `plan`, up to having the result where it belongs.
    fn attempt(&self, plan: &Plan, log: &mut RunLog) -> Result<Target> {
        let clock = Instant::now();
        let target = self.send(plan)?;
        log.actual.send = clock.elapsed().as_secs_f64();

        let clock = Instant::now();
        self.build_on(plan, &target)?;
        log.actual.build = clock.elapsed().as_secs_f64();

        let clock = Instant::now();
        let outs: Vec<_> = target.outputs.values().collect();
        let (from, to) = (&plan.candidate.builder, &self.destination);
        if from != to {
            let delivered = self.on_host(to, 0, |to| {
                self.on_host(from, 1, |from| {
                    run::deliver(from, to, &outs, &self.delivery(plan))
                })
            })?;
            log.delivered = Some(delivered);
        }
        log.actual.deliver = clock.elapsed().as_secs_f64();
        Ok(target)
    }

    /// Carry out `plan`. If its builder is lost for good, go on with the best
    /// plan that does without it; Nix keeps whatever was finished.
    fn carry_out(&self, plan: &Plan, store: &Store, opts: &RunOpts) -> Result<Target> {
        let mut plan = plan;
        let mut lost: BTreeSet<HostName> = BTreeSet::new();
        loop {
            let c = &plan.candidate;
            let need = &self.details[&c.builder].need;
            let mut log = RunLog {
                at: now()?,
                project: self.flake.url.clone(),
                what: self.installable.clone(),
                network: Network::current().key(),
                builder: c.builder.clone(),
                heavy_on: c.offload.as_ref().map(|o| o.to.clone()),
                to_compile: c.work.heavy,
                small: c.work.trivial,
                upload_bytes: c.upload_bytes,
                fetch_bytes: need.fetch_bytes,
                estimated: runlog::estimate(plan),
                actual: Phases::default(),
                delivered: None,
                outcome: "done".into(),
            };
            let result = self.attempt(plan, &mut log);
            if let Err(e) = &result {
                log.outcome = last_line(e);
            }
            // Losing a log entry is no reason to fail a build.
            if let Err(e) = store
                .log_run(&log)
                .and_then(|()| self.learn(plan, &log, store))
            {
                eprintln!("could not save timings: {}", last_line(&e));
            }
            let e = match result {
                Ok(target) => {
                    let (took, guess) = (log.actual.total(), log.estimated.total());
                    eprintln!("took {}, estimated {}", duration(took), duration(guess));
                    return Ok(target);
                }
                Err(e) => e,
            };
            let Some(Lost(h)) = e.downcast_ref() else {
                return Err(e);
            };
            lost.insert(h.clone());
            let uses = |p: &Plan, h: &HostName| {
                let c = &p.candidate;
                c.builder == *h
                    || c.offload.as_ref().is_some_and(|o| o.to == *h)
                    || self.details[&c.builder].helpers.iter().any(|(n, _)| n == h)
            };
            let next = self.plans.iter().find(|p| !lost.iter().any(|h| uses(p, h)));
            let Some(next) =
                next.filter(|_| opts.on.is_none() && !lost.contains(&self.destination))
            else {
                return Err(e.context("gave up; run it again to continue where it stopped"));
            };
            let c = &next.candidate;
            eprintln!("{e}, going on with {}", c.builder);
            if c.local && c.on_battery && c.work.heavy > 0 && !opts.yes {
                if !std::io::stdin().is_terminal() {
                    return Err(e.context("not building here on battery without --yes"));
                }
                if ask("Build here on battery? [y/N]: ")?.trim() != "y" {
                    return Err(e);
                }
            }
            plan = next;
        }
    }

    /// Use what a run showed to improve later estimates.
    fn learn(&self, plan: &Plan, log: &RunLog, store: &Store) -> Result<()> {
        let c = &plan.candidate;
        if log.outcome != "done" {
            return Ok(());
        }
        // A build split over two machines says nothing about either.
        if c.work.heavy > 0
            && c.offload.is_none()
            && let Some(secs) = runlog::build_only(log.actual.build, c.fetch_secs)
        {
            let mut h = store.history()?;
            h.record(c.builder.clone(), c.guessed_build_secs(), secs, log.at);
            store.save_history(&h)?;
        }
        if let Some(d) = &log.delivered {
            let mut all = store.topology()?;
            if let Some(s) = all.networks.get_mut(&log.network) {
                let known = s.unpack_bps.get(&self.destination).copied();
                let learned = receive::learn(known, d.cached_bytes, d.cached_secs);
                if let Some(bps) = learned.filter(|_| learned != known) {
                    s.unpack_bps.insert(self.destination.clone(), bps);
                    store.save_topology(&all)?;
                }
            }
        }
        if !c.local && !c.remote_eval {
            let mut all = store.topology()?;
            if let Some(r) = all
                .networks
                .get_mut(&log.network)
                .and_then(|s| s.reached.get_mut(&c.builder))
            {
                let learned = runlog::learn_speed(r.up_bps, c.upload_bytes, log.actual.send);
                if learned != r.up_bps {
                    r.up_bps = learned;
                    store.save_topology(&all)?;
                }
            }
        }
        Ok(())
    }

    /// Activate `system`. If the connection drops, find out how it went rather
    /// than activating again: the switch itself carries on over there.
    fn activate(&self, system: &StorePath, command: &[String], mode: Mode) -> Result<()> {
        let to = &self.destination;
        let remote = self
            .remotes
            .get(to)
            .map_or(Remote::Local, |r| r.borrow().clone());
        let result = remote.interactive(command);
        if !result.as_ref().is_err_and(|e| e.is::<Dropped>()) {
            return result;
        }
        if !matches!(mode, Mode::Switch | Mode::Test) {
            bail!("lost the connection to {to} while activating; check it, then run this again");
        }
        let current = |r: &Remote| r.pipe("readlink -f /run/current-system", b"");
        let since = Instant::now();
        loop {
            if self.on_host(to, 1, current)?.trim() == system.as_str() {
                eprintln!("{to} finished activating");
                return Ok(());
            }
            if since.elapsed() > self.patience.give_up {
                bail!("{to} is back but not running the new system; run this again");
            }
            std::thread::sleep(self.patience.poll);
        }
    }
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

/// Compression costs more than it saves on a fast link.
fn slow(bps: Option<f64>) -> bool {
    bps.is_none_or(|b| b < 10e6)
}

fn build(
    hosts: &HostsFile,
    store: &Store,
    cfg: &Config,
    opts: RunOpts,
    installable: String,
    no_link: bool,
) -> Result<()> {
    let on = opts.on.as_ref().map(|h| h.0.clone());
    let session = Session::new()?;
    let p = prepare(
        &session,
        hosts,
        store,
        cfg,
        on,
        &What::Build { installable },
        None,
    )?;
    let plan = p.pick(cfg, &opts)?;
    let target = p.carry_out(plan, store, &opts)?;
    let outs: Vec<_> = target.outputs.values().collect();
    if !no_link {
        let mut args: Vec<String> = [
            "nix",
            "--extra-experimental-features",
            "nix-command",
            "build",
        ]
        .map(String::from)
        .into();
        args.extend(outs.iter().map(|o| o.as_str().to_string()));
        Remote::Local.interactive(&args)?;
    }
    for o in outs {
        println!("{o}");
    }
    Ok(())
}

fn switch(
    hosts: &HostsFile,
    store: &Store,
    cfg: &Config,
    opts: RunOpts,
    which: Vec<HostArg>,
    flake: String,
    mode: Mode,
) -> Result<()> {
    let session = Session::new()?;
    let local = session.local_name().clone();
    // This machine last: activating it may restart the network.
    let mut names: Vec<HostName> = Vec::new();
    for h in which.into_iter().map(|h| h.0) {
        if !names.contains(&h) {
            names.push(h);
        }
    }
    if names.is_empty() {
        names.push(local.clone());
    }
    names.sort_by_key(|n| *n == local);
    let several = names.len() > 1;

    let attrs: Vec<String> = names
        .iter()
        .map(|n| system_attr(hosts, n, &flake))
        .collect::<Result<_>>()?;
    let mut evaluated: Vec<(Target, f64)> = Vec::new();
    if several {
        // Each takes gigabytes of memory, so only two at once.
        for pair in attrs.chunks(2) {
            pair.iter().for_each(|a| eprintln!("evaluating {a} ..."));
            let done: Vec<_> = std::thread::scope(|s| {
                let jobs: Vec<_> = pair.iter().map(|a| s.spawn(|| timed_eval(a))).collect();
                jobs.into_iter()
                    .map(|j| j.join().expect("evaluation panicked"))
                    .collect()
            });
            for d in done {
                evaluated.push(d?);
            }
        }
    }
    let deploy_nodes = nix::deploy_nodes(&flake)?;
    let on = || opts.on.as_ref().map(|h| h.0.clone());
    let plan_for = |i: usize| -> Result<Prepared> {
        let what = What::Switch {
            host: Some(HostArg(names[i].clone())),
            flake: flake.clone(),
        };
        prepare(&session, hosts, store, cfg, on(), &what, evaluated.get(i))
    };

    // All checks and questions first, so that nothing waits for an answer later.
    let mut failed: Vec<(HostName, Error)> = Vec::new();
    let mut jobs = Vec::new();
    for (i, name) in names.iter().enumerate() {
        if several {
            eprintln!("\n== {name}");
        }
        let ready = (|| {
            let mut p = plan_for(i)?;
            show_changes(store, &p.flake, name)?;
            let job = Job::new(&mut p, mode, deploy_nodes.contains(name.as_str()))?;
            let choice = p.pick(cfg, &opts)?.candidate.builder.clone();
            Ok((i, p, job, choice))
        })();
        match ready {
            Ok(job) => jobs.push(job),
            Err(e) if several => {
                eprintln!("leaving out {name}: {e:#}");
                failed.push((name.clone(), e));
            }
            Err(e) => return Err(e),
        }
    }

    let mut built = Vec::new();
    for (turn, (i, mut p, job, choice)) in jobs.into_iter().enumerate() {
        let name = &names[i];
        let result = (|| {
            if turn > 0 {
                // Builds so far may have made this one smaller, or moved the work.
                eprintln!("\n== building {name}");
                let remotes = std::mem::take(&mut p.remotes);
                p = plan_for(i)?;
                for (h, r) in remotes {
                    p.remotes.entry(h).or_insert(r);
                }
            }
            let best = p.plans.first().context("no usable builder")?;
            // Keep to what was agreed to if it is still on offer.
            let plan = p
                .plans
                .iter()
                .find(|p| p.candidate.builder == choice)
                .unwrap_or(best);
            p.carry_out(plan, store, &opts)
        })();
        match result {
            Ok(target) => built.push((p, job, target)),
            Err(e) if several => {
                eprintln!("{name} failed: {e:#}");
                failed.push((name.clone(), e));
            }
            Err(e) => return Err(e),
        }
    }

    for (p, job, target) in &built {
        let name = &p.destination;
        let clock = Instant::now();
        let result = job.activate(p, target, mode);
        let entry = Activation {
            at: now()?,
            project: p.flake.url.clone(),
            host: name.clone(),
            mode: format!("{mode:?}"),
            secs: clock.elapsed().as_secs_f64(),
            outcome: result.as_ref().map_or_else(last_line, |()| "done".into()),
        };
        if let Err(e) = store.log_activation(&entry) {
            eprintln!("could not log this: {}", last_line(&e));
        }
        match result.and_then(|()| {
            if matches!(mode, Mode::Switch | Mode::Boot) {
                store.save_switched(&p.flake.url, name, &p.flake.inputs)?;
            }
            Ok(())
        }) {
            Ok(()) => {}
            Err(e) if several => {
                eprintln!("{name} failed: {e:#}");
                failed.push((name.clone(), e));
            }
            Err(e) => return Err(e),
        }
    }
    if several {
        let bad = |n: &HostName| failed.iter().find(|(f, _)| f == n);
        eprintln!();
        for n in &names {
            match bad(n) {
                None => eprintln!("{n}: done"),
                Some((_, e)) => eprintln!("{n}: {}", last_line(e)),
            }
        }
    }
    if !failed.is_empty() {
        bail!("{} of {} hosts failed", failed.len(), names.len());
    }
    Ok(())
}

/// How one machine is activated, settled before anything is built.
struct Job {
    kind: Kind,
    as_root: bool,
    deployed: bool,
}

impl Job {
    fn new(p: &mut Prepared, mode: Mode, deployed: bool) -> Result<Self> {
        // Find out now, not after a long build, whether the target is there.
        let host = p.hosts.hosts.get(&p.destination);
        let kind = host.map(|h| h.kind).unwrap_or_default();
        let to = if p.destination == p.local {
            Remote::Local
        } else {
            let host = host.context("that host is not in the hosts file")?;
            p.session
                .connect(&host.ssh)
                .with_context(|| format!("connecting to {}", p.destination))?
        };
        let as_root = run::is_root(&to)?;
        if p.destination != p.local {
            p.remotes.insert(p.destination.clone(), RefCell::new(to));
        }
        // Reject an unsupported mode before building anything.
        run::activation(&p.target.drv_path, kind, mode, as_root)?;
        Ok(Self {
            kind,
            as_root,
            deployed,
        })
    }

    fn activate(&self, p: &Prepared, target: &Target, mode: Mode) -> Result<()> {
        let system = target
            .outputs
            .get("out")
            .context("the system has no \"out\" output")?;
        eprintln!("activating on {} ...", p.destination);
        if self.deployed {
            // deploy-rs copies the derivations itself, path by path; this leaves
            // it nothing to copy.
            p.on_host(&p.destination, 1, |to| {
                run::send_derivation(to, &target.drv_path, &p.closure, &p.flake, true)
            })?;
            return Remote::Local.interactive(&run::deploy(
                &p.flake_ref,
                p.destination.as_str(),
                mode,
            ));
        }
        p.activate(
            system,
            &run::activation(system, self.kind, mode, self.as_root)?,
            mode,
        )
    }
}

fn ask(question: &str) -> Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line)? == 0 {
        bail!("no answer");
    }
    Ok(line)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_command_line_parses() {
        // Reading arguments back can panic if two share a name.
        for line in [
            "kyubey --hosts f init d",
            "kyubey --hosts f hosts",
            "kyubey --hosts f scan --cached",
            "kyubey --hosts f trust . --set a,b --self c",
            "kyubey --hosts f plan --on a build .#x",
            "kyubey --hosts f plan switch a --flake .",
            "kyubey --hosts f plan update a --flake .",
            "kyubey --hosts f build .#x --no-link --on a --yes",
            "kyubey --hosts f switch a b --flake . --mode boot --yes",
            "kyubey --hosts f switch",
            "kyubey --hosts f config",
        ] {
            let cli =
                Cli::try_parse_from(line.split(' ')).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(cli.hosts.as_deref(), Some(Path::new("f")), "{line}");
        }
        assert!(Cli::try_parse_from(["kyubey", "switch", "-x"]).is_err());
    }
}
