// SPDX-License-Identifier: MPL-2.0
//! Direct arithmetic checks for the cave bake helpers.

use super::{clip_where, index_range, normal_y, segment_crosses};
use crate::Mode;
#[path = "../pcg/mod.rs"]
mod pcg;

type Tri = [[f32; 3]; 3];

#[expect(
    clippy::disallowed_methods,
    reason = "test-only arithmetic oracle preserves std float operations (ADR-15416)"
)]
mod reference {
    use super::Tri;
    pub(super) fn index_range(lo: f32, hi: f32, max: usize) -> Option<(usize, usize)> {
        if !(lo.is_finite() && hi.is_finite()) || hi < 0.0 || lo > max as f32 {
            return None;
        }
        let a = lo.max(0.0).ceil() as usize;
        let b = (hi.min(max as f32)) as usize;
        (a <= b).then_some((a, b))
    }

    /// The unit normal's y of `t`, wound as given.
    pub(super) fn normal_y(t: &Tri) -> f32 {
        let u = [t[1][0] - t[0][0], t[1][1] - t[0][1], t[1][2] - t[0][2]];
        let v = [t[2][0] - t[0][0], t[2][1] - t[0][1], t[2][2] - t[0][2]];
        let n = [
            u[1] * v[2] - u[2] * v[1],
            u[2] * v[0] - u[0] * v[2],
            u[0] * v[1] - u[1] * v[0],
        ];
        let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if len > 1e-9 { n[1] / len } else { 0.0 }
    }

    /// Whether the segment `p`..`q` crosses `t` (ends and edges included).
    pub(super) fn segment_crosses(p: [f32; 3], q: [f32; 3], t: &Tri) -> bool {
        let sub = |a: [f32; 3], b: [f32; 3]| [a[0] - b[0], a[1] - b[1], a[2] - b[2]];
        let cross = |a: [f32; 3], b: [f32; 3]| {
            [
                a[1] * b[2] - a[2] * b[1],
                a[2] * b[0] - a[0] * b[2],
                a[0] * b[1] - a[1] * b[0],
            ]
        };
        let dot = |a: [f32; 3], b: [f32; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let (e1, e2, d) = (sub(t[1], t[0]), sub(t[2], t[0]), sub(q, p));
        let h = cross(d, e2);
        let det = dot(e1, h);
        if det.abs() < 1e-9 {
            return false;
        }
        let s = sub(p, t[0]);
        let u = dot(s, h) / det;
        if !(0.0..=1.0).contains(&u) {
            return false;
        }
        let qv = cross(s, e1);
        let v = dot(d, qv) / det;
        if v < 0.0 || u + v > 1.0 {
            return false;
        }
        (0.0..=1.0).contains(&(dot(e2, qv) / det))
    }

    /// The part of `t` where the linear function taking the values `d` at its corners is at least 0,
    /// as triangles wound as `t` is.
    pub(super) fn clip_where(t: &Tri, d: [f32; 3]) -> Vec<Tri> {
        let mut poly: Vec<[f32; 3]> = Vec::with_capacity(4);
        for i in 0..3 {
            let j = (i + 1) % 3;
            let (a, b) = (t[i], t[j]);
            if d[i] >= 0.0 {
                poly.push(a);
            }
            if (d[i] >= 0.0) != (d[j] >= 0.0) {
                let k = d[i] / (d[i] - d[j]);
                poly.push([
                    a[0] + (b[0] - a[0]) * k,
                    a[1] + (b[1] - a[1]) * k,
                    a[2] + (b[2] - a[2]) * k,
                ]);
            }
        }
        let area = |t: &Tri| {
            let u = [t[1][0] - t[0][0], t[1][1] - t[0][1], t[1][2] - t[0][2]];
            let v = [t[2][0] - t[0][0], t[2][1] - t[0][1], t[2][2] - t[0][2]];
            let n = [
                u[1] * v[2] - u[2] * v[1],
                u[2] * v[0] - u[0] * v[2],
                u[0] * v[1] - u[1] * v[0],
            ];
            n[0] * n[0] + n[1] * n[1] + n[2] * n[2]
        };
        (1..poly.len().saturating_sub(1))
            .map(|i| [poly[0], poly[i], poly[i + 1]])
            .filter(|t| area(t) > 1e-8)
            .collect()
    }
}

#[test]
fn twelve_thousand_cave_helper_cases_match_raw_bits() {
    let _guard = Mode::Strict.enter_step();
    let mut rng = pcg::Rng::new(0x4341_5645_4d41_5448);
    assert!(pcg::reference_vectors_hold());
    for case in 0..12_000usize {
        let mut t: Tri = core::array::from_fn(|_| core::array::from_fn(|_| rng.f32() * 128.0 - 64.0));
        if case.is_multiple_of(16) {
            t[2] = t[1];
        }
        let p = core::array::from_fn(|_| rng.f32() * 128.0 - 64.0);
        let q = core::array::from_fn(|_| rng.f32() * 128.0 - 64.0);
        assert_eq!(
            normal_y(&t, 1e-9).to_bits(),
            reference::normal_y(&t).to_bits(),
            "normal case {case}"
        );
        assert_eq!(
            segment_crosses(p, q, &t, 1e-9),
            reference::segment_crosses(p, q, &t),
            "segment case {case}"
        );
        let d = core::array::from_fn(|_| rng.f32() * 16.0 - 8.0);
        let actual = clip_where(&t, d, 1e-8);
        let expected = reference::clip_where(&t, d);
        assert_eq!(actual.len(), expected.len(), "clip size case {case}");
        for (a, b) in actual
            .iter()
            .flatten()
            .flatten()
            .zip(expected.iter().flatten().flatten())
        {
            assert_eq!(a.to_bits(), b.to_bits(), "clip case {case}");
        }
        let mut lo = rng.f32() * 128.0 - 32.0;
        let mut hi = rng.f32() * 128.0 - 32.0;
        if case.is_multiple_of(512) {
            lo = f32::NAN;
        }
        if case.is_multiple_of(513) {
            hi = f32::INFINITY;
        }
        assert_eq!(
            index_range(lo, hi, 63),
            reference::index_range(lo, hi, 63),
            "range case {case}"
        );
    }
}

#[test]
fn rounded_lattice_bound_never_exceeds_the_last_sample() {
    let _guard = Mode::Strict.enter_step();
    let max = 16_777_219usize;
    assert_eq!(
        index_range(0.0, max as f32, max),
        Some((0, max)),
        "a rounded f32 bound must not create an out-of-range sample index"
    );
    assert_eq!(index_range(max as f32, max as f32, max), Some((max, max)));
}
