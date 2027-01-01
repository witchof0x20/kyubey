use kyubey::{
    cores::split,
    direct::{Hop, config, hop_args},
    exec::Endpoint,
    history::History,
    hosts::Kind,
    machines::{Machine, Req, choose, configured, parse_list},
    reuse::{Node, cache_wins, pick},
    run::{Mode, activation, build_args, shell_quote},
    timings::{Timings, package},
    types::{HostName, StorePath},
};

const VM: &str = "ssh://builder@vm-builder aarch64-linux /run/key 4 1 big-parallel - -";
const BIRCH: &str = "ssh://nix-ssh@birch.lan?compress=true x86_64-linux,i686-linux /run/key 4 2 big-parallel,kvm big-parallel -";

fn host(n: &str) -> HostName {
    n.to_string().try_into().unwrap()
}
fn req(system: &str, features: &[&str]) -> Req {
    Req {
        system: system.into(),
        features: features.iter().map(|f| f.to_string()).collect(),
    }
}

#[test]
fn machine_lines() {
    let m = Machine::parse(BIRCH).unwrap();
    assert_eq!(m.host, "birch.lan");
    assert!(m.covers(&req("x86_64-linux", &["big-parallel", "kvm"])));
    assert!(!m.covers(&req("x86_64-linux", &[])), "mandatory feature");
    assert!(!m.covers(&req("aarch64-linux", &["big-parallel"])));
    assert!(!m.covers(&req("x86_64-linux", &["big-parallel", "nixos-test"])));
    for bad in [
        "",
        "ssh://a",
        "ssh://a x86_64-linux\nssh://b x86_64-linux",
        "ssh://a x;y",
        "x86_64-linux foo",
    ] {
        assert!(Machine::parse(bad).is_err(), "{bad:?}");
    }
    let list = parse_list(&format!("{VM};;{BIRCH};garbage"));
    assert_eq!(list.len(), 2);
}

#[test]
fn only_needed_helpers_are_listed() {
    let all = [
        (host("vm"), Machine::parse(VM).unwrap()),
        (host("birch"), Machine::parse(BIRCH).unwrap()),
    ];
    let picked = choose(&[req("aarch64-linux", &[])].into(), &all).unwrap();
    assert_eq!(
        picked.iter().map(|p| p.0.as_str()).collect::<Vec<_>>(),
        ["vm"]
    );
    assert!(choose(&[].into(), &all).unwrap().is_empty());
    let err = choose(&[req("riscv64-linux", &[])].into(), &all).unwrap_err();
    assert_eq!(err, ["cannot build riscv64-linux"]);
    let err = choose(&[req("aarch64-linux", &["kvm"])].into(), &all).unwrap_err();
    assert_eq!(err, ["cannot build aarch64-linux needing kvm"]);
}

#[test]
fn core_split_never_exceeds_the_limit() {
    for limit in 1..=64 {
        for heavy in 0..20 {
            let (jobs, cores) = split(limit, heavy);
            assert!(
                jobs >= 1 && cores >= 1 && jobs * cores <= limit,
                "{limit} {heavy}"
            );
        }
    }
    assert_eq!(split(11, 1), (1, 11));
    assert_eq!(split(11, 9), (2, 5));
}

#[test]
fn system_builders_are_always_overridden() {
    let drv = StorePath::try_from("/nix/store/00000000000000000000000000000000-a.drv".to_string())
        .unwrap();
    let args = build_args(&drv, ["out", "dev"], Some((2, 5)), &[]);
    let at = args.iter().position(|a| a == "--builders").unwrap();
    assert_eq!(args[at + 1], "");
    assert!(args.windows(2).any(|w| w == ["--max-jobs", "2"]));
    assert!(args.windows(2).any(|w| w == ["--cores", "5"]));
    assert_eq!(args.last().unwrap(), &format!("{drv}^dev,out"));
    let args = build_args(&drv, ["out"], None, &[VM.to_string()]);
    let at = args.iter().position(|a| a == "--builders").unwrap();
    assert_eq!(args[at + 1], VM);
    assert!(!args.iter().any(|a| a == "--cores" || a == "--max-jobs"));
}

#[test]
fn quoting_survives_a_real_shell() {
    for s in [
        "",
        "a b",
        "it's",
        "$(id)",
        "`id`",
        "a;b\n\\c",
        ".#x.\"y z\"",
        "*?",
    ] {
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("printf %s {}", shell_quote(s)))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
    }
}

#[test]
fn activation_commands() {
    let out = StorePath::try_from(
        "/nix/store/00000000000000000000000000000000-nixos-system-x".to_string(),
    )
    .unwrap();
    let a = activation(&out, Kind::Nixos, Mode::Boot, false).unwrap();
    assert_eq!(
        a,
        [
            "nixos-rebuild",
            "boot",
            "--no-reexec",
            "--store-path",
            out.as_str(),
            "--sudo"
        ]
    );
    assert!(
        !activation(&out, Kind::Nixos, Mode::Switch, true)
            .unwrap()
            .contains(&"--sudo".to_string())
    );
}

#[test]
fn history_learns_a_ratio() {
    let mut h = History::default();
    assert_eq!(h.correction(&host("a")), 1.0);
    for actual in [200.0, 300.0, 5000.0] {
        h.record(host("a"), 100.0, actual, 0);
    }
    assert_eq!(
        h.correction(&host("a")),
        3.0,
        "median, so one odd build does not dominate"
    );
    assert_eq!(h.correction(&host("b")), 1.0);
    h.record(host("b"), 100.0, 0.5, 0);
    assert_eq!(h.correction(&host("b")), 1.0, "too short to mean anything");
    h.record(host("b"), 100.0, 1e9, 0);
    assert!(h.correction(&host("b")) <= 20.0);
}

#[test]
fn builders_are_what_nix_says_they_are() {
    let names = [
        (
            host("birch"),
            ["birch".to_string(), "birch.lan".into()].into(),
        ),
        (host("vm"), ["vm-builder".to_string()].into()),
        (host("aspen"), ["aspen".to_string()].into()),
    ]
    .into();
    let lists = [
        (host("laptop"), parse_list(&format!("{VM};{BIRCH}"))),
        (
            host("aspen"),
            parse_list("ssh://birch x86_64-linux;ssh://stranger x86_64-linux"),
        ),
        (host("birch"), parse_list("ssh://birch.lan x86_64-linux")),
    ];
    let found = configured(&names, &lists);
    assert_eq!(
        found.keys().map(|h| h.as_str()).collect::<Vec<_>>(),
        ["birch", "vm"]
    );
    let birch = &found[&host("birch")];
    let on: Vec<_> = birch.on.iter().map(|h| h.as_str()).collect();
    assert_eq!(
        on,
        ["aspen", "laptop"],
        "a host listing itself does not count"
    );
    assert!(birch.systems.contains("i686-linux"));
}

#[test]
fn mac_activation() {
    let out = StorePath::try_from(
        "/nix/store/00000000000000000000000000000000-darwin-system".to_string(),
    )
    .unwrap();
    let a = activation(&out, Kind::Darwin, Mode::Switch, false).unwrap();
    assert_eq!(a[0], "sudo");
    assert!(
        a.iter()
            .any(|w| w.contains("nix-env -p /nix/var/nix/profiles/system --set"))
    );
    assert_eq!(a.last().unwrap(), out.as_str());
    let check = activation(&out, Kind::Darwin, Mode::DryActivate, true).unwrap();
    assert!(
        check[0] != "sudo" && !check.iter().any(|w| w.contains("nix-env")),
        "must change nothing"
    );
    assert!(activation(&out, Kind::Darwin, Mode::Boot, false).is_err());
}

fn node(build_secs: f64, inputs: &[usize], upload: Option<&[usize]>) -> Node {
    Node {
        build_secs,
        inputs: inputs.to_vec(),
        upload: upload.map(<[usize]>::to_vec),
    }
}

#[test]
fn reuse_only_when_faster() {
    // 0 (not here) needs 1 and 2, which are; 1 is slow to build, 2 is slow to send.
    let nodes = [
        node(5.0, &[1, 2], None),
        node(100.0, &[], Some(&[0])),
        node(1.0, &[], Some(&[1])),
    ];
    let p = pick(&nodes, &[0], &[10.0, 50.0]);
    assert_eq!((p.build, p.reuse), (vec![0, 2], vec![1]));
}

#[test]
fn reusing_a_result_saves_its_whole_subtree() {
    // 1 is quick by itself, but would drag in 2.
    let nodes = [
        node(5.0, &[1], None),
        node(1.0, &[2], Some(&[0])),
        node(100.0, &[], None),
    ];
    let p = pick(&nodes, &[0], &[10.0]);
    assert_eq!((p.build, p.reuse), (vec![0], vec![1]));
}

#[test]
fn shared_uploads_are_paid_for_once() {
    let nodes = [
        node(5.0, &[1, 2], None),
        node(20.0, &[], Some(&[0])),
        node(4.0, &[], Some(&[0, 1])),
    ];
    let p = pick(&nodes, &[0], &[10.0, 1.0]);
    assert_eq!(p.reuse, [1, 2]);
}

#[test]
fn cache_or_laptop() {
    assert!(cache_wins(Some(2e6), Some(50e6)), "ordinary internet");
    assert!(
        !cache_wins(Some(100e6), Some(5e6)),
        "same LAN, slow internet"
    );
    assert!(
        cache_wins(None, Some(1e6)) && cache_wins(Some(1e9), None),
        "unmeasured: as Nix does"
    );
}

#[test]
fn borrowed_keys_are_limited_to_one_hop() {
    let to = Endpoint {
        address: "maple.lan".to_string().try_into().unwrap(),
        port: 2222,
        user: "root".to_string().try_into().unwrap(),
        jumped: false,
    };
    let from = Endpoint {
        address: "birch.lan".to_string().try_into().unwrap(),
        port: 22,
        ..to.clone()
    };
    let hop = Hop { from, to };
    assert_eq!(
        hop_args(&hop),
        ["-h", "birch.lan", "-h", "birch.lan>root@[maple.lan]:2222"]
    );
    let c = config(&hop.to);
    for needed in [
        "HostName maple.lan",
        "Port 2222",
        "User root",
        "StrictHostKeyChecking yes",
        "ForwardAgent no",
    ] {
        assert!(c.contains(needed), "{needed}");
    }
}

#[test]
fn heavy_only_entry() {
    let vm = Machine::parse(VM).unwrap().heavy_only().unwrap();
    assert!(vm.covers(&req("aarch64-linux", &["big-parallel"])));
    assert!(
        !vm.covers(&req("aarch64-linux", &[])),
        "small work stays here"
    );
    assert_eq!(Machine::parse(&vm.line).unwrap().host, "vm-builder");
    assert!(
        !Machine::parse(&vm.line)
            .unwrap()
            .covers(&req("aarch64-linux", &[]))
    );
    let birch = Machine::parse(BIRCH).unwrap();
    assert!(
        birch
            .heavy_only()
            .unwrap()
            .line
            .starts_with("ssh://nix-ssh@")
    );
    assert!(
        Machine::parse("ssh://a x86_64-linux")
            .unwrap()
            .heavy_only()
            .is_none(),
        "cannot do heavy work"
    );
}

#[test]
fn package_names_ignore_versions() {
    for (name, want) in [
        ("foo-deps-0.1.0", "foo-deps"),
        ("rust-std-1.98.1-x86_64-unknown-linux-gnu", "rust-std"),
        ("unit-nix-gc.service", "unit-nix-gc.service"),
        ("7zip-23.01", "7zip"),
    ] {
        assert_eq!(package(name), want);
    }
}

#[test]
fn timings_come_from_build_logs() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("ab");
    std::fs::create_dir(&sub).unwrap();
    let hash = "0".repeat(30);
    for n in ["foo-1.0", "foo-1.1", "bar-2"] {
        std::fs::write(sub.join(format!("{hash}-{n}.drv.bz2")), "x").unwrap();
    }
    std::fs::write(sub.join("not a log"), "x").unwrap();
    let t = Timings::read(dir.path(), &["foo".to_string(), "baz".into()].into());
    // Created and written at once; some filesystems have no creation times.
    assert!(t.secs("foo").is_none_or(|s| s < 5.0));
    assert!(t.secs("bar").is_none() && t.secs("baz").is_none());
    let t = Timings::from_samples([("foo", 9.0), ("foo", 1.0), ("foo", 10.0)]);
    assert_eq!(t.secs("foo"), Some(9.0));
    // Rebuilding the same derivation overwrites its log but keeps the creation
    // date, so some samples span the time between two builds.
    let day = 86_400.0;
    let t = Timings::from_samples([
        ("a", 100.0),
        ("a", 9784.0),
        ("a", 130.0),
        ("a", day),
        ("b", day),
    ]);
    assert_eq!(t.secs("a"), Some(130.0));
    assert_eq!(t.secs("b"), None);
}

#[test]
fn machine_speed_comes_from_shared_packages() {
    let here = Timings::from_samples([
        ("a", 10.0),
        ("b", 20.0),
        ("c", 100.0),
        ("tiny", 0.1),
        ("d", 50.0),
    ]);
    let there = Timings::from_samples([
        ("a", 30.0),
        ("b", 60.0),
        ("c", 300.0),
        ("tiny", 9.0),
        ("x", 1.0),
    ]);
    assert_eq!(there.ratio_to(&here), Some(3.0));
    let few = Timings::from_samples([("a", 30.0), ("b", 60.0)]);
    assert_eq!(few.ratio_to(&here), None, "two packages prove nothing");
    // Times from elsewhere are converted, and never replace our own.
    let mut t = Timings::from_samples([("a", 10.0)]);
    t.fill_in(&Timings::from_samples([("a", 99.0), ("x", 30.0)]), 3.0);
    assert_eq!((t.secs("a"), t.secs("x")), (Some(10.0), Some(10.0)));
}

#[test]
fn slowness_allows_for_core_counts() {
    use kyubey::timings::slowness;
    assert_eq!(slowness(3.0, 16.0, 16.0), 3.0);
    // Two cores instead of the four a package can use explain half of it.
    assert_eq!(slowness(3.0, 2.0, 16.0), 1.5);
    assert!(slowness(1e6, 16.0, 16.0) <= 5.0);
}

#[test]
fn remote_log_listing() {
    let h = "0".repeat(30);
    let text = format!(
        "100 160 /nix/var/log/nix/drvs/ab/{h}-foo-1.2.drv.bz2\n0 50 /nix/var/log/nix/drvs/ab/{h}-bar-1.drv.bz2\nnonsense\n100 90 /x/{h}-baz-1.drv.bz2\n"
    );
    let t = Timings::from_listing(&text);
    assert_eq!(t.secs("foo"), Some(60.0));
    assert!(t.secs("bar").is_none() && t.secs("baz").is_none());
}

#[test]
fn hydra_answers() {
    use kyubey::hydra::{askable, build_secs};
    let b = |finished, status: i32, start, stop| {
        format!(
            r#"{{"finished":{finished},"buildstatus":{status},"starttime":{start},"stoptime":{stop},"nixname":"x"}}"#
        )
    };
    assert_eq!(build_secs(&b(1, 0, 100, 275)), Some(175.0));
    assert_eq!(
        build_secs(&b(1, 0, 100, 100)),
        None,
        "already built: says nothing"
    );
    assert_eq!(build_secs(&b(1, 1, 100, 275)), None, "failed");
    assert_eq!(build_secs(&b(0, 0, 100, 275)), None, "still running");
    assert_eq!(build_secs("<html>"), None);
    for bad in ["", "a b", "a/../b", "x\"", "${x}", "-a"] {
        assert!(!askable(bad), "{bad:?}");
    }
    assert!(askable("firefox-unwrapped"));
}

#[test]
fn downloads_count_each_path_once() {
    let path = |c: &str| StorePath::try_from(format!("/nix/store/{}-x", c.repeat(32))).unwrap();
    let (a, b, c) = (path("a"), path("b"), path("c"));
    let refs = [a.clone(), b.clone(), c.clone()];
    // a and b need each other and c; c is already there.
    let info = |p: &StorePath| (*p != c).then_some((10, refs.as_slice()));
    assert_eq!(kyubey::gather::closure_bytes([&a, &a, &b], info), 20);
}

#[test]
fn learning_from_runs() {
    use kyubey::runlog::{build_only, learn_speed};
    assert_eq!(build_only(100.0, 20.0), Some(80.0));
    assert_eq!(build_only(100.0, 80.0), None, "mostly a download");
    assert_eq!(
        learn_speed(Some(2e6), 1000, 1.0),
        Some(2e6),
        "too small to count"
    );
    assert_eq!(learn_speed(Some(2e6), 40_000_000, 10.0), Some(3e6));
    assert_eq!(learn_speed(None, 40_000_000, 10.0), Some(4e6));
}

#[test]
fn transfers_are_modelled_by_protocol() {
    use kyubey::transfer::Link;
    let far = Link {
        bps: Some(5e6),
        rtt: Some(0.08),
    };
    // Measured on a real link: 150 small paths in 27 s one by one, about 1900
    // in 4 s as a stream.
    let stepwise = far.stepwise_secs(150, 750e3);
    assert!((22.0..33.0).contains(&stepwise), "{stepwise}");
    let stream = far.stream_secs(1900, 9_000_000);
    assert!((3.0..9.0).contains(&stream), "{stream}");
    // Describing a system is an hour's work one way, a minute's the other.
    assert!(far.stepwise_secs(22_454, 100e6) > 3600.0);
    assert!(far.stream_secs(22_454, 100_000_000) < 90.0);
    let near = Link {
        bps: Some(100e6),
        rtt: Some(0.0005),
    };
    assert!(near.stepwise_secs(150, 750e3) < 1.0);
    assert_eq!(far.stream_secs(0, 0), 0.0);
}

#[test]
fn receiving_speed_from_store_records() {
    use kyubey::receive::{SCRIPT, expect, guess, learn, secs, speed};
    // Two stretches, 1 GB in 50 s each, with a long wait between them, then
    // an unrelated trickle.
    let records = [
        "1000 400000000 10",
        "1025 300000000 5",
        "1050 300000000 9",
        "2000 500000000 2",
        "2025 400000000 2",
        "2050 100000000 2",
        "90000 5000 1",
    ];
    assert_eq!(speed(&records.join("\n")), Some(20e6));
    assert_eq!(
        speed("1000 400000000 10\n"),
        None,
        "one moment is not a speed"
    );
    assert_eq!(speed("1 5 1\n20 5 1\nnonsense\n"), None);
    // 20 MB/s unpacked is all a 6 MB/s link can bring in.
    assert_eq!(expect(Some(20e6), Some(6e6), 16), guess(16));
    assert_eq!(expect(Some(20e6), Some(100e6), 2), 20e6);
    assert_eq!(expect(None, Some(100e6), 2), guess(2));
    // A fast link does not help a machine that unpacks slowly.
    assert_eq!(secs(600_000_000, 2_400_000_000, 120e6, 10e6), 240.0);
    assert_eq!(secs(600_000_000, 2_400_000_000, 6e6, 100e6), 100.0);
    assert!(guess(2) < guess(16) && guess(1000) <= 200e6);
    assert_eq!(learn(Some(10e6), 400_000_000, 20.0), Some(15e6));
    assert_eq!(learn(Some(10e6), 1000, 20.0), Some(10e6));
    // The pipeline that produces the records, on a small sample.
    let json = r#"[{"ca":null,"narHash":"sha256-1","narSize":100,"path":"/nix/store/a","references":["/nix/store/x","/nix/store/y"],"registrationTime":7,"signatures":["cache.nixos.org-1:aa,bb"],"valid":true},{"narSize":50,"path":"/nix/store/b","references":[],"registrationTime":7,"signatures":[],"valid":true},{"narSize":30,"path":"/nix/store/c","references":[],"registrationTime":7,"ultimate":false,"signatures":["cache.nixos.org-1:cc"]}]"#;
    let script = SCRIPT.split_once("2>/dev/null |").unwrap().1;
    let out = std::process::Command::new("sh")
        .args(["-c", &format!("printf %s \"$0\" | {script}"), json])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "7 130 2\n");
}

#[test]
fn overlapping_deliveries() {
    use kyubey::transfer::{Parts, delivery_secs, worth_overlapping};
    let parts = |cached, sent, unpack| Parts {
        cached,
        sent,
        unpack,
    };
    assert!(worth_overlapping(&parts(260.0, 80.0, 5.0)));
    assert!(
        !worth_overlapping(&parts(260.0, 3.0, 0.1)) && !worth_overlapping(&parts(2.0, 80.0, 5.0))
    );
    assert_eq!(delivery_secs(&parts(260.0, 80.0, 5.0)), 265.0);
    assert_eq!(delivery_secs(&parts(260.0, 3.0, 1.0)), 263.0);
}
