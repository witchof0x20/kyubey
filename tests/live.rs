//! Against real machines, so ignored by default:
//! KYUBEY_FROM=a KYUBEY_TO=b KYUBEY_PATH=/nix/store/... cargo test --test live -- --ignored
use kyubey::{
    exec::{Remote, Session},
    nix,
    run::deliver,
    transfer::Options,
    types::{SshDest, StorePath},
};

fn var<T: TryFrom<String, Error = anyhow::Error>>(name: &str) -> T {
    std::env::var(name).expect(name).try_into().unwrap()
}

fn connect(s: &Session, name: &str) -> Remote {
    s.connect(&[var::<SshDest>(name)]).unwrap()
}

/// KYUBEY_PATH must be on KYUBEY_FROM and not yet on KYUBEY_TO.
#[test]
#[ignore]
fn direct_copy() {
    let s = Session::new().unwrap();
    let (from, to) = (connect(&s, "KYUBEY_FROM"), connect(&s, "KYUBEY_TO"));
    let path: StorePath = var("KYUBEY_PATH");
    assert!(
        !nix::missing(&to, [&path]).unwrap().is_empty(),
        "already there"
    );
    let (f, t) = (var("KYUBEY_FROM"), var("KYUBEY_TO"));
    // Not through `deliver`, which would hide a failure by relaying.
    kyubey::direct::copy(s.dir(), &f, &t, &[&path], kyubey::transfer::IMPORT).unwrap();
    assert!(nix::missing(&to, [&path]).unwrap().is_empty());
    let how = Options {
        compress: false,
        caches: None,
        direct: None,
        link_bps: None,
        unpack_bps: None,
    };
    deliver(&from, &to, &[&path], &how).unwrap();
}

/// A host can be asked about its own caches.
#[test]
#[ignore]
fn remote_cache_query() {
    let s = Session::new().unwrap();
    let from = connect(&s, "KYUBEY_FROM");
    let cached = std::fs::canonicalize("/run/current-system/sw/bin/bash").unwrap();
    let cached = cached
        .to_str()
        .unwrap()
        .split('/')
        .take(4)
        .collect::<Vec<_>>()
        .join("/");
    let cached: StorePath = cached.try_into().unwrap();
    let private: StorePath = var("KYUBEY_PATH");
    let cache = kyubey::gather::PUBLIC_CACHE.to_string().try_into().unwrap();
    let asked = [cached.clone(), private].into();
    let found = nix::cache_infos(&from, &asked, &cache).unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), [&cached]);
}

/// Asks hydra.nixos.org about two well-known packages. Needs KYUBEY_FLAKE.
#[test]
#[ignore]
fn hydra_lookup() {
    let flake = nix::flake(&std::env::var("KYUBEY_FLAKE").unwrap()).unwrap();
    let names = ["ripgrep", "firefox-unwrapped", "surely-not-in-nixpkgs"]
        .map(String::from)
        .into();
    let mut answers = kyubey::hydra::Answers::default();
    let t = answers.lookup(&names, &flake, "x86_64-linux", 1).unwrap();
    assert!(t.secs("firefox-unwrapped").unwrap() > t.secs("ripgrep").unwrap());
    assert!(t.secs("surely-not-in-nixpkgs").is_none());
    let saved = serde_json::to_string(&answers).unwrap();
    assert!(
        saved.contains("surely-not-in-nixpkgs"),
        "remembered, so not checked again"
    );
}

/// Copies KYUBEY_PATH and all it needs, and compares the time with the model.
#[test]
#[ignore]
fn stream_from_here() {
    let s = Session::new().unwrap();
    let to = connect(&s, "KYUBEY_TO");
    let path: StorePath = var("KYUBEY_PATH");
    let closure = nix::closure_on(&Remote::Local, &[&path]).unwrap();
    let missing = nix::missing(&to, &closure).unwrap();
    let bytes: u64 = nix::path_infos(&missing)
        .unwrap()
        .values()
        .map(|i| i.nar_size)
        .sum();
    let link = kyubey::transfer::Link {
        bps: to.throughput(true, &|_, _| {}).ok(),
        rtt: to.round_trip().ok(),
    };
    let start = std::time::Instant::now();
    let how = Options {
        compress: true,
        caches: None,
        direct: None,
        link_bps: None,
        unpack_bps: None,
    };
    kyubey::transfer::copy(&Remote::Local, &to, &[&path], &how).unwrap();
    let took = start.elapsed().as_secs_f64();
    assert!(nix::missing(&to, &closure).unwrap().is_empty());
    println!(
        "{} paths, {} MB, {link:?}",
        missing.len(),
        bytes / 1_000_000
    );
    println!(
        "took {took:.0} s, model says {:.0} s",
        link.stream_secs(missing.len(), bytes)
    );
}

/// Forces an overlapping delivery of KYUBEY_PATH, which must need something
/// that KYUBEY_TO lacks and the public cache has.
#[test]
#[ignore]
fn overlap_from_here() {
    let s = Session::new().unwrap();
    let to = connect(&s, "KYUBEY_TO");
    let path: StorePath = var("KYUBEY_PATH");
    let caches = [kyubey::gather::PUBLIC_CACHE.to_string().try_into().unwrap()];
    let how = Options {
        compress: true,
        caches: Some(&caches),
        direct: None,
        // Pretend everything is slow, so that overlapping looks worthwhile.
        link_bps: Some(1.0),
        unpack_bps: Some(1.0),
    };
    let done = kyubey::transfer::copy(&Remote::Local, &to, &[&path], &how).unwrap();
    println!("{done:?}");
    assert!(done.overlapped && done.cached_paths > 0 && done.sent_paths > 0);
    assert!(nix::missing(&to, [&path]).unwrap().is_empty());
}
