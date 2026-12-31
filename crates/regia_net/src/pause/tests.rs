// SPDX-License-Identifier: MPL-2.0
//! The sans-IO pause core (ADR-11572): record codecs, the authority's issuer rule and abuse
//! limits, hostile frames, and the mirror's settle and countdown anchor.

use regia_rules::pause::{PausePolicy, PauseRight};

use super::*;
use crate::pause_wire::{PauseFrame, PauseRecord, PauseRecordKind};

const TICK_US: u64 = 16_667;

fn any_player() -> TickPolicy {
    PausePolicy {
        rights: vec![PauseRight::AnyPlayer],
        ..PausePolicy::network_default()
    }
    .resolve(60)
}

fn ctl_frame(seq: u64, ctl: PauseCtl) -> PauseFrame {
    PauseFrame {
        records: vec![PauseRecord {
            kind: PauseRecordKind::Ctl,
            body: PauseCtlRecord { seq, ctl }.encode().expect("client ctl"),
        }],
    }
}

/// The refusals `peer` was sent since the last call, as `(seq, code)`.
fn refusals(out: &[(PeerId, PauseFrame)], peer: PeerId) -> Vec<(u64, &'static str)> {
    out.iter()
        .filter(|(p, _)| *p == peer)
        .flat_map(|(_, f)| f.records.iter())
        .filter(|r| r.kind == PauseRecordKind::Refused)
        .map(|r| {
            let r = PauseRefusedRecord::decode(&r.body).expect("refused decodes");
            (r.seq, r.code)
        })
        .collect()
}

/// An authority with two seated peers (1 → seat 0, 2 → seat 1), stepped past the start's
/// minimum running time.
fn two_seats(policy: TickPolicy) -> PauseAuthority {
    let mut a = PauseAuthority::new(policy, 0x11, "test");
    assert_eq!(a.connect(PeerId(1), None), 0);
    assert_eq!(a.connect(PeerId(2), None), 1);
    let min = a.ledger.policy.abuse.min_running_ticks;
    for t in 0..=min {
        a.step(t, true);
    }
    a.take_outgoing();
    a
}

/// A `Ctl` body carrying the authority-only `SetAdmins` kind (tag 7), which never decodes.
fn set_admins_body() -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_varint(1);
    w.write_bits(7, 8);
    w.finish()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let n = (self.next() as usize) % (max + 1);
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// Every record body round-trips through its codec (the fuzz fixture is canonical).
#[test]
fn pause_records_roundtrip() {
    let fixture = fuzz_records_fixture();
    assert_eq!(fuzz_records(&fixture).expect("fixture decodes"), fixture);
    let wire = crate::pause_wire::fuzz_fixture();
    assert_eq!(
        crate::pause_wire::fuzz_reserved(&wire).expect("wire fixture"),
        wire
    );
    // A client cannot carry an authority-only input.
    assert!(
        PauseCtlRecord {
            seq: 1,
            ctl: PauseCtl::SetAdmins(vec![0]),
        }
        .encode()
        .is_none()
    );
    assert!(
        PauseCtlRecord::decode(&set_admins_body()).is_err(),
        "SetAdmins kind refused on decode"
    );
}

/// A count past its cap is refused before anything is allocated.
#[test]
fn pause_records_check_caps_before_allocating() {
    let mut w = BitWriter::new();
    for v in [1u64, 2, 3] {
        w.write_varint(v);
    }
    w.write_bits(0, 64);
    w.write_bits(0, 8);
    w.write_varint(0);
    w.write_varint(1_000_000); // rows
    let err = PauseStateRecord::decode(&w.finish()).expect_err("too many rows");
    assert!(matches!(err, DecodeError::TooLong { .. }), "{err:?}");
    // A row count under the cap but past the bytes left.
    let mut w = BitWriter::new();
    for v in [1u64, 2, 3] {
        w.write_varint(v);
    }
    w.write_bits(0, 64);
    w.write_bits(0, 8);
    w.write_varint(0);
    w.write_varint(200);
    assert!(PauseStateRecord::decode(&w.finish()).is_err());
    let mut w = BitWriter::new();
    w.write_bits(0, 1);
    w.write_bits(0, 1);
    w.write_varint(0);
    w.write_varint(1);
    w.write_varint(0);
    w.write_varint(9); // roles of one seat: cap 8
    assert!(matches!(
        PauseRolesRecord::decode(&w.finish()),
        Err(DecodeError::TooLong { .. })
    ));
    // An unknown refusal code does not decode.
    let mut w = BitWriter::new();
    w.write_varint(1);
    put_str(&mut w, "pause_made_up");
    assert!(PauseRefusedRecord::decode(&w.finish()).is_err());
}

/// `pause_refusals_and_forgery` (spec 124 § 13, ADR-11572): the issuer is the connection's seat;
/// records a client may not send are counted and change nothing; refusals go to the issuer only.
#[test]
fn pause_refusals_and_forgery() {
    // A peer cannot pause as another seat: there is no issuer field, so peer 2's pause is seat 1's.
    let mut a = two_seats(any_player());
    let before = a.ledger.digest();
    // Peer 2 sends records only the server may send: a Running state, roles naming it host, a
    // policy, a refusal and a reserved kind.
    let mut forged_roles = PauseRoles {
        host: Some(1),
        ..Default::default()
    };
    forged_roles.admins.insert(1);
    let forged = PauseFrame {
        records: vec![
            PauseRecord {
                kind: PauseRecordKind::State,
                body: PauseStateRecord::of_ledger(&a.ledger, 99).encode(),
            },
            PauseRecord {
                kind: PauseRecordKind::Roles,
                body: PauseRolesRecord::of_roles(&forged_roles, Some(1)).encode(),
            },
            PauseRecord {
                kind: PauseRecordKind::Policy,
                body: PausePolicyRecord::of_policy(&a.ledger.policy, 0, "x").encode(),
            },
            PauseRecord {
                kind: PauseRecordKind::Refused,
                body: PauseRefusedRecord {
                    seq: 1,
                    code: "pause_no_right",
                }
                .encode(),
            },
            PauseRecord {
                kind: PauseRecordKind::Reserved(0x09),
                body: vec![1, 2, 3],
            },
            // A Ctl body that does not decode (an authority-only kind: SetAdmins).
            PauseRecord {
                kind: PauseRecordKind::Ctl,
                body: set_admins_body(),
            },
        ],
    };
    a.receive(PeerId(2), &forged);
    let t = a.ctl_tick() + 1;
    a.step(t, true);
    assert_eq!(a.rejects().wrong_kind, 5);
    assert_eq!(a.rejects().malformed, 1);
    assert_eq!(
        a.ledger.roles,
        PauseRoles::default(),
        "forged roles changed nothing"
    );
    assert!(!a.ledger.is_frozen());
    // Only the control tick moved.
    let mut twin = two_seats(any_player());
    twin.step(t, true);
    assert_eq!(a.ledger.digest(), twin.ledger.digest());
    assert_ne!(before, a.ledger.digest());
    // A peer with no seat is ignored.
    a.receive(PeerId(9), &ctl_frame(1, PauseCtl::Pause { name: "x".into() }));
    assert_eq!(a.rejects().no_seat, 1);

    // Peer 2 pauses: charged to seat 1, whatever the name says.
    a.receive(
        PeerId(2),
        &ctl_frame(
            1,
            PauseCtl::Pause {
                name: "seat 0".into(),
            },
        ),
    );
    a.step(t + 1, true);
    let pause = a.ledger.active_pause().expect("paused").clone();
    assert_eq!(pause.charged, Some(1));
    // Peer 1's resume is not the pauser's: under the default it becomes a request, not a resume.
    a.take_outgoing();
    a.receive(PeerId(1), &ctl_frame(1, PauseCtl::Resume));
    a.step(t + 2, true);
    assert!(
        matches!(a.ledger.phase, PausePhase::Paused { .. }),
        "{:?}",
        a.ledger.phase
    );
    // A second pause while paused is refused to its issuer only.
    a.take_outgoing();
    a.receive(PeerId(1), &ctl_frame(2, PauseCtl::Pause { name: "a".into() }));
    a.step(t + 3, true);
    let out = a.take_outgoing();
    assert_eq!(refusals(&out, PeerId(1)), vec![(2, "pause_already")]);
    assert!(refusals(&out, PeerId(2)).is_empty());
}

/// The token bucket: 4 a second, burst 8 (spec 124 § 13).
#[test]
fn pause_refusals_rate_limit_4_per_s_burst_8() {
    let mut a = two_seats(any_player());
    for seq in 1..=12 {
        a.receive(PeerId(1), &ctl_frame(seq, PauseCtl::Vote { yes: true }));
    }
    let t = a.ctl_tick() + 1;
    a.step(t, true);
    let out = refusals(&a.take_outgoing(), PeerId(1));
    let limited = out.iter().filter(|(_, c)| *c == "pause_rate_limited").count();
    let other = out.iter().filter(|(_, c)| *c == "pause_vote_none").count();
    assert_eq!((other, limited), (8, 4), "{out:?}");
    // One second refills four tokens.
    for k in 1..=60 {
        a.step(t + k, true);
    }
    for seq in 13..=17 {
        a.receive(PeerId(1), &ctl_frame(seq, PauseCtl::Vote { yes: true }));
    }
    a.step(t + 61, true);
    let out = refusals(&a.take_outgoing(), PeerId(1));
    let limited = out.iter().filter(|(_, c)| *c == "pause_rate_limited").count();
    assert_eq!((out.len() - limited, limited), (4, 1), "{out:?}");
    // The other seat's bucket is its own.
    a.receive(PeerId(2), &ctl_frame(1, PauseCtl::Vote { yes: true }));
    a.step(t + 62, true);
    assert_eq!(
        refusals(&a.take_outgoing(), PeerId(2)),
        vec![(1, "pause_vote_none")]
    );
}

/// One peer's inputs that wait for a control tick are capped, and so are the answers to them.
#[test]
fn a_flood_of_inputs_between_control_ticks_is_bounded_per_peer() {
    let mut a = two_seats(any_player());
    let t = a.ctl_tick() + 1;
    let flood = PauseFrame {
        records: (1..=8)
            .map(|seq| PauseRecord {
                kind: PauseRecordKind::Ctl,
                body: PauseCtlRecord {
                    seq,
                    ctl: PauseCtl::Resume,
                }
                .encode()
                .expect("client ctl"),
            })
            .collect(),
    };
    // The world's last tick was no send tick: the inputs wait.
    for k in 0..100 {
        a.receive(PeerId(1), &flood);
        a.step(t + k, false);
    }
    a.receive(PeerId(2), &ctl_frame(1, PauseCtl::Vote { yes: true }));
    a.step(t + 100, true);
    let out = a.take_outgoing();
    let answers = refusals(&out, PeerId(1)).len();
    assert!(answers <= 32, "{answers} answers to one peer's flood");
    assert_eq!(refusals(&out, PeerId(2)), vec![(1, "pause_vote_none")]);
    assert!(
        a.rejects().refused >= 800,
        "every input is counted: {:?}",
        a.rejects()
    );
    // The next tick takes inputs again.
    a.receive(PeerId(1), &ctl_frame(9, PauseCtl::Vote { yes: true }));
    a.step(t + 101, true);
    assert_eq!(refusals(&a.take_outgoing(), PeerId(1)).len(), 1);
}

/// `pause_too_soon` within 5 s of a resume.
#[test]
fn pause_refusals_too_soon_after_resume() {
    let mut a = two_seats(any_player());
    let mut t = a.ctl_tick() + 1;
    a.receive(PeerId(2), &ctl_frame(1, PauseCtl::Pause { name: "b".into() }));
    a.step(t, true);
    assert!(a.ledger.is_frozen());
    t += 1;
    a.receive(PeerId(2), &ctl_frame(2, PauseCtl::Resume));
    a.step(t, true);
    let resume = a.ledger.policy.countdown.resume_ticks;
    assert_eq!(resume, 180);
    while a.ledger.is_frozen() {
        t += 1;
        a.step(t, true);
    }
    a.take_outgoing();
    t += 1;
    a.receive(PeerId(1), &ctl_frame(1, PauseCtl::Pause { name: "a".into() }));
    a.step(t, true);
    assert_eq!(
        refusals(&a.take_outgoing(), PeerId(1)),
        vec![(1, "pause_too_soon")]
    );
    // After 5 s it goes through.
    for _ in 0..300 {
        t += 1;
        a.step(t, true);
    }
    a.receive(PeerId(1), &ctl_frame(2, PauseCtl::Pause { name: "a".into() }));
    a.step(t + 1, true);
    assert!(a.ledger.is_frozen());
    assert_eq!(a.ledger.active_pause().and_then(|p| p.charged), Some(0));
}

/// Hostile bytes never panic, and records a client may not send (or that do not decode) change
/// nothing: the authority's ledger matches a twin that never saw them.
#[test]
fn pause_refusals_hostile_frames_change_nothing() {
    let mut rng = Rng(0x5eed_0007);
    let mut a = two_seats(any_player());
    let mut twin = two_seats(any_player());
    let mut mirror = PauseMirror::default();
    let base = fuzz_records_fixture();
    for i in 0..4_000u64 {
        // Raw bytes, then mutated fixtures, through every decoder.
        let mut bytes = rng.bytes(96);
        if i % 3 == 0 {
            bytes.insert(0, crate::pause_wire::TAG_PAUSE);
        }
        let _ = PauseFrame::decode(&bytes);
        for kind in 1..=6u8 {
            let _ = fuzz_record(kind, &bytes);
        }
        let mut m = base.clone();
        let at = (rng.next() as usize) % m.len();
        m[at] ^= 1 << (rng.next() % 8);
        let _ = fuzz_records(&m);
        // Frames of any kind but Ctl, plus Ctl bodies that do not decode, at the authority.
        let kind = PauseRecordKind::from_u8(1 + (rng.next() % 15) as u8).unwrap_or(PauseRecordKind::State);
        let body = rng.bytes(64);
        if kind == PauseRecordKind::Ctl && PauseCtlRecord::decode(&body).is_ok() {
            continue;
        }
        let frame = PauseFrame {
            records: vec![PauseRecord { kind, body }],
        };
        a.receive(PeerId(1 + (i % 2) as u32), &frame);
        mirror.receive(&frame, i * TICK_US, 40_000, TICK_US);
        mirror.poll(i * TICK_US, Some(i));
        if i % 50 == 0 {
            let t = a.ctl_tick() + 1;
            a.step(t, true);
            twin.step(t, true);
            assert_eq!(
                a.ledger.digest(),
                twin.ledger.digest(),
                "hostile frame {i} changed the ledger"
            );
        }
    }
    assert!(a.rejects().wrong_kind + a.rejects().malformed > 1_000);
}

fn state(seq: u64, ctl_tick: u64, phase: PausePhase) -> PauseFrame {
    let s = PauseStateRecord {
        seq,
        ctl_tick,
        world_tick: 500,
        phase,
        rows: Vec::new(),
        requests: Vec::new(),
        vote: None,
        digest: seq,
    };
    PauseFrame {
        records: vec![PauseRecord {
            kind: PauseRecordKind::State,
            body: s.encode(),
        }],
    }
}

fn active(id: u32) -> ActivePause {
    ActivePause {
        id,
        kind: PauseKind::Direct,
        charged: Some(1),
        by_name: "Ada".into(),
        at_world_tick: 500,
        since_ctl: 100,
        paused_ticks: 0,
    }
}

/// The mirror freezes on the first frozen state, settles at the agreed tick (or at the limit),
/// and ends the freeze at `r0 + C·dt − one_way` (spec 124 § 7.4, § 7.5).
#[test]
fn pause_mirror_settles_and_anchors_the_countdown() {
    let mut m = PauseMirror::default();
    m.receive(
        &state(1, 100, PausePhase::Paused { pause: active(1) }),
        1_000_000,
        40_000,
        TICK_US,
    );
    assert!(m.is_frozen());
    m.poll(1_100_000, Some(498));
    assert!(!m.is_settled());
    m.poll(1_200_000, Some(500));
    assert!(m.is_settled());
    let events = m.drain_events();
    assert!(matches!(
        events[0],
        NetPauseEvent::Ledger(PauseEvent::Paused {
            at_world_tick: 500,
            ..
        })
    ));
    assert_eq!(
        events[1],
        NetPauseEvent::Settled {
            at_world_tick: 500,
            waited_ms: 200
        }
    );
    // An older state is ignored.
    m.receive(
        &state(0, 90, PausePhase::Running { since_ctl: 0 }),
        1_300_000,
        40_000,
        TICK_US,
    );
    assert!(m.is_frozen());
    // The countdown: 180 control ticks left when it arrives at 2.0 s with a 40 ms round trip.
    let countdown = PausePhase::Countdown {
        pause: active(1),
        kind: CountdownKind::Resume { by: Some(1) },
        ends_ctl: 400,
    };
    m.receive(&state(2, 220, countdown.clone()), 2_000_000, 40_000, TICK_US);
    let at = 2_000_000 + 180 * TICK_US - 20_000;
    assert_eq!(m.resume_at_us(), Some(at));
    // A resend of the countdown does not move the anchor.
    m.receive(&state(3, 230, countdown), 2_200_000, 40_000, TICK_US);
    assert_eq!(m.resume_at_us(), Some(at));
    m.poll(at - 1, Some(500));
    assert!(m.is_frozen());
    m.poll(at, Some(500));
    assert!(!m.is_frozen());
    let events = m.drain_events();
    assert!(
        events.contains(&NetPauseEvent::LocalResume { next_world_tick: 501 }),
        "{events:?}"
    );
    // The proxy clock restarts on the first state past the agreed tick.
    m.poll(at + 1, Some(500));
    assert!(!m.take_interp_restart());
    m.poll(at + 2, Some(501));
    assert!(m.take_interp_restart());
    assert!(!m.take_interp_restart());
    // Running arrives after the local resume: nothing more happens.
    m.receive(
        &state(4, 401, PausePhase::Running { since_ctl: 400 }),
        at + 30_000,
        40_000,
        TICK_US,
    );
    assert!(!m.is_frozen());
    assert!(
        !m.drain_events()
            .iter()
            .any(|e| matches!(e, NetPauseEvent::LocalResume { .. }))
    );
}

/// Settle gives up at the limit (500 ms) and holds the newest state.
#[test]
fn pause_mirror_settle_limit() {
    let mut m = PauseMirror::default();
    m.receive(
        &state(1, 100, PausePhase::Paused { pause: active(1) }),
        0,
        40_000,
        TICK_US,
    );
    m.poll(499_000, Some(400));
    assert!(!m.is_settled());
    m.poll(500_000, Some(400));
    assert!(m.is_settled());
    assert!(m.drain_events().contains(&NetPauseEvent::Settled {
        at_world_tick: 500,
        waited_ms: 500
    }));
    // Running without a countdown (a 0 s countdown) ends the freeze at once.
    m.receive(
        &state(2, 101, PausePhase::Running { since_ctl: 101 }),
        600_000,
        40_000,
        TICK_US,
    );
    assert!(!m.is_frozen());
}

/// The mirror sends client inputs only, numbered, in frames of at most eight records.
#[test]
fn pause_mirror_outbox() {
    let mut m = PauseMirror::default();
    assert_eq!(m.press(PauseCtl::SetAdmins(vec![1])), None);
    for _ in 0..10 {
        m.press(PauseCtl::Request);
    }
    let frames = m.take_outgoing();
    assert_eq!(
        frames.iter().map(|f| f.records.len()).collect::<Vec<_>>(),
        vec![8, 2]
    );
    let seqs: Vec<u64> = frames
        .iter()
        .flat_map(|f| f.records.iter())
        .map(|r| PauseCtlRecord::decode(&r.body).expect("ctl").seq)
        .collect();
    assert_eq!(seqs, (1..=10).collect::<Vec<_>>());
    for f in &frames {
        assert!(f.encode().is_ok());
    }
}
