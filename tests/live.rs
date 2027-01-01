//! Against real machines, so ignored by default:
//! KYUBEY_FROM=a KYUBEY_TO=b KYUBEY_PATH=/nix/store/... cargo test --test live -- --ignored
use kyubey::{
    exec::{Remote, Session},
    nix,
    run::{Delivery, deliver},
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
    kyubey::direct::copy(s.dir(), &f, &t, &[&path], true).unwrap();
    assert!(nix::missing(&to, [&path]).unwrap().is_empty());
    let how = Delivery {
        compress: false,
        use_cache: true,
        direct: None,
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
