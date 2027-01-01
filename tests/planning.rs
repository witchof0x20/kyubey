use kyubey::{
    config::Config,
    cores::dynamic_limit,
    plan::{Candidate, Decision, Offload, Work, decide, rank},
    types::HostName,
};

fn cand(name: &str) -> Candidate {
    Candidate {
        builder: HostName::try_from(name.to_string()).unwrap(),
        local: false,
        remote_eval: false,
        on_battery: false,
        upload_bytes: 0,
        upload_paths: 1,
        upload_bps: Some(10e6),
        rtt: Some(0.0),
        eval_secs: 0.0,
        cores: 16.0,
        correction: 1.0,
        work: Work {
            heavy_core_secs: 1600.0,
            heavy: 4,
            trivial: 0,
            chain_secs: 0.0,
        },
        fetch_secs: 0.0,
        delivery_secs: 0.0,
        delivery_bytes: 0,
        offload: None,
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
        chain_secs: 0.0,
    };
    let both = ["a", "b"].map(|n| Candidate {
        work: quick.clone(),
        ..cand(n)
    });
    let plans = rank(both.into(), &Config::default());
    assert!(matches!(decide(&plans, &Config::default()), Decision::Run));
}

fn offload(core_secs: f64, transfer_secs: f64) -> Option<Offload> {
    Some(Offload {
        to: HostName::try_from("helper".to_string()).unwrap(),
        core_secs,
        heavy: 2,
        cores: 16.0,
        transfer_secs,
        chain_secs: 0.0,
    })
}

fn here(offload: Option<Offload>, on_battery: bool) -> Candidate {
    Candidate {
        local: true,
        on_battery,
        offload,
        ..cand("laptop")
    }
}

#[test]
fn heavy_packages_go_elsewhere_only_if_it_pays() {
    let helped = |plans: Vec<kyubey::plan::Plan>| plans[0].candidate.offload.is_some();
    let cfg = Config::default();
    // 1600 core-seconds on 16 cores: 100 s here. Moving half runs in parallel.
    assert!(helped(rank(
        vec![here(None, false), here(offload(800.0, 10.0), false)],
        &cfg
    )));
    // ... unless the results take too long to come back.
    assert!(!helped(rank(
        vec![here(None, false), here(offload(800.0, 200.0), false)],
        &cfg
    )));
    // On battery a slower build that spares this machine is worth it.
    assert!(helped(rank(
        vec![here(None, true), here(offload(1600.0, 50.0), true)],
        &cfg
    )));
}

#[test]
fn steps_that_wait_for_each_other_cannot_run_in_parallel() {
    let mut c = cand("big");
    c.cores = 64.0;
    c.work.chain_secs = 90.0;
    assert_eq!(rank(vec![c], &Config::default())[0].build_secs, 90.0);
}

#[test]
fn bringing_the_result_back_counts() {
    let far = Candidate {
        cores: 32.0,
        delivery_secs: 300.0,
        ..cand("far")
    };
    let plans = rank(vec![far, here(None, false)], &Config::default());
    assert_eq!(plans[0].candidate.builder.as_str(), "laptop");
}

#[test]
fn a_close_call_goes_to_this_machine_unless_on_battery() {
    let cfg = Config::default();
    let other = || Candidate {
        cores: 15.0,
        ..cand("other")
    };
    assert_eq!(
        decide(&rank(vec![here(None, false), other()], &cfg), &cfg),
        Decision::Run
    );
    let far = Candidate {
        delivery_secs: 200.0,
        ..cand("other")
    };
    assert!(matches!(
        decide(&rank(vec![here(None, true), far], &cfg), &cfg),
        Decision::Ask(_)
    ));
}

#[test]
fn practically_equal_plans_stay_here() {
    let cfg = Config::default();
    let other = |delay| Candidate {
        delivery_secs: delay,
        ..cand("other")
    };
    let here = |battery| Candidate {
        eval_secs: 3.0,
        ..here(None, battery)
    };
    let first = |v| rank(v, &cfg)[0].candidate.builder.to_string();
    assert_eq!(first(vec![other(0.0), here(false)]), "laptop");
    assert_eq!(first(vec![other(0.0), here(true)]), "other");
    let slower = Candidate {
        eval_secs: 10.0,
        ..here(false)
    };
    assert_eq!(first(vec![other(0.0), slower]), "other");
}
