//! Files kyubey writes, under the XDG data dir. Private to the user.
use crate::{
    history::History,
    hydra::Answers,
    inputs::Inputs,
    nix::Target,
    runlog::{Activation, RunLog},
    topology::Topology,
    trust::TrustDb,
    types::HostName,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{ErrorKind, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
};

fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    // The spec says to ignore relative values.
    match std::env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        Some(p) => Ok(p.join("kyubey")),
        None => {
            let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
            Ok(home.join(fallback).join("kyubey"))
        }
    }
}

pub fn config_path() -> Result<PathBuf> {
    Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml"))
}

/// What was planned last time, and the hosts that were compared for it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Planned {
    pub target: Target,
    pub hosts: BTreeSet<HostName>,
}

pub fn switched_key(project: &str, host: &HostName) -> String {
    format!("{project} {host}")
}

pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn open() -> Result<Self> {
        Ok(Self {
            dir: xdg("XDG_DATA_HOME", ".local/share")?,
        })
    }

    fn read(&self, name: &str) -> Result<Option<String>> {
        match std::fs::read_to_string(self.dir.join(name)) {
            Ok(t) => Ok(Some(t)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", self.dir.join(name).display())),
        }
    }

    /// Replace atomically, so an interrupted write never leaves half a file.
    fn write(&self, name: &str, text: &str) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let tmp = self.dir.join(format!("{name}.{}.tmp", std::process::id()));
        std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?
            .write_all(text.as_bytes())?;
        std::fs::rename(&tmp, self.dir.join(name))?;
        Ok(())
    }

    pub fn trust(&self) -> Result<TrustDb> {
        match self.read("trust.toml")? {
            Some(t) => TrustDb::parse(&t).with_context(|| {
                let path = self.dir.join("trust.toml");
                format!(
                    "{} is damaged, or was written by a newer kyubey: try updating",
                    path.display()
                )
            }),
            None => Ok(TrustDb::default()),
        }
    }
    pub fn save_trust(&self, db: &TrustDb) -> Result<()> {
        self.write("trust.toml", &db.to_toml()?)
    }

    pub fn topology(&self) -> Result<Topology> {
        match self.read("topology.json")? {
            Some(t) => serde_json::from_str(&t).context("in topology.json"),
            None => Ok(Topology::default()),
        }
    }
    pub fn save_topology(&self, t: &Topology) -> Result<()> {
        self.write("topology.json", &serde_json::to_string_pretty(t)?)
    }

    pub fn history(&self) -> Result<History> {
        match self.read("build-times.json")? {
            Some(t) => serde_json::from_str(&t).context("in build-times.json"),
            None => Ok(History::default()),
        }
    }
    pub fn hydra(&self) -> Result<Answers> {
        match self.read("hydra.json")? {
            Some(t) => serde_json::from_str(&t).context("in hydra.json"),
            None => Ok(Answers::default()),
        }
    }
    pub fn save_hydra(&self, a: &Answers) -> Result<()> {
        self.write("hydra.json", &serde_json::to_string_pretty(a)?)
    }
    pub fn save_history(&self, h: &History) -> Result<()> {
        self.write("build-times.json", &serde_json::to_string(h)?)
    }

    /// The inputs of the last system activated per project and host.
    pub fn switched(&self) -> Result<BTreeMap<String, Inputs>> {
        match self.read("switched.json")? {
            Some(t) => serde_json::from_str(&t).context("in switched.json"),
            None => Ok(BTreeMap::new()),
        }
    }
    pub fn save_switched(&self, project: &str, host: &HostName, inputs: &Inputs) -> Result<()> {
        let mut all = self.switched()?;
        all.insert(switched_key(project, host), inputs.clone());
        self.write("switched.json", &serde_json::to_string(&all)?)
    }

    /// Note what a plan was for, to get a head start on the next one.
    pub fn save_planned(&self, installable: &str, planned: Planned) -> Result<()> {
        let mut all = self.planned();
        all.insert(installable.into(), planned);
        self.write("planned.json", &serde_json::to_string(&all)?)
    }
    /// Only a hint, so anything unreadable counts as nothing.
    pub fn planned(&self) -> BTreeMap<String, Planned> {
        let text = self.read("planned.json").ok().flatten();
        text.and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn log_run(&self, run: &RunLog) -> Result<()> {
        self.append("runs.jsonl", &serde_json::to_string(run)?)
    }
    pub fn log_activation(&self, a: &Activation) -> Result<()> {
        self.append("activations.jsonl", &serde_json::to_string(a)?)
    }
    fn append(&self, name: &str, line: &str) -> Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(self.dir.join(name))?
            .write_all(format!("{line}\n").as_bytes())?;
        Ok(())
    }

    pub fn hosts_path(&self) -> Result<Option<PathBuf>> {
        let Some(t) = self.read("hosts-path")? else {
            return Ok(None);
        };
        let p = PathBuf::from(t.strip_suffix('\n').unwrap_or(&t));
        if !p.is_absolute() {
            bail!("recorded hosts file path is not absolute; run `kyubey init` again");
        }
        Ok(Some(p))
    }
    pub fn save_hosts_path(&self, p: &Path) -> Result<()> {
        self.write(
            "hosts-path",
            &format!("{}\n", p.to_str().context("path is not UTF-8")?),
        )
    }
}

/// The network this machine is on.
#[derive(Clone, Debug)]
pub struct Network {
    pub ssid: Option<String>,
    /// The access point's MAC.
    pub bssid: Option<String>,
    /// Interface, address and MAC of the default gateway.
    pub gateway: Option<String>,
}

impl Network {
    pub fn current() -> Self {
        let Some((dev, gateway)) = default_route() else {
            return Self {
                ssid: None,
                bssid: None,
                gateway: None,
            };
        };
        let (ssid, bssid) = query(Command::new("busctl").args([
            "--json=short",
            "call",
            "net.connman.iwd",
            "/",
            "org.freedesktop.DBus.ObjectManager",
            "GetManagedObjects",
        ]))
        .and_then(|v| iwd_wifi(&v, &dev))
        .map_or((None, None), |(s, b)| (Some(s), b));
        Self {
            ssid,
            bssid,
            gateway: Some(gateway),
        }
    }

    /// As specific as we can be: one access point, or one wired gateway.
    pub fn key(&self) -> String {
        match (&self.ssid, &self.bssid, &self.gateway) {
            (Some(s), Some(b), _) => format!("wifi {b} {s}"),
            (Some(s), None, _) => format!("wifi {s}"),
            (None, _, Some(g)) => g.clone(),
            (None, _, None) => "unknown".into(),
        }
    }

    /// For display. An SSID is chosen by strangers, so escape control characters.
    pub fn name(&self) -> String {
        match (&self.ssid, &self.bssid) {
            (Some(s), Some(b)) => format!("{} (access point {b})", s.escape_debug()),
            (Some(s), None) => s.escape_debug().to_string(),
            _ => self.key().escape_debug().to_string(),
        }
    }
}

fn query(cmd: &mut Command) -> Option<Value> {
    serde_json::from_slice(&cmd.output().ok()?.stdout).ok()
}

/// The SSID and access point interface `dev` is using, from iwd's object tree.
pub fn iwd_wifi(reply: &Value, dev: &str) -> Option<(String, Option<String>)> {
    let objects = reply.get("data")?.get(0)?.as_object()?;
    let prop = |o: &Value, iface: &str, name: &str| o.get(iface)?.get(name)?.get("data").cloned();
    let (path, device) = objects.iter().find(|(_, o)| {
        prop(o, "net.connman.iwd.Device", "Name").is_some_and(|n| n.as_str() == Some(dev))
    })?;
    let network = "net.connman.iwd.Network";
    let connected = objects.values().find(|o| {
        prop(o, network, "Connected") == Some(Value::Bool(true))
            && prop(o, network, "Device").is_some_and(|d| d.as_str() == Some(path))
    })?;
    let ssid = prop(connected, network, "Name")?.as_str()?.to_string();
    let mac_ok = |m: &String| {
        m.len() == 17
            && m.bytes().enumerate().all(|(i, b)| {
                if i % 3 == 2 {
                    b == b':'
                } else {
                    b.is_ascii_hexdigit()
                }
            })
    };
    let bssid = prop(device, "net.connman.iwd.Station", "ConnectedAccessPoint")
        .and_then(|ap| objects.get(ap.as_str()?))
        .and_then(|ap| prop(ap, "net.connman.iwd.BasicServiceSet", "Address"))
        .and_then(|a| Some(a.as_str()?.to_ascii_lowercase()))
        .filter(mac_ok);
    Some((ssid, bssid))
}

/// From `route -n get default` and `arp -n GATEWAY` on macOS.
pub fn mac_gateway(route: &str, arp: impl Fn(&str) -> String) -> Option<(String, String)> {
    let get = |k: &str| {
        let value = route
            .lines()
            .find_map(|l| l.trim().strip_prefix(k)?.strip_prefix(':'));
        value.map(|v| v.trim().to_string())
    };
    let (gateway, dev) = (get("gateway")?, get("interface")?);
    let arp = arp(&gateway);
    let mac = arp
        .lines()
        .find_map(|l| l.split(" at ").nth(1)?.split(' ').next());
    let mac = mac.filter(|m| m.contains(':')).unwrap_or("?");
    Some((dev.clone(), format!("{dev} {gateway} {mac}")))
}

fn default_route() -> Option<(String, String)> {
    if cfg!(target_os = "macos") {
        let text = |c: &mut Command| {
            let out = c.output().map(|o| o.stdout).unwrap_or_default();
            String::from_utf8_lossy(&out).into_owned()
        };
        let route = text(Command::new("/sbin/route").args(["-n", "get", "default"]));
        return mac_gateway(&route, |g| {
            text(Command::new("/usr/sbin/arp").args(["-n", g]))
        });
    }
    let ip = |args: &[&str]| query(Command::new("ip").arg("-j").args(args));
    let routes = ip(&["route", "show", "default"])?;
    let r = routes
        .as_array()?
        .iter()
        .min_by_key(|r| r.get("metric").and_then(Value::as_u64).unwrap_or(0))?;
    let gateway = r.get("gateway")?.as_str()?;
    let dev = r.get("dev")?.as_str()?;
    let neigh = ip(&["neigh", "show", gateway, "dev", dev])?;
    let mac = neigh
        .get(0)
        .and_then(|n| n.get("lladdr"))
        .and_then(Value::as_str)
        .unwrap_or("?");
    Some((dev.into(), format!("{dev} {gateway} {mac}")))
}
