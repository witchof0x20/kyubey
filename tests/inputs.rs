//! Recognizers must accept exactly the documented language and nothing else.
use kyubey::{
    config::Config,
    drv::Drv,
    hosts::{Cores, HostsFile},
    probe::Probe,
    topology::parse_peers,
    trust::{TrustDb, parse_selection},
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

const PROBE: &str = "kyubey-probe=1\nkernel=Linux\ncpus=16\nload=4.35\nidle_pct=62.5\ndisk_free_kb=1000\nbattery=0\nnix.system=x86_64-linux\nnix.extra-platforms=i686-linux\nnix.max-jobs=16\nnix.system-features=kvm big-parallel\nend=1\n";

#[test]
fn probe() {
    let p = Probe::parse(PROBE).unwrap();
    assert_eq!((p.cpus, p.on_battery), (16, false));
    assert!(p.supports_system("i686-linux") && !p.supports_system("aarch64-linux"));
    assert!(p.features.contains("kvm"));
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
    let birch = HostName::try_from("birch".to_string()).unwrap();
    db.set("git+file:///a", [birch.clone()].into());
    assert!(db.get("git+file:///a").unwrap().contains(&birch));
    assert!(db.get("git+file:///b").is_none());
    assert_eq!(TrustDb::parse(&db.to_toml().unwrap()).unwrap(), db);
}
