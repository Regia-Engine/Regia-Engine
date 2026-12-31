// SPDX-License-Identifier: MPL-2.0
//! Range delta tests: seeded random round trips, minimal deltas, refusals and batch parity.

use super::*;

/// A small deterministic generator (xorshift64*), so every run sees the same cases.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }

    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next() as u8).collect()
    }
}

/// A random snapshot of up to `max_ranges` ranges over a few kinds.
fn random_snapshot(rng: &mut Rng, max_ranges: u64) -> RangeSnapshot {
    let mut snap = RangeSnapshot::new();
    let count = rng.below(max_ranges + 1);
    let mut key = RangeKey::new(0, 0);
    for _ in 0..count {
        key = if rng.below(8) == 0 {
            RangeKey::new(key.kind + 1, rng.below(4))
        } else {
            RangeKey::new(key.kind, key.sub + 1 + rng.below(3))
        };
        let len = rng.below(72) as usize;
        let bytes = rng.bytes(len);
        assert!(snap.push(key, &bytes).is_ok());
    }
    snap
}

/// `base` after churn: most ranges unchanged, some edited in place, resized, replaced, dropped or
/// inserted.
fn churned(rng: &mut Rng, base: &RangeSnapshot) -> RangeSnapshot {
    let mut out = RangeSnapshot::new();
    let mut last: Option<RangeKey> = None;
    for (key, bytes) in base.iter() {
        if rng.below(6) == 0 {
            let gap_free = last.is_none_or(|l| l.kind != key.kind || l.sub + 1 < key.sub);
            if gap_free && key.sub > 0 {
                let new_key = RangeKey::new(key.kind, key.sub - 1);
                if last.is_none_or(|l| new_key > l) {
                    let len = rng.below(40) as usize;
                    let fresh = rng.bytes(len);
                    assert!(out.push(new_key, &fresh).is_ok());
                }
            }
        }
        let mut bytes = bytes.to_vec();
        match rng.below(10) {
            0 => continue,
            1 | 2 if !bytes.is_empty() => {
                for _ in 0..=rng.below(3) {
                    let at = rng.below(bytes.len() as u64) as usize;
                    bytes[at] = rng.next() as u8;
                }
            }
            3 => {
                let len = rng.below(9) as usize;
                let extra = rng.bytes(len);
                let at = rng.below(bytes.len() as u64 + 1) as usize;
                bytes.splice(at..at, extra);
            }
            4 if !bytes.is_empty() => {
                let at = rng.below(bytes.len() as u64) as usize;
                bytes.truncate(at);
            }
            5 => {
                let len = rng.below(72) as usize;
                bytes = rng.bytes(len);
            }
            _ => {}
        }
        assert!(out.push(key, &bytes).is_ok());
        last = Some(key);
    }
    out
}

/// A random view over `shared`: some ranges overridden, some hidden, a few private additions.
fn random_view(rng: &mut Rng, shared: &RangeSnapshot) -> RangeView {
    let mut view = RangeView::new();
    let mut extra_kind = 1000;
    for (key, bytes) in shared.iter() {
        match rng.below(12) {
            0 => assert!(view.hide(key).is_ok()),
            1 => {
                let mut changed = bytes.to_vec();
                changed.push(rng.next() as u8);
                assert!(view.set(key, &changed).is_ok());
            }
            _ => {}
        }
    }
    for sub in 0..rng.below(4) {
        extra_kind += 1;
        let len = rng.below(16) as usize;
        let bytes = rng.bytes(len);
        assert!(view.set(RangeKey::new(extra_kind, sub), &bytes).is_ok());
    }
    view
}

fn round_trip(shared: &RangeSnapshot, base: Option<&RangeSnapshot>, target: DeltaTarget<'_>) -> Vec<u8> {
    let mut expected = RangeSnapshot::new();
    assert!(expected.assign_target(shared, target).is_ok());
    let delta = match encode_range_delta(shared, base, target, RangeDeltaConfig::default()) {
        Ok(delta) => delta,
        Err(e) => panic!("encode refused: {e}"),
    };
    let mut got = RangeSnapshot::new();
    if let Err(e) = apply_range_delta(base, &delta, &mut got) {
        panic!("apply refused: {e}");
    }
    assert_eq!(got, expected);
    assert_eq!(got.fingerprint(), expected.fingerprint());
    delta
}

#[test]
fn random_deltas_round_trip() {
    let mut rng = Rng(0x5EED_0001);
    let mut patched = 0;
    let mut replaced = 0;
    for _ in 0..400 {
        let base = random_snapshot(&mut rng, 60);
        let target = churned(&mut rng, &base);
        round_trip(&target, Some(&base), DeltaTarget::Shared);
        round_trip(&target, None, DeltaTarget::Shared);
        let view = random_view(&mut rng, &target);
        round_trip(&target, Some(&base), DeltaTarget::View(&view));
        let stats = RangeDeltaEncoder::new(RangeDeltaConfig::default())
            .encode(&target, Some(&base), DeltaTarget::Shared, &mut Vec::new())
            .unwrap_or_default();
        patched += stats.patched;
        replaced += stats.replaced;
    }
    assert!(patched > 100, "patched {patched}");
    assert!(replaced > 100, "replaced {replaced}");
}

#[test]
fn unrelated_snapshots_round_trip() {
    let mut rng = Rng(0x5EED_0002);
    for _ in 0..200 {
        let base = random_snapshot(&mut rng, 30);
        let target = random_snapshot(&mut rng, 30);
        round_trip(&target, Some(&base), DeltaTarget::Shared);
        let view = random_view(&mut rng, &target);
        round_trip(&target, Some(&base), DeltaTarget::View(&view));
    }
}

#[test]
fn identical_snapshots_give_a_minimal_delta() {
    let mut rng = Rng(0x5EED_0003);
    let snap = loop {
        let snap = random_snapshot(&mut rng, 400);
        if snap.len() > 200 {
            break snap;
        }
    };
    let delta = round_trip(&snap, Some(&snap), DeltaTarget::Shared);
    let n = snap.len() as u64;
    let header = FIXED_HEADER_BYTES + varint_len(n) + varint_len(snap.total_bytes() as u64);
    assert_eq!(delta.len(), header + 1 + varint_len(n));
    let stats = RangeDeltaEncoder::new(RangeDeltaConfig::default())
        .encode(&snap, Some(&snap), DeltaTarget::Shared, &mut Vec::new())
        .unwrap_or_default();
    assert_eq!(stats.kept as usize, snap.len());
    assert_eq!(stats.patched + stats.replaced + stats.dropped + stats.inserted, 0);
    // An empty view changes nothing either.
    let empty = RangeView::new();
    let viewed = round_trip(&snap, Some(&snap), DeltaTarget::View(&empty));
    assert_eq!(viewed, delta);
}

#[test]
fn a_small_edit_is_patched_and_a_large_range_replaced() {
    let mut base = RangeSnapshot::new();
    let long = vec![7u8; 600];
    assert!(base.push(RangeKey::new(1, 1), &[0u8; 40]).is_ok());
    assert!(base.push(RangeKey::new(1, 2), &long).is_ok());
    let mut target = RangeSnapshot::new();
    let mut edited = [0u8; 40];
    edited[3] = 9;
    edited[30] = 9;
    let mut long_edited = long.clone();
    long_edited[10] = 1;
    assert!(target.push(RangeKey::new(1, 1), &edited).is_ok());
    assert!(target.push(RangeKey::new(1, 2), &long_edited).is_ok());
    let config = RangeDeltaConfig {
        patch_max_bytes: 512,
        ..RangeDeltaConfig::default()
    };
    let mut out = Vec::new();
    let stats = RangeDeltaEncoder::new(config).encode(&target, Some(&base), DeltaTarget::Shared, &mut out);
    let Ok(stats) = stats else {
        panic!("encode refused")
    };
    assert_eq!((stats.patched, stats.replaced), (1, 1));
    let mut got = RangeSnapshot::new();
    assert_eq!(apply_range_delta(Some(&base), &out, &mut got), Ok(()));
    assert_eq!(got, target);
    // The same delta with no patching at all still applies: the receiver needs no sender config.
    let config = RangeDeltaConfig {
        patch_max_bytes: 0,
        ..RangeDeltaConfig::default()
    };
    let stats = RangeDeltaEncoder::new(config).encode(&target, Some(&base), DeltaTarget::Shared, &mut out);
    assert_eq!(stats.map(|s| (s.patched, s.replaced)), Ok((0, 2)));
    assert_eq!(apply_range_delta(Some(&base), &out, &mut got), Ok(()));
    assert_eq!(got, target);
}

#[test]
fn key_order_and_size_caps_are_refused() {
    let mut snap = RangeSnapshot::new();
    assert!(snap.push(RangeKey::new(2, 5), b"a").is_ok());
    let refused = snap.push(RangeKey::new(2, 5), b"b");
    assert!(matches!(refused, Err(RangeDeltaError::KeyOrder { index: 1, .. })));
    assert!(matches!(
        snap.push(RangeKey::new(1, 99), b"b"),
        Err(RangeDeltaError::KeyOrder { .. })
    ));
    assert!(snap.push(RangeKey::new(3, 0), b"b").is_ok());
    assert_eq!(snap.len(), 2);

    let mut view = RangeView::new();
    assert!(view.hide(RangeKey::new(4, 4)).is_ok());
    assert!(matches!(
        view.set(RangeKey::new(4, 4), b"x"),
        Err(RangeDeltaError::KeyOrder { .. })
    ));

    let mut small = RangeSnapshot::with_max_bytes(10);
    assert!(small.push(RangeKey::new(0, 0), &[1u8; 6]).is_ok());
    assert_eq!(
        small.push(RangeKey::new(0, 1), &[1u8; 5]),
        Err(RangeDeltaError::SnapshotTooLarge { bytes: 11, cap: 10 })
    );
    assert_eq!(small.len(), 1);

    let mut big = RangeSnapshot::new();
    assert!(big.push(RangeKey::new(0, 0), &[1u8; 64]).is_ok());
    let config = RangeDeltaConfig {
        max_snapshot_bytes: 63,
        ..RangeDeltaConfig::default()
    };
    let mut out = vec![1, 2, 3];
    let refused = RangeDeltaEncoder::new(config).encode(&big, None, DeltaTarget::Shared, &mut out);
    assert!(matches!(refused, Err(RangeDeltaError::SnapshotTooLarge { .. })));
    assert!(out.is_empty());

    let delta = round_trip(&big, None, DeltaTarget::Shared);
    let mut receiver = RangeSnapshot::with_max_bytes(63);
    assert!(matches!(
        apply_range_delta(None, &delta, &mut receiver),
        Err(RangeDeltaError::SnapshotTooLarge { .. })
    ));
}

#[test]
fn wrong_base_version_and_magic_are_refused() {
    let mut rng = Rng(0x5EED_0004);
    let base = loop {
        let base = random_snapshot(&mut rng, 20);
        if !base.is_empty() {
            break base;
        }
    };
    let target = churned(&mut rng, &base);
    let delta = round_trip(&target, Some(&base), DeltaTarget::Shared);
    let mut out = RangeSnapshot::new();
    let other = churned(&mut rng, &target);
    if other != base {
        assert_eq!(
            apply_range_delta(Some(&other), &delta, &mut out),
            Err(RangeDeltaError::BaseMismatch)
        );
    }
    assert_eq!(
        apply_range_delta(None, &delta, &mut out),
        Err(RangeDeltaError::BaseMismatch)
    );

    assert_eq!(range_delta_version(&delta), Ok(Some(RANGE_DELTA_VERSION)));
    let mut newer = delta.clone();
    newer[4..8].copy_from_slice(&(RANGE_DELTA_VERSION + 1).to_le_bytes());
    assert_eq!(
        apply_range_delta(Some(&base), &newer, &mut out),
        Err(RangeDeltaError::UnsupportedVersion {
            got: RANGE_DELTA_VERSION + 1,
            supported: RANGE_DELTA_VERSION
        })
    );
    let mut bad = delta.clone();
    bad[0] = b'X';
    assert_eq!(
        apply_range_delta(Some(&base), &bad, &mut out),
        Err(RangeDeltaError::BadMagic)
    );
    assert_eq!(range_delta_version(&bad), Ok(None));
    assert_eq!(
        apply_range_delta(Some(&base), b"RG", &mut out),
        Err(RangeDeltaError::BadMagic)
    );
}

#[test]
fn malformed_deltas_are_refused_without_panicking() {
    let mut rng = Rng(0x5EED_0005);
    let mut out = RangeSnapshot::new();
    for _ in 0..40 {
        let base = random_snapshot(&mut rng, 24);
        let target = churned(&mut rng, &base);
        let view = random_view(&mut rng, &target);
        let delta = round_trip(&target, Some(&base), DeltaTarget::View(&view));
        // Every cut is refused: the ops no longer cover the base, or the counts disagree.
        for cut in 0..delta.len() {
            assert!(
                apply_range_delta(Some(&base), &delta[..cut], &mut out).is_err(),
                "cut {cut}"
            );
        }
        // Flipped and garbage bytes never panic.
        for at in 0..delta.len() {
            let mut flipped = delta.clone();
            flipped[at] ^= 1 << rng.below(8);
            let _ = apply_range_delta(Some(&base), &flipped, &mut out);
        }
        let mut garbage = delta[..FIXED_HEADER_BYTES.min(delta.len())].to_vec();
        let len = rng.below(64) as usize;
        garbage.extend(rng.bytes(len));
        let _ = apply_range_delta(Some(&base), &garbage, &mut out);
    }
    // A run past the base, an unknown op and a huge declared count are refused.
    let mut base = RangeSnapshot::new();
    assert!(base.push(RangeKey::new(0, 0), b"abc").is_ok());
    let delta = round_trip(&base, Some(&base), DeltaTarget::Shared);
    let mut past = delta.clone();
    if let Some(last) = past.last_mut() {
        *last = 2;
    }
    assert!(matches!(
        apply_range_delta(Some(&base), &past, &mut out),
        Err(RangeDeltaError::Malformed(_))
    ));
    let mut unknown = delta.clone();
    let op_at = unknown.len() - 2;
    unknown[op_at] = 9;
    assert_eq!(
        apply_range_delta(Some(&base), &unknown, &mut out),
        Err(RangeDeltaError::Malformed("unknown op"))
    );
    let mut huge = delta[..FIXED_HEADER_BYTES].to_vec();
    put_varint(&mut huge, u64::MAX);
    put_varint(&mut huge, 3);
    assert!(apply_range_delta(Some(&base), &huge, &mut out).is_err());
}

#[test]
fn the_range_hash_is_pinned() {
    // The hash feeds every fingerprint a delta carries: it must be the same on every platform.
    assert_eq!(range_hash(b""), PINNED_EMPTY_HASH);
    assert_eq!(range_hash(b"regia range delta"), PINNED_TEXT_HASH);
    assert_eq!(RangeSnapshot::new().fingerprint(), PINNED_EMPTY_FINGERPRINT);
}

const PINNED_EMPTY_HASH: u64 = 0x185e_7462_db64_34a4;
const PINNED_TEXT_HASH: u64 = 0xc810_99e0_3ad7_4045;
const PINNED_EMPTY_FINGERPRINT: u64 = 0xf7e2_7bea_df41_96a5;

/// The recipients of a send tick: a mix of full snapshots, recent and old bases, shared targets and
/// views, as the batch sees them.
struct Tick {
    shared: RangeSnapshot,
    bases: Vec<RangeSnapshot>,
    views: Vec<RangeView>,
}

impl Tick {
    fn new(rng: &mut Rng, recipients: usize) -> Self {
        let first = random_snapshot(rng, 120);
        let second = churned(rng, &first);
        let shared = churned(rng, &second);
        let bases = vec![first, second];
        let views = (0..recipients).map(|_| random_view(rng, &shared)).collect();
        Self { shared, bases, views }
    }

    fn recipients(&self) -> Vec<RecipientDelta<'_>> {
        (0..self.views.len())
            .map(|i| RecipientDelta {
                base: match i % 4 {
                    0 => None,
                    1 | 2 => self.bases.get(1),
                    _ => self.bases.first(),
                },
                target: if i % 3 == 0 {
                    DeltaTarget::View(&self.views[i])
                } else {
                    DeltaTarget::Shared
                },
            })
            .collect()
    }
}

type BatchTrace = Vec<(Result<RangeDeltaStats, RangeDeltaError>, Vec<u8>)>;

fn batch_trace(batch: &RangeDeltaBatch) -> BatchTrace {
    (0..batch.len())
        .map(|i| {
            let result = batch
                .result(i)
                .cloned()
                .unwrap_or(Err(RangeDeltaError::Malformed("missing")));
            (result, batch.delta(i).unwrap_or(&[]).to_vec())
        })
        .collect()
}

#[test]
fn the_batch_matches_serial_encodes_for_every_worker_count() {
    regia_core::tasks::init(regia_core::tasks::TaskPoolOptions {
        compute_threads: Some(8),
        ..regia_core::tasks::TaskPoolOptions::default()
    });
    let mut rng = Rng(0x5EED_0006);
    let ticks: Vec<Tick> = (0..6).map(|_| Tick::new(&mut rng, 14)).collect();
    let mut reference: Vec<BatchTrace> = Vec::new();
    for tick in &ticks {
        let trace = tick
            .recipients()
            .iter()
            .map(|r| {
                let mut out = Vec::new();
                let result = RangeDeltaEncoder::new(RangeDeltaConfig::default()).encode(
                    &tick.shared,
                    r.base,
                    r.target,
                    &mut out,
                );
                (result, out)
            })
            .collect();
        reference.push(trace);
    }
    for workers in [1, 2, 4, 8, 8, 3] {
        // One batch across every tick: the reused slots must not leak one tick into the next.
        let mut batch = RangeDeltaBatch::new(RangeDeltaConfig::default());
        batch.set_workers(workers);
        for (tick, expected) in ticks.iter().zip(&reference) {
            batch.run(&tick.shared, &tick.recipients());
            assert_eq!(&batch_trace(&batch), expected, "workers {workers}");
            assert_eq!(batch.last_timings().jobs, 14);
            for (i, r) in tick.recipients().iter().enumerate() {
                let mut got = RangeSnapshot::new();
                let mut want = RangeSnapshot::new();
                assert!(want.assign_target(&tick.shared, r.target).is_ok());
                let delta = batch.delta(i).unwrap_or(&[]);
                assert_eq!(apply_range_delta(r.base, delta, &mut got), Ok(()));
                assert_eq!(got, want);
            }
        }
    }
    // A smaller tick after a larger one reports only its own recipients.
    let mut batch = RangeDeltaBatch::new(RangeDeltaConfig::default());
    batch.set_workers(4);
    batch.run(&ticks[0].shared, &ticks[0].recipients());
    let few = &ticks[1].recipients()[..3];
    batch.run(&ticks[1].shared, few);
    assert_eq!(batch.len(), 3);
    assert!(batch.result(3).is_none());
    assert_eq!(batch_trace(&batch), reference[1][..3].to_vec());
}

#[test]
fn oversized_assignment_clears_the_reused_destination_with_or_without_a_view() {
    let key = RangeKey::new(1, 1);
    let mut source = RangeSnapshot::new();
    assert_eq!(source.push(key, b"large"), Ok(()));
    assert_eq!(source.push(RangeKey::new(1, 2), b"later"), Ok(()));
    let empty = RangeView::new();
    let mut dest = RangeSnapshot::with_max_bytes(4);
    for target in [DeltaTarget::Shared, DeltaTarget::View(&empty)] {
        assert_eq!(dest.push(key, b"old"), Ok(()));
        assert_eq!(
            dest.assign_target(&source, target),
            Err(RangeDeltaError::SnapshotTooLarge { bytes: 5, cap: 4 })
        );
        assert!(dest.is_empty());
        assert_eq!(dest.fingerprint(), RangeSnapshot::new().fingerprint());
    }
}

/// A tiny delta names a target of the largest size allowed. Its bytes can only come from the base
/// or the delta, so it is refused before the size reserves memory.
#[test]
fn a_target_size_past_the_base_and_the_delta_is_refused_before_it_allocates() {
    let empty = RangeSnapshot::new();
    let delta =
        encode_range_delta(&empty, None, DeltaTarget::Shared, RangeDeltaConfig::default()).expect("encodes");
    let mut lie = delta[..FIXED_HEADER_BYTES].to_vec();
    put_varint(&mut lie, 0);
    let mut out = RangeSnapshot::new();
    put_varint(&mut lie, out.max_bytes as u64);
    assert!(matches!(
        apply_range_delta(None, &lie, &mut out),
        Err(RangeDeltaError::Malformed(_))
    ));
    assert!(
        out.data.capacity() <= 4096,
        "{} bytes reserved",
        out.data.capacity()
    );
}
