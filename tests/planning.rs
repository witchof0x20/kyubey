use kyubey::{
    config::Config,
    cores::dynamic_limit,
    plan::{Candidate, Decision, Work, decide, rank},
    types::HostName,
};

fn cand(name: &str) -> Candidate {
    Candidate {
        builder: HostName::try_from(name.to_string()).unwrap(),
        local: false,
        remote_eval: false,
        on_battery: false,
        upload_bytes: 0,
        upload_bps: Some(10e6),
        eval_secs: 0.0,
        cores: 16.0,
        correction: 1.0,
        work: Work {
            heavy_core_secs: 1600.0,
            heavy: 4,
            trivial: 0,
        },
    }
}

#[test]
fn dynamic_cores_leave_room_for_games() {
    assert_eq!(dynamic_limit(16, 100.0, 4), 12);
    assert_eq!(dynamic_limit(16, 50.0, 4), 4);
    assert_eq!(dynamic_limit(16, 5.0, 4), 1);
    assert_eq!(dynamic_limit(1, 100.0, 9), 1);
}

#[test]
fn more_cores_win_when_the_link_is_fast() {
    let big = Candidate {
        cores: 64.0,
        upload_bytes: 10_000_000,
        ..cand("aspen")
    };
    let plans = rank(vec![cand("laptop"), big], &Config::default());
    assert_eq!(plans[0].candidate.builder.as_str(), "aspen");
}

#[test]
fn slow_link_keeps_work_at_home() {
    let big = Candidate {
        cores: 64.0,
        upload_bytes: 100_000_000,
        upload_bps: Some(50e3),
        ..cand("aspen")
    };
    let plans = rank(
        vec![
            big,
            Candidate {
                local: true,
                ..cand("laptop")
            },
        ],
        &Config::default(),
    );
    assert_eq!(plans[0].candidate.builder.as_str(), "laptop");
}

#[test]
fn battery_discourages_but_does_not_forbid_local_builds() {
    let local = Candidate {
        local: true,
        on_battery: true,
        ..cand("laptop")
    };
    let remote = Candidate {
        cores: 10.0,
        ..cand("birch")
    };
    let plans = rank(vec![local.clone(), remote], &Config::default());
    assert_eq!(plans[0].candidate.builder.as_str(), "birch");
    let only = rank(vec![local], &Config::default());
    assert!(matches!(
        decide(&only, &Config::default()),
        Decision::Ask(_)
    ));
}

#[test]
fn autonomy() {
    let cfg = Config::default();
    let slow = Candidate {
        cores: 2.0,
        ..cand("slow")
    };
    let clear = rank(vec![cand("a"), slow], &cfg);
    assert!(matches!(decide(&clear, &cfg), Decision::Run));
    let close = rank(vec![cand("a"), cand("b")], &cfg);
    assert!(matches!(decide(&close, &cfg), Decision::Ask(_)));
    let upload = rank(
        vec![Candidate {
            upload_bytes: 900_000_000,
            upload_bps: Some(1e9),
            ..cand("a")
        }],
        &cfg,
    );
    assert!(matches!(decide(&upload, &cfg), Decision::Ask(_)));
    let unknown = rank(
        vec![Candidate {
            upload_bytes: 1,
            upload_bps: None,
            ..cand("a")
        }],
        &cfg,
    );
    assert!(matches!(decide(&unknown, &cfg), Decision::Ask(_)));
    assert!(matches!(decide(&[], &cfg), Decision::Impossible));
}

#[test]
fn past_builds_correct_the_estimate() {
    let slow = Candidate {
        correction: 3.0,
        ..cand("slow")
    };
    let plans = rank(vec![slow, cand("ok")], &Config::default());
    assert_eq!(plans[0].candidate.builder.as_str(), "ok");
    assert_eq!(plans[1].build_secs, 3.0 * plans[0].build_secs);
}

#[test]
fn close_calls_only_matter_for_long_builds() {
    let quick = Work {
        heavy_core_secs: 100.0,
        heavy: 1,
        trivial: 0,
    };
    let both = ["a", "b"].map(|n| Candidate {
        work: quick.clone(),
        ..cand(n)
    });
    let plans = rank(both.into(), &Config::default());
    assert!(matches!(decide(&plans, &Config::default()), Decision::Run));
}
