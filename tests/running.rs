use kyubey::{
    cores::split,
    history::History,
    machines::{Machine, Req, choose, configured, parse_list},
    run::{Mode, activation, build_args, shell_quote},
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
    let a = activation(&out, Mode::Boot, false);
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
    assert!(!activation(&out, Mode::Switch, true).contains(&"--sudo".to_string()));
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
