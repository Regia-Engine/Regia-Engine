// SPDX-License-Identifier: MPL-2.0
// ADR-14206. Mark: copy (test-only oracle, module `source`). Copied as is: the hull module without
// its tests, and from the model module the three build constants, `ConvexPart`, `CollisionModel`,
// the point canonicalisation, the bounding sphere, `from_points`, `from_points_with`, `outside`,
// `from_parts`, `merged` and `encode`. Named issues: doc comments are dropped, `pub(crate)` items
// and `canonical` are `pub` so the test reaches them, and the magic is `RGCOLM01`; the code is
// otherwise byte for byte (`rustfmt::skip` keeps its layout), std `min`/`max`/`sqrt` included, since
// they are what the port is checked against.

//! Differential oracle for `regia_phys_core::geom` (ADR-14206).
//!
//! Module `source` is the code the port came from, unchanged. Seeded point clouds (random boxes,
//! spheres, lattices with coplanar faces and ties, flat sets, lines, duplicates, slivers, signed zeros
//! and non-finite values, mixed scales and budgets) run through both, and every output is compared by
//! bits: hull vertices, triangles, error and flat normal; part vertices, planes, edges, sphere and
//! error; model bounds; the encoded bytes.
//!
//! One documented exception: where an extremum fold's result is a zero, std `min`/`max` returns the
//! zero the target picks (its sign differs by target and optimisation level) and the port returns
//! `+0` (`regia_phys_core::float`). So the box corners, the sphere centre, the plane offsets and
//! `outside` must match by bits, or the source gives a zero and the port gives `+0`.

#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::float::det_max;
use regia_phys_core::geom::{self, CollisionModel, ConvexPart, HullParams};
use regia_phys_core::{DetMath, PinnedLibm};
use rng::Rng;

#[allow(
    dead_code,
    clippy::all,
    clippy::disallowed_methods,
    reason = "the source as it was written: std min/max/sqrt are the behaviour under comparison"
)]
#[rustfmt::skip]
mod source {
    pub mod hull {
        use std::collections::BTreeMap;

        pub type P3 = [f64; 3];

        fn sub(a: P3, b: P3) -> P3 {
            [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
        }

        fn dot(a: P3, b: P3) -> f64 {
            a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
        }

        fn cross(a: P3, b: P3) -> P3 {
            [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
        }

        fn norm(a: P3) -> f64 {
            dot(a, a).sqrt()
        }

        #[derive(Clone, Copy, Debug, PartialEq)]
        pub enum HullError {
            Degenerate,
            Flat(P3),
        }

        #[derive(Clone, Debug, PartialEq)]
        pub struct Hull {
            pub vertices: Vec<P3>,
            pub faces: Vec<[usize; 3]>,
        }

        struct Face {
            v: [usize; 3],
            n: P3,
            d: f64,
            alive: bool,
        }

        impl Face {
            fn new(points: &[P3], v: [usize; 3], fallback: P3) -> Face {
                let (a, b, c) = (points[v[0]], points[v[1]], points[v[2]]);
                let c = cross(sub(b, a), sub(c, a));
                let len = norm(c);
                let n = if len > 0.0 && len.is_finite() { [c[0] / len, c[1] / len, c[2] / len] } else { fallback };
                Face { v, n, d: dot(n, a), alive: true }
            }

            fn dist(&self, p: P3) -> f64 {
                dot(self.n, p) - self.d
            }
        }

        pub fn greedy_hull(
            points: &[P3],
            max_vertices: usize,
            tolerance: f64,
        ) -> Result<(Hull, f64), HullError> {
            let n = points.len();
            if n < 4 {
                return Err(HullError::Degenerate);
            }
            let (mut lo, mut hi) = ([f64::MAX; 3], [f64::MIN; 3]);
            let mut extreme = [0usize; 6];
            for (i, p) in points.iter().enumerate() {
                for k in 0..3 {
                    if p[k] < lo[k] {
                        lo[k] = p[k];
                        extreme[2 * k] = i;
                    }
                    if p[k] > hi[k] {
                        hi[k] = p[k];
                        extreme[2 * k + 1] = i;
                    }
                }
            }
            let scale = (0..3).map(|k| hi[k] - lo[k]).fold(0.0f64, f64::max);
            if !(scale > 0.0 && scale.is_finite()) {
                return Err(HullError::Degenerate);
            }
            let eps = scale * 1e-9;
            let thin = scale * 1e-6;

            // The initial tetrahedron: the farthest pair of extremes, the point farthest from their
            // line, the point farthest from their plane.
            let (mut i0, mut i1, mut best) = (0, 0, -1.0f64);
            for a in 0..6 {
                for b in a + 1..6 {
                    let d = sub(points[extreme[a]], points[extreme[b]]);
                    let d2 = dot(d, d);
                    if d2 > best {
                        (i0, i1, best) = (extreme[a], extreme[b], d2);
                    }
                }
            }
            if best.sqrt() <= thin {
                return Err(HullError::Degenerate);
            }
            let dir = sub(points[i1], points[i0]);
            let (mut i2, mut best) = (0, -1.0f64);
            for (i, p) in points.iter().enumerate() {
                let c = cross(sub(*p, points[i0]), dir);
                let d2 = dot(c, c);
                if d2 > best {
                    (i2, best) = (i, d2);
                }
            }
            if best.sqrt() / norm(dir) <= thin {
                return Err(HullError::Degenerate);
            }
            let c = cross(dir, sub(points[i2], points[i0]));
            let plane = [c[0] / norm(c), c[1] / norm(c), c[2] / norm(c)];
            let (mut i3, mut best) = (0, -1.0f64);
            for (i, p) in points.iter().enumerate() {
                let d = dot(plane, sub(*p, points[i0])).abs();
                if d > best {
                    (i3, best) = (i, d);
                }
            }
            if best <= thin {
                return Err(HullError::Flat(plane));
            }

            let tet = [i0, i1, i2, i3];
            let centroid = {
                let mut c = [0.0; 3];
                for &i in &tet {
                    for k in 0..3 {
                        c[k] += points[i][k] * 0.25;
                    }
                }
                c
            };
            let mut faces: Vec<Face> = Vec::new();
            for v in [[i0, i1, i2], [i0, i1, i3], [i0, i2, i3], [i1, i2, i3]] {
                let mut f = Face::new(points, v, plane);
                if f.dist(centroid) > 0.0 {
                    f = Face::new(points, [v[0], v[2], v[1]], plane);
                }
                faces.push(f);
            }
            // Directed edge -> the face that has it.
            let mut edges: BTreeMap<(usize, usize), usize> = BTreeMap::new();
            for (fi, f) in faces.iter().enumerate() {
                for e in 0..3 {
                    edges.insert((f.v[e], f.v[(e + 1) % 3]), fi);
                }
            }

            let mut on_hull = vec![false; n];
            for &i in &tet {
                on_hull[i] = true;
            }
            let mut vertex_count = 4;
            // Candidates: (point, its farthest face, distance).
            let mut outside: Vec<(usize, usize, f64)> = Vec::new();
            for (i, p) in points.iter().enumerate() {
                if on_hull[i] {
                    continue;
                }
                let mut far = (0usize, f64::MIN);
                for (fi, f) in faces.iter().enumerate() {
                    let d = f.dist(*p);
                    if d > far.1 {
                        far = (fi, d);
                    }
                }
                if far.1 > eps {
                    outside.push((i, far.0, far.1));
                }
            }

            while let Some(pick) = (0..outside.len()).reduce(|a, b| if outside[b].2 > outside[a].2 { b } else { a }) {
                if vertex_count >= max_vertices.max(4) || outside[pick].2 <= tolerance {
                    break;
                }
                let (apex_index, start, _) = outside.swap_remove(pick);
                let apex = points[apex_index];

                // Visible faces, by breadth-first search from the start face across edges.
                let mut visible = vec![start];
                let mut seen = vec![false; faces.len()];
                seen[start] = true;
                let mut at = 0;
                while at < visible.len() {
                    let f = &faces[visible[at]];
                    let v = f.v;
                    for e in 0..3 {
                        if let Some(&nb) = edges.get(&(v[(e + 1) % 3], v[e]))
                            && !seen[nb]
                        {
                            seen[nb] = true;
                            if faces[nb].alive && faces[nb].dist(apex) > eps {
                                visible.push(nb);
                            }
                        }
                    }
                    at += 1;
                }
                let mut is_visible = vec![false; faces.len()];
                for &f in &visible {
                    is_visible[f] = true;
                }
                let mut horizon: Vec<(usize, usize, P3)> = Vec::new();
                for &fi in &visible {
                    let v = faces[fi].v;
                    for e in 0..3 {
                        let (a, b) = (v[e], v[(e + 1) % 3]);
                        let across = edges.get(&(b, a)).copied();
                        if across.is_none_or(|nb| !is_visible[nb]) {
                            horizon.push((a, b, faces[fi].n));
                        }
                    }
                }
                for &fi in &visible {
                    faces[fi].alive = false;
                    let v = faces[fi].v;
                    for e in 0..3 {
                        edges.remove(&(v[e], v[(e + 1) % 3]));
                    }
                }
                let first_new = faces.len();
                for (a, b, fallback) in horizon {
                    let f = Face::new(points, [a, b, apex_index], fallback);
                    for e in 0..3 {
                        edges.insert((f.v[e], f.v[(e + 1) % 3]), faces.len());
                    }
                    faces.push(f);
                }
                on_hull[apex_index] = true;
                vertex_count += 1;

                // Re-score the candidates: a point whose face died is measured against every live face,
                // the others only against the new ones (the hull only grows).
                let mut kept = Vec::with_capacity(outside.len());
                for (i, fi, d) in outside {
                    let p = points[i];
                    let mut far = if faces[fi].alive { (fi, d) } else { (0usize, f64::MIN) };
                    let range = if faces[fi].alive { first_new..faces.len() } else { 0..faces.len() };
                    for gi in range {
                        if !faces[gi].alive {
                            continue;
                        }
                        let dg = faces[gi].dist(p);
                        if dg > far.1 {
                            far = (gi, dg);
                        }
                    }
                    if far.1 > eps {
                        kept.push((i, far.0, far.1));
                    }
                }
                outside = kept;
            }

            let error = outside.iter().map(|o| o.2).fold(0.0f64, f64::max);
            let mut remap = vec![usize::MAX; n];
            let mut vertices = Vec::new();
            for (i, &on) in on_hull.iter().enumerate() {
                if on {
                    remap[i] = vertices.len();
                    vertices.push(points[i]);
                }
            }
            let faces = faces.iter().filter(|f| f.alive).map(|f| f.v.map(|i| remap[i])).collect();
            Ok((Hull { vertices, faces }, error))
        }
    }

    use hull::{HullError, P3, greedy_hull};

    pub const MAX_HULL_VERTICES: usize = 32;
    pub const HULL_TOLERANCE: f32 = 0.02;
    pub const FLAT_THICKNESS: f32 = 0.1;
    pub const MAGIC: &[u8; 8] = b"RGCOLM01";


    #[derive(Clone, Debug, PartialEq)]
    pub struct ConvexPart {
        pub name: String,
        pub vertices: Vec<[f32; 3]>,
        pub planes: Vec<[f32; 4]>,
        pub edges: Vec<[u16; 2]>,
        pub centre: [f32; 3],
        pub radius: f32,
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct CollisionModel {
        pub parts: Vec<ConvexPart>,
        pub centre: [f32; 3],
        pub radius: f32,
        pub lo: [f32; 3],
        pub hi: [f32; 3],
    }


    pub fn canonical(points: &mut Vec<P3>) {
        points.retain(|p| p.iter().all(|c| c.is_finite()));
        points.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])).then(a[2].total_cmp(&b[2])));
        points.dedup_by(|a, b| a.map(f64::to_bits) == b.map(f64::to_bits));
    }

    fn sphere_of<'a>(points: impl Iterator<Item = &'a [f32; 3]> + Clone) -> ([f32; 3], f32, [f32; 3], [f32; 3]) {
        let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
        for p in points.clone() {
            for k in 0..3 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
        let c = [(lo[0] + hi[0]) * 0.5, (lo[1] + hi[1]) * 0.5, (lo[2] + hi[2]) * 0.5];
        let mut r2 = 0.0f32;
        for p in points {
            let d = [p[0] - c[0], p[1] - c[1], p[2] - c[2]];
            r2 = r2.max(d[0] * d[0] + d[1] * d[1] + d[2] * d[2]);
        }
        (c, r2.sqrt(), lo, hi)
    }


    impl ConvexPart {
        pub fn from_points(name: &str, points: &[[f32; 3]]) -> Option<ConvexPart> {
            Self::from_points_with(name, points, MAX_HULL_VERTICES, HULL_TOLERANCE).map(|(p, _)| p)
        }

        pub fn from_points_with(
            name: &str,
            points: &[[f32; 3]],
            max_vertices: usize,
            tolerance: f32,
        ) -> Option<(ConvexPart, f32)> {
            let mut pts: Vec<P3> = points.iter().map(|p| p.map(f64::from)).collect();
            canonical(&mut pts);
            let tol = f64::from(tolerance);
            let (hull, error) = match greedy_hull(&pts, max_vertices, tol) {
                Ok(h) => h,
                Err(HullError::Flat(n)) => {
                    let h = f64::from(FLAT_THICKNESS) * 0.5;
                    let mut thick: Vec<P3> = Vec::with_capacity(pts.len() * 2);
                    for p in &pts {
                        thick.push([p[0] - n[0] * h, p[1] - n[1] * h, p[2] - n[2] * h]);
                        thick.push([p[0] + n[0] * h, p[1] + n[1] * h, p[2] + n[2] * h]);
                    }
                    canonical(&mut thick);
                    greedy_hull(&thick, max_vertices, tol).ok()?
                }
                Err(HullError::Degenerate) => return None,
            };
            let vertices: Vec<[f32; 3]> = hull.vertices.iter().map(|v| v.map(|c| c as f32)).collect();

            // Group coplanar triangles into faces; each face keeps the plane of its first triangle.
            let scale = {
                let (_, r, _, _) = sphere_of(vertices.iter());
                f64::from(r.max(1e-3))
            };
            let mut groups: Vec<(P3, f64)> = Vec::new();
            let mut group_of = Vec::with_capacity(hull.faces.len());
            for f in &hull.faces {
                let (a, b, c) = (hull.vertices[f[0]], hull.vertices[f[1]], hull.vertices[f[2]]);
                let u = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
                let v = [c[0] - a[0], c[1] - a[1], c[2] - a[2]];
                let n = [u[1] * v[2] - u[2] * v[1], u[2] * v[0] - u[0] * v[2], u[0] * v[1] - u[1] * v[0]];
                let len = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
                if len.is_nan() || len <= 0.0 {
                    group_of.push(usize::MAX);
                    continue;
                }
                let n = [n[0] / len, n[1] / len, n[2] / len];
                let d = n[0] * a[0] + n[1] * a[1] + n[2] * a[2];
                let found = groups.iter().position(|(gn, gd)| {
                    gn[0] * n[0] + gn[1] * n[1] + gn[2] * n[2] > 1.0 - 1e-9 && (gd - d).abs() <= 1e-6 * scale
                });
                group_of.push(found.unwrap_or_else(|| {
                    groups.push((n, d));
                    groups.len() - 1
                }));
            }
            let planes: Vec<[f32; 4]> = groups
                .iter()
                .map(|(n, _)| {
                    let n = n.map(|c| c as f32);
                    let w =
                        vertices.iter().map(|v| n[0] * v[0] + n[1] * v[1] + n[2] * v[2]).fold(f32::MIN, f32::max);
                    [n[0], n[1], n[2], w]
                })
                .collect();
            let mut edges: Vec<[u16; 2]> = Vec::new();
            let mut owner: std::collections::BTreeMap<(usize, usize), usize> = std::collections::BTreeMap::new();
            for (fi, f) in hull.faces.iter().enumerate() {
                for k in 0..3 {
                    owner.insert((f[k], f[(k + 1) % 3]), group_of[fi]);
                }
            }
            for (&(a, b), &g) in &owner {
                if a < b && owner.get(&(b, a)).is_none_or(|&h| h != g) {
                    edges.push([a as u16, b as u16]);
                }
            }
            let (centre, radius, _, _) = sphere_of(vertices.iter());
            Some((ConvexPart { name: name.to_owned(), vertices, planes, edges, centre, radius }, error as f32))
        }

        pub fn outside(&self, p: [f32; 3]) -> f32 {
            self.planes.iter().map(|q| q[0] * p[0] + q[1] * p[1] + q[2] * p[2] - q[3]).fold(f32::MIN, f32::max)
        }
    }


    impl CollisionModel {
        pub fn from_parts(parts: Vec<ConvexPart>) -> Option<CollisionModel> {
            if parts.is_empty() {
                return None;
            }
            let (centre, radius, lo, hi) = sphere_of(parts.iter().flat_map(|p| p.vertices.iter()));
            Some(CollisionModel { parts, centre, radius, lo, hi })
        }

        pub fn merged(&self) -> Option<CollisionModel> {
            let points: Vec<[f32; 3]> = self.parts.iter().flat_map(|p| p.vertices.iter().copied()).collect();
            Self::from_parts(vec![ConvexPart::from_points("merged", &points)?])
        }

        pub fn encode(&self) -> Vec<u8> {
            let mut w = Vec::new();
            w.extend_from_slice(MAGIC);
            w.extend_from_slice(&(self.parts.len() as u32).to_le_bytes());
            let f = |w: &mut Vec<u8>, v: f32| w.extend_from_slice(&v.to_bits().to_le_bytes());
            for p in &self.parts {
                let name = &p.name.as_bytes()[..p.name.len().min(255)];
                w.push(name.len() as u8);
                w.extend_from_slice(name);
                w.extend_from_slice(&(p.vertices.len() as u16).to_le_bytes());
                for v in &p.vertices {
                    v.iter().for_each(|c| f(&mut w, *c));
                }
                w.extend_from_slice(&(p.planes.len() as u16).to_le_bytes());
                for q in &p.planes {
                    q.iter().for_each(|c| f(&mut w, *c));
                }
                w.extend_from_slice(&(p.edges.len() as u16).to_le_bytes());
                for e in &p.edges {
                    w.extend_from_slice(&e[0].to_le_bytes());
                    w.extend_from_slice(&e[1].to_le_bytes());
                }
                p.centre.iter().for_each(|c| f(&mut w, *c));
                f(&mut w, p.radius);
            }
            self.centre.iter().for_each(|c| f(&mut w, *c));
            f(&mut w, self.radius);
            self.lo.iter().chain(&self.hi).for_each(|c| f(&mut w, *c));
            w
        }
    }
}

/// The source's build constants, as params for the port.
fn fixture() -> HullParams {
    HullParams {
        max_vertices: 32,
        tolerance: 0.02,
        flat_thickness: 0.1,
    }
}

/// Bit-identical.
fn same(port: f32, src: f32) -> bool {
    port.to_bits() == src.to_bits()
}

/// Bit-identical, or the source's fold gave a zero (either sign) and the port's gave `+0`.
fn same_or_plus_zero(port: f32, src: f32) -> bool {
    same(port, src) || (src == 0.0 && port.to_bits() == 0)
}

/// What a comparison saw, for the coverage floor at the end.
#[derive(Default, Debug)]
struct Seen {
    cases: u32,
    none: u32,
    flat: u32,
    degenerate: u32,
    budget_bound: u32,
    with_error: u32,
    zero_fold: u32,
    merged: u32,
}

fn check_hull(pts: &[[f64; 3]], budget: usize, tol: f64, seen: &mut Seen, what: &str) {
    let port = geom::greedy_hull(pts, budget, tol);
    let src = source::hull::greedy_hull(pts, budget, tol);
    match (port, src) {
        (Ok((ph, pe)), Ok((sh, se))) => {
            assert_eq!(pe.to_bits(), se.to_bits(), "{what}: hull error {pe} vs {se}");
            assert_eq!(ph.faces, sh.faces, "{what}: triangles");
            let pv: Vec<[u64; 3]> = ph.vertices.iter().map(|v| v.map(f64::to_bits)).collect();
            let sv: Vec<[u64; 3]> = sh.vertices.iter().map(|v| v.map(f64::to_bits)).collect();
            assert_eq!(pv, sv, "{what}: hull vertices");
            if ph.vertices.len() >= core::cmp::max(budget, 4) && pts.len() > ph.vertices.len() {
                seen.budget_bound += 1;
            }
            if pe > 0.0 {
                seen.with_error += 1;
            }
        }
        (Err(geom::HullError::Degenerate), Err(source::hull::HullError::Degenerate)) => seen.degenerate += 1,
        (Err(geom::HullError::Flat(pn)), Err(source::hull::HullError::Flat(sn))) => {
            assert_eq!(pn.map(f64::to_bits), sn.map(f64::to_bits), "{what}: flat normal");
            seen.flat += 1;
        }
        (p, s) => panic!("{what}: port {p:?}, source {s:?}"),
    }
}

/// Compare one part; returns whether a zero-sign fold difference was allowed.
fn check_part(port: &ConvexPart, src: &source::ConvexPart, what: &str) -> bool {
    assert_eq!(port.name, src.name, "{what}");
    let pv: Vec<[u32; 3]> = port.vertices.iter().map(|v| v.map(f32::to_bits)).collect();
    let sv: Vec<[u32; 3]> = src.vertices.iter().map(|v| v.map(f32::to_bits)).collect();
    assert_eq!(pv, sv, "{what}: vertices");
    assert_eq!(port.edges, src.edges, "{what}: edges");
    assert_eq!(port.planes.len(), src.planes.len(), "{what}: plane count");
    let mut zero = false;
    for (p, s) in port.planes.iter().zip(&src.planes) {
        for k in 0..3 {
            assert!(same(p[k], s[k]), "{what}: plane normal {p:?} vs {s:?}");
        }
        assert!(
            same_or_plus_zero(p[3], s[3]),
            "{what}: plane offset {p:?} vs {s:?}"
        );
        zero |= !same(p[3], s[3]);
    }
    for k in 0..3 {
        assert!(
            same_or_plus_zero(port.centre[k], src.centre[k]),
            "{what}: centre {:?} vs {:?}",
            port.centre,
            src.centre
        );
        zero |= !same(port.centre[k], src.centre[k]);
    }
    assert!(
        same(port.radius, src.radius),
        "{what}: radius {} vs {}",
        port.radius,
        src.radius
    );
    zero
}

fn check_model(port: &CollisionModel, src: &source::CollisionModel, what: &str) -> bool {
    assert_eq!(port.parts.len(), src.parts.len(), "{what}: part count");
    let mut zero = false;
    for (p, s) in port.parts.iter().zip(&src.parts) {
        zero |= check_part(p, s, what);
    }
    assert!(same(port.radius, src.radius), "{what}: model radius");
    for k in 0..3 {
        for (p, s) in [
            (port.centre[k], src.centre[k]),
            (port.lo[k], src.lo[k]),
            (port.hi[k], src.hi[k]),
        ] {
            assert!(
                same_or_plus_zero(p, s),
                "{what}: model bounds {port:?} vs {src:?}"
            );
            zero |= !same(p, s);
        }
    }
    zero
}

/// The port's model in the source's types, so the source's `encode` can write it.
fn as_source(m: &CollisionModel) -> source::CollisionModel {
    source::CollisionModel {
        parts: m
            .parts
            .iter()
            .map(|p| source::ConvexPart {
                name: p.name.clone(),
                vertices: p.vertices.clone(),
                planes: p.planes.clone(),
                edges: p.edges.clone(),
                centre: p.centre,
                radius: p.radius,
            })
            .collect(),
        centre: m.centre,
        radius: m.radius,
        lo: m.lo,
        hi: m.hi,
    }
}

/// Run one point set through both builds with `budget` and `tol`, compare everything, and return the
/// port's part.
fn check_points(
    points: &[[f32; 3]],
    budget: u32,
    tol: f32,
    seen: &mut Seen,
    what: &str,
) -> Option<ConvexPart> {
    seen.cases += 1;
    // The hull itself, on the canonical points both builds hand it.
    let mut pts: Vec<[f64; 3]> = points.iter().map(|p| p.map(f64::from)).collect();
    source::canonical(&mut pts);
    check_hull(&pts, budget as usize, f64::from(tol), seen, what);

    let params = HullParams {
        max_vertices: budget,
        tolerance: tol,
        ..fixture()
    };
    let port = ConvexPart::from_points_with(what, points, &params);
    let src = source::ConvexPart::from_points_with(what, points, budget as usize, tol);
    let port = match (port, src) {
        (None, None) => {
            seen.none += 1;
            return None;
        }
        (Some((p, pe)), Some((s, se))) => {
            assert!(same(pe, se), "{what}: part error {pe} vs {se}");
            if check_part(&p, &s, what) {
                seen.zero_fold += 1;
            }
            p
        }
        (p, s) => panic!("{what}: port {p:?}, source {s:?}"),
    };
    // Point queries at the vertices, the centre and beyond the sphere.
    let src_part = &as_source(&CollisionModel::from_parts(vec![port.clone()]).expect("one part")).parts[0];
    let c = port.centre;
    let far = [c[0] + port.radius * 2.0, c[1] - port.radius, c[2] + 0.5];
    for q in port.vertices.iter().copied().chain([c, far]) {
        let (a, b) = (port.outside(q), src_part.outside(q));
        assert!(same_or_plus_zero(a, b), "{what}: outside({q:?}) {a} vs {b}");
    }
    // The model, its bytes and the round trip.
    let model = CollisionModel::from_parts(vec![port.clone()]).expect("one part");
    let src_model = source::CollisionModel::from_parts(vec![
        source::ConvexPart::from_points_with(what, points, budget as usize, tol)
            .expect("built above")
            .0,
    ])
    .expect("one part");
    if check_model(&model, &src_model, what) {
        seen.zero_fold += 1;
    }
    let bytes = model.encode().expect("a built part encodes");
    assert_eq!(bytes, as_source(&model).encode(), "{what}: encoded bytes");
    assert_eq!(
        CollisionModel::decode(&bytes).as_ref(),
        Ok(&model),
        "{what}: round trip"
    );
    Some(port)
}

/// A uniform `f32` in `[-1, 1)`.
fn sym(r: &mut Rng) -> f32 {
    r.f32() * 2.0 - 1.0
}

fn pick<T: Copy>(r: &mut Rng, from: &[T]) -> T {
    from[(r.next_u32() as usize) % from.len()]
}

const SCALES: [f32; 9] = [1e-3, 0.01, 0.25, 1.0, 1.0, 3.0, 100.0, 1e3, 1e4];
const BUDGETS: [u32; 8] = [0, 4, 5, 8, 16, 32, 64, 200];
const TOLERANCES: [f32; 5] = [0.0, 1e-4, 0.02, 0.02, 0.5];

/// A signed zero for an exact zero coordinate, half the time.
fn maybe_neg_zero(r: &mut Rng, v: f32) -> f32 {
    if v == 0.0 && r.bool() { -0.0 } else { v }
}

/// One point set of family `family` (0..10).
fn cloud(r: &mut Rng, family: u32) -> Vec<[f32; 3]> {
    let s = pick(r, &SCALES);
    let o = [sym(r) * s * 4.0, sym(r) * s * 4.0, sym(r) * s * 4.0];
    let mut p = Vec::new();
    match family {
        // A uniform box cloud.
        0 => {
            for _ in 0..4 + r.next_u32() % 60 {
                p.push([o[0] + sym(r) * s, o[1] + sym(r) * s, o[2] + sym(r) * s]);
            }
        }
        // Points on a sphere: every point is a hull vertex, so the budget decides.
        1 => {
            for _ in 0..20 + r.next_u32() % 180 {
                let v = [sym(r), sym(r), sym(r)];
                let l = PinnedLibm.sqrt(v[0] * v[0] + v[1] * v[1] + v[2] * v[2]);
                if l > 1e-3 {
                    p.push([o[0] + v[0] / l * s, o[1] + v[1] / l * s, o[2] + v[2] / l * s]);
                }
            }
        }
        // A small integer lattice: coplanar faces, equal distances, duplicates, signed zeros.
        2 => {
            let k = 2 + r.next_u32() % 4;
            for _ in 0..4 + r.next_u32() % 80 {
                let c = [0, 1, 2].map(|_| (r.next_u32() % k) as f32 - (k / 2) as f32);
                let c = c.map(|v| maybe_neg_zero(r, v));
                p.push([c[0] * s, c[1] * s, c[2] * s]);
            }
        }
        // Coplanar: an axis plane (exact) or a general plane through `o` (flat within rounding).
        3 => {
            let axis = (r.next_u32() % 4) as usize;
            let (u, v) = ([sym(r), sym(r), sym(r)], [sym(r), sym(r), sym(r)]);
            for _ in 0..3 + r.next_u32() % 40 {
                let (a, b) = (sym(r) * s, sym(r) * s);
                if axis < 3 {
                    let mut q = [o[0] + a, o[1] + b, o[2] + a * b / s];
                    q[axis] = maybe_neg_zero(r, 0.0);
                    p.push(q);
                } else {
                    p.push([
                        o[0] + a * u[0] + b * v[0],
                        o[1] + a * u[1] + b * v[1],
                        o[2] + a * u[2] + b * v[2],
                    ]);
                }
            }
        }
        // Lines and tiny sets: no hull.
        4 => {
            let d = [sym(r), sym(r), sym(r)];
            let line = r.bool();
            for _ in 0..r.next_u32() % 7 {
                if line {
                    let t = sym(r) * s;
                    p.push([o[0] + d[0] * t, o[1] + d[1] * t, o[2] + d[2] * t]);
                } else {
                    p.push([o[0] + sym(r) * s, o[1] + sym(r) * s, o[2] + sym(r) * s]);
                }
            }
        }
        // A few points repeated many times, plus neighbours one ulp away.
        5 => {
            let distinct: Vec<[f32; 3]> = (0..1 + r.next_u32() % 7)
                .map(|_| [o[0] + sym(r) * s, o[1] + sym(r) * s, o[2] + sym(r) * s])
                .collect();
            for _ in 0..distinct.len() * 4 {
                let mut q = pick(r, &distinct);
                if r.next_u32().is_multiple_of(5) {
                    let k = (r.next_u32() % 3) as usize;
                    q[k] = f32::from_bits(q[k].to_bits() + 1);
                }
                p.push(q);
            }
        }
        // Box corners with jitter, interior points, signed zeros and non-finite values.
        6 => {
            let e = [
                sym(r).abs() * s + s * 0.01,
                sym(r).abs() * s + s * 0.01,
                sym(r).abs() * s + s * 0.01,
            ];
            for i in 0..8 {
                let c = [0, 1, 2].map(|k| if (i >> k) & 1 == 1 { e[k] } else { -e[k] });
                let j = if r.bool() { s * 1e-4 * sym(r) } else { 0.0 };
                p.push([c[0] + j, c[1], c[2]]);
            }
            for _ in 0..r.next_u32() % 12 {
                p.push([sym(r) * e[0], maybe_neg_zero(r, 0.0), sym(r) * e[2]]);
            }
            for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
                if r.bool() {
                    p.push([bad, sym(r), 0.0]);
                }
            }
        }
        // Slivers and needles: one or two axes squeezed toward the degeneracy thresholds.
        7 => {
            let squeeze = pick(r, &[1e-8f32, 1e-7, 1e-6, 2e-6, 1e-5, 1e-3]);
            let two = r.bool();
            for _ in 0..4 + r.next_u32() % 30 {
                p.push([
                    o[0] + sym(r) * s,
                    o[1] + sym(r) * s * squeeze,
                    o[2] + sym(r) * s * if two { squeeze } else { 1.0 },
                ]);
            }
        }
        // Points that all sit on zero planes: every coordinate an exact zero of either sign or `±s`.
        8 => {
            for _ in 0..4 + r.next_u32() % 20 {
                let c = [0, 1, 2].map(|_| match r.next_u32() % 3 {
                    0 => maybe_neg_zero(r, 0.0),
                    1 => s,
                    _ => -s,
                });
                p.push(c);
            }
        }
        // A wide cloud at a large offset: coordinates whose f32 spacing is coarse against the size.
        _ => {
            let far = s * 1e3;
            for _ in 0..4 + r.next_u32() % 40 {
                p.push([far + sym(r) * s, -far + sym(r) * s, far * 0.5 + sym(r) * s]);
            }
        }
    }
    // A shuffle, so input order varies while canonical order does not.
    for i in (1..p.len()).rev() {
        let j = (r.next_u32() as usize) % (i + 1);
        p.swap(i, j);
    }
    p
}

#[test]
fn the_port_matches_the_source_bit_for_bit_on_seeded_point_clouds() {
    let mut seen = Seen::default();
    let mut previous: Option<ConvexPart> = None;
    for seed in 0..12_000u64 {
        let mut r = Rng::new(0x5247_4f52_0000_0000 ^ seed);
        let family = (seed % 10) as u32;
        let points = cloud(&mut r, family);
        // Half the cases use the source's constants, the rest a random budget and tolerance.
        let (budget, tol) = if seed % 2 == 0 {
            (32, 0.02)
        } else {
            (pick(&mut r, &BUDGETS), pick(&mut r, &TOLERANCES))
        };
        let what = format!("seed {seed} family {family} budget {budget} tolerance {tol}");
        let part = check_points(&points, budget, tol, &mut seen, &what);
        // Every so often, two parts in one model and their merged hull (the source's constants).
        if let (Some(a), Some(b)) = (previous.take(), part.clone())
            && seed % 7 == 0
        {
            let model = CollisionModel::from_parts(vec![a, b]).expect("two parts");
            let src = as_source(&model);
            let pm = model.merged(&fixture());
            let sm = src.merged();
            match (pm, sm) {
                (Some(p), Some(s)) => {
                    check_model(&p, &s, &what);
                    seen.merged += 1;
                    assert_eq!(p.encode().expect("encode"), as_source(&p).encode());
                }
                (None, None) => {}
                (p, s) => panic!("{what}: merged port {p:?}, source {s:?}"),
            }
            assert_eq!(
                model.encode().expect("encode"),
                src.encode(),
                "{what}: two-part bytes"
            );
        }
        previous = part;
    }
    println!("oracle: {seen:?}");
    // Coverage floor: every path the port could diverge on was exercised many times.
    assert!(seen.cases >= 12_000, "{seen:?}");
    for (n, what) in [
        (seen.none, "no part"),
        (seen.flat, "flat point sets"),
        (seen.degenerate, "degenerate point sets"),
        (seen.budget_bound, "budget-bound hulls"),
        (seen.with_error, "hulls with a positive error"),
        (seen.zero_fold, "zero-result folds"),
        (seen.merged, "merged models"),
    ] {
        assert!(n >= 50, "only {n} {what}: {seen:?}");
    }
}

#[test]
fn the_port_matches_the_source_on_the_ported_unit_fixtures() {
    // The source's own test shapes, through both builds: a cube, a slab, a tetrahedron budget.
    let mut cube = Vec::new();
    for x in [-1.0f32, 1.0] {
        for y in [-1.0, 1.0] {
            for z in [-1.0, 1.0] {
                cube.push([x, y, z]);
            }
        }
    }
    let quad = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 1.0]];
    let mut seen = Seen::default();
    for (points, budget, tol) in [
        (cube.clone(), 32, 0.02),
        (cube.clone(), 4, 0.0),
        (cube.clone(), 32, 10.0),
        (quad.to_vec(), 32, 0.02),
    ] {
        check_points(&points, budget, tol, &mut seen, "fixture");
    }
    // `det_max` keeps std's bits away from a zero result: the comparison above is not vacuous.
    assert_eq!(det_max(1.5, -2.0).to_bits(), 1.5f32.to_bits());
}
