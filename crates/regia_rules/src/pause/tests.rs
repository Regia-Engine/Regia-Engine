// SPDX-License-Identifier: MPL-2.0
//! Tests of the pause policy and ledger (spec 124 § 16 row 1; ADR-10154, ADR-10374).

use super::*;

/// The seats of the worked example: a host, two commanders and two wingmen (spec 124 § 5.4).
const HOST: u16 = 0x0100;
const CMD1: u16 = 0x0101;
const CMD2: u16 = 0x0102;
const WING1: u16 = 0x0200;
const WING2: u16 = 0x0201;

/// A small deterministic generator (xorshift), as the crate's other seeded tests use.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound.max(1)
    }
}

/// A partner game's policy (§ 5.4) at 60 Hz, with its role table: the host and two commanders may
/// pause, two wingmen may not.
fn partner_ledger() -> PauseLedger {
    let mut ledger = PauseLedger::new(partner_example().resolve(60));
    let mut roles = PauseRoles {
        host: Some(HOST),
        ..PauseRoles::default()
    };
    roles.roles.insert(CMD1, vec!["commander".to_owned()]);
    roles.roles.insert(CMD2, vec!["commander".to_owned()]);
    ledger.roles = roles.capped();
    ledger.set_connected([HOST, CMD1, CMD2, WING1, WING2]);
    ledger
}

/// Step the ledger over the half-open range `from..to` on a live match.
fn run(ledger: &mut PauseLedger, from: u64, to: u64) {
    for tick in from..to {
        ledger.step(tick, &mut [], true);
    }
}

fn pause(name: &str) -> PauseCtl {
    PauseCtl::Pause {
        name: name.to_owned(),
    }
}

/// A partner game's rules as a policy (spec 124 § 16 row 1): the host and the commanders pause directly, the
/// count budget refuses the fourth pause, the time budget times out mid-pause with the long
/// countdown, a resume by the pauser gives the short one, a wingman asks the holders, and requests
/// decline, expire and cool down.
#[test]
fn partner_rules_as_policy() {
    let mut ledger = partner_ledger();
    // `min_running_s` (5 s = 300 ticks) holds the first pause back: the world has to run first.
    run(&mut ledger, 0, 300);
    let at = 300;

    // The host pauses directly, charged to the host's seat (the host is a player, not exempt).
    ledger
        .apply(at, &IssuedCtl::host(1, pause("host")))
        .expect("the host pauses");
    assert!(matches!(
        &ledger.phase,
        PausePhase::Paused { pause }
            if pause.charged == Some(HOST)
                && matches!(pause.kind, PauseKind::Direct)
                && pause.by_name == "host"
    ));
    ledger.step(at, &mut [], true);
    ledger
        .apply(at + 1, &IssuedCtl::seat(HOST, 2, PauseCtl::Resume))
        .expect("the host resumes");
    ledger.step(at + 1, &mut [], true);
    // The resume countdown (3 s at 60 Hz) runs 180 control ticks.
    assert!(matches!(
        &ledger.phase,
        PausePhase::Countdown { kind: CountdownKind::Resume { by: Some(HOST) }, ends_ctl, .. }
            if *ends_ctl == at + 181
    ));
    run(&mut ledger, at + 2, at + 400);
    assert!(
        matches!(ledger.phase, PausePhase::Running { .. }),
        "the resume countdown ended"
    );

    // Both commanders pause directly too. A commander's third pause is allowed, the fourth is
    // refused with `pause_budget_count`.
    for index in 0..4u64 {
        let tick = at + 800 + index * 1_000;
        run(&mut ledger, tick.saturating_sub(600), tick);
        let result = ledger.apply(tick, &IssuedCtl::seat(CMD1, 10 + index, pause("cmd1")));
        if index < 3 {
            result.unwrap_or_else(|e| panic!("pause {index} is allowed: {e}"));
            ledger
                .apply(tick + 1, &IssuedCtl::seat(CMD1, 11 + index, PauseCtl::Resume))
                .expect("the pauser resumes");
            run(&mut ledger, tick + 2, tick + 400);
        } else {
            assert_eq!(
                result,
                Err(PauseRefusal::BudgetCount { seat: CMD1 }),
                "the fourth pause is refused"
            );
        }
    }
    assert_eq!(ledger.row(CMD1).map(|row| row.pauses), Some(3));

    // A commander with 540 s used (32 400 of its 36 000 ticks) gets exactly 3 600 paused ticks,
    // then `BudgetTimedOut` and a 600-tick countdown; the countdown is not charged.
    let budget_at = at + 4_400;
    ledger.set_row(BudgetRow {
        seat: CMD2,
        pauses: 0,
        paused_ticks: 32_400,
        occupant: None,
    });
    run(&mut ledger, budget_at - 400, budget_at);
    ledger
        .apply(budget_at, &IssuedCtl::seat(CMD2, 20, pause("cmd2")))
        .expect("cmd2 still has time budget");
    // Earlier resumes already queued their own `CountdownStarted` events. The timeout check
    // below reads only what this pause produces.
    ledger.drain_events();
    let mut timed_out_at = None;
    let mut countdown_ticks = None;
    for offset in 0..=4_300u64 {
        let tick = budget_at + offset;
        ledger.step(tick, &mut [], true);
        for event in ledger.drain_events() {
            match event {
                PauseEvent::BudgetTimedOut { seat, paused_ticks } => {
                    assert_eq!((seat, paused_ticks), (CMD2, 36_000), "exactly the budget");
                    timed_out_at = Some(tick);
                }
                PauseEvent::CountdownStarted { kind, ticks } => {
                    assert!(matches!(kind, CountdownKind::BudgetTimeout));
                    countdown_ticks = Some(ticks);
                }
                _ => {}
            }
        }
    }
    assert_eq!(
        timed_out_at,
        Some(budget_at + 3_599),
        "the budget runs out on tick c + k - 1"
    );
    assert_eq!(countdown_ticks, Some(600), "10 s at 60 Hz");
    assert_eq!(
        ledger.row(CMD2).map(|row| row.paused_ticks),
        Some(36_000),
        "the budget is exactly spent, never exceeded"
    );
    run(&mut ledger, budget_at + 4_301, budget_at + 5_200);
    assert!(
        matches!(ledger.phase, PausePhase::Running { .. }),
        "the timeout countdown ended"
    );
    // The countdown's 600 ticks were not charged.
    assert_eq!(ledger.row(CMD2).map(|row| row.paused_ticks), Some(36_000));
    // A next pause by the same seat is refused on time, not count.
    assert_eq!(
        ledger.apply(budget_at + 5_200, &IssuedCtl::seat(CMD2, 21, pause("cmd2"))),
        Err(PauseRefusal::BudgetTime { seat: CMD2 })
    );

    // A resume by the pauser gives the 180-tick countdown (3 s).
    let resume_at = budget_at + 6_000;
    run(&mut ledger, budget_at + 5_200, resume_at);
    ledger
        .apply(resume_at, &IssuedCtl::seat(HOST, 30, pause("host")))
        .expect("the host pauses again");
    ledger
        .apply(resume_at + 1, &IssuedCtl::seat(HOST, 31, PauseCtl::Resume))
        .expect("the pauser resumes");
    match &ledger.phase {
        PausePhase::Countdown {
            kind: CountdownKind::Resume { by },
            ends_ctl,
            ..
        } => {
            assert_eq!(*by, Some(HOST));
            assert_eq!(*ends_ctl, resume_at + 1 + 180, "3 s at 60 Hz");
        }
        other => panic!("the resume countdown runs: {other:?}"),
    }
    run(&mut ledger, resume_at + 2, resume_at + 600);

    // A wingman's press opens a request to the host and both commanders, not to other wingmen.
    let ask_at = resume_at + 600;
    ledger
        .apply(ask_at, &IssuedCtl::seat(WING1, 40, pause("wing")))
        .expect("the press becomes a request");
    let request_id = ledger.requests[0].id;
    assert_eq!(
        ledger.requests[0].recipients,
        vec![HOST, CMD1, CMD2],
        "the holders answer"
    );
    assert!(!ledger.requests[0].recipients.contains(&WING2));
    assert_eq!(ledger.requests[0].expires_ctl, ask_at + 900, "15 s at 60 Hz");
    // The first accept pauses, charged to the approver.
    ledger
        .apply(
            ask_at + 1,
            &IssuedCtl::seat(
                HOST,
                41,
                PauseCtl::Answer {
                    id: request_id,
                    accept: true,
                },
            ),
        )
        .expect("the accept pauses");
    assert!(matches!(
        &ledger.phase,
        PausePhase::Paused { pause }
            if matches!(pause.kind, PauseKind::Granted { requester, approver } if requester == WING1 && approver == HOST)
                && pause.charged == Some(HOST)
    ));
    assert!(ledger.requests.is_empty());
    ledger
        .apply(ask_at + 2, &IssuedCtl::seat(HOST, 42, PauseCtl::Resume))
        .expect("resume");
    run(&mut ledger, ask_at + 3, ask_at + 600);

    // A decline by all ends the request and the requester cools down for 600 ticks.
    let ask2 = ask_at + 700;
    ledger
        .apply(ask2, &IssuedCtl::seat(WING1, 50, pause("wing")))
        .expect("a request opens");
    let id = ledger.requests[0].id;
    for (index, seat) in [HOST, CMD1, CMD2].iter().enumerate() {
        ledger
            .apply(
                ask2 + index as u64 + 1,
                &IssuedCtl::seat(*seat, 60 + index as u64, PauseCtl::Answer { id, accept: false }),
            )
            .expect("a decline is answered");
    }
    assert!(ledger.requests.is_empty(), "every recipient declined");
    assert_eq!(
        ledger.cooldown_until(WING1),
        Some(ask2 + 3 + 600),
        "the cooldown is 10 s at 60 Hz"
    );
    // The cooldown refuses a new request before it ends.
    run(&mut ledger, ask2 + 4, ask2 + 300);
    assert_eq!(
        ledger.apply(ask2 + 300, &IssuedCtl::seat(WING1, 51, PauseCtl::Request)),
        Err(PauseRefusal::RequestCooldown {
            until_ctl: ask2 + 603
        })
    );

    // An unanswered request expires after 900 ticks (15 s) and cools down the same way.
    run(&mut ledger, ask2 + 301, ask2 + 603);
    let ask3 = ask2 + 603;
    ledger
        .apply(ask3, &IssuedCtl::seat(WING1, 52, pause("wing")))
        .expect("the cooldown ended");
    assert!(!ledger.requests.is_empty());
    let mut expired = None;
    for offset in 1..1_000u64 {
        ledger.step(ask3 + offset, &mut [], true);
        if ledger
            .drain_events()
            .iter()
            .any(|event| matches!(event, PauseEvent::RequestExpired { .. }))
        {
            expired = Some(offset);
            break;
        }
    }
    assert_eq!(expired, Some(900), "15 s at 60 Hz");
    assert!(ledger.requests.is_empty());
}

/// The local policy never refuses on budget and never times out (spec 124 § 5.4, rule 5).
#[test]
fn local_session_has_no_limit() {
    let mut ledger = PauseLedger::new(PausePolicy::local_default().resolve(60));
    ledger.set_connected([0x0100]);
    let seat = 0x0100;
    // A thousand pause/resume cycles: no count limit, no refusals, a 0 s countdown that ends on
    // the tick after the resume.
    for index in 0..1_000u64 {
        let at = index * 10;
        ledger
            .apply(at, &IssuedCtl::seat(seat, index * 2, pause("solo")))
            .unwrap_or_else(|e| panic!("cycle {index}: {e}"));
        ledger.step(at, &mut [], true);
        ledger
            .apply(at + 1, &IssuedCtl::seat(seat, index * 2 + 1, PauseCtl::Resume))
            .unwrap_or_else(|e| panic!("resume {index}: {e}"));
        assert!(
            matches!(ledger.phase, PausePhase::Countdown { .. }),
            "the countdown phase runs"
        );
        ledger.step(at + 1, &mut [], true);
        assert!(
            matches!(ledger.phase, PausePhase::Running { .. }),
            "a 0 s countdown ends on its own tick"
        );
    }
    assert_eq!(ledger.row(seat).map(|row| row.pauses), Some(1_000));
    // One endless pause never times out: no budget, no auto-resume timer, nobody else to wait for.
    // The cycles above already queued their own `Resumed` events; this stretch reads only its own.
    ledger.drain_events();
    ledger
        .apply(20_000, &IssuedCtl::seat(seat, 9_999, pause("long")))
        .expect("the endless pause starts");
    for tick in 20_001..130_000 {
        ledger.step(tick, &mut [], true);
        let ended = ledger.drain_events().iter().any(|event| {
            matches!(
                event,
                PauseEvent::BudgetTimedOut { .. }
                    | PauseEvent::AutoResumed
                    | PauseEvent::OrphanResumed
                    | PauseEvent::Resumed { .. }
            )
        });
        assert!(!ended, "no timer ends a local pause");
    }
    assert!(
        matches!(ledger.phase, PausePhase::Paused { .. }),
        "the pause holds"
    );
}

/// Either budget limit first, each with its own code (spec 124 § 5.3).
#[test]
fn either_first() {
    // The count limit first.
    let policy = PausePolicy {
        rights: vec![PauseRight::AnyPlayer],
        budget: PauseBudget {
            max_pauses: Some(2),
            ..PauseBudget::default()
        },
        abuse: AbuseLimits {
            min_running_s: 0.0,
            ..AbuseLimits::default()
        },
        ..PausePolicy::network_default()
    };
    let mut ledger = PauseLedger::new(policy.resolve(60));
    ledger.set_connected([0x0100]);
    let seat = 0x0100;
    for index in 0..2u64 {
        ledger
            .apply(index * 100, &IssuedCtl::seat(seat, index, pause("a")))
            .expect("pause");
        ledger
            .apply(
                index * 100 + 1,
                &IssuedCtl::seat(seat, index + 10, PauseCtl::Resume),
            )
            .expect("resume");
        run(&mut ledger, index * 100 + 2, (index + 1) * 100);
    }
    assert_eq!(
        ledger.apply(200, &IssuedCtl::seat(seat, 9, pause("a"))),
        Err(PauseRefusal::BudgetCount { seat }),
        "the count ran out first"
    );

    // The time limit first.
    let policy = PausePolicy {
        rights: vec![PauseRight::AnyPlayer],
        budget: PauseBudget {
            max_total_s: Some(10.0),
            ..PauseBudget::default()
        },
        abuse: AbuseLimits {
            min_running_s: 0.0,
            ..AbuseLimits::default()
        },
        ..PausePolicy::network_default()
    };
    let mut ledger = PauseLedger::new(policy.resolve(60));
    ledger.set_connected([0x0100]);
    ledger
        .apply(0, &IssuedCtl::seat(seat, 1, pause("a")))
        .expect("pause");
    let mut timed_out = None;
    for offset in 0..2_000u64 {
        ledger.step(offset, &mut [], true);
        if ledger
            .drain_events()
            .iter()
            .any(|event| matches!(event, PauseEvent::BudgetTimedOut { .. }))
        {
            timed_out = Some(offset);
            break;
        }
    }
    assert_eq!(timed_out, Some(599), "10 s at 60 Hz; the start tick is charged");
    run(&mut ledger, 1_200, 2_000);
    assert_eq!(
        ledger.apply(2_000, &IssuedCtl::seat(seat, 2, pause("a"))),
        Err(PauseRefusal::BudgetTime { seat }),
        "the time ran out first, with its own code"
    );
}

/// The same per-tick input sets in 1,000 seeded permutations give one digest (spec 124 § 16 row 1).
#[test]
fn arrival_order_does_not_matter() {
    // A scripted stretch of play: direct pauses, requests, answers, resumes and hostile noise.
    let mut rng = Rng::new(0x5EED_1234);
    let seats = [HOST, CMD1, CMD2, WING1, WING2];
    let mut ticks: Vec<(u64, Vec<IssuedCtl>)> = Vec::new();
    let mut sequence = 0u64;
    for tick in 0..240u64 {
        let mut inputs = Vec::new();
        for _ in 0..rng.below(5) {
            let seat = seats[rng.below(5) as usize];
            let issuer = if rng.below(10) == 0 {
                IssuedCtl::host(sequence, pause("host"))
            } else {
                let ctl = match rng.below(10) {
                    0..=2 => pause("press"),
                    3 | 4 => PauseCtl::Request,
                    5 => PauseCtl::Answer {
                        id: u32::try_from(rng.below(3)).unwrap_or(0),
                        accept: rng.below(2) == 0,
                    },
                    6 => PauseCtl::Resume,
                    7 => PauseCtl::CancelRequest {
                        id: u32::try_from(rng.below(3)).unwrap_or(0),
                    },
                    8 => PauseCtl::Vote {
                        yes: rng.below(2) == 0,
                    },
                    _ => pause("other"),
                };
                IssuedCtl::seat(seat, sequence, ctl)
            };
            sequence += 1;
            inputs.push(issuer);
        }
        ticks.push((tick, inputs));
    }

    let reference = {
        let mut ledger = partner_ledger();
        for (tick, inputs) in &ticks {
            let mut batch = inputs.clone();
            ledger.step(*tick, &mut batch, true);
        }
        ledger.drain_events();
        ledger.digest()
    };

    let mut rng = Rng::new(0xA11C_E7A1);
    for permutation in 0..1_000u64 {
        let mut ledger = partner_ledger();
        for (tick, inputs) in &ticks {
            let mut batch = inputs.clone();
            // A seeded shuffle of the tick's inputs.
            for index in (1..batch.len()).rev() {
                let swap = rng.below(u64::try_from(index + 1).unwrap_or(1)) as usize;
                batch.swap(index, swap);
            }
            ledger.step(*tick, &mut batch, true);
        }
        ledger.drain_events();
        assert_eq!(
            ledger.digest(),
            reference,
            "permutation {permutation} changed the ledger"
        );
    }
}

/// The refusal codes are exactly spec 124 § 14's ledger list, lowercase and unique.
#[test]
fn refusal_codes_are_the_spec_list() {
    let mut sorted = PauseRefusal::CODES.to_vec();
    sorted.sort_unstable();
    let mut unique = sorted.clone();
    unique.dedup();
    assert_eq!(sorted.len(), unique.len(), "no duplicate codes");
    for code in PauseRefusal::CODES {
        assert!(
            code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
            "{code}"
        );
    }
    // The codes the ledger does not produce belong to the net work items (spec 124 § 14).
    for session_code in [
        "pause_policy_locked",
        "pause_policy_mismatch",
        "pause_migrating",
        "pause_inject_disabled",
    ] {
        assert!(!PauseRefusal::CODES.contains(&session_code));
    }
}

/// The policies the property test runs under: a partner game's, the engine default, an auto-resume timer, a
/// vote with an anyone-after rule, a resume-on-leave rule, and the local one.
fn stream_policies() -> Vec<PausePolicy> {
    vec![
        partner_example(),
        PausePolicy::network_default(),
        PausePolicy {
            auto_resume_after_s: Some(30.0),
            ..PausePolicy::network_default()
        },
        PausePolicy {
            without_right: WithoutRight::Vote(VoteRule::default()),
            resume: ResumeRights {
                anyone_after_s: Some(45.0),
                ..ResumeRights::default()
            },
            ..PausePolicy::network_default()
        },
        PausePolicy {
            on_pauser_leave: OnPauserLeave::Resume,
            ..PausePolicy::network_default()
        },
        PausePolicy::local_default(),
    ]
}

/// One random control stream (hostile inputs included). Returns the batches, tick by tick.
fn random_stream(rng: &mut Rng, seats: &[u16]) -> Vec<(u64, Vec<IssuedCtl>, bool)> {
    let ticks = 30 + rng.below(40);
    let mut stream = Vec::new();
    let mut sequence = 0u64;
    for tick in 0..ticks {
        let mut batch = Vec::new();
        for _ in 0..rng.below(4) {
            let seat = seats[rng.below(seats.len() as u64) as usize];
            let ctl = match rng.below(16) {
                0..=2 => pause(&"x".repeat(rng.below(40) as usize)),
                3 | 4 => PauseCtl::Request,
                5 | 6 => PauseCtl::Answer {
                    id: u32::try_from(rng.below(8)).unwrap_or(0),
                    accept: rng.below(2) == 0,
                },
                7 => PauseCtl::Vote {
                    yes: rng.below(2) == 0,
                },
                8 | 9 => PauseCtl::Resume,
                10 => PauseCtl::CancelRequest {
                    id: u32::try_from(rng.below(8)).unwrap_or(0),
                },
                11 => PauseCtl::SetRoles(PauseRoles {
                    host: Some(seats[rng.below(5) as usize]),
                    ..PauseRoles::default()
                }),
                12 => PauseCtl::SetAdmins(vec![seats[rng.below(7) as usize]]),
                13 => PauseCtl::Load(Box::new(PauseSave {
                    policy_hash: 0,
                    policy_source: 0,
                    ctl_tick: tick,
                    rows: vec![BudgetRow {
                        seat,
                        pauses: u16::try_from(rng.below(4)).unwrap_or(0),
                        paused_ticks: rng.below(1_000),
                        occupant: None,
                    }],
                    identities: Vec::new(),
                })),
                _ => PauseCtl::Resume,
            };
            let issuer = if rng.below(12) == 0 {
                IssuedCtl::host(sequence, ctl)
            } else {
                IssuedCtl::seat(seat, sequence, ctl)
            };
            sequence += 1;
            batch.push(issuer);
        }
        // A tick the world does not step (a between-matches gap) appears too.
        let world_running = rng.below(10) > 0;
        stream.push((tick, batch, world_running));
    }
    stream
}

fn stream_ledger(policy: &PausePolicy) -> PauseLedger {
    let mut ledger = PauseLedger::new(policy.clone().resolve(60));
    let mut roles = PauseRoles {
        host: Some(HOST),
        ..PauseRoles::default()
    };
    roles.roles.insert(CMD1, vec!["commander".to_owned()]);
    roles.roles.insert(CMD2, vec!["commander".to_owned()]);
    roles.admins.insert(0x0300);
    ledger.roles = roles.capped();
    ledger.set_connected([HOST, CMD1, CMD2, WING1, WING2]);
    ledger
}

/// One seeded control stream: the batches, whether the world steps, and the digest it produced.
type SeededStream = (Vec<(u64, Vec<IssuedCtl>, bool)>, u64);

/// Seeded property test (spec 124 § 16 row 1): 10,000 random control streams, hostile ones among
/// them, never break the invariants: charging never exceeds the budget, at most one pause holds
/// the match, every request expires, the caps hold, nothing panics, and the same stream digests
/// the same.
#[test]
fn ledger_invariants() {
    let policies = stream_policies();
    let seats = [HOST, CMD1, CMD2, WING1, WING2, 0x0300, 0xFFFF];
    let mut rng = Rng::new(0x1234_ABCD_5678_EF90);
    let mut first_stream: Option<SeededStream> = None;
    let mut first_digest = 0u64;
    for stream_index in 0..10_000u64 {
        let policy = &policies[(stream_index % policies.len() as u64) as usize];
        let stream = random_stream(&mut rng, &seats);
        let mut ledger = stream_ledger(policy);
        let mut max_expires = 0u64;
        let mut was_frozen = false;
        for (tick, batch, world_running) in &stream {
            let mut batch = batch.clone();
            ledger.step(*tick, &mut batch, *world_running);
            assert!(ledger.requests.len() <= MAX_OPEN_REQUESTS, "request cap");
            assert!(ledger.rows.len() <= MAX_BUDGET_ROWS, "row cap");
            for request in &ledger.requests {
                assert!(request.recipients.len() <= MAX_RECIPIENTS, "recipient cap");
                max_expires = max_expires.max(request.expires_ctl);
            }
            // Charging never spends a tick past the budget cap.
            if let Some(max) = ledger.policy.budget.max_total_ticks {
                for row in &ledger.rows {
                    assert!(row.paused_ticks <= max, "a row above its budget");
                }
            }
            // The world runs only when the ledger is Running: at most one pause holds it, and the
            // phase machine is one state.
            let frozen = ledger.is_frozen();
            if frozen {
                was_frozen = true;
                assert!(ledger.active_pause().is_some(), "frozen means a pause holds");
            }
            ledger.drain_events();
        }
        let _ = was_frozen;
        if first_stream.is_none() {
            first_digest = ledger.digest();
        }
        // Every request expires: step past the last expiry.
        if max_expires > 0 {
            for tick in stream.len() as u64..=max_expires + 1 {
                ledger.step(tick, &mut [], true);
            }
        }
        assert!(ledger.requests.is_empty(), "every request expired");
        if first_stream.is_none() {
            first_stream = Some((stream.clone(), first_digest));
        }
    }
    // Determinism: the first stream, replayed, digests the same.
    let (stream, digest) = first_stream.expect("at least one stream ran");
    let mut replay = stream_ledger(&policies[0]);
    for (tick, batch, world_running) in &stream {
        let mut batch = batch.clone();
        replay.step(*tick, &mut batch, *world_running);
    }
    replay.drain_events();
    assert_eq!(replay.digest(), digest, "the same stream digests the same");
}

/// The save round-trips, refuses truncation and over-long bodies, and checks caps before
/// allocating (spec 124 § 11.2).
#[test]
fn pause_save_round_trips_and_refuses() {
    let save = PauseSave {
        policy_hash: 0xABCD_EF01_2345_6789,
        policy_source: 2,
        ctl_tick: 9_999,
        rows: vec![
            BudgetRow {
                seat: 0x0101,
                pauses: 3,
                paused_ticks: 36_000,
                occupant: None,
            },
            BudgetRow {
                seat: 0x0200,
                pauses: 1,
                paused_ticks: 42,
                occupant: Some(PauseIdentity([7; 32])),
            },
        ],
        identities: vec![(
            PauseIdentity([9; 32]),
            BudgetRow {
                seat: 0x0300,
                pauses: 2,
                paused_ticks: 5,
                occupant: Some(PauseIdentity([9; 32])),
            },
        )],
    };
    let bytes = save.to_section_bytes();
    assert_eq!(PauseSave::from_section_bytes(&bytes), Ok(save.clone()));
    // Every truncation is a clean error.
    for cut in 0..bytes.len() {
        assert!(
            PauseSave::from_section_bytes(&bytes[..cut]).is_err(),
            "truncation at {cut} must refuse"
        );
    }
    // Trailing bytes are refused.
    let mut padded = bytes.clone();
    padded.push(0);
    assert!(PauseSave::from_section_bytes(&padded).is_err());
    // A row count above the cap is refused before anything is allocated.
    let mut hostile = bytes.clone();
    let rows_at = 1 + 8 + 1 + 8;
    hostile[rows_at..rows_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(PauseSave::from_section_bytes(&hostile).is_err());
    // A wrong version is refused by name.
    let mut versioned = bytes;
    versioned[0] = 2;
    let error = PauseSave::from_section_bytes(&versioned).expect_err("a wrong version is refused");
    assert!(error.contains("version"), "{error}");
}

/// Policy resolution turns seconds into control ticks with `ceil`, once (spec 124 § 5).
#[test]
fn resolve_ceils_seconds_into_ticks() {
    let ticks = |secs: f32| ceil_ticks(secs, 60);
    assert_eq!(ticks(3.0), 180);
    assert_eq!(ticks(0.5), 30);
    assert_eq!(ticks(0.02), 2);
    assert_eq!(ticks(0.01), 1, "a fraction of a tick rounds up");
    assert_eq!(ticks(0.0), 0);
    assert_eq!(ticks(-1.0), 0);
    assert_eq!(ticks(f32::NAN), 0);
    assert_eq!(ticks(f32::INFINITY), 0, "not finite reads as zero");

    let policy = partner_example();
    let resolved = policy.resolve(60);
    assert_eq!(resolved.budget.max_total_ticks, Some(36_000), "600 s at 60 Hz");
    assert_eq!(resolved.countdown.resume_ticks, 180);
    assert_eq!(resolved.countdown.timeout_ticks, 600);
    match &resolved.without_right {
        TickWithoutRight::Request(routing) => {
            assert_eq!(routing.expires_after_ticks, 900, "15 s at 60 Hz");
            assert_eq!(routing.to, RequestTo::Holders);
        }
        other => panic!("the example routes requests: {other:?}"),
    }
    assert_eq!(resolved.orphan_resume_after_ticks, 3_600, "60 s at 60 Hz");
    assert_eq!(resolved.abuse.min_running_ticks, 300, "5 s at 60 Hz");
    assert_eq!(resolved.abuse.request_cooldown_ticks, 600);
    // Another rate resolves the same seconds differently.
    let at_30 = policy.resolve(30);
    assert_eq!(at_30.countdown.resume_ticks, 90);
    assert_ne!(policy.hash(), PausePolicy::network_default().hash());
}

/// Code > rules > manifest mode > manifest > default, and a mode patch over the manifest table
/// (spec 124 § 5.5).
#[test]
fn policy_sources_precedence() {
    let mut code = PausePolicy::network_default();
    code.countdown.resume_s = 1.0;
    let rules_patch = crate::ruleset::PausePatch {
        countdown: Some(Countdowns {
            resume_s: 2.0,
            ..Countdowns::default()
        }),
        ..crate::ruleset::PausePatch::default()
    };
    let base = crate::ruleset::PausePatch {
        countdown: Some(Countdowns {
            resume_s: 4.0,
            ..Countdowns::default()
        }),
        enabled: Some(true),
        ..crate::ruleset::PausePatch::default()
    };
    let mode_patch = crate::ruleset::PausePatch {
        enabled: Some(false),
        ..crate::ruleset::PausePatch::default()
    };
    let mut manifest = ManifestPausePolicy {
        base,
        modes: BTreeMap::new(),
    };
    manifest.modes.insert("deathmatch".to_owned(), mode_patch);

    // Code wins over everything.
    let (policy, source) = resolve_policy(
        Some(&code),
        Some(&rules_patch),
        Some(&manifest),
        Some("deathmatch"),
    );
    assert_eq!(source, PausePolicySource::Code);
    assert_eq!(policy.countdown.resume_s, 1.0);

    // Rules wins over the manifest, applied over it.
    let (policy, source) = resolve_policy(None, Some(&rules_patch), Some(&manifest), None);
    assert_eq!(source, PausePolicySource::Rules);
    assert_eq!(policy.countdown.resume_s, 2.0, "the rules patch wins");
    assert!(policy.enabled, "the manifest base shows through the patch");

    // The manifest: its mode patch over its base.
    let (policy, source) = resolve_policy(None, None, Some(&manifest), Some("deathmatch"));
    assert_eq!(source, PausePolicySource::Manifest);
    assert!(!policy.enabled, "the mode patch wins over the base");
    assert_eq!(
        policy.countdown.resume_s, 4.0,
        "the base shows through the mode patch"
    );
    let (policy, source) = resolve_policy(None, None, Some(&manifest), Some("strategy"));
    assert_eq!(source, PausePolicySource::Manifest);
    assert!(policy.enabled, "a mode without a patch keeps the base");

    // The engine default.
    let (policy, source) = resolve_policy(None, None, None, None);
    assert_eq!(source, PausePolicySource::Default);
    assert_eq!(policy, PausePolicy::network_default());
    assert_eq!(PausePolicySource::Rules.as_str(), "rules");
}

/// A budget row follows its player: a different identity on the seat starts fresh, a returning
/// identity gets its row back (spec 124 § 5.3).
#[test]
fn budget_rows_follow_identities() {
    let mut ledger = partner_ledger();
    let ada = PauseIdentity([1; 32]);
    let bev = PauseIdentity([2; 32]);
    ledger.set_occupant(CMD1, Some(ada));
    ledger.set_row(BudgetRow {
        seat: CMD1,
        pauses: 3,
        paused_ticks: 1_000,
        occupant: Some(ada),
    });
    // A different human takes the seat: a fresh row, the old one parked under ada's identity.
    ledger.set_occupant(CMD1, Some(bev));
    assert_eq!(
        ledger.row(CMD1).map(|row| (row.pauses, row.paused_ticks)),
        Some((0, 0)),
        "the newcomer starts fresh"
    );
    assert_eq!(ledger.identities.len(), 1);
    // Ada returns: her row comes back.
    ledger.set_occupant(CMD1, Some(ada));
    assert_eq!(
        ledger.row(CMD1).map(|row| (row.pauses, row.paused_ticks)),
        Some((3, 1_000)),
        "a returning player keeps the budget"
    );
    assert!(ledger.identities.is_empty());
}

/// The digest changes when the state does, and equals itself when it does not.
#[test]
fn the_digest_tracks_the_state() {
    let mut ledger = partner_ledger();
    run(&mut ledger, 0, 300);
    let running = ledger.digest();
    // The same tick, replayed idle, keeps the digest (the arrival order of nothing).
    {
        let mut idle = partner_ledger();
        idle.ctl_tick = ledger.ctl_tick;
        assert_eq!(idle.digest(), running, "equal states digest equal");
    }
    ledger
        .apply(300, &IssuedCtl::seat(CMD1, 1, pause("x")))
        .expect("pause");
    assert_ne!(ledger.digest(), running);
    let paused = ledger.digest();
    ledger.step(300, &mut [], true);
    assert_ne!(ledger.digest(), paused, "the charge moves the digest");
}

/// Serde round-trips the policy (the RON file shape is read by `.rules.ron` v2's `PausePatch`,
/// tested in `regia_framework::ruleset_file`); the default policy is the engine's networked default.
#[test]
fn the_policy_round_trips_through_serde() {
    let policy = partner_example();
    let text = serde_json::to_string(&policy).expect("serialize");
    let back: PausePolicy = serde_json::from_str(&text).expect("deserialize");
    assert_eq!(back, policy);
    // Defaults: every field of the default policy is § 5.5 item 4's.
    let default = PausePolicy::default();
    assert!(default.enabled);
    assert_eq!(default.rights, vec![PauseRight::Host]);
    assert_eq!(default.countdown.resume_s, 3.0);
    assert_eq!(default.countdown.timeout_s, 10.0);
    assert_eq!(default.orphan_resume_after_s, 60.0);
    assert_eq!(default.budget.max_pauses, None);
    assert_eq!(default.on_load, LoadedStart::Paused);
}
