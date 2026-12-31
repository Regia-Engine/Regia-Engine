// SPDX-License-Identifier: MPL-2.0
//! Test-only cave bake reference with caller-supplied grid triangle enumeration and storage.

#![expect(
    clippy::disallowed_methods,
    reason = "test-only arithmetic oracle preserves std float operations (ADR-15416)"
)]

use regia_phys_core::Mode;
use regia_phys_core::geom::height::{Diagonal, GridFrame, HeightGrid, HeightInterp};
use regia_phys_core::geom::tri_source::TriangleSource;
use regia_phys_core::geom::tris::height_on_tri;
use regia_phys_core::tools::cave_carve::{self, CarveParams, HeightQuantizer};
use std::collections::{BTreeMap, BTreeSet};

mod pcg;
use pcg::Rng;

fn partner_fixture() -> CarveParams {
    CarveParams {
        raise_min: 1.0,
        hollow_min: 3.0,
        mouth_headroom: 4.0,
        top_min_ny: 0.05,
        normal_epsilon: 1e-9,
        segment_epsilon: 1e-9,
        clip_area_sq_min: 1e-8,
        edge_slack: 1e-5,
        ..CarveParams::default()
    }
}

struct RoundSamples;

impl HeightQuantizer for RoundSamples {
    fn raw_sample(&self, height: f32, height_scale: regia_phys_core::geom::height::Scale) -> f32 {
        (height_scale.invert(height) + 0.5).floor()
    }
}

fn enumerate_grid(map: &HeightGrid, cx: usize, cz: usize, h: &dyn Fn(usize, usize) -> f32) -> Vec<Tri> {
    let col = if map.frame().mirror_x {
        map.cols() - 2 - cx
    } else {
        cx
    };
    let first = 2 * (cz * (map.cols() - 1) + col);
    (first..first + 2)
        .filter_map(|id| map.triangle_by_id(id as u32))
        .map(|t| {
            t.vertices.map(|p| {
                let [x, z] = map.lattice(p.x, p.z);
                [p.x, h(x.round() as usize, z.round() as usize), p.z]
            })
        })
        .collect()
}

fn tri_bits(tris: &[Tri]) -> Vec<u32> {
    tris.iter().flatten().flatten().map(|v| v.to_bits()).collect()
}

fn bake_hash(
    map: Option<&HeightGrid>,
    floors: &[Tri],
    walls: &[Tri],
    holes: &[Vec<[f32; 2]>],
    counts: (usize, usize, usize),
) -> u64 {
    use regia_phys_core::hash::{Mix, StateHash};
    let mut mix = Mix::new(u64::from_le_bytes(*b"RGCAVE01"));
    mix.u64(counts.0 as u64);
    mix.u64(counts.1 as u64);
    mix.u64(counts.2 as u64);
    map.is_some().hash_into(&mut mix);
    if let Some(map) = map {
        map.hash_into(&mut mix);
    }
    for tris in [floors, walls] {
        mix.u64(tris.len() as u64);
        for word in tri_bits(tris) {
            mix.u64(u64::from(word));
        }
    }
    mix.u64(holes.len() as u64);
    for h in holes {
        mix.u64(h.len() as u64);
        for v in h.iter().flatten() {
            mix.u64(u64::from(v.to_bits()));
        }
    }
    mix.finish()
}

#[test]
fn cave_carve_strict_fast_golden() {
    use regia_phys_core::StateHash;
    use regia_phys_core::geom::tris::StaticTriSet;
    let frame = GridFrame {
        origin: [-16.0, 8.0],
        spacing: 4.0,
        height_scale: regia_phys_core::geom::height::Scale::Mul(0.25),
        mirror_x: true,
        ..GridFrame::default()
    };
    let map = HeightGrid::new(
        frame,
        HeightInterp::two_triangle(Diagonal::CheckerFalling),
        9,
        8,
        (0..72).map(|i| 16.0 + (i % 5) as f32 * 0.125).collect(),
    )
    .expect("grid");
    let tops = vec![
        [[-12.0, 24.25, 12.0], [-12.0, 25.5, 28.0], [8.0, 27.75, 28.0]],
        [[-12.0, 24.25, 12.0], [8.0, 27.75, 28.0], [8.0, 26.5, 12.0]],
    ];
    let roofs: Vec<Tri> = tops
        .iter()
        .map(|t| [t[0], t[2], t[1]].map(|p| [p[0], p[1] - 6.5, p[2]]))
        .collect();
    let sides = vec![
        [[-12.0, 0.0, 12.0], [8.0, 0.0, 12.0], [8.0, 26.5, 12.0]],
        [[-12.0, 0.0, 12.0], [8.0, 26.5, 12.0], [-12.0, 24.25, 12.0]],
    ];
    let params = partner_fixture();
    let enumeration = |cx, cz, h: &dyn Fn(usize, usize) -> f32| enumerate_grid(&map, cx, cz, h);
    let reference = reference(&map, &tops, &roofs, &sides, &params, &RoundSamples, &enumeration);
    let expected = bake_hash(
        reference.map.as_ref(),
        &reference.floors,
        &reference.walls,
        &reference.holes,
        reference.counts,
    );
    for mode in [Mode::Strict, Mode::Fast] {
        let c = cave_carve::carve(mode, &map, &tops, &roofs, &sides, &params, &RoundSamples).expect("carve");
        assert!(c.counts.0 > 0 && c.counts.1 > 0 && c.counts.2 > 0 && !c.lintels.is_empty());
        let actual = bake_hash(c.map.as_ref(), &c.floors, &c.walls, &c.holes, c.counts);
        assert_eq!(actual, expected, "{mode:?}");
        let base = StaticTriSet::new(&[], &[]).expect("base");
        let merged = c.merge_into(&base).expect("merge");
        let reference_merged = base
            .merged_with_holes(&reference.floors, &reference.walls, &reference.holes)
            .expect("reference merge");
        assert_eq!(merged.state_hash(), reference_merged.state_hash());
        println!(
            "cave-carve-word {mode:?} {actual:016x} merged={:016x}",
            merged.state_hash()
        );
        if mode == Mode::Strict {
            println!(
                "regia-det-golden {{\"scenario\":\"phys_cave_carve\",\"target\":\"{}-{}\",\"status\":\"ok\",\"hash\":\"{actual:016x}\",\"agrees_with_reference\":true}}",
                std::env::consts::ARCH,
                std::env::consts::OS
            );
        }
    }
}

#[test]
fn ten_thousand_seeded_shells_match_the_reference_bit_for_bit() {
    assert!(pcg::reference_vectors_hold());
    let mut rng = Rng::new(0x4341_5645_5345_4544);
    let mut active = 0;
    let mut mouths = 0;
    for case in 0..10_000usize {
        let cols = 5 + (rng.next_u32() % 4) as usize;
        let rows = 5 + (rng.next_u32() % 4) as usize;
        let spacing = [1.0, 2.0, 8.0][case % 3];
        let frame = GridFrame {
            origin: [-8.0, 16.0],
            spacing,
            mirror_x: rng.bool(),
            height_scale: regia_phys_core::geom::height::Scale::Mul([1.0, 0.125, 2.0][case % 3]),
            ..GridFrame::default()
        };
        let diagonal = [
            Diagonal::Rising,
            Diagonal::Falling,
            Diagonal::CheckerRising,
            Diagonal::CheckerFalling,
        ][case % 4];
        let samples = (0..cols * rows)
            .map(|_| frame.height_scale.invert(rng.f32() * 4.0 + 4.0))
            .collect();
        let map = HeightGrid::new(frame, HeightInterp::two_triangle(diagonal), cols, rows, samples)
            .expect("seeded grid");
        let x = frame.origin[0] + (0.5 + rng.f32()) * spacing;
        let z = frame.origin[1] + (0.5 + rng.f32()) * spacing;
        let w = (cols as f32 - 3.0) * spacing;
        let d = (rows as f32 - 3.0) * spacing;
        let y = 9.0 + rng.f32() * 24.0;
        let slope = rng.f32() * 4.0 - 2.0;
        let a = [x, y, z];
        let b = [x, y + slope, z + d];
        let c = [x + w, y + slope, z + d];
        let e = [x + w, y, z];
        let tops = if case.is_multiple_of(13) {
            vec![]
        } else {
            vec![[a, b, c], [a, c, e]]
        };
        let roof_y = y - (1.0 + rng.f32() * 6.0);
        let roofs = if case.is_multiple_of(7) {
            vec![]
        } else {
            tops.iter()
                .map(|t| [t[0], t[2], t[1]].map(|p| [p[0], roof_y, p[2]]))
                .collect()
        };
        let sides = if case.is_multiple_of(5) {
            vec![
                [[x, 0.0, z], [x + w, 0.0, z], [x + w, y, z]],
                [[x, 0.0, z], [x + w, y, z], [x, y, z]],
            ]
        } else {
            vec![]
        };
        let mut params = partner_fixture();
        if case.is_multiple_of(11) {
            params.max_raised_samples = (rng.next_u32() % 12) as usize;
        }
        let enumeration = |cx, cz, h: &dyn Fn(usize, usize) -> f32| enumerate_grid(&map, cx, cz, h);
        let expected = reference(&map, &tops, &roofs, &sides, &params, &RoundSamples, &enumeration);
        let actual = cave_carve::carve(Mode::Strict, &map, &tops, &roofs, &sides, &params, &RoundSamples)
            .expect("valid seeded carve");
        assert_eq!(actual.counts, expected.counts, "counts case {case}");
        assert_eq!(
            tri_bits(&actual.floors),
            tri_bits(&expected.floors),
            "floors case {case}"
        );
        assert_eq!(
            tri_bits(&actual.walls),
            tri_bits(&expected.walls),
            "walls case {case}"
        );
        assert_eq!(
            tri_bits(&actual.lintels),
            tri_bits(&expected.lintels),
            "lintels case {case}"
        );
        assert_eq!(
            actual.holes.iter().map(Vec::len).collect::<Vec<_>>(),
            expected.holes.iter().map(Vec::len).collect::<Vec<_>>(),
            "holes case {case}"
        );
        assert_eq!(
            actual
                .holes
                .iter()
                .flatten()
                .flatten()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            expected
                .holes
                .iter()
                .flatten()
                .flatten()
                .map(|v| v.to_bits())
                .collect::<Vec<_>>(),
            "holes case {case}"
        );
        let bits = |map: Option<&HeightGrid>| {
            map.map(|g| g.raw_samples().iter().map(|v| v.to_bits()).collect::<Vec<_>>())
        };
        assert_eq!(
            bits(actual.map.as_ref()),
            bits(expected.map.as_ref()),
            "heights case {case}"
        );
        for r in &actual.raised {
            assert_eq!(r.before.to_bits(), map.sample(r.ix, r.iz).to_bits());
            assert_eq!(
                Some(r.after.to_bits()),
                actual.map.as_ref().map(|m| m.sample(r.ix, r.iz).to_bits())
            );
        }
        active += usize::from(actual.map.is_some());
        mouths += actual.counts.2;
    }
    assert!(
        active > 8_000 && mouths > 10_000,
        "active={active}, mouths={mouths}"
    );
}

type Tri = [[f32; 3]; 3];
type Enumeration<'a> = dyn Fn(usize, usize, &dyn Fn(usize, usize) -> f32) -> Vec<Tri> + 'a;

#[derive(Default)]
struct Carve {
    map: Option<HeightGrid>,
    floors: Vec<Tri>,
    walls: Vec<Tri>,
    lintels: Vec<Tri>,
    holes: Vec<Vec<[f32; 2]>>,
    counts: (usize, usize, usize),
}

struct Grid<'a> {
    map: &'a HeightGrid,
    params: &'a CarveParams,
    max_x: usize,
    max_z: usize,
    enumerate: &'a Enumeration<'a>,
}

impl Grid<'_> {
    fn x(&self, ix: usize) -> f32 {
        let column = if self.map.frame().mirror_x {
            self.max_x - ix
        } else {
            ix
        };
        self.map.frame().origin[0] + column as f32 * self.map.frame().spacing
    }
    fn z(&self, iz: usize) -> f32 {
        self.map.frame().origin[1] + iz as f32 * self.map.frame().spacing
    }
    fn height(&self, ix: usize, iz: usize) -> f32 {
        self.map.sample(ix, iz)
    }
    fn ix_range(&self, x0: f32, x1: f32) -> Option<(usize, usize)> {
        let f = self.map.frame();
        if f.mirror_x {
            index_range(
                self.max_x as f32 - (x1 - f.origin[0]) / f.spacing,
                self.max_x as f32 - (x0 - f.origin[0]) / f.spacing,
                self.max_x,
            )
        } else {
            index_range(
                (x0 - f.origin[0]) / f.spacing,
                (x1 - f.origin[0]) / f.spacing,
                self.max_x,
            )
        }
    }
    fn iz_range(&self, z0: f32, z1: f32) -> Option<(usize, usize)> {
        let f = self.map.frame();
        index_range(
            (z0 - f.origin[1]) / f.spacing,
            (z1 - f.origin[1]) / f.spacing,
            self.max_z,
        )
    }
}

fn cell_triangles(g: &Grid<'_>, cx: usize, cz: usize, h: &dyn Fn(usize, usize) -> f32) -> Vec<Tri> {
    (g.enumerate)(cx, cz, h)
}

fn reference(
    map: &HeightGrid,
    tops: &[Tri],
    roofs: &[Tri],
    sides: &[Tri],
    params: &CarveParams,
    quantizer: &dyn HeightQuantizer,
    enumerate: &Enumeration<'_>,
) -> Carve {
    if tops.is_empty() {
        return Carve::default();
    }
    let g = Grid {
        map,
        params,
        max_x: map.cols() - 1,
        max_z: map.rows() - 1,
        enumerate,
    };

    // The top of the rock over each sample the classes cover.
    let mut raised: BTreeMap<(usize, usize), f32> = BTreeMap::new();
    rasterise(&g, tops, |(ix, iz), top| {
        if top <= g.height(ix, iz) + params.raise_min {
            return;
        }
        let room = raised.len() < params.max_raised_samples;
        let v = match raised.entry((ix, iz)) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) if room => e.insert(top),
            std::collections::btree_map::Entry::Vacant(_) => return,
        };
        *v = v.max(top);
    });
    if raised.is_empty() {
        return Carve::default();
    }
    // Raised samples under a roof with room over the ground: the hollow of the cave. The rest of
    // the raised samples are solid rock up to the top.
    // The lowest such roof over each, the piece's opening height there.
    let mut roof_at: BTreeMap<(usize, usize), f32> = BTreeMap::new();
    rasterise(&g, roofs, |k, roof| {
        if raised.contains_key(&k) && roof >= g.height(k.0, k.1) + params.hollow_min {
            let v = roof_at.entry(k).or_insert(roof);
            *v = v.min(roof);
        }
    });
    let hollow: BTreeSet<(usize, usize)> = roof_at.keys().copied().collect();
    let quantised: BTreeMap<(usize, usize), f32> = raised
        .iter()
        .map(|(&k, &top)| (k, quantizer.raw_sample(top, map.frame().height_scale)))
        .collect();
    let new_h = |ix: usize, iz: usize| -> f32 {
        quantised
            .get(&(ix, iz))
            .map_or_else(|| g.height(ix, iz), |&r| map.frame().height_scale.apply(r))
    };
    // The cave's floor: the old ground in the hollow, the rock's top elsewhere.
    let floor_h = |ix: usize, iz: usize| -> f32 {
        if hollow.contains(&(ix, iz)) {
            g.height(ix, iz)
        } else {
            new_h(ix, iz)
        }
    };

    // Cells with a hollow corner, and which of them are mouths: open on low ground.
    let mut cells: BTreeSet<(usize, usize)> = BTreeSet::new();
    for &(ix, iz) in &hollow {
        for (cx, cz) in [
            (ix.wrapping_sub(1), iz.wrapping_sub(1)),
            (ix, iz.wrapping_sub(1)),
            (ix.wrapping_sub(1), iz),
            (ix, iz),
        ] {
            if cx < g.max_x && cz < g.max_z {
                cells.insert((cx, cz));
            }
        }
    }
    let corners = |cx: usize, cz: usize| [(cx, cz), (cx + 1, cz), (cx, cz + 1), (cx + 1, cz + 1)];
    // The piece's opening height over a cell: its lowest roof over the hollow corners.
    let opening = |cx: usize, cz: usize| {
        corners(cx, cz)
            .iter()
            .filter_map(|k| roof_at.get(k))
            .copied()
            .fold(f32::MAX, f32::min)
    };
    // Every face of the pieces, with its box, for the test that a cell is open through them.
    let faces: Vec<(Tri, [f32; 3], [f32; 3])> = tops
        .iter()
        .chain(roofs)
        .chain(sides)
        .map(|t| {
            let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
            for p in t {
                for i in 0..3 {
                    lo[i] = lo[i].min(p[i]);
                    hi[i] = hi[i].max(p[i]);
                }
            }
            (*t, lo, hi)
        })
        .collect();
    let blocked = |p: [f32; 3], q: [f32; 3]| {
        faces.iter().any(|(t, lo, hi)| {
            (0..3).all(|i| p[i].min(q[i]) <= hi[i] && p[i].max(q[i]) >= lo[i]) && segment_crosses(p, q, t)
        })
    };
    let mouths: BTreeSet<(usize, usize)> = cells
        .iter()
        .copied()
        .filter(|&(cx, cz)| {
            let top = opening(cx, cz);
            let ks = corners(cx, cz);
            ks.iter().filter(|k| hollow.contains(k)).any(|&(hx, hz)| {
                ks.iter().filter(|k| !quantised.contains_key(k)).any(|&(ox, oz)| {
                    let (floor, ground) = (g.height(hx, hz), g.height(ox, oz));
                    // Low ground beside the rock, room under the piece's roof, and nothing of
                    // the piece between the two corners at a craft's height.
                    let y = floor.max(ground) + params.mouth_headroom * 0.5;
                    ground < new_h(hx, hz) - params.mouth_headroom
                        && top >= floor.max(ground) + params.mouth_headroom
                        && !blocked([g.x(hx), y, g.z(hz)], [g.x(ox), y, g.z(oz)])
                })
            })
        })
        .collect();

    // The covered ground: every cave cell, and the cells round a mouth (the hole's edge).
    let mut floor_cells = cells.clone();
    for &(cx, cz) in &mouths {
        for dz in 0..3usize {
            for dx in 0..3usize {
                let (x, z) = ((cx + dx).wrapping_sub(1), (cz + dz).wrapping_sub(1));
                if x < g.max_x && z < g.max_z {
                    floor_cells.insert((x, z));
                }
            }
        }
    }
    let mut out = Carve {
        counts: (quantised.len(), cells.len(), mouths.len()),
        ..Carve::default()
    };
    out.lintels = lintels(&g, &mouths, &opening, &new_h, &floor_h);
    out.walls.extend(out.lintels.iter().copied());
    for &(cx, cz) in &floor_cells {
        for t in cell_triangles(&g, cx, cz, &floor_h) {
            if normal_y(&t) >= params.floor_min_ny {
                out.floors.push(t);
            } else {
                out.walls.push(t);
            }
        }
    }
    // The roof: the raised cells over the hollow facing down, flat enough to be ceilings, and
    // every face of a cell closed on low ground (the piece's side stands between), so a craft
    // inside is held where the rock is drawn.
    for &(cx, cz) in &cells {
        if mouths.contains(&(cx, cz)) {
            continue;
        }
        let side = corners(cx, cz).iter().any(|k| !quantised.contains_key(k));
        for t in cell_triangles(&g, cx, cz, &new_h) {
            let down = [t[0], t[2], t[1]];
            if side || normal_y(&down) <= -params.ceiling_min_ny {
                out.walls.push(down);
            }
        }
    }
    // Mouth holes, one rectangle per run of cells along a row.
    let mut rows: Vec<(usize, usize)> = mouths.iter().map(|&(x, z)| (z, x)).collect();
    rows.sort_unstable();
    let rect = |cz: usize, a: usize, b: usize| {
        let (x0, x1) = (g.x(b + 1), g.x(a));
        let (z0, z1) = (g.z(cz), g.z(cz + 1));
        vec![[x0, z0], [x1, z0], [x1, z1], [x0, z1]]
    };
    let mut run: Option<(usize, usize, usize)> = None;
    for (cz, cx) in rows {
        run = match run {
            Some((rz, a, b)) if rz == cz && b + 1 == cx => Some((rz, a, cx)),
            Some((rz, a, b)) => {
                out.holes.push(rect(rz, a, b));
                Some((cz, cx, cx))
            }
            None => Some((cz, cx, cx)),
        };
    }
    if let Some((rz, a, b)) = run {
        out.holes.push(rect(rz, a, b));
    }

    let mut new_map = map.clone();
    for (&(ix, iz), &raw) in &quantised {
        // In range by construction.
        new_map.set_raw_sample(ix, iz, raw);
    }
    new_map.rebuild_peaks();
    out.map = Some(new_map);
    out
}

fn index_range(lo: f32, hi: f32, max: usize) -> Option<(usize, usize)> {
    if !(lo.is_finite() && hi.is_finite()) || hi < 0.0 || lo > max as f32 {
        return None;
    }
    let a = lo.max(0.0).ceil() as usize;
    let b = (hi.min(max as f32)) as usize;
    (a <= b).then_some((a, b))
}

/// The unit normal's y of `t`, wound as given.
fn normal_y(t: &Tri) -> f32 {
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
fn segment_crosses(p: [f32; 3], q: [f32; 3], t: &Tri) -> bool {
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
fn clip_where(t: &Tri, d: [f32; 3]) -> Vec<Tri> {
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

/// For every sample under one of `tris`, `f(sample, height of the triangle there)`.
fn rasterise(g: &Grid<'_>, tris: &[Tri], mut f: impl FnMut((usize, usize), f32)) {
    for t in tris {
        let (mut lo, mut hi) = ([f32::MAX; 2], [f32::MIN; 2]);
        for p in t {
            (lo[0], lo[1], hi[0], hi[1]) =
                (lo[0].min(p[0]), lo[1].min(p[2]), hi[0].max(p[0]), hi[1].max(p[2]));
        }
        let (Some((ix0, ix1)), Some((iz0, iz1))) = (g.ix_range(lo[0], hi[0]), g.iz_range(lo[1], hi[1]))
        else {
            continue;
        };
        for iz in iz0..=iz1 {
            for ix in ix0..=ix1 {
                if let Some(y) = height_on_tri(t[0], t[1], t[2], g.x(ix), g.z(iz), g.params.edge_slack) {
                    f((ix, iz), y);
                }
            }
        }
    }
}

fn lintels(
    g: &Grid<'_>,
    mouths: &BTreeSet<(usize, usize)>,
    opening: &dyn Fn(usize, usize) -> f32,
    new_h: &dyn Fn(usize, usize) -> f32,
    floor_h: &dyn Fn(usize, usize) -> f32,
) -> Vec<Tri> {
    let mut out = Vec::new();
    for &(cx, cz) in mouths {
        let top = opening(cx, cz);
        let over = |i: usize, j: usize| new_h(i, j).max(top);
        out.extend(cell_triangles(g, cx, cz, &over));
        for f in cell_triangles(g, cx, cz, floor_h) {
            for c in clip_where(&f, f.map(|p| top - p[1])) {
                out.push([c[0], c[2], c[1]].map(|p| [p[0], top, p[2]]));
            }
        }
        let centre = [(g.x(cx) + g.x(cx + 1)) * 0.5, (g.z(cz) + g.z(cz + 1)) * 0.5];
        // Each edge round the cell, with the cell across it.
        let edges = [
            ((cx, cz), (cx + 1, cz), (cx, cz.wrapping_sub(1))),
            ((cx + 1, cz), (cx + 1, cz + 1), (cx + 1, cz)),
            ((cx + 1, cz + 1), (cx, cz + 1), (cx, cz + 1)),
            ((cx, cz + 1), (cx, cz), (cx.wrapping_sub(1), cz)),
        ];
        for (a, b, across) in edges {
            if mouths.contains(&across) && opening(across.0, across.1) <= top {
                continue;
            }
            let (ha, hb) = (over(a.0, a.1), over(b.0, b.1));
            let p = |k: (usize, usize), y: f32| [g.x(k.0), y, g.z(k.1)];
            let (a_low, b_low, a_top, b_top) = (p(a, top), p(b, top), p(a, ha), p(b, hb));
            for (t, tall) in [
                ([a_low, b_low, b_top], hb > top),
                ([a_low, b_top, a_top], ha > top),
            ] {
                if !tall {
                    continue;
                }
                // Wound so its normal points away from the cell's centre.
                let u = [t[1][0] - t[0][0], t[1][1] - t[0][1], t[1][2] - t[0][2]];
                let v = [t[2][0] - t[0][0], t[2][1] - t[0][1], t[2][2] - t[0][2]];
                let (nx, nz) = (u[1] * v[2] - u[2] * v[1], u[0] * v[1] - u[1] * v[0]);
                let mid = [
                    (a_low[0] + b_low[0]) * 0.5 - centre[0],
                    (a_low[2] + b_low[2]) * 0.5 - centre[1],
                ];
                out.push(if nx * mid[0] + nz * mid[1] < 0.0 {
                    [t[0], t[2], t[1]]
                } else {
                    t
                });
            }
        }
    }
    out
}
