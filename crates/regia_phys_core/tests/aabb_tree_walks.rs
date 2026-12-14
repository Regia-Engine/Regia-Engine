// SPDX-License-Identifier: MPL-2.0
//! The `AabbTree` walks against hand-built scenes (ADR-14235, spec 142 § 3.9):
//!
//! - `query`, `ray_cast` and `box_cast` end at the first callback that says so (`false`, or `0`), and
//!   the two casts hand every later callback the fraction clipped so far;
//! - `query_closest` returns what a loop over every proxy finds, visits only leaves strictly nearer
//!   than the bound at that moment, and applies the category mask;
//! - `enlarge_proxy` grows the ancestors up to the root or up to one that already holds the new box,
//!   flags the path to the root, and leaves a query in the new region finding the proxy before any
//!   refit.

use regia_phys_core::aabb_tree::{AabbTree, BoxCastInput, RayCastInput};
use regia_phys_core::float::{det_clamp, det_min};
use regia_phys_core::linalg::{Aabb, Vec3};

/// A 32-bit LCG: the scenes must be identical on every target, so no host RNG.
#[derive(Clone, Copy, Debug)]
struct Lcg(u32);

impl Lcg {
    fn next(&mut self) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        self.0
    }

    fn unit(&mut self) -> f32 {
        (self.next() >> 8) as f32 / (1u32 << 24) as f32
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    fn vec(&mut self, lo: f32, hi: f32) -> Vec3 {
        Vec3::new(self.range(lo, hi), self.range(lo, hi), self.range(lo, hi))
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

/// 64 boxes in a row along x, box `k` spanning `[k, k + 1]` with the single category bit `k % 3`,
/// rebuilt once so the layout is the median partition.
fn row_tree() -> AabbTree {
    let mut t = AabbTree::new();
    for k in 0..64u64 {
        let id = t.create_proxy(
            cube(Vec3::new(k as f32 + 0.5, 0.0, 0.0), 0.5),
            1 << (k % 3),
            k,
            false,
        );
        assert_eq!(id, k as i32, "tree-local ids are dense");
    }
    assert_eq!(t.rebuild(true), 64);
    assert_eq!(t.validate(), Ok(()));
    t
}

/// The categories of the closest-point scene: one bit, the other bit, and both, so that an any-bit
/// mask over the first and third categories, an all-bits mask and the full mask each keep a different
/// third of the boxes.
const CLOSEST_CATEGORIES: [u64; 3] = [0b001, 0b010, 0b011];

fn closest_category(k: u64) -> u64 {
    CLOSEST_CATEGORIES[(k % 3) as usize]
}

/// Squared distance from `p` to the box (zero inside), the tree's own formula.
fn distance_sq(p: Vec3, b: Aabb) -> f32 {
    let q = Vec3::new(
        det_clamp(p.x, b.lower.x, b.upper.x),
        det_clamp(p.y, b.lower.y, b.upper.y),
        det_clamp(p.z, b.lower.z, b.upper.z),
    );
    (p - q).length_squared()
}

/// The category rule of every walk, written out: all mask bits, or any of them.
fn passes(category: u64, mask: u64, require_all: bool) -> bool {
    if require_all {
        category & mask == mask
    } else {
        category & mask != 0
    }
}

/// `query` ends at the first `false`: a callback that refuses every leaf is called once, and one that
/// accepts `n` leaves is called exactly `n + 1` times (`n` when the tree ran out first). Every leaf it
/// accepted is distinct.
#[test]
fn query_stops_when_the_callback_refuses() {
    let t = row_tree();
    let all = cube(Vec3::new(32.0, 0.0, 0.0), 32.5);
    for accept in [0usize, 1, 5, 63, 64] {
        let mut accepted = Vec::new();
        let mut calls = 0;
        t.query(all, u64::MAX, false, |_, user| {
            calls += 1;
            if accepted.len() < accept {
                accepted.push(user);
                true
            } else {
                false
            }
        });
        assert_eq!(calls, (accept + 1).min(64), "accepting {accept}");
        assert_eq!(accepted.len(), accept);
        accepted.sort_unstable();
        assert!(
            accepted.windows(2).all(|w| w[0] != w[1]),
            "a leaf was reported twice"
        );
        for &k in &accepted {
            assert!(all.overlaps(cube(Vec3::new(k as f32 + 0.5, 0.0, 0.0), 0.5)));
        }
    }

    // A query box that reaches nothing never calls back.
    t.query(cube(Vec3::new(500.0, 0.0, 0.0), 2.0), u64::MAX, false, |_, _| {
        panic!("a query away from every box reported a leaf")
    });
}

/// The mask decides which leaves a walk reports: any shared bit, or all mask bits with
/// `require_all_bits`.
#[test]
fn query_applies_the_category_mask() {
    let t = row_tree();
    let all = cube(Vec3::new(32.0, 0.0, 0.0), 32.5);
    let report = |mask: u64, require_all: bool| {
        let mut seen = Vec::new();
        t.query(all, mask, require_all, |_, user| {
            seen.push(user);
            true
        });
        seen.sort_unstable();
        seen
    };
    let want = |mask: u64, require_all: bool| -> Vec<u64> {
        (0..64)
            .filter(|&k| passes(1 << (k % 3), mask, require_all))
            .collect()
    };
    for (mask, require_all) in [
        (0b100, false),
        (0b011, false),
        (0b011, true),
        (0b111, true),
        (0b101, false),
        (u64::MAX, false),
        (0, false),
    ] {
        assert_eq!(
            report(mask, require_all),
            want(mask, require_all),
            "mask {mask:#b}"
        );
    }
    assert_eq!(report(0b100, false).len(), 21);
    assert_eq!(report(0b011, false).len(), 43);
    assert!(report(0b011, true).is_empty());
    assert!(report(0, false).is_empty());
}

/// `ray_cast` ends at the first callback that returns `0`. A returned fraction clips the segment:
/// every later callback sees the best fraction so far as `max_fraction`, and the boxes reported are
/// exactly those the final segment still reaches.
#[test]
fn ray_cast_stops_on_zero_and_clips_to_the_best_fraction() {
    let t = row_tree();
    let ray = RayCastInput {
        origin: Vec3::new(-1.0, 0.0, 0.0),
        translation: Vec3::new(200.0, 0.0, 0.0),
        max_fraction: 1.0,
    };
    // The ray enters box `k` where its near face is, x = k.
    let entry = |user: u64| (user as f32 + 1.0) / 200.0;

    let mut calls = 0;
    t.ray_cast(&ray, u64::MAX, false, |_, _, _| {
        calls += 1;
        0.0
    });
    assert_eq!(calls, 1, "a callback returning 0 ends the cast at once");

    let mut calls = 0;
    t.ray_cast(&ray, u64::MAX, false, |_, _, _| {
        calls += 1;
        if calls < 4 { -1.0 } else { 0.0 }
    });
    assert_eq!(calls, 4, "the cast went on after the callback returned 0");

    let mut seen: Vec<(u64, f32)> = Vec::new();
    t.ray_cast(&ray, u64::MAX, false, |input, _, user| {
        seen.push((user, input.max_fraction));
        entry(user)
    });
    check_clip(&seen, entry, "ray");

    // A miss is no clip: a callback that only ever returns -1 sees `max_fraction` stay at 1.
    let mut fractions = Vec::new();
    t.ray_cast(&ray, u64::MAX, false, |input, _, _| {
        fractions.push(input.max_fraction);
        -1.0
    });
    assert_eq!(fractions.len(), 64);
    assert!(fractions.iter().all(|&f| f == 1.0));
}

/// What a cast over the row must report when every callback returns its box's entry fraction: every
/// box the final segment still reaches, and every callback sees the best fraction so far. One leaf
/// beyond the clip can be reported: the walk tests both leaves of a sibling pair against the segment
/// before either callback runs, so the second leaf of the pair iteration that clipped the segment is
/// still reported. Such a leaf must directly follow the report that set the clip.
fn check_clip(seen: &[(u64, f32)], entry: impl Fn(u64) -> f32, what: &str) {
    let reported: Vec<u64> = seen.iter().map(|&(user, _)| user).collect();
    assert!(
        reported.windows(2).all(|w| w[0] != w[1]),
        "a box was reported twice: {reported:?}"
    );
    let best = reported
        .iter()
        .fold(1.0, |best, &user| det_min(best, entry(user)));
    assert_eq!(best, entry(0), "the nearest box on the {what} must be reported");
    for k in 0..64u64 {
        if entry(k) <= best {
            assert!(
                reported.contains(&k),
                "box {k} is inside the clip and was not reported"
            );
        }
    }
    let mut clip = 1.0f32;
    for (i, &(user, max_fraction)) in seen.iter().enumerate() {
        assert_eq!(max_fraction, clip, "callback for box {user}");
        if entry(user) > clip {
            let (previous, clip_before) = seen[i - 1];
            assert_eq!(
                clip,
                entry(previous),
                "box {user} is beyond the clip {clip} and the report before it did not set that clip"
            );
            assert!(
                entry(previous) < clip_before,
                "box {user} is beyond the clip and the report before it did not tighten it"
            );
        }
        clip = det_min(clip, entry(user));
    }
}

/// `box_cast` ends at the first callback that returns `0`, and clips like the ray cast (a returned
/// fraction counts only strictly below the current one).
#[test]
fn box_cast_stops_on_zero_and_clips_to_the_best_fraction() {
    let t = row_tree();
    let cast = BoxCastInput {
        aabb: cube(Vec3::new(-2.0, 0.0, 0.0), 0.5),
        translation: Vec3::new(200.0, 0.0, 0.0),
        max_fraction: 1.0,
    };
    // The swept box spans x in [-2.5, -1.5] at the start; its far face reaches box `k`'s near face
    // (x = k) at this fraction.
    let entry = |user: u64| (user as f32 + 1.5) / 200.0;

    let mut calls = 0;
    t.box_cast(&cast, u64::MAX, false, |_, _, _| {
        calls += 1;
        0.0
    });
    assert_eq!(calls, 1, "a callback returning 0 ends the cast at once");

    let mut calls = 0;
    t.box_cast(&cast, u64::MAX, false, |_, _, _| {
        calls += 1;
        if calls < 4 { -1.0 } else { 0.0 }
    });
    assert_eq!(calls, 4, "the cast went on after the callback returned 0");

    let mut seen: Vec<(u64, f32)> = Vec::new();
    t.box_cast(&cast, u64::MAX, false, |input, _, user| {
        seen.push((user, input.max_fraction));
        entry(user)
    });
    check_clip(&seen, entry, "sweep");

    // A box cast away from the row: the callback is never called.
    let away = BoxCastInput {
        aabb: cube(Vec3::new(500.0, 0.0, 0.0), 0.5),
        translation: Vec3::new(0.0, 5.0, 0.0),
        max_fraction: 1.0,
    };
    t.box_cast(&away, u64::MAX, false, |_, _, _| {
        panic!("a sweep away from every box reported a leaf")
    });
}

/// `query_closest` returns the smallest squared distance a loop over every proxy finds (or the
/// starting bound when nothing is nearer), for any mask. A leaf is visited only while it is strictly
/// nearer than the bound at that moment, and the bound never loosens.
#[test]
fn query_closest_matches_brute_force() {
    const COUNT: usize = 400;
    const QUERIES: usize = 600;
    let mut rng = Lcg(0xc105_e700);
    let mut t = AabbTree::new();
    let mut boxes = Vec::with_capacity(COUNT);
    for k in 0..COUNT as u64 {
        let b = cube(rng.vec(-12.0, 12.0), rng.range(0.3, 1.3));
        assert_eq!(t.create_proxy(b, closest_category(k), k, false), k as i32);
        boxes.push(b);
    }
    assert_eq!(t.rebuild(true), COUNT);
    assert_eq!(t.validate(), Ok(()));

    // (mask, require all): one bit of two categories, any of two bits, all of two bits, everything.
    const CASES: [(u64, bool); 4] = [(0b101, false), (0b011, false), (0b011, true), (u64::MAX, false)];
    let (mut found, mut nothing) = ([0usize; 4], [0usize; 4]);
    for q in 0..QUERIES {
        let point = rng.vec(-14.0, 14.0);
        // The reach cycles with a period that shares no factor with the masks', so every mask case
        // sees every reach: a bound of zero (only a point inside a box is found), a short reach and a
        // long one.
        let radius = match q % 3 {
            0 => 0.0,
            1 => rng.range(0.0, 0.6),
            _ => rng.range(0.5, 4.0),
        };
        let start = radius * radius;
        let (mask, require_all) = CASES[q % 4];

        let mut want = start;
        let mut candidates = 0usize;
        for (k, &b) in boxes.iter().enumerate() {
            if !passes(closest_category(k as u64), mask, require_all) {
                continue;
            }
            candidates += 1;
            want = det_min(want, distance_sq(point, b));
        }
        assert!(candidates > 0, "query {q}: the mask keeps no box");

        let mut bound = start;
        let mut last_distance = None;
        let mut visited = 0usize;
        let got = t.query_closest(point, start, mask, require_all, |min_sq, _, user| {
            assert!(
                min_sq <= bound,
                "the bound loosened from {bound} to {min_sq} at query {q}"
            );
            bound = min_sq;
            let k = user as usize;
            assert!(
                passes(closest_category(k as u64), mask, require_all),
                "a leaf the mask rejects was visited at query {q}"
            );
            let distance = distance_sq(point, boxes[k]);
            assert!(
                distance < min_sq,
                "a leaf {distance} from the point was visited with the bound at {min_sq} (query {q})"
            );
            assert!(
                last_distance.is_none_or(|d| distance < d),
                "the distances of the visited leaves must fall (query {q})"
            );
            last_distance = Some(distance);
            visited += 1;
            distance
        });
        assert_eq!(got.to_bits(), want.to_bits(), "query {q} at {point:?}");
        if want < start {
            found[q % 4] += 1;
            assert_eq!(
                last_distance,
                Some(got),
                "query {q}: the last leaf visited is the nearest"
            );
        } else {
            nothing[q % 4] += 1;
            assert_eq!(visited, 0, "query {q}: nothing is nearer than the bound");
        }
    }
    eprintln!("CLOSEST: found per mask case {found:?}, nothing per mask case {nothing:?}");
    // Every mask case must find boxes and miss them, or it proves nothing.
    for (case, (&found_case, &nothing_case)) in found.iter().zip(&nothing).enumerate() {
        assert!(
            found_case > 20,
            "mask case {case}: only {found_case} queries found a box"
        );
        assert!(
            nothing_case > 20,
            "mask case {case}: only {nothing_case} queries found nothing"
        );
    }
}

/// A far box: every ancestor up to the root is enlarged and flagged; a box the parent already holds:
/// only the flags above the parent change. In both cases the tree validates before any refit, a query
/// in the new region finds the proxy at once, and the proxy's box is the new one.
#[test]
fn enlarge_proxy_grows_ancestors_and_flags_the_path() {
    let mut rng = Lcg(0xe71a_9e00);
    let mut t = AabbTree::new();
    let mut boxes = Vec::new();
    for k in 0..200u64 {
        let b = cube(rng.vec(-20.0, 20.0), 0.5);
        assert_eq!(t.create_proxy(b, 1, k, false), k as i32);
        boxes.push(b);
    }
    assert_eq!(t.rebuild(true), 200);
    assert!(!t.has_moved());

    // Every fourth proxy grows into a small region no box is in, far from its own, so most queries
    // there reach a grown leaf.
    for k in (0..200u64).step_by(4) {
        let grown = cube(rng.vec(100.0, 106.0), 0.5);
        t.enlarge_proxy(k as i32, grown);
        boxes[k as usize] = grown;
        assert_eq!(t.fat_aabb(k as i32), grown, "proxy {k}");
        assert!(t.has_moved(), "proxy {k}: the path to the root is not flagged");
        assert_eq!(t.validate(), Ok(()), "proxy {k}");
    }

    // Before any refit, a query reports exactly the boxes it overlaps, in the far region as in the
    // near one: an ancestor that was not enlarged would hide its leaf.
    let mut far_hits = 0usize;
    for q in 0..600 {
        let center = if q % 2 == 0 {
            rng.vec(99.0, 107.0)
        } else {
            rng.vec(-21.0, 21.0)
        };
        let query = cube(center, rng.range(0.2, 2.0));
        let mut got = Vec::new();
        t.query(query, u64::MAX, false, |_, user| {
            got.push(user);
            true
        });
        got.sort_unstable();
        let want: Vec<u64> = (0..200)
            .filter(|&k| boxes[k].overlaps(query))
            .map(|k| k as u64)
            .collect();
        assert_eq!(got, want, "query {q}");
        far_hits += usize::from(q % 2 == 0 && !got.is_empty());
    }
    assert!(far_hits > 100, "the far region is rarely reached: {far_hits}");
    let root = t.root_aabb();
    assert!(boxes.iter().all(|&b| root.contains(b)));

    // After a refit the ancestors are refit from their children and the flags are gone.
    t.refit();
    assert_eq!(t.validate(), Ok(()));
    t.clear_moved();
    assert!(!t.has_moved());
    assert_eq!(t.validate(), Ok(()));
    assert!(boxes.iter().all(|&b| t.root_aabb().contains(b)));

    // Two boxes at x = 0 and x = 4 under one parent, two at x = 100 and x = 104 under another.
    let mut t = AabbTree::new();
    let ids: Vec<i32> = [0.0, 4.0, 100.0, 104.0]
        .iter()
        .enumerate()
        .map(|(k, &x)| {
            let id = t.create_proxy(cube(Vec3::new(x, 0.0, 0.0), 1.0), 1, k as u64, false);
            assert_eq!(id, k as i32);
            id
        })
        .collect();
    assert_eq!(t.height(), 2);
    let root = t.root_aabb();
    assert_eq!(
        root,
        Aabb {
            lower: Vec3::new(-1.0, -1.0, -1.0),
            upper: Vec3::new(105.0, 1.0, 1.0)
        }
    );

    // The second box grows toward its sibling. The parent (x in [-1, 5]) already holds the new box,
    // so no box changes above the leaf, and the root is flagged anyway.
    let toward_sibling = Aabb {
        lower: Vec3::new(2.0, -1.0, -1.0),
        upper: Vec3::new(5.0, 1.0, 1.0),
    };
    t.enlarge_proxy(ids[1], toward_sibling);
    assert_eq!(t.fat_aabb(ids[1]), toward_sibling);
    assert_eq!(
        t.root_aabb(),
        root,
        "an ancestor changed although it held the new box"
    );
    assert!(t.has_moved(), "the root is above the leaf and must be flagged");
    assert_eq!(t.validate(), Ok(()));
    let mut seen = Vec::new();
    t.query(cube(Vec3::new(2.5, 0.0, 0.0), 0.1), u64::MAX, false, |_, user| {
        seen.push(user);
        true
    });
    assert_eq!(seen, [1], "only the enlarged box covers x = 2.5");

    // With the path flagged already, a second enlargement under the same parent stays consistent.
    let far = cube(Vec3::new(500.0, 500.0, 500.0), 1.0);
    t.enlarge_proxy(ids[0], far);
    assert_eq!(t.validate(), Ok(()));
    assert!(t.has_moved());
    let mut seen = Vec::new();
    t.query(
        cube(Vec3::new(500.0, 500.0, 500.0), 0.5),
        u64::MAX,
        false,
        |_, user| {
            seen.push(user);
            true
        },
    );
    assert_eq!(seen, [0]);
    t.refit();
    t.clear_moved();
    assert_eq!(t.validate(), Ok(()));
    assert!(!t.has_moved());
}
