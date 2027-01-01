//! Recognizers must accept exactly the documented language and nothing else.
use kyubey::{
    config::Config,
    drv::Drv,
    hosts::{Cores, HostsFile},
    probe::Probe,
    state::{Network, iwd_wifi},
    topology::{Scan, Topology, parse_peers},
    trust::{Trust, TrustDb, parse_own, parse_selection},
    types::{HostName, SshDest, StorePath},
};

const A: &str = "/nix/store/00000000000000000000000000000000-a.drv";
const SRC: &str = "/nix/store/11111111111111111111111111111111-src";
const OUT: &str = "/nix/store/22222222222222222222222222222222-out";

fn drv(env: &str) -> String {
    format!(
        r#"Derive([("out","{OUT}","","")],[("{A}",["dev","out"])],["{SRC}"],"x86_64-linux","/bin/sh",["-c","echo \"hi\"\n"],[{env}])"#
    )
}

#[test]
fn names_cannot_smuggle_ssh_options() {
    for bad in ["", "-oProxyCommand=x", "a b", "a;b", "a\nb", "a/b"] {
        assert!(SshDest::try_from(bad.to_string()).is_err(), "{bad:?}");
        assert!(HostName::try_from(bad.to_string()).is_err(), "{bad:?}");
    }
    assert!(SshDest::try_from("root@birch.vpn".to_string()).is_ok());
    assert!(HostName::try_from("root@birch".to_string()).is_err());
}

#[test]
fn store_paths() {
    assert!(StorePath::try_from(A.to_string()).unwrap().is_drv());
    for bad in [
        "/nix/store/short-a",
        "/nix/store/00000000000000000000000000000000-a/b",
        "/nix/store/00000000000000000000000000000000-",
        "/nix/store/eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee-a",
        "/tmp/x",
    ] {
        assert!(StorePath::try_from(bad.to_string()).is_err(), "{bad}");
    }
}

#[test]
fn derivation() {
    let d = Drv::parse(&drv(
        r#"("requiredSystemFeatures","kvm big-parallel"),("src","x")"#,
    ))
    .unwrap();
    assert_eq!(d.outputs["out"].path.as_str(), OUT);
    assert_eq!(d.input_drvs.values().next().unwrap(), &["dev", "out"]);
    assert_eq!(d.input_srcs[0].as_str(), SRC);
    assert_eq!(d.system, "x86_64-linux");
    assert_eq!(d.features(), ["big-parallel", "kvm"]);
    assert!(!d.is_trivial());
    assert!(Drv::parse(&drv("")).unwrap().is_trivial());
}

#[test]
fn derivation_structured_attrs() {
    let d = Drv::parse(&drv(
        r#"("__json","{\"requiredSystemFeatures\":[\"kvm\"],\"src\":\"x\"}")"#,
    ))
    .unwrap();
    assert_eq!(d.features(), ["kvm"]);
    assert!(!d.is_trivial());
}

#[test]
fn derivation_rejects_malformed() {
    let good = drv("");
    assert!(Drv::parse(&format!("{good}x")).is_err());
    assert!(Drv::parse(&good[..good.len() - 1]).is_err());
    assert!(Drv::parse(&good.replace("Derive(", "DrvWithVersion(")).is_err());
    // A floating content-addressed output has no path to plan with.
    assert!(Drv::parse(&good.replace(OUT, "")).is_err());
}

#[test]
fn hosts_file() {
    let f = HostsFile::parse(
        r#"
        [hosts.birch]
        ssh = ["birch", "birch.vpn"]
        cores = "dynamic"
        reserve_cores = 4
        [hosts.aspen]
        ssh = ["aspen"]
        [hosts.small]
        ssh = ["small"]
        cores = 2
        "#,
    )
    .unwrap();
    let get = |n: &str| &f.hosts[&HostName::try_from(n.to_string()).unwrap()];
    assert_eq!(get("birch").cores, Cores::Dynamic);
    assert_eq!(get("aspen").cores, Cores::Nix);
    assert_eq!(get("small").cores, Cores::Fixed(2.try_into().unwrap()));
    for bad in [
        "[hosts.a]\nssh=[]",
        "[hosts.a]\nssh=[\"a\"]\ncores=0",
        "[hosts.a]\nssh=[\"a\"]\ncores=\"lots\"",
        "[hosts.a]\nssh=[\"a\"]\nreserve_cores=2",
        "[hosts.a]\nssh=[\"-x\"]",
        "[hosts.a]\nssh=[\"a\"]\ntypo=1",
    ] {
        assert!(HostsFile::parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn config() {
    assert_eq!(Config::parse("").unwrap(), Config::default());
    assert!(Config::parse("ask_upload_mb = 5").is_ok());
    for bad in [
        "nope = 1",
        "close_margin = -1.0",
        "battery_penalty = nan",
        "hosts_file = \"rel\"",
    ] {
        assert!(Config::parse(bad).is_err(), "{bad}");
    }
}

const PROBE: &str = "kyubey-probe=1\nkernel=Linux\ncpus=16\nload=4.35\nidle_pct=62.5\ndisk_free_kb=1000\nbattery=0\nnix.system=x86_64-linux\nnix.extra-platforms=i686-linux\nnix.max-jobs=16\nnix.system-features=kvm big-parallel\ntrusted=1\nbuilders=\nbuilds=3\nsubstituters=https://cache.nixos.org/ http://home.lan:5000 -bad file:///x\nend=1\n";

#[test]
fn probe() {
    let p = Probe::parse(PROBE).unwrap();
    assert_eq!((p.cpus, p.on_battery), (16, false));
    assert!(p.supports_system("i686-linux") && !p.supports_system("aarch64-linux"));
    assert!(p.features.contains("kvm"));
    // Trailing slashes do not make a different cache; only web caches count.
    assert_eq!(
        p.caches.iter().map(|c| c.as_str()).collect::<Vec<_>>(),
        ["https://cache.nixos.org", "http://home.lan:5000"]
    );
    // Truncated, duplicated, unknown and out-of-range input.
    assert!(Probe::parse(PROBE.strip_suffix("end=1\n").unwrap()).is_err());
    assert!(Probe::parse(&PROBE.replace("cpus=16", "cpus=16\ncpus=16")).is_err());
    assert!(Probe::parse(&PROBE.replace("cpus=16", "cpus=16\nwat=1")).is_err());
    assert!(Probe::parse(&PROBE.replace("62.5", "162.5")).is_err());
    assert!(Probe::parse(&PROBE.replace("cpus=16", "cpus=0")).is_err());
}

#[test]
fn peers() {
    let p = parse_peers("self AAAAkey\npeer 0 AAAAother\npeer 1 -\nend\n", 2).unwrap();
    assert_eq!(p.own_keys, ["AAAAkey"]);
    assert_eq!(p.peers, [Some("AAAAother".to_string()), None]);
    assert!(parse_peers("peer 0 -\nend\n", 2).is_err());
    assert!(parse_peers("peer 0 -\npeer 7 -\nend\n", 2).is_err());
    assert!(parse_peers("peer 0 -\npeer 1 -\n", 2).is_err());
}

#[test]
fn trust_selection() {
    assert_eq!(parse_selection("1, 3", 3).unwrap(), [0, 2]);
    assert_eq!(parse_selection("all", 2).unwrap(), [0, 1]);
    assert!(parse_selection("none", 2).unwrap().is_empty());
    for bad in ["", "0", "4", "1-2", "x"] {
        assert!(parse_selection(bad, 3).is_err(), "{bad:?}");
    }
}

#[test]
fn trust_is_per_project() {
    let mut db = TrustDb::default();
    let host = |n: &str| HostName::try_from(n.to_string()).unwrap();
    db.decide(
        "git+file:///a",
        [(host("birch"), Trust::Any), (host("aspen"), Trust::No)],
    );
    assert!(db.trusts("git+file:///a", &host("birch")));
    assert!(!db.trusts("git+file:///a", &host("aspen")));
    assert!(!db.trusts("git+file:///b", &host("birch")));
    // A declined host is not asked about again; a new one is.
    assert!(db.decided("git+file:///a", &host("aspen")));
    assert!(!db.decided("git+file:///a", &host("vm")));
    assert_eq!(TrustDb::parse(&db.to_toml().unwrap()).unwrap(), db);
    // The first version stored only the hosts that were trusted.
    let old = TrustDb::parse("[projects]\n\"git+file:///a\" = [\"birch\"]\n").unwrap();
    assert!(old.trusts("git+file:///a", &host("birch")));
    assert!(!old.decided("git+file:///a", &host("aspen")));
}

#[test]
fn wifi_comes_from_the_interface_in_use() {
    let net = |name: &str, dev: &str, on: bool| {
        serde_json::json!({"net.connman.iwd.Network": {
            "Name": {"type": "s", "data": name},
            "Connected": {"type": "b", "data": on},
            "Device": {"type": "o", "data": dev},
        }})
    };
    let dev = |name: &str, ap: &str| {
        serde_json::json!({
            "net.connman.iwd.Device": {"Name": {"type": "s", "data": name}},
            "net.connman.iwd.Station": {"ConnectedAccessPoint": {"type": "o", "data": ap}},
        })
    };
    let ap = |mac: &str| serde_json::json!({"net.connman.iwd.BasicServiceSet": {"Address": {"type": "s", "data": mac}}});
    let reply = serde_json::json!({"type": "a{oa{sa{sv}}}", "data": [{
        "/0": dev("wlan0", "/0/b/1"), "/1": dev("wlan1", "/1/a/1"),
        "/0/a": net("old", "/0", false), "/0/b": net("home", "/0", true),
        "/0/b/1": ap("02:00:00:00:00:01"), "/0/b/2": ap("02:00:00:00:00:02"),
        "/1/a": net("other", "/1", true), "/1/a/1": ap("nonsense"),
    }]});
    let home = ("home".to_string(), Some("02:00:00:00:00:01".to_string()));
    assert_eq!(iwd_wifi(&reply, "wlan0"), Some(home));
    assert_eq!(iwd_wifi(&reply, "wlan1"), Some(("other".into(), None)));
    assert_eq!(iwd_wifi(&reply, "wlan2"), None);
    assert_eq!(iwd_wifi(&serde_json::json!({}), "wlan0"), None);
}

fn wifi(ssid: &str, ap: &str) -> Network {
    Network {
        ssid: Some(ssid.into()),
        bssid: Some(ap.into()),
        gateway: Some("gw1".into()),
    }
}

fn scan(net: &Network, at: u64, birch: Option<f64>) -> Scan {
    let reach = serde_json::json!({"via": "birch", "up_bps": birch, "down_bps": 1.0});
    let mut s: Scan = serde_json::from_value(
        serde_json::json!({"scanned_at": at, "reached": {"birch": reach}, "links": {}}),
    )
    .unwrap();
    s.measured_on(net);
    s
}

#[test]
fn most_specific_scan_wins() {
    let mut t = Topology::default();
    let up = |t: &Topology, n: &Network| {
        let f = t.find(n)?;
        Some((f.exact, f.scan.reached.values().next().unwrap().up_bps))
    };
    assert!(up(&t, &wifi("home", "a")).is_none());
    for (ap, at, bps) in [
        ("a", 1, Some(10.0)),
        ("b", 3, Some(30.0)),
        ("c", 2, Some(20.0)),
    ] {
        t.save(&wifi("home", ap), scan(&wifi("home", ap), at, bps));
    }
    assert_eq!(up(&t, &wifi("home", "a")), Some((true, Some(10.0))));
    // No data for this access point: the newest scan of the same name.
    assert_eq!(up(&t, &wifi("home", "z")), Some((false, Some(30.0))));
    assert!(up(&t, &wifi("cafe", "a")).is_none());
    // An access point scanned without a speed borrows only the speed.
    t.save(&wifi("home", "d"), scan(&wifi("home", "d"), 9, None));
    assert_eq!(up(&t, &wifi("home", "d")), Some((true, Some(30.0))));
    // ... and lends nothing it does not have.
    assert_eq!(up(&t, &wifi("home", "z")), Some((false, Some(30.0))));
}

#[test]
fn older_scans_still_count_for_their_network() {
    for key in ["gw1", "wifi home"] {
        let text =
            format!(r#"{{"networks":{{"{key}":{{"scanned_at":1,"reached":{{}},"links":{{}}}}}}}}"#);
        let t: Topology = serde_json::from_str(&text).unwrap();
        assert!(!t.find(&wifi("home", "a")).unwrap().exact, "{key}");
    }
    let wired = Network {
        ssid: None,
        bssid: None,
        gateway: Some("gw1".into()),
    };
    let mut t = Topology::default();
    t.save(&wired, scan(&wired, 1, None));
    assert!(t.find(&wired).unwrap().exact);
}

#[test]
fn trusted_only_with_its_own_system() {
    let host = |n: &str| HostName::try_from(n.to_string()).unwrap();
    let (p, maple, birch) = ("git+file:///a", host("maple"), host("birch"));
    let text = "[projects.\"git+file:///a\"]\nbirch = true\nmaple = \"self\"\noak = false\n";
    let mut db = TrustDb::parse(text).unwrap();
    assert!(db.may_build(p, &maple, Some(&maple)));
    assert!(
        !db.may_build(p, &maple, Some(&birch)),
        "another host's system"
    );
    assert!(!db.may_build(p, &maple, None), "not a system at all");
    assert!(
        !db.trusts(p, &maple),
        "not a general builder, so never a helper"
    );
    assert!(db.decided(p, &maple));
    assert!(db.may_build(p, &birch, Some(&maple)) && db.may_build(p, &birch, None));
    assert!(!db.may_build(p, &host("oak"), Some(&host("oak"))));
    assert_eq!(TrustDb::parse(&db.to_toml().unwrap()).unwrap(), db);

    // Leaving it out of a list of general builders does not take it away.
    db.choose(p, [(maple.clone(), false), (birch.clone(), false)]);
    assert!(db.may_build(p, &maple, Some(&maple)));
    assert!(!db.may_build(p, &birch, Some(&birch)));
    db.choose(p, [(maple.clone(), true)]);
    assert!(db.trusts(p, &maple));

    for bad in ["\"Self\"", "\"yes\"", "1"] {
        assert!(
            TrustDb::parse(&format!("[projects.a]\nx = {bad}\n")).is_err(),
            "{bad}"
        );
    }
}

#[test]
fn own_system_answers() {
    for (text, want) in [
        ("", Trust::Own),
        ("self\n", Trust::Own),
        ("any", Trust::Any),
        ("no", Trust::No),
    ] {
        assert_eq!(parse_own(text).unwrap(), want, "{text:?}");
    }
    assert!(parse_own("y").is_err());
}

#[test]
fn input_changes() {
    use kyubey::inputs::{changes, direct};
    let lock = |rev: &str, at: u64, extra: &str| {
        let text = format!(
            r#"{{"root":"r","nodes":{{"r":{{"inputs":{{"nixpkgs":"n","tool":"t","same":["nixpkgs"]{extra}}}}},
            "n":{{"locked":{{"rev":"{rev}","lastModified":{at}}}}},"t":{{"locked":{{"narHash":"x"}}}},
            "deep":{{"locked":{{"rev":"{rev}2","lastModified":1}}}}}}}}"#
        );
        direct(&serde_json::from_str(&text).unwrap())
    };
    let (old, new) = (
        lock("a", 1_766_188_800, ""),
        lock("b", 1_767_139_200, r#","new":"t""#),
    );
    assert_eq!(
        old.len(),
        2,
        "only direct inputs, without ones that follow others"
    );
    let c = changes(&old, &new);
    assert_eq!(c["nixpkgs"], "2025-12-20 -> 2025-12-31");
    assert_eq!(c["new"], "added");
    assert_eq!(c.len(), 2);
    assert!(changes(&old, &old).is_empty());
    let leap = lock("c", 1_709_164_800, "");
    assert_eq!(changes(&old, &leap)["nixpkgs"], "2025-12-20 -> 2024-02-29");
    assert_eq!(
        changes(&old, &lock("d", 1_766_188_900, ""))["nixpkgs"],
        "newer commit from 2025-12-20"
    );
}

#[test]
fn mac_networks_are_told_apart() {
    use kyubey::state::mac_gateway;
    let route = "   route to: default\n    gateway: 10.0.0.1\n  interface: en0\n";
    let arp = |_: &str| "? (10.0.0.1) at a8:9c:0:1:2:3 on en0 ifscope [ethernet]\n".to_string();
    assert_eq!(
        mac_gateway(route, arp).unwrap().1,
        "en0 10.0.0.1 a8:9c:0:1:2:3"
    );
    let none = |_: &str| "10.0.0.1 (10.0.0.1) -- no entry\n".to_string();
    assert_eq!(mac_gateway(route, none).unwrap().1, "en0 10.0.0.1 ?");
    assert!(mac_gateway("route: not in table", arp).is_none());
}

#[test]
fn link_grid() {
    let text = r#"{"scanned_at":1,"reached":{},"links":{
        "birch":{"maple":"direct","oak":"none"},"maple":{"birch":"unverified","oak":"none"}}}"#;
    let g = kyubey::ui::grid(&serde_json::from_str(text).unwrap());
    let plain = console::strip_ansi_codes(&g);
    let lines: Vec<_> = plain.lines().collect();
    assert_eq!(lines[1], " 1 birch  ·  ●");
    assert_eq!(lines[2], " 2 maple  ○  ·");
    assert!(lines[3].contains("identity unknown") && !plain.contains("oak"));
}

#[test]
fn announced_derivations() {
    use kyubey::prefetch::announced;
    let drv = "/nix/store/00000000000000000000000000000000-a.drv";
    assert_eq!(
        announced(&format!("instantiated 'a' -> '{drv}'"))
            .unwrap()
            .as_str(),
        drv
    );
    for bad in [
        format!("warning: instantiated 'a' -> '{drv}'"),
        "instantiated 'a' -> '/etc/passwd'".into(),
        format!("instantiated 'a' -> '{drv}"),
        "evaluating file 'x'".into(),
    ] {
        assert!(announced(&bad).is_none(), "{bad}");
    }
}

#[test]
fn a_host_is_asked_about_each_path_once() {
    use kyubey::prefetch::Memory;
    let p = |c: &str| StorePath::try_from(format!("/nix/store/{}-x", c.repeat(32))).unwrap();
    let (a, b, c) = (p("a"), p("b"), p("c"));
    let m = Memory::default();
    let asked = std::cell::RefCell::new(Vec::new());
    // Lacks b and c.
    let ask = |new: &[&StorePath]| {
        asked.borrow_mut().push(new.len());
        Ok(new
            .iter()
            .filter(|p| ***p != a)
            .map(|p| (*p).clone())
            .collect())
    };
    assert_eq!(m.missing_with([&a, &b], ask).unwrap(), [b.clone()].into());
    assert_eq!(
        m.missing_with([&a, &b, &c], ask).unwrap(),
        [b.clone(), c.clone()].into()
    );
    assert_eq!(m.missing_with([&a, &c], ask).unwrap(), [c.clone()].into());
    assert_eq!(*asked.borrow(), [2, 1]);
    // A failed question is not remembered as an answer.
    let m = Memory::default();
    assert!(m.missing_with([&a], |_| anyhow::bail!("offline")).is_err());
    assert_eq!(m.missing_with([&b], ask).unwrap().len(), 1);
}
