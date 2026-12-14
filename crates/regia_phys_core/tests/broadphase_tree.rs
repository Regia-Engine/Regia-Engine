// SPDX-License-Identifier: MPL-2.0
//! The tree broadphase against its references (ADR-14235, spec 142 § 3.9):
//!
//! - the [`TreeBroadPhase`] adapter reports exactly [`AllPairs`]'s pairs through random walks,
//!   teleports, sleep toggles, kind flips, statics and proxy-count changes;
//! - the begun/ended pair sequence does not depend on the insertion or move order, or on a full rebuild
//!   or a state round trip in the middle of a run;
//! - a run restored from a snapshot continues exactly like the straight run;
//! - the incrementally rebuilt dynamic tree stays within 20 % of a fresh build's area ratio;
//! - a strict golden locks the begun/ended sequence on every target;
//! - the pair set equals a loop over every proxy pair, both on a row where every rule has one known
//!   outcome and on the mixed scene after every step;
//! - `load` refuses a pair set whose keys are out of order, that names a missing proxy, or that has a
//!   pair without a dynamic member;
//! - `create_proxy` refuses an id above `MAX_PROXY_ID`.
//!
//! `bench_broadphase` (ignored) prints the pair-update and query timings for `docs/perf-log.md`.

use regia_phys_core::broad::{AllPairs, BroadPhase, Proxy, SweepX};
use regia_phys_core::float::{det_clamp, det_max, det_min};
use regia_phys_core::hash::{Mix, StateHash};
use regia_phys_core::linalg::{Aabb, Vec3};
use regia_phys_core::pairs::{
    BroadPhasePairs, MAX_PROXY_ID, PairFilter, ProxyError, ProxyKind, TreeBroadPhase, aabb_margin, pair_ids,
    pair_key, update_fat_aabb,
};
use regia_phys_core::query::world::{
    self, Capsule, MoverPlane, QueryFilter, QueryShape, ShapeCastInput, ShapeHit, ShapeLookup,
};
use regia_phys_core::state::{DetReadLimits, DetStateError, DetWriter, from_bytes, to_bytes};

/// A 32-bit LCG: the scenes must be identical on every target, so no host RNG.
#[derive(Clone, Copy, Debug)]
struct Lcg(u32);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0
    }

    /// Uniform in `[0, 1)`.
    fn unit(&mut self) -> f32 {
        (self.next() >> 8) as f32 / (1u32 << 24) as f32
    }

    /// Uniform in `[lo, hi)`.
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    /// True with probability `1 / n`.
    fn one_in(&mut self, n: u32) -> bool {
        (self.next() >> 8).is_multiple_of(n)
    }

    fn vec(&mut self, lo: f32, hi: f32) -> Vec3 {
        Vec3::new(self.range(lo, hi), self.range(lo, hi), self.range(lo, hi))
    }

    /// A Fisher-Yates shuffle of `0..n`.
    fn permutation(&mut self, n: usize) -> Vec<u32> {
        let mut out: Vec<u32> = (0..n as u32).collect();
        for i in (1..n).rev() {
            let j = (self.next() >> 8) as usize % (i + 1);
            out.swap(i, j);
        }
        out
    }
}

/// A box body in a test scene.
#[derive(Clone, Copy, Debug)]
struct Body {
    center: Vec3,
    half: Vec3,
    fat: Aabb,
    awake: bool,
    kind: ProxyKind,
}

impl Body {
    fn tight(&self) -> Aabb {
        Aabb {
            lower: self.center - self.half,
            upper: self.center + self.half,
        }
    }

    fn margin(&self) -> f32 {
        aabb_margin(self.half.x + self.half.y + self.half.z)
    }

    fn random(rng: &mut Lcg, world: f32, kind: ProxyKind) -> Self {
        let center = rng.vec(-world, world);
        let half = rng.vec(0.2, 1.0);
        let mut body = Self {
            center,
            half,
            fat: Aabb {
                lower: center,
                upper: center,
            },
            awake: !rng.one_in(4),
            kind,
        };
        body.fat = body.tight().inflate(body.margin());
        body
    }

    fn proxy(&self) -> Proxy {
        Proxy {
            fat_aabb: self.fat,
            awake: self.awake,
            dynamic: self.kind == ProxyKind::Dynamic,
            query_only: false,
        }
    }

    /// Move the box and refresh the fat box the way the world does: only when the tight box leaves
    /// it. Returns whether the fat box changed.
    fn step(&mut self, rng: &mut Lcg, world: f32, walk: f32, teleport_one_in: u32) -> bool {
        let c = if rng.one_in(teleport_one_in) {
            rng.vec(-world, world)
        } else {
            self.center + rng.vec(-walk, walk)
        };
        self.center = Vec3::new(
            det_clamp(c.x, -world, world),
            det_clamp(c.y, -world, world),
            det_clamp(c.z, -world, world),
        );
        let tight = self.tight();
        let margin = self.margin();
        update_fat_aabb(&mut self.fat, tight, margin)
    }
}

fn random_kind(rng: &mut Lcg) -> ProxyKind {
    match (rng.next() >> 8) & 7 {
        0 | 1 => ProxyKind::Static,
        2 => ProxyKind::Kinematic,
        _ => ProxyKind::Dynamic,
    }
}

/// A box with half-width `r` on every axis.
fn cube(c: Vec3, r: f32) -> Aabb {
    let e = Vec3::new(r, r, r);
    Aabb {
        lower: c - e,
        upper: c + e,
    }
}

/// The collide rule of the pair set, written out (Box3D's `b3ShouldShapesCollide`): equal non-zero
/// groups decide alone (a positive group always collides, a negative one never); otherwise each side's
/// mask must share a category with the other's.
fn collides(a: PairFilter, b: PairFilter) -> bool {
    if a.group_index == b.group_index && a.group_index != 0 {
        return a.group_index > 0;
    }
    (a.mask_bits & b.category_bits) != 0 && (a.category_bits & b.mask_bits) != 0
}

/// Why the pair set holds no pair of two overlapping proxies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Refusal {
    /// Neither member is dynamic.
    NoDynamic,
    /// The filters do not collide.
    Filter,
    /// Both members belong to one body.
    SameBody,
}

impl Refusal {
    /// The column of the brute-force test's totals.
    const fn slot(self) -> usize {
        match self {
            Self::NoDynamic => 1,
            Self::Filter => 2,
            Self::SameBody => 3,
        }
    }
}

/// The reference for the pair set: every pair of live proxies whose fat boxes overlap, kept when it
/// has a dynamic member, two bodies and colliding filters. `bodies` is the body each id was created
/// with. Also returns every overlapping pair the rules refuse, with the first rule that refuses it.
fn reference_pairs(bp: &BroadPhasePairs, bodies: &[u32]) -> (Vec<u64>, Vec<(u64, Refusal)>) {
    let live: Vec<u32> = (0..bodies.len() as u32)
        .filter(|&id| bp.fat_aabb(id).is_some())
        .collect();
    let mut pairs = Vec::new();
    let mut refused = Vec::new();
    for (i, &a) in live.iter().enumerate() {
        for &b in &live[i + 1..] {
            let (Some(fa), Some(fb)) = (bp.fat_aabb(a), bp.fat_aabb(b)) else {
                continue;
            };
            if !fa.overlaps(fb) {
                continue;
            }
            let key = pair_key(a, b);
            if bp.kind(a) != Some(ProxyKind::Dynamic) && bp.kind(b) != Some(ProxyKind::Dynamic) {
                refused.push((key, Refusal::NoDynamic));
            } else if bodies[a as usize] == bodies[b as usize] {
                refused.push((key, Refusal::SameBody));
            } else if !collides(
                bp.filter(a).expect("a live proxy has a filter"),
                bp.filter(b).expect("a live proxy has a filter"),
            ) {
                refused.push((key, Refusal::Filter));
            } else {
                pairs.push(key);
            }
        }
    }
    (pairs, refused)
}

/// Run one pair update and compare it with its references: the set equals `expected` and the
/// brute-force reference, the refused overlapping pairs are `expected_refused`, and `begun` and
/// `ended` are exactly the differences from `before`. Returns the new set.
fn step_and_check(
    bp: &mut BroadPhasePairs,
    bodies: &[u32],
    before: &[u64],
    expected: &[(u32, u32)],
    expected_refused: &[((u32, u32), Refusal)],
    label: &str,
) -> Vec<u64> {
    let mut begun = Vec::new();
    bp.update_pairs(&mut begun);
    let mut ended = Vec::new();
    bp.end_disjoint_pairs(&mut ended);
    let got: Vec<u64> = bp.pairs().collect();
    let want: Vec<u64> = expected.iter().map(|&(a, b)| pair_key(a, b)).collect();
    assert_eq!(got, want, "pair set, {label}");
    assert_eq!(bp.pair_count(), want.len(), "{label}");
    let (reference, refused) = reference_pairs(bp, bodies);
    assert_eq!(got, reference, "brute force, {label}");
    assert_eq!(
        refused,
        expected_refused
            .iter()
            .map(|&((a, b), why)| (pair_key(a, b), why))
            .collect::<Vec<_>>(),
        "refused overlapping pairs, {label}"
    );
    let begun_want: Vec<u64> = want.iter().copied().filter(|k| !before.contains(k)).collect();
    let ended_want: Vec<u64> = before.iter().copied().filter(|k| !want.contains(k)).collect();
    assert_eq!(begun, begun_want, "begun, {label}");
    assert_eq!(ended, ended_want, "ended, {label}");
    for kind in [ProxyKind::Static, ProxyKind::Kinematic, ProxyKind::Dynamic] {
        assert_eq!(bp.tree(kind).validate(), Ok(()), "tree {kind:?}, {label}");
    }
    got
}

#[test]
fn adapter_matches_all_pairs() {
    const WORLD: f32 = 14.0;
    let mut rng = Lcg(0x5eed_0001);
    let mut bodies: Vec<Body> = (0..500)
        .map(|i| {
            let kind = if i % 5 == 0 {
                ProxyKind::Static
            } else {
                ProxyKind::Dynamic
            };
            Body::random(&mut rng, WORLD, kind)
        })
        .collect();
    let mut tree = TreeBroadPhase::new();
    let mut reference = Vec::new();
    let mut got = Vec::new();
    let mut proxies = Vec::new();
    let mut total_pairs = 0usize;
    for step in 0..10_000u32 {
        if step > 0 && step % 1000 == 0 {
            // Proxy count changes: drop the tail, or grow it.
            if step % 2000 == 0 {
                bodies.truncate(bodies.len() - 7);
            } else {
                for _ in 0..9 {
                    let kind = random_kind(&mut rng);
                    let kind = if kind == ProxyKind::Kinematic {
                        ProxyKind::Dynamic
                    } else {
                        kind
                    };
                    bodies.push(Body::random(&mut rng, WORLD, kind));
                }
            }
        }
        for body in &mut bodies {
            match body.kind {
                ProxyKind::Dynamic => {
                    if body.awake {
                        body.step(&mut rng, WORLD, 0.12, 300);
                    }
                    if rng.one_in(150) {
                        body.awake = !body.awake;
                    }
                }
                _ => {
                    if rng.one_in(4000) {
                        body.step(&mut rng, WORLD, 0.0, 1);
                    }
                }
            }
            if rng.one_in(6000) {
                body.kind = if body.kind == ProxyKind::Dynamic {
                    ProxyKind::Static
                } else {
                    ProxyKind::Dynamic
                };
            }
        }
        proxies.clear();
        proxies.extend(bodies.iter().map(Body::proxy));
        AllPairs.find_pairs(&proxies, &mut reference);
        tree.find_pairs(&proxies, &mut got);
        assert_eq!(got, reference, "pairs differ at step {step}");
        total_pairs += reference.len();
        if step % 997 == 0 {
            for kind in [ProxyKind::Static, ProxyKind::Kinematic, ProxyKind::Dynamic] {
                assert_eq!(
                    tree.inner().tree(kind).validate(),
                    Ok(()),
                    "tree {kind:?} at step {step}"
                );
            }
        }
    }
    // The scene must actually produce pairs, or the comparison proves nothing.
    assert!(total_pairs > 100_000, "only {total_pairs} pairs over the run");
}

/// One step's begun and ended keys.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct StepEvents {
    begun: Vec<u64>,
    ended: Vec<u64>,
}

/// A scene for the native pair API: mixed kinds, filters, shared bodies, destroys and re-creates.
#[derive(Clone, Debug)]
struct Scene {
    rng: Lcg,
    bodies: Vec<Option<Body>>,
    filters: Vec<PairFilter>,
    owners: Vec<u32>,
}

const SCENE_WORLD: f32 = 10.0;

impl Scene {
    fn new(seed: u32, count: usize) -> Self {
        let mut rng = Lcg(seed);
        let mut bodies = Vec::with_capacity(count);
        let mut filters = Vec::with_capacity(count);
        let mut owners = Vec::with_capacity(count);
        for i in 0..count {
            let kind = random_kind(&mut rng);
            bodies.push(Some(Body::random(&mut rng, SCENE_WORLD, kind)));
            let category_bits = 1u64 << ((rng.next() >> 8) & 3);
            let mask_bits = if rng.one_in(6) {
                !(1u64 << ((rng.next() >> 8) & 3))
            } else {
                u64::MAX
            };
            let group_index = match (rng.next() >> 8) & 15 {
                0 => -1,
                1 => -2,
                2 => 1,
                _ => 0,
            };
            filters.push(PairFilter {
                category_bits,
                mask_bits,
                group_index,
            });
            // Every 17th proxy shares its neighbor's body, so same-body pairs are skipped.
            owners.push(if i % 17 == 16 { i as u32 - 1 } else { i as u32 });
        }
        Self {
            rng,
            bodies,
            filters,
            owners,
        }
    }

    fn create(&self, bp: &mut BroadPhasePairs, id: u32) {
        if let Some(body) = self.bodies[id as usize] {
            let r = bp.create_proxy(
                id,
                body.fat,
                body.kind,
                self.filters[id as usize],
                self.owners[id as usize],
            );
            assert_eq!(r, Ok(()));
        }
    }

    /// Advance the bodies one step and apply the changes to `bp` in `order`. Bodies change in id order,
    /// so the scene is the same whatever `order` is.
    fn advance(&mut self, bp: &mut BroadPhasePairs, order: &[u32], ended: &mut Vec<u64>) {
        let mut moved = vec![false; self.bodies.len()];
        let mut destroyed = vec![false; self.bodies.len()];
        let mut created = vec![false; self.bodies.len()];
        for (id, slot) in self.bodies.iter_mut().enumerate() {
            match slot {
                Some(body) => {
                    if self.rng.one_in(2500) {
                        *slot = None;
                        destroyed[id] = true;
                        continue;
                    }
                    moved[id] = match body.kind {
                        ProxyKind::Dynamic => {
                            self.rng.one_in(3) && body.step(&mut self.rng, SCENE_WORLD, 0.15, 200)
                        }
                        ProxyKind::Kinematic => body.step(&mut self.rng, SCENE_WORLD, 0.05, 100_000),
                        ProxyKind::Static => {
                            self.rng.one_in(1500) && body.step(&mut self.rng, SCENE_WORLD, 0.0, 1)
                        }
                    };
                }
                None => {
                    if self.rng.one_in(40) {
                        let kind = random_kind(&mut self.rng);
                        *slot = Some(Body::random(&mut self.rng, SCENE_WORLD, kind));
                        created[id] = true;
                    }
                }
            }
        }
        let start = ended.len();
        for &id in order {
            let i = id as usize;
            if destroyed[i] {
                assert_eq!(bp.destroy_proxy(id, ended), Ok(()));
            } else if created[i] {
                self.create(bp, id);
            } else if moved[i] {
                let fat = self.bodies[i].map(|b| b.fat).expect("moved body exists");
                assert_eq!(bp.move_proxy(id, fat), Ok(()));
            }
        }
        // Destroys in a different order end the same pairs; the step reports them sorted.
        ended[start..].sort_unstable();
    }
}

/// Run `steps` steps; `hook(step, bp)` runs after each step's changes and before the pair update.
fn run_scene(
    seed: u32,
    count: usize,
    steps: u32,
    insert_order: &[u32],
    move_order: &[u32],
    mut hook: impl FnMut(u32, BroadPhasePairs) -> BroadPhasePairs,
) -> (Vec<StepEvents>, u64) {
    let mut scene = Scene::new(seed, count);
    let mut bp = BroadPhasePairs::new();
    for &id in insert_order {
        scene.create(&mut bp, id);
    }
    let mut log = Vec::with_capacity(steps as usize);
    for step in 0..steps {
        let mut events = StepEvents::default();
        if step > 0 {
            scene.advance(&mut bp, move_order, &mut events.ended);
        }
        bp = hook(step, bp);
        bp.update_pairs(&mut events.begun);
        let mut disjoint = Vec::new();
        bp.end_disjoint_pairs(&mut disjoint);
        events.ended.extend(disjoint);
        log.push(events);
    }
    for kind in [ProxyKind::Static, ProxyKind::Kinematic, ProxyKind::Dynamic] {
        assert_eq!(bp.tree(kind).validate(), Ok(()));
    }
    (log, bp.state_hash())
}

fn round_trip(bp: &BroadPhasePairs) -> BroadPhasePairs {
    let bytes = to_bytes(bp).expect("broadphase saves");
    from_bytes(&bytes, DetReadLimits::DEFAULT).expect("broadphase loads")
}

#[test]
fn pair_sequence_is_layout_independent() {
    const SEED: u32 = 0x1a70_0042;
    const COUNT: usize = 300;
    let ascending: Vec<u32> = (0..COUNT as u32).collect();
    let (baseline, hash) = run_scene(SEED, COUNT, 1000, &ascending, &ascending, |_, bp| bp);
    let begun: usize = baseline.iter().map(|e| e.begun.len()).sum();
    let ended: usize = baseline.iter().map(|e| e.ended.len()).sum();
    assert!(
        begun > 2000 && ended > 1000,
        "scene too quiet: {begun} begun, {ended} ended"
    );

    let mut rng = Lcg(0xdead_0007);
    for variant in 0..20 {
        let insert = rng.permutation(COUNT);
        let moves = rng.permutation(COUNT);
        let (log, h) = run_scene(SEED, COUNT, 1000, &insert, &moves, |_, bp| bp);
        for (step, (a, b)) in baseline.iter().zip(&log).enumerate() {
            assert_eq!(a, b, "insertion order {variant} differs at step {step}");
        }
        assert_eq!(h, hash, "insertion order {variant} final state hash");
    }

    // A full rebuild of every tree (through a state round trip, mid-step with marks pending) and a
    // static rebuild change the layout, never the pairs.
    let (log, h) = run_scene(SEED, COUNT, 1000, &ascending, &ascending, |step, mut bp| {
        if step == 250 {
            bp.rebuild_static_tree();
        }
        if step == 500 { round_trip(&bp) } else { bp }
    });
    assert_eq!(log, baseline, "rebuilt run differs");
    assert_eq!(h, hash);
}

#[test]
fn restore_continues_like_the_straight_run() {
    const SEED: u32 = 0x7e57_0500;
    const COUNT: usize = 300;
    let order: Vec<u32> = (0..COUNT as u32).collect();
    let (straight, hash) = run_scene(SEED, COUNT, 1500, &order, &order, |_, bp| bp);

    // Save at step 500 (after the step's moves, so marks are pending), drop everything, restore into
    // a fresh broadphase and continue.
    let (restored, h) = run_scene(SEED, COUNT, 1500, &order, &order, |step, bp| {
        if step != 500 {
            return bp;
        }
        let bytes = to_bytes(&bp).expect("broadphase saves");
        let saved_hash = bp.state_hash();
        drop(bp);
        let fresh: BroadPhasePairs = from_bytes(&bytes, DetReadLimits::DEFAULT).expect("broadphase loads");
        assert_eq!(fresh.state_hash(), saved_hash, "restored state hash");
        fresh
    });
    assert_eq!(restored.len(), straight.len());
    for (step, (a, b)) in straight.iter().zip(&restored).enumerate() {
        assert_eq!(a, b, "restored run differs at step {step}");
    }
    assert_eq!(h, hash);
}

#[test]
fn restore_rejects_bad_pairs() {
    let order: Vec<u32> = (0..50).collect();
    let mut scene = Scene::new(3, 50);
    let mut bp = BroadPhasePairs::new();
    for &id in &order {
        scene.create(&mut bp, id);
    }
    let mut begun = Vec::new();
    bp.update_pairs(&mut begun);
    let mut ended = Vec::new();
    scene.advance(&mut bp, &order, &mut ended);
    let bytes = to_bytes(&bp).expect("broadphase saves");
    // Truncated input is an error, never a panic.
    for cut in [1, bytes.len() / 2, bytes.len() - 1] {
        assert!(from_bytes::<BroadPhasePairs>(&bytes[..cut], DetReadLimits::DEFAULT).is_err());
    }
}

/// One proxy as `BroadPhasePairs` saves it: what the record table holds besides the derived tree leaf.
struct SavedProxy {
    kind: ProxyKind,
    fat: Aabb,
    filter: PairFilter,
    body: u32,
    pending: bool,
}

/// The body of a saved broadphase with the record table `records` (by id) and the pair set `keys`, in
/// the layout `BroadPhasePairs::save` writes. A test builds it so it can damage one part alone.
fn saved_body(records: &[Option<SavedProxy>], keys: &[u64]) -> Vec<u8> {
    let mut w = DetWriter::new();
    w.seq(records, |w, record| match record {
        None => w.bool(false),
        Some(p) => {
            w.bool(true);
            w.u8(p.kind as u8);
            w.f32(p.fat.lower.x);
            w.f32(p.fat.lower.y);
            w.f32(p.fat.lower.z);
            w.f32(p.fat.upper.x);
            w.f32(p.fat.upper.y);
            w.f32(p.fat.upper.z);
            w.u64(p.filter.category_bits);
            w.u64(p.filter.mask_bits);
            w.i32(p.filter.group_index);
            w.u32(p.body);
            w.bool(p.pending);
        }
    });
    w.length(keys.len());
    for &key in keys {
        w.u64(key);
    }
    w.into_bytes().expect("the writer records no error")
}

/// A row of boxes one unit apart (half-width 0.6, so neighbors overlap and no others do): ids 0 to 6
/// with the kinds dynamic, static, kinematic, dynamic, static, dynamic, dynamic; 7 was created,
/// paired with 6 and destroyed, so it is a hole in the record table; 8 is a lone kinematic box far
/// away. Every mark is cleared and the pairs are (0,1), (2,3), (3,4), (4,5) and (5,6).
fn restore_row() -> (BroadPhasePairs, Vec<Option<SavedProxy>>, Vec<u64>) {
    let kinds = [
        ProxyKind::Dynamic,
        ProxyKind::Static,
        ProxyKind::Kinematic,
        ProxyKind::Dynamic,
        ProxyKind::Static,
        ProxyKind::Dynamic,
        ProxyKind::Dynamic,
    ];
    let row = |id: u32, kind: ProxyKind| SavedProxy {
        kind,
        fat: cube(Vec3::new(id as f32, 0.0, 0.0), 0.6),
        filter: PairFilter::DEFAULT,
        body: id,
        pending: false,
    };
    let mut bp = BroadPhasePairs::new();
    let mut records = Vec::new();
    for (id, &kind) in kinds.iter().enumerate() {
        let id = id as u32;
        let saved = row(id, kind);
        assert_eq!(
            bp.create_proxy(id, saved.fat, kind, PairFilter::DEFAULT, id),
            Ok(())
        );
        records.push(Some(saved));
    }
    // 7 pairs with 6 while it lives; its destroy ends that pair.
    let seven = row(7, ProxyKind::Dynamic);
    assert_eq!(
        bp.create_proxy(7, seven.fat, seven.kind, PairFilter::DEFAULT, 7),
        Ok(())
    );
    let mut begun = Vec::new();
    bp.update_pairs(&mut begun);
    assert_eq!(begun.len(), 6, "the row and proxy 7");
    let mut ended = Vec::new();
    assert_eq!(bp.destroy_proxy(7, &mut ended), Ok(()));
    assert_eq!(ended, [pair_key(6, 7)]);
    records.push(None);
    let eight = row(8, ProxyKind::Kinematic);
    assert_eq!(
        bp.create_proxy(8, eight.fat, eight.kind, PairFilter::DEFAULT, 8),
        Ok(())
    );
    begun.clear();
    bp.update_pairs(&mut begun);
    assert!(begun.is_empty(), "proxy 8 is alone");
    records.push(Some(eight));
    let keys: Vec<u64> = bp.pairs().collect();
    assert_eq!(keys.len(), 5, "the row's pairs");
    (bp, records, keys)
}

/// The body [`saved_body`] builds for the row is byte for byte what the broadphase saves, and it loads
/// back to the same state: so the damage in a refusal test is the only difference from a valid body.
fn assert_same_as_saved(bp: &BroadPhasePairs, records: &[Option<SavedProxy>], keys: &[u64]) -> Vec<u8> {
    let built = saved_body(records, keys);
    assert_eq!(
        built,
        to_bytes(bp).expect("broadphase saves"),
        "saved_body does not write the layout of BroadPhasePairs::save"
    );
    let loaded: BroadPhasePairs = from_bytes(&built, DetReadLimits::DEFAULT).expect("the built body loads");
    assert_eq!(
        loaded.state_hash(),
        bp.state_hash(),
        "the built body is another state"
    );
    built
}

/// `bytes` must be refused as a `bad_value` whose detail is `expected`.
fn assert_refused(bytes: &[u8], expected: &str) {
    match from_bytes::<BroadPhasePairs>(bytes, DetReadLimits::DEFAULT) {
        Err(DetStateError::BadValue { detail }) => assert_eq!(detail, expected),
        Err(other) => panic!("expected bad_value {expected:?}, got {other:?}"),
        Ok(loaded) => panic!(
            "the damaged pair set loaded with {} pairs; expected bad_value {expected:?}",
            loaded.pair_count()
        ),
    }
}

#[test]
fn restore_rejects_pair_keys_out_of_order() {
    let (bp, records, keys) = restore_row();
    let valid = assert_same_as_saved(&bp, &records, &keys);
    assert_eq!(keys.len(), 5, "the damage needs at least two keys");

    let mut swapped = keys.clone();
    swapped.swap(0, 1);
    let mut duplicated = keys.clone();
    duplicated[3] = duplicated[2];
    let mut reversed = keys.clone();
    reversed.reverse();
    let mut appended = keys.clone();
    appended.push(keys[0]);
    for damaged in [swapped, duplicated, reversed, appended] {
        let bytes = saved_body(&records, &damaged);
        assert_ne!(bytes, valid, "the damage changed nothing");
        assert_refused(&bytes, "pair keys out of order");
    }
}

#[test]
fn restore_rejects_a_pair_naming_a_missing_proxy() {
    let (bp, records, keys) = restore_row();
    let valid = assert_same_as_saved(&bp, &records, &keys);
    // 7 is a hole in the record table; 9 and `u32::MAX` lie beyond it. The keys stay in order, so
    // the order check passes and the missing member is what refuses the set.
    for missing in [7u32, 9, u32::MAX] {
        let mut damaged = keys.clone();
        damaged.push(pair_key(5, missing));
        let bytes = saved_body(&records, &damaged);
        assert_ne!(bytes, valid, "the damage changed nothing");
        assert_refused(&bytes, "pair names a missing proxy");
    }
}

#[test]
fn restore_rejects_a_pair_without_a_dynamic_member() {
    let (bp, records, keys) = restore_row();
    let valid = assert_same_as_saved(&bp, &records, &keys);
    // Static with static, kinematic with kinematic, and one proxy with itself: every member is live.
    for (a, b) in [(1u32, 4u32), (2, 8), (3, 3)] {
        let mut damaged = keys.clone();
        damaged.push(pair_key(a, b));
        damaged.sort_unstable();
        let bytes = saved_body(&records, &damaged);
        assert_ne!(bytes, valid, "the damage changed nothing");
        assert_refused(&bytes, "pair is not a dynamic pair");
    }
}

#[test]
fn incremental_tree_quality_stays_near_a_fresh_build() {
    const WORLD: f32 = 20.0;
    let mut rng = Lcg(0x0a7e_a000);
    let mut bodies: Vec<Body> = (0..1000)
        .map(|_| Body::random(&mut rng, WORLD, ProxyKind::Dynamic))
        .collect();
    let mut bp = BroadPhasePairs::new();
    for (id, body) in bodies.iter().enumerate() {
        assert_eq!(
            bp.create_proxy(
                id as u32,
                body.fat,
                ProxyKind::Dynamic,
                PairFilter::DEFAULT,
                id as u32
            ),
            Ok(())
        );
    }
    let mut events = Vec::new();
    bp.update_pairs(&mut events);
    let initial = bp.tree(ProxyKind::Dynamic).area_ratio();
    for _ in 0..10_000 {
        for (id, body) in bodies.iter_mut().enumerate() {
            if rng.one_in(4) && body.step(&mut rng, WORLD, 0.3, 500) {
                assert_eq!(bp.move_proxy(id as u32, body.fat), Ok(()));
            }
        }
        events.clear();
        bp.update_pairs(&mut events);
        events.clear();
        bp.end_disjoint_pairs(&mut events);
    }
    let incremental = bp.tree(ProxyKind::Dynamic).area_ratio();
    let mut fresh_tree = bp.tree(ProxyKind::Dynamic).clone();
    fresh_tree.rebuild(true);
    let fresh = fresh_tree.area_ratio();
    eprintln!(
        "TREE QUALITY: initial {initial:.3}, after 10k steps {incremental:.3}, fresh rebuild {fresh:.3}"
    );
    assert!(
        incremental <= fresh * 1.2,
        "area ratio {incremental} vs fresh {fresh}"
    );
    assert_eq!(fresh_tree.validate(), Ok(()));
}

/// The locked digest of [`golden_events`]: begun and ended keys of every step, mixed in order.
const PAIR_SEQUENCE_GOLDEN: u64 = 0xf53d_9b10_31c3_3e4b;

fn golden_events() -> (u64, usize) {
    let order: Vec<u32> = (0..400).collect();
    let (log, hash) = run_scene(0x601d_e000, 400, 1000, &order, &order, |_, bp| bp);
    let mut mix = Mix::new(u64::from_le_bytes(*b"RGBPGOLD"));
    let mut events = 0;
    for step in &log {
        mix.u64(step.begun.len() as u64);
        for &key in &step.begun {
            mix.u64(key);
        }
        mix.u64(step.ended.len() as u64);
        for &key in &step.ended {
            mix.u64(key);
        }
        events += step.begun.len() + step.ended.len();
    }
    mix.u64(hash);
    (mix.finish(), events)
}

#[test]
fn pair_sequence_golden() {
    let (digest, events) = golden_events();
    assert!(events > 3000, "golden scene too quiet: {events} events");
    assert_eq!(
        digest, PAIR_SEQUENCE_GOLDEN,
        "pair sequence golden moved: got {digest:#018x}"
    );
}

#[test]
fn pair_keys_round_trip() {
    for (a, b) in [(0u32, 1u32), (7, 3), (u32::MAX - 1, u32::MAX)] {
        let key = regia_phys_core::pairs::pair_key(a, b);
        let (lo, hi) = pair_ids(key);
        assert_eq!((lo, hi), (a.min(b), a.max(b)));
    }
}

/// Nineteen boxes one unit apart (half-width 0.6, so neighbors overlap and no others do), each with a
/// kind, a body and a filter chosen so that every rule has neighbors with one known outcome. The set
/// is compared with that list and with the brute-force reference after creates, moves, a destroy and a
/// re-create with another kind, and a state round trip.
#[test]
fn pair_rules_match_the_written_rules() {
    use ProxyKind::{Dynamic, Kinematic, Static};
    const ALL: u64 = u64::MAX;
    let filter = |category_bits: u64, mask_bits: u64, group_index: i32| PairFilter {
        category_bits,
        mask_bits,
        group_index,
    };
    // (kind, body, filter) by id.
    let specs: [(ProxyKind, u32, PairFilter); 19] = [
        (Dynamic, 0, PairFilter::DEFAULT),
        (Static, 1, PairFilter::DEFAULT),
        (Kinematic, 2, PairFilter::DEFAULT),
        (Dynamic, 3, PairFilter::DEFAULT),
        (Kinematic, 4, PairFilter::DEFAULT),
        (Kinematic, 5, filter(2, ALL, 0)),
        (Dynamic, 6, filter(1, 4, 0)),
        (Dynamic, 7, filter(4, ALL, 0)),
        (Dynamic, 8, filter(8, 8, 0)),
        (Dynamic, 9, filter(1, ALL, -1)),
        (Dynamic, 10, filter(1, ALL, -1)),
        (Dynamic, 11, filter(1, 1, 1)),
        (Dynamic, 12, filter(8, 8, 1)),
        (Dynamic, 13, PairFilter::DEFAULT),
        (Dynamic, 13, PairFilter::DEFAULT),
        (Dynamic, 15, PairFilter::DEFAULT),
        (Static, 16, PairFilter::DEFAULT),
        (Static, 17, PairFilter::DEFAULT),
        (Dynamic, 18, PairFilter::DEFAULT),
    ];
    // Every pair of neighbors, with the rule that refuses it (`None` for a pair of the set).
    let neighbors: [(u32, u32, Option<Refusal>); 18] = [
        (0, 1, None),
        (1, 2, Some(Refusal::NoDynamic)),
        (2, 3, None),
        (3, 4, None),
        (4, 5, Some(Refusal::NoDynamic)),
        // 6's mask (4) does not reach 5's category (2), although 5's mask reaches 6's.
        (5, 6, Some(Refusal::Filter)),
        // Categories 1 and 4: each mask reaches the other's category.
        (6, 7, None),
        // 8's mask (8) does not reach 7's category (4).
        (7, 8, Some(Refusal::Filter)),
        (8, 9, Some(Refusal::Filter)),
        // The same negative group never collides.
        (9, 10, Some(Refusal::Filter)),
        // Groups -1 and 1 differ, so the bits decide, and they collide.
        (10, 11, None),
        // The same positive group always collides, although 11's mask (1) does not reach 12's
        // category (8).
        (11, 12, None),
        (12, 13, Some(Refusal::Filter)),
        (13, 14, Some(Refusal::SameBody)),
        (14, 15, None),
        (15, 16, None),
        (16, 17, Some(Refusal::NoDynamic)),
        (17, 18, None),
    ];
    let expected: Vec<(u32, u32)> = neighbors
        .iter()
        .filter_map(|&(a, b, why)| why.is_none().then_some((a, b)))
        .collect();
    let refused: Vec<((u32, u32), Refusal)> = neighbors
        .iter()
        .filter_map(|&(a, b, why)| why.map(|why| ((a, b), why)))
        .collect();
    assert_eq!(expected.len(), 9, "every pair kind is in the list");
    assert_eq!(
        refused
            .iter()
            .filter(|(_, why)| *why == Refusal::NoDynamic)
            .count(),
        3
    );
    assert_eq!(
        refused.iter().filter(|(_, why)| *why == Refusal::Filter).count(),
        5
    );
    assert_eq!(
        refused
            .iter()
            .filter(|(_, why)| *why == Refusal::SameBody)
            .count(),
        1
    );

    // Created in a scrambled order, so the trees are not built in id order.
    let mut bp = BroadPhasePairs::new();
    let mut bodies = vec![0u32; specs.len()];
    for id in Lcg(0x2a1e_0019).permutation(specs.len()) {
        let (kind, body, filter) = specs[id as usize];
        bodies[id as usize] = body;
        assert_eq!(
            bp.create_proxy(id, cube(Vec3::new(id as f32, 0.0, 0.0), 0.6), kind, filter, body),
            Ok(())
        );
    }
    let set = step_and_check(&mut bp, &bodies, &[], &expected, &refused, "the row created");

    // The kinematic 2 leaves. The static 16 moves between the dynamic 3 and the kinematic 4, so it
    // now overlaps 3 (a pair) and 4 (no dynamic member).
    assert_eq!(bp.move_proxy(2, cube(Vec3::new(200.0, 0.0, 0.0), 0.6)), Ok(()));
    assert_eq!(bp.move_proxy(16, cube(Vec3::new(3.5, 0.0, 0.0), 0.6)), Ok(()));
    let expected: &[(u32, u32)] = &[
        (0, 1),
        (3, 4),
        (3, 16),
        (6, 7),
        (10, 11),
        (11, 12),
        (14, 15),
        (17, 18),
    ];
    let refused: &[((u32, u32), Refusal)] = &[
        ((4, 5), Refusal::NoDynamic),
        ((4, 16), Refusal::NoDynamic),
        ((5, 6), Refusal::Filter),
        ((7, 8), Refusal::Filter),
        ((8, 9), Refusal::Filter),
        ((9, 10), Refusal::Filter),
        ((12, 13), Refusal::Filter),
        ((13, 14), Refusal::SameBody),
    ];
    let set = step_and_check(&mut bp, &bodies, &set, expected, refused, "after the moves");

    // 3 is destroyed and comes back as a static box: its two pairs end with the destroy, and it
    // pairs with nothing.
    let mut ended = Vec::new();
    assert_eq!(bp.destroy_proxy(3, &mut ended), Ok(()));
    assert_eq!(ended, [pair_key(3, 4), pair_key(3, 16)]);
    let after_destroy: Vec<u64> = set.iter().copied().filter(|k| !ended.contains(k)).collect();
    assert_eq!(
        bp.create_proxy(
            3,
            cube(Vec3::new(3.0, 0.0, 0.0), 0.6),
            Static,
            PairFilter::DEFAULT,
            3
        ),
        Ok(())
    );
    let expected: &[(u32, u32)] = &[(0, 1), (6, 7), (10, 11), (11, 12), (14, 15), (17, 18)];
    let refused: Vec<((u32, u32), Refusal)> = Vec::from([
        ((3, 4), Refusal::NoDynamic),
        ((3, 16), Refusal::NoDynamic),
        ((4, 5), Refusal::NoDynamic),
        ((4, 16), Refusal::NoDynamic),
        ((5, 6), Refusal::Filter),
        ((7, 8), Refusal::Filter),
        ((8, 9), Refusal::Filter),
        ((9, 10), Refusal::Filter),
        ((12, 13), Refusal::Filter),
        ((13, 14), Refusal::SameBody),
    ]);
    let set = step_and_check(
        &mut bp,
        &bodies,
        &after_destroy,
        expected,
        &refused,
        "after 3 came back static",
    );

    // The kinematic 2 returns on top of 0 and 1: a kinematic-dynamic pair begins, and 2 with the
    // static 1 is one more pair without a dynamic member.
    assert_eq!(bp.move_proxy(2, cube(Vec3::new(0.5, 0.0, 0.0), 0.6)), Ok(()));
    let expected: &[(u32, u32)] = &[(0, 1), (0, 2), (6, 7), (10, 11), (11, 12), (14, 15), (17, 18)];
    let mut refused2 = refused.clone();
    refused2.insert(0, ((1, 2), Refusal::NoDynamic));
    let set = step_and_check(&mut bp, &bodies, &set, expected, &refused2, "after 2 came back");

    // A state round trip keeps the set, and the restored broadphase reports no change.
    let mut restored = round_trip(&bp);
    assert_eq!(restored.state_hash(), bp.state_hash());
    let again = step_and_check(
        &mut restored,
        &bodies,
        &set,
        expected,
        &refused2,
        "after the round trip",
    );
    assert_eq!(again, set);
}

/// After every step's `update_pairs` and `end_disjoint_pairs`, the pair set is exactly what a loop over
/// every proxy pair computes from `fat_aabb`, `kind`, `filter` and the body each proxy was created
/// with: kinematic-dynamic pairs are found whatever the layout, pairs without a dynamic member are
/// not, and the filter and same-body rules hold.
#[test]
fn pair_set_matches_brute_force() {
    const SEED: u32 = 0x5a1e_0009;
    const COUNT: usize = 240;
    const STEPS: u32 = 600;
    let mut scene = Scene::new(SEED, COUNT);
    let mut bp = BroadPhasePairs::new();
    let mut rng = Lcg(0x51a7_0003);
    let insert = rng.permutation(COUNT);
    let moves = rng.permutation(COUNT);
    for &id in &insert {
        scene.create(&mut bp, id);
    }
    // The pairs, then the refused overlapping pairs by rule.
    let mut totals = [0usize; 4];
    let mut kinematic_pairs = 0usize;
    let (mut begun, mut ended) = (Vec::new(), Vec::new());
    for step in 0..STEPS {
        if step > 0 {
            scene.advance(&mut bp, &moves, &mut ended);
        }
        bp.update_pairs(&mut begun);
        bp.end_disjoint_pairs(&mut ended);
        let got: Vec<u64> = bp.pairs().collect();
        let (want, refused) = reference_pairs(&bp, &scene.owners);
        assert_eq!(got, want, "step {step}");
        assert_eq!(bp.pair_count(), want.len(), "step {step}");
        totals[0] += want.len();
        for (_, why) in refused {
            totals[why.slot()] += 1;
        }
        kinematic_pairs += want
            .iter()
            .filter(|&&key| {
                let (a, b) = pair_ids(key);
                bp.kind(a) == Some(ProxyKind::Kinematic) || bp.kind(b) == Some(ProxyKind::Kinematic)
            })
            .count();
        begun.clear();
        ended.clear();
    }
    eprintln!(
        "PAIR SET: over {STEPS} steps {} pairs, refused {} without a dynamic member, {} by the filter, \
         {} of one body; {} pairs had a kinematic member",
        totals[0], totals[1], totals[2], totals[3], kinematic_pairs
    );
    // The scene must exercise every rule, or the comparison proves nothing.
    assert!(totals[0] > 20_000, "too few pairs: {}", totals[0]);
    assert!(
        totals[1] > 5_000,
        "too few pairs without a dynamic member: {}",
        totals[1]
    );
    assert!(totals[2] > 2_500, "too few filter refusals: {}", totals[2]);
    assert!(totals[3] > 40, "too few same-body refusals: {}", totals[3]);
    assert!(
        kinematic_pairs > 3_500,
        "too few kinematic pairs: {kinematic_pairs}"
    );
}

/// `create_proxy` refuses an id above `MAX_PROXY_ID` with `ProxyError::IdTooLarge` and changes nothing:
/// no proxy, no pending mark, no pair at the next update. `u32::MAX` is an error, never an allocation.
#[test]
fn create_proxy_refuses_ids_above_the_limit() {
    let mut bp = BroadPhasePairs::new();
    let box_at = |x: f32| cube(Vec3::new(x, 0.0, 0.0), 0.6);
    // Ascending, so the smallest refused id comes first.
    for id in [MAX_PROXY_ID + 1, 1 << 31, u32::MAX] {
        assert_eq!(
            bp.create_proxy(id, box_at(0.0), ProxyKind::Dynamic, PairFilter::DEFAULT, id),
            Err(ProxyError::IdTooLarge(id)),
            "id {id}"
        );
        assert_eq!(bp.proxy_count(), 0, "id {id}");
        assert_eq!(bp.fat_aabb(id), None, "id {id}");
        assert_eq!(bp.kind(id), None, "id {id}");
        assert_eq!(bp.filter(id), None, "id {id}");
    }
    let (mut begun, mut ended) = (Vec::new(), Vec::new());
    bp.update_pairs(&mut begun);
    bp.end_disjoint_pairs(&mut ended);
    assert!(
        begun.is_empty() && ended.is_empty(),
        "a refused id left a pending mark"
    );
    assert_eq!(
        ProxyError::IdTooLarge(u32::MAX).to_string(),
        format!(
            "broadphase proxy id {} is above the limit {MAX_PROXY_ID}",
            u32::MAX
        )
    );

    // The range below the limit works as before: any order, and a live id is still `IdInUse`.
    assert_eq!(
        bp.create_proxy(1, box_at(1.0), ProxyKind::Dynamic, PairFilter::DEFAULT, 1),
        Ok(())
    );
    assert_eq!(
        bp.create_proxy(0, box_at(0.0), ProxyKind::Static, PairFilter::DEFAULT, 0),
        Ok(())
    );
    assert_eq!(
        bp.create_proxy(0, box_at(0.0), ProxyKind::Static, PairFilter::DEFAULT, 0),
        Err(ProxyError::IdInUse(0))
    );
    bp.update_pairs(&mut begun);
    assert_eq!(begun, [pair_key(0, 1)]);
    assert_eq!(bp.proxy_count(), 2);
}

/// Timings for `docs/perf-log.md`; no pass bar. Run with
/// `cargo test --release -p regia_phys_core --test broadphase_tree -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark: prints timings for docs/perf-log.md"]
#[expect(
    clippy::disallowed_methods,
    reason = "a benchmark measures the host clock; it is not sim input"
)]
fn bench_broadphase() {
    use std::time::Instant;
    const WORLD: f32 = 60.0;
    const N: usize = 20_000;
    const STEPS: u32 = 60;
    for moving_one_in in [50u32, 1] {
        let mut rng = Lcg(0xbe_0c40);
        let mut bodies: Vec<Body> = (0..N)
            .map(|i| {
                let kind = if i % 10 == 0 {
                    ProxyKind::Static
                } else {
                    ProxyKind::Dynamic
                };
                let mut b = Body::random(&mut rng, WORLD, kind);
                b.awake = true;
                b
            })
            .collect();
        let mut proxies: Vec<Proxy> = bodies.iter().map(Body::proxy).collect();
        let mut tree = TreeBroadPhase::new();
        let mut sweep = SweepX::default();
        let mut out = Vec::new();
        tree.find_pairs(&proxies, &mut out);
        let (mut t_tree, mut t_sweep) = (0.0f64, 0.0f64);
        let mut pairs = 0;
        for _ in 0..STEPS {
            for body in &mut bodies {
                if body.kind == ProxyKind::Dynamic && rng.one_in(moving_one_in) {
                    // Force a fat-box change so "moving" means "re-pairs this step".
                    body.step(&mut rng, WORLD, 0.5, 1_000_000);
                    body.fat = body.tight().inflate(body.margin());
                }
            }
            proxies.clear();
            proxies.extend(bodies.iter().map(Body::proxy));
            let t = Instant::now();
            tree.find_pairs(&proxies, &mut out);
            t_tree += t.elapsed().as_secs_f64();
            pairs = out.len();
            let t = Instant::now();
            sweep.find_pairs(&proxies, &mut out);
            t_sweep += t.elapsed().as_secs_f64();
            assert_eq!(out.len(), pairs);
        }
        let pct = 100 / moving_one_in;
        eprintln!(
            "BENCH pair update {N} boxes {pct}% moving: tree adapter {:.3} ms/step, SweepX {:.3} ms/step, {pairs} pairs",
            t_tree * 1e3 / STEPS as f64,
            t_sweep * 1e3 / STEPS as f64
        );

        if moving_one_in == 50 {
            let bp = tree.inner();
            let boxes = FatBoxes(bp);
            let filter = QueryFilter::DEFAULT;
            let mut hits = 0u32;
            let t = Instant::now();
            const RAYS: u32 = 10_000;
            for _ in 0..RAYS {
                let origin = rng.vec(-WORLD, WORLD);
                let translation = rng.vec(-30.0, 30.0);
                if world::cast_ray_closest(bp, &boxes, origin, translation, filter).is_some() {
                    hits += 1;
                }
            }
            let ray_us = t.elapsed().as_secs_f64() * 1e6 / RAYS as f64;
            let t = Instant::now();
            let mut found = 0usize;
            let mut ids = Vec::new();
            for _ in 0..RAYS {
                let c = rng.vec(-WORLD, WORLD);
                let e = rng.vec(0.5, 3.0);
                ids.clear();
                let aabb = Aabb {
                    lower: c - e,
                    upper: c + e,
                };
                world::overlap_aabb(bp, aabb, filter, &mut ids);
                found += ids.len();
            }
            let box_us = t.elapsed().as_secs_f64() * 1e6 / RAYS as f64;
            eprintln!(
                "BENCH queries {N} boxes: ray closest {ray_us:.2} us/ray ({hits} of {RAYS} hit), \
                 box overlap {box_us:.2} us/query ({found} ids)"
            );
        }
    }
}

/// The bench's shapes: each proxy's fat box is its shape, so the ray query measures the tree walk plus
/// a slab test per reached leaf.
struct FatBoxes<'a>(&'a BroadPhasePairs);

impl ShapeLookup for FatBoxes<'_> {
    fn ray_cast(&self, id: u32, origin: Vec3, translation: Vec3, max_fraction: f32) -> Option<ShapeHit> {
        let b = self.0.fat_aabb(id)?;
        let (mut t0, mut t1) = (0.0f32, max_fraction);
        for (o, d, lo, hi) in [
            (origin.x, translation.x, b.lower.x, b.upper.x),
            (origin.y, translation.y, b.lower.y, b.upper.y),
            (origin.z, translation.z, b.lower.z, b.upper.z),
        ] {
            if d == 0.0 {
                if o < lo || o > hi {
                    return None;
                }
                continue;
            }
            let (a, c) = ((lo - o) / d, (hi - o) / d);
            t0 = det_max(t0, det_min(a, c));
            t1 = det_min(t1, det_max(a, c));
        }
        (t0 <= t1).then(|| ShapeHit {
            fraction: t0,
            point: origin + t0 * translation,
            normal: Vec3::ZERO,
        })
    }

    fn shape_cast(&self, _: u32, _: &ShapeCastInput<'_>) -> Option<ShapeHit> {
        None
    }

    fn overlap(&self, _: u32, _: &QueryShape<'_>) -> bool {
        false
    }

    fn closest_point(&self, _: u32, _: Vec3) -> Option<(Vec3, f32)> {
        None
    }

    fn collide_mover(&self, _: u32, _: &Capsule, _: &mut Vec<MoverPlane>) {}
}
