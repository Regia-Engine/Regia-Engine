// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 10: the integer queries against committed vector tables, closed forms and brute force.
//!
//! The tables in `tests/fixtures/query_*.txt` hold one query and its answer per line, written by the slow reference in
//! `query_reference`; `write_the_vector_tables` (ignored) writes them again. They are plain integers, so every target
//! must give the same lines.

mod common;
mod query_reference;

use std::num::NonZeroUsize;

use common::{COARSE, FINE, SplitMix64, VOLUMES, base, gen_log};
use query_reference::{Slow, column_row, directions, probe_row, segment_row};
use regia_voxel_core::{
    BRICK_VOXELS, BrickCoord, CrossingBuf, CrossingKind, CsgMode, DIST_CLAMP, DIST_ONE, FieldError,
    MAX_CROSSINGS, Material, Op, OpReport, PROBE_DIRS, PROBE_HEIGHTS, Shape, VOXEL_MM_ALLOWED, VolumeId,
    VolumeSpec, Voxel, VoxelField, replay,
};

const COLUMNS: &str = include_str!("fixtures/query_column.txt");
const SEGMENTS: &str = include_str!("fixtures/query_segment.txt");
const PROBES: &str = include_str!("fixtures/query_probe.txt");

/// A field after the first `ops` generated ops.
fn dug(ops: usize) -> VoxelField {
    let one = NonZeroUsize::new(1).expect("one thread");
    replay(&base(), &gen_log(ops), one).expect("every generated op is valid")
}

/// The field the tables are written on.
fn table_field() -> VoxelField {
    dug(60)
}

fn small(x: i64) -> i32 {
    i32::try_from(x).expect("a query coordinate")
}

fn volume(q: &[i64]) -> VolumeId {
    VolumeId(u16::try_from(q[0]).expect("a volume id"))
}

fn triple(q: &[i64]) -> [i32; 3] {
    [small(q[0]), small(q[1]), small(q[2])]
}

fn clip(q: &[i64]) -> Option<[[i32; 2]; 2]> {
    (q[0] != 0).then(|| [[small(q[1]), small(q[2])], [small(q[3]), small(q[4])]])
}

/// The crate's answer to a column row, in the reference's form.
fn column_answer(field: &VoxelField, q: &[i64]) -> Vec<i64> {
    let mut buf = CrossingBuf::new();
    field
        .column(volume(q), small(q[1]), small(q[2]), &mut buf)
        .expect("the line is in the box");
    let mut out = vec![i64::from(buf.overflowed())];
    for c in buf.as_slice() {
        out.extend([i64::from(c.y_mm), i64::from(c.kind == CrossingKind::Roof)]);
        out.extend(c.gradient);
        out.push(i64::from(c.material.0));
    }
    out
}

/// The crate's answer to a segment row.
fn segment_answer(field: &VoxelField, q: &[i64]) -> Vec<i64> {
    let hit = field
        .segment(volume(q), triple(&q[1..]), triple(&q[4..]), clip(&q[7..]))
        .expect("a known volume");
    hit.map_or_else(Vec::new, |h| {
        let mut out = vec![i64::try_from(h.t_q32).expect("t fits")];
        out.extend(h.point_mm.map(i64::from));
        out.extend(h.gradient);
        out
    })
}

/// The crate's answer to a probe row.
fn probe_answer(field: &VoxelField, q: &[i64]) -> Vec<i64> {
    let push = field
        .probe_disc(
            volume(q),
            triple(&q[1..]),
            small(q[4]),
            [small(q[5]), small(q[6])],
            clip(&q[7..]),
        )
        .expect("a known volume");
    vec![
        i64::from(push.xz_mm[0]),
        i64::from(push.xz_mm[1]),
        i64::from(push.contacts),
    ]
}

/// A row of a table: the query and its answer.
type Row = (Vec<i64>, Vec<i64>);

/// The state term a table was written on, and its rows.
fn parse(table: &str) -> (u64, Vec<Row>) {
    let ints = |s: &str| -> Vec<i64> {
        s.split_whitespace()
            .map(|w| w.parse().expect("an integer"))
            .collect()
    };
    let mut term = 0;
    let mut rows = Vec::new();
    for line in table.lines().filter(|l| !l.is_empty() && !l.starts_with('#')) {
        if let Some(value) = line.strip_prefix("state_term ") {
            term = value.trim().parse().expect("a state term");
            continue;
        }
        let (query, answer) = line.split_once('|').expect("query | answer");
        rows.push((ints(query), ints(answer)));
    }
    (term, rows)
}

type Answer = fn(&VoxelField, &[i64]) -> Vec<i64>;

/// Checks a table's field, then every row against the crate and against the reference; returns the rows.
fn check(table: &str, answer: Answer, reference: Answer) -> Vec<Row> {
    let field = table_field();
    let (term, rows) = parse(table);
    assert_eq!(field.state_term(), term, "the table was written on this field");
    for (query, expected) in &rows {
        assert_eq!(&answer(&field, query), expected, "the crate at {query:?}");
        assert_eq!(&reference(&field, query), expected, "the reference at {query:?}");
    }
    rows
}

#[test]
fn column_crossings_match_the_vector_table() {
    let rows = check(COLUMNS, column_answer, column_row);
    // The table exercises columns with several floors and roofs, and more than one material.
    assert!(rows.len() >= 150);
    assert!(rows.iter().filter(|(_, a)| a.len() > 1 + 2 * 6).count() >= 10);
    for material in 1..=3 {
        assert!(
            rows.iter()
                .any(|(_, a)| a[1..].chunks(6).any(|c| c[5] == material))
        );
    }
}

#[test]
fn segment_hits_match_the_vector_table() {
    let rows = check(SEGMENTS, segment_answer, segment_row);
    assert!(rows.len() >= 200);
    // Misses, solid starts and hits along the way all occur.
    let hits = |f: &dyn Fn(&[i64]) -> bool| rows.iter().filter(|(_, a)| f(a)).count();
    assert!(hits(&|a| a.is_empty()) >= 20);
    assert!(hits(&|a| a.first() == Some(&0)) >= 20);
    assert!(hits(&|a| a.first().is_some_and(|&t| t > 0)) >= 60);
}

#[test]
fn probe_disc_matches_the_vector_table() {
    let rows = check(PROBES, probe_answer, probe_row);
    assert!(rows.len() >= 80);
    assert!(rows.iter().filter(|(_, a)| a[2] > 0).count() >= 30);
    assert!(rows.iter().filter(|(_, a)| a[2] == 0).count() >= 5);
    assert_eq!(directions().len(), PROBE_DIRS);
    assert!(
        rows.iter()
            .all(|(_, a)| a[2] <= (PROBE_DIRS * PROBE_HEIGHTS) as i64)
    );
}

/// A point of a volume's box, now and then on the lattice.
fn inside(rng: &mut SplitMix64, spec: &VolumeSpec) -> [i64; 3] {
    let (lo, hi) = spec.box_mm();
    let v = i64::from(spec.voxel_mm);
    let on_lattice = rng.below(4) == 0;
    [0, 1, 2].map(|a| {
        let p = i64::from(rng.range(small(lo[a]), small(hi[a])));
        if on_lattice { p - (p - lo[a]) % v } else { p }
    })
}

/// An XZ rectangle inside a volume's box, or none (all zeros).
fn some_clip(rng: &mut SplitMix64, spec: &VolumeSpec) -> [i64; 5] {
    if rng.below(3) != 0 {
        return [0; 5];
    }
    let (a, b) = (inside(rng, spec), inside(rng, spec));
    [1, a[0].min(b[0]), a[2].min(b[2]), a[0].max(b[0]), a[2].max(b[2])]
}

fn column_queries(rng: &mut SplitMix64, count: usize) -> Vec<Vec<i64>> {
    (0..count)
        .map(|i| {
            let spec = VOLUMES[i % 2];
            let p = inside(rng, &spec);
            vec![i64::from(spec.id.0), p[0], p[2]]
        })
        .collect()
}

/// Segments of six kinds: between points of the box, from outside through it, along one axis (often on a lattice
/// line), along a lattice diagonal through corners, of length zero, and across a face.
fn segment_queries(rng: &mut SplitMix64, count: usize) -> Vec<Vec<i64>> {
    (0..count)
        .map(|i| {
            let spec = VOLUMES[i % 2];
            let v = i64::from(spec.voxel_mm);
            let from = inside(rng, &spec);
            let (from, to) = match (i / 2) % 6 {
                0 => (from, inside(rng, &spec)),
                1 => {
                    let far = |p: [i64; 3], rng: &mut SplitMix64| {
                        p.map(|c| c + i64::from(rng.range(-40_000, 40_000)))
                    };
                    (far(from, rng), far(from, rng))
                }
                2 => {
                    let mut to = from;
                    to[usize::try_from(rng.below(3)).expect("an axis")] +=
                        i64::from(rng.range(-9_000, 9_000));
                    (from, to)
                }
                3 => {
                    // Eight cells through eight lattice corners.
                    let (lo, _) = spec.box_mm();
                    let corner = [0, 1, 2].map(|a| from[a] - (from[a] - lo[a]) % v);
                    let step = [0, 1, 2].map(|_| i64::from(rng.range(-1, 1)));
                    (corner, [0, 1, 2].map(|a| corner[a] + 8 * v * step[a]))
                }
                4 => (from, from),
                _ => {
                    let mut to = inside(rng, &spec);
                    to[1] += 12_000;
                    (to, from)
                }
            };
            let mut row = vec![i64::from(spec.id.0)];
            row.extend(from);
            row.extend(to);
            row.extend(some_clip(rng, &spec));
            row
        })
        .collect()
}

fn probe_queries(rng: &mut SplitMix64, count: usize) -> Vec<Vec<i64>> {
    (0..count)
        .map(|i| {
            let spec = VOLUMES[i % 2];
            let p = inside(rng, &spec);
            let mut row = vec![i64::from(spec.id.0), p[0], p[1], p[2]];
            let low = p[1] - i64::from(rng.range(0, 1_500));
            row.extend([
                i64::from(rng.range(200, 4_500)),
                low,
                low + i64::from(rng.range(0, 3_000)),
            ]);
            row.extend(some_clip(rng, &spec));
            row
        })
        .collect()
}

/// Writes the three tables with the reference. Run it by hand after an intended change of the § 10 rules, together
/// with a `VOXEL_BITS_VERSION` bump: `cargo test -p regia_voxel_core --test queries -- --ignored`.
#[test]
#[ignore = "writes the committed vector tables"]
fn write_the_vector_tables() {
    let field = table_field();
    let mut rng = SplitMix64::new(0x0122_0010_0000_0001);
    // Air points are rare in a random draw of a mostly solid field, so half of the probes and segments start in air.
    let slow = [Slow::new(&field, 1), Slow::new(&field, 2)];
    let airy = |queries: Vec<Vec<i64>>, count: usize| {
        let in_air = |q: &Vec<i64>| {
            slow[usize::try_from(q[0]).expect("an id") - 1].solid_at([q[1], q[2], q[3]]) == Some(false)
        };
        let (air, rest): (Vec<_>, Vec<_>) = queries.into_iter().partition(in_air);
        let mut rows: Vec<_> = air.into_iter().take(count * 3 / 4).collect();
        let more = count - rows.len();
        rows.extend(rest.into_iter().take(more));
        rows
    };
    let mut columns = column_queries(&mut rng, 200);
    // Columns with several floors are as rare: more of them, from their own generator.
    let several = |q: &Vec<i64>| column_row(&field, q).len() > 1 + 2 * 6;
    let more = column_queries(&mut SplitMix64::new(0x0122_0010_0000_0004), 4_000);
    columns.extend(more.into_iter().filter(several).take(24));
    let segments = airy(segment_queries(&mut rng, 1_200), 260);
    let probes = airy(probe_queries(&mut rng, 600), 120);
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let tables: [(&str, &str, Vec<Vec<i64>>, Answer); 3] = [
        (
            "query_column.txt",
            "volume x z | overflowed (y kind gx gy gz material)...",
            columns,
            column_row,
        ),
        (
            "query_segment.txt",
            "volume from(3) to(3) clipped x0 z0 x1 z1 | t_q32 point(3) gradient(3)",
            segments,
            segment_row,
        ),
        (
            "query_probe.txt",
            "volume centre(3) radius band(2) clipped x0 z0 x1 z1 | x z contacts",
            probes,
            probe_row,
        ),
    ];
    let words = |row: &[i64]| row.iter().map(i64::to_string).collect::<Vec<_>>().join(" ");
    for (name, header, queries, reference) in tables {
        let mut text = format!(
            "# Spec 122 section 10 vectors, written by tests/query_reference (write_the_vector_tables).\n# {header}\n\
             state_term {}\n",
            field.state_term()
        );
        for query in queries {
            text += &format!("{} | {}\n", words(&query), words(&reference(&field, &query)));
        }
        std::fs::write(dir.join(name), text).expect("the fixture writes");
    }
}

#[test]
fn queries_match_the_reference_on_seeded_fields() {
    let mut rng = SplitMix64::new(0x0122_0010_0000_0002);
    for ops in [3, 25, 200] {
        let field = dug(ops);
        for q in column_queries(&mut rng, 60) {
            assert_eq!(
                column_answer(&field, &q),
                column_row(&field, &q),
                "{ops} ops, column {q:?}"
            );
        }
        for q in segment_queries(&mut rng, 240) {
            assert_eq!(
                segment_answer(&field, &q),
                segment_row(&field, &q),
                "{ops} ops, segment {q:?}"
            );
        }
        for q in probe_queries(&mut rng, 40) {
            assert_eq!(
                probe_answer(&field, &q),
                probe_row(&field, &q),
                "{ops} ops, probe {q:?}"
            );
        }
        for i in 0..400 {
            let spec = VOLUMES[i % 2];
            // One millimetre past each face as well as inside.
            let p = inside(&mut rng, &spec).map(|c| c + i64::from(rng.range(-1, 1)));
            let answer = field.solid_at(spec.id, triple(&p));
            match Slow::new(&field, i64::from(spec.id.0)).solid_at(p) {
                Some(solid) => assert_eq!(answer, Ok(solid), "{ops} ops, {p:?}"),
                None => assert_eq!(answer, Err(FieldError::OutOfVolume), "{ops} ops, {p:?}"),
            }
        }
    }
}

/// A volume whose rock ends at a height given per lattice level: `dist(level)` for the whole level, material 7.
fn layered(spec: VolumeSpec, dist: impl Fn(i64) -> i64) -> VoxelField {
    let mut field = VoxelField::new(&[spec], Material::AIR).expect("a valid volume");
    let clamp = i64::from(DIST_CLAMP);
    for z in 0..spec.bricks[2] {
        for y in 0..spec.bricks[1] {
            let voxels: [Voxel; BRICK_VOXELS] = std::array::from_fn(|i| {
                let level = i64::from(y) * 8 + i64::try_from((i / 8) % 8).expect("a level");
                let dist = i16::try_from(dist(level).clamp(-clamp, clamp)).expect("clamped");
                let material = if dist < 0 { Material(7) } else { Material::AIR };
                Voxel { dist, material }
            });
            for x in 0..spec.bricks[0] {
                let [x, y, z] = [x, y, z].map(|c| u8::try_from(c).expect("a brick"));
                let volume = spec.id;
                field
                    .write_brick(BrickCoord { volume, x, y, z }, &voxels)
                    .expect("canonical voxels");
            }
        }
    }
    field
}

#[test]
fn column_of_a_flat_floor_is_exact() {
    let mut buf = CrossingBuf::new();
    for voxel_mm in VOXEL_MM_ALLOWED {
        let v = i64::from(voxel_mm);
        let spec = VolumeSpec {
            id: VolumeId(5),
            voxel_mm,
            origin_mm: [-4_000, -9_000, 2_000],
            bricks: [2, 3, 2],
            rim: 4,
            below: Material(1),
            above: Material::AIR,
        };
        // Every height over one voxel, across a brick edge (levels 7 and 8), in steps that reach each kind of offset.
        for offset in (0..=v).step_by(usize::try_from(v / 125).expect("a step")) {
            let height = 7 * v + offset;
            let field = layered(spec, |level| {
                ((level * v - height) * i64::from(DIST_ONE)).div_euclid(v)
            });
            for (x, z) in [(-4_000, 2_000), (-3_999, 2_001), (-3_250, 3_000), (-2_126, 3_874)] {
                field
                    .column(spec.id, x, z, &mut buf)
                    .expect("the line is in the box");
                assert!(!buf.overflowed());
                let [floor] = buf.as_slice() else {
                    panic!(
                        "one floor at {height} of {voxel_mm} mm voxels: {:?}",
                        buf.as_slice()
                    );
                };
                assert_eq!((floor.kind, floor.material), (CrossingKind::Floor, Material(7)));
                assert_eq!((floor.gradient[0], floor.gradient[2]), (0, 0));
                assert!(floor.gradient[1] > 0, "the gradient points up into air");
                let error = i64::from(floor.y_mm) - (-9_000 + height);
                // Exact when both levels store their distance without rounding; else within the stored 1/4096 voxel
                // (under a millimetre) and the floor rounding.
                if offset * i64::from(DIST_ONE) % v == 0 {
                    assert_eq!(error, 0, "{offset} mm into a {voxel_mm} mm voxel");
                } else {
                    assert!(
                        (-1..=1).contains(&error),
                        "{offset} mm into a {voxel_mm} mm voxel: {error}"
                    );
                }
            }
        }
    }
}

/// The parameters at which the closed segment is inside the closed cell, as `(first, last, denominator)`.
fn cell_span(lo: [i128; 3], v: i128, from: [i128; 3], to: [i128; 3]) -> Option<(i128, i128, i128)> {
    // Start with 0..=1 and cut with each slab, over one common denominator.
    let d = [0, 1, 2].map(|a| to[a] - from[a]);
    let den: i128 = d.iter().filter(|&&d| d != 0).map(|d| d.abs()).product();
    let (mut first, mut last) = (0, den);
    for a in 0..3 {
        if d[a] == 0 {
            if from[a] < lo[a] || from[a] > lo[a] + v {
                return None;
            }
            continue;
        }
        let scale = den / d[a];
        let (p, q) = ((lo[a] - from[a]) * scale, (lo[a] + v - from[a]) * scale);
        first = first.max(p.min(q));
        last = last.min(p.max(q));
    }
    (first <= last).then_some((first, last, den))
}

#[test]
fn segment_never_skips_a_solid_cell() {
    let mut rng = SplitMix64::new(0x0122_0010_0000_0003);
    let one: i128 = 1 << 32;
    let (mut crossed, mut grazed) = (0, 0);
    for ops in [12, 80] {
        let field = dug(ops);
        // Every solid cell of the first volume, found by reading its corners.
        let slow = Slow::new(&field, i64::from(FINE.id.0));
        let n = FINE.points().map(i128::from);
        let v = i128::from(FINE.voxel_mm);
        let mut solid = Vec::new();
        for z in 0..n[2] - 1 {
            for y in 0..n[1] - 1 {
                for x in 0..n[0] - 1 {
                    if slow.is_solid_cell([x, y, z]) {
                        solid.push([x * v, y * v, z * v]);
                    }
                }
            }
        }
        assert!(solid.len() > 1_000, "{} solid cells", solid.len());
        for q in segment_queries(&mut rng, 480) {
            if q[0] != i64::from(FINE.id.0) {
                continue;
            }
            // Unclipped: a clip may end the search before a cell.
            let (from, to) = (triple(&q[1..]), triple(&q[4..]));
            let hit = field.segment(FINE.id, from, to, None).expect("a known volume");
            let (from, to) = (from.map(i128::from), to.map(i128::from));
            // The latest parameter the first solid cell on the segment allows. A cell met in one point counts when that
            // point is a whole parameter (a lattice diagonal through its corner): between two parameters there is
            // nothing to evaluate.
            let mut bound: Option<i128> = None;
            for &lo in &solid {
                let Some((first, last, den)) = cell_span(lo, v, from, to) else {
                    continue;
                };
                let whole = first * one % den == 0;
                if first < last || whole {
                    crossed += usize::from(first < last);
                    grazed += usize::from(first == last);
                    let t = (first * one + den - 1) / den;
                    bound = Some(bound.map_or(t, |b| b.min(t)));
                }
            }
            if let Some(bound) = bound {
                let hit = hit.unwrap_or_else(|| panic!("{q:?} skips a solid cell at {bound}"));
                assert!(
                    i128::from(hit.t_q32) <= bound,
                    "{q:?} hits at {}, a solid cell at {bound}",
                    hit.t_q32
                );
            }
        }
    }
    assert!(
        crossed > 1_000 && grazed > 100,
        "{crossed} crossed, {grazed} grazed"
    );
}

#[test]
fn column_overflow_is_reported() {
    let spec = VolumeSpec {
        id: VolumeId(9),
        bricks: [2, 6, 2],
        ..FINE
    };
    // Levels 0..=last alternate solid and air, then stay as `last`: `last` crossings.
    let stripes = |last: i64| {
        layered(spec, move |level| {
            if level.min(last) % 2 == 0 {
                -i64::from(DIST_ONE)
            } else {
                i64::from(DIST_ONE)
            }
        })
    };
    let mut buf = CrossingBuf::new();
    let full = i64::try_from(MAX_CROSSINGS).expect("fits");
    for (last, kept, overflowed) in [
        (47, MAX_CROSSINGS, true),
        (full + 1, MAX_CROSSINGS, true),
        (full, MAX_CROSSINGS, false),
        (3, 3, false),
    ] {
        let field = stripes(last);
        field.column(spec.id, 600, 700, &mut buf).expect("in the box");
        assert_eq!(
            (buf.as_slice().len(), buf.overflowed()),
            (kept, overflowed),
            "{last} crossings"
        );
        // The lowest crossings are the ones kept, each halfway between its two levels.
        for (i, c) in buf.as_slice().iter().enumerate() {
            let kind = if i % 2 == 0 {
                CrossingKind::Floor
            } else {
                CrossingKind::Roof
            };
            assert_eq!(
                (c.y_mm, c.kind),
                (250 * small(i64::try_from(i).expect("fits")) + 125, kind)
            );
        }
    }
    // A refused call leaves no crossing of the call before it.
    let field = stripes(47);
    field.column(spec.id, 600, 700, &mut buf).expect("in the box");
    assert_eq!(
        field.column(spec.id, -1, 700, &mut buf),
        Err(FieldError::OutOfVolume)
    );
    assert!(buf.as_slice().is_empty() && !buf.overflowed());
}

#[test]
fn queries_refuse_an_unknown_volume() {
    let field = base();
    let id = VolumeId(3);
    let unknown = FieldError::UnknownVolume(id);
    let mut buf = CrossingBuf::new();
    assert_eq!(field.solid_at(id, [0; 3]), Err(unknown.clone()));
    assert_eq!(field.column(id, 0, 0, &mut buf), Err(unknown.clone()));
    assert_eq!(field.segment(id, [0; 3], [1; 3], None), Err(unknown.clone()));
    assert_eq!(field.probe_disc(id, [0; 3], 1, [0, 1], None), Err(unknown));
}

/// The largest legal volume, its box starting at `origin`: rock with the strongest distances of both signs in the
/// corner bricks and the middle one.
fn largest(origin: i64) -> VoxelField {
    let spec = VolumeSpec {
        id: VolumeId(1_023),
        voxel_mm: 1_000,
        origin_mm: [small(origin); 3],
        bricks: [128; 3],
        rim: 4,
        below: Material(1),
        above: Material::AIR,
    };
    let mut field = VoxelField::new(&[spec], Material(255)).expect("a valid volume");
    let voxels: [Voxel; BRICK_VOXELS] = std::array::from_fn(|i| {
        if (i / 64 + i / 8 + i).is_multiple_of(2) {
            Voxel::AIR
        } else {
            Voxel::solid(Material(200))
        }
    });
    let volume = spec.id;
    for i in 0..8 {
        let [x, y, z] = [i & 1, (i >> 1) & 1, i >> 2].map(|b: u8| b * 127);
        field
            .write_brick(BrickCoord { volume, x, y, z }, &voxels)
            .expect("canonical voxels");
    }
    // Air through the middle, so a segment can cross most of the box.
    for x in 1..127 {
        let at = BrickCoord {
            volume,
            x,
            y: 64,
            z: 64,
        };
        field
            .write_brick(at, &[Voxel::AIR; BRICK_VOXELS])
            .expect("canonical voxels");
    }
    field
}

#[test]
fn extreme_coordinates_do_not_overflow() {
    let (min, max) = (i64::from(i32::MIN), i64::from(i32::MAX));
    // The lowest and highest origins a volume of 1 m voxels can have, one that ends just inside `i32`, and 0. The
    // box over the highest origin reaches past `i32`.
    let lowest = -2_147_483_000;
    let highest = 2_147_483_000;
    for origin in [lowest, 0, highest - 1_023_000, highest] {
        let field = largest(origin);
        let id = 1_023;
        // Test builds check arithmetic, so an `i64` overflow in a query panics here; the reference works in `i128`.
        let end = (origin + 1_023_000).min(max);
        let middle = (origin + 516_300).min(max);
        for x in [origin, origin + 1, middle, end - 1, end] {
            for z in [origin, origin + 333, end] {
                let q = [id, x, z];
                assert_eq!(
                    column_answer(&field, &q),
                    column_row(&field, &q),
                    "origin {origin}, {q:?}"
                );
            }
        }
        let corner = [origin, origin, origin];
        let points = [
            [min; 3],
            [max; 3],
            [min, max, min],
            [max, min, max],
            [min, middle, middle],
            [max, middle, middle],
            corner,
            [end; 3],
            [middle; 3],
        ];
        for from in points {
            for to in points {
                for clip in [[0, 0, 0, 0, 0], [1, min, min, max, max], [1, max, max, min, min]] {
                    let mut q = vec![id];
                    q.extend(from);
                    q.extend(to);
                    q.extend(clip);
                    assert_eq!(
                        segment_answer(&field, &q),
                        segment_row(&field, &q),
                        "origin {origin}, {q:?}"
                    );
                }
            }
            for (radius, band) in [
                (max, [min, max]),
                (max, [middle, middle]),
                (min, [min, max]),
                (1, [max, min]),
            ] {
                let mut q = vec![id];
                q.extend(from);
                q.push(radius);
                q.extend(band);
                q.extend([0; 5]);
                assert_eq!(
                    probe_answer(&field, &q),
                    probe_row(&field, &q),
                    "origin {origin}, {q:?}"
                );
            }
        }
        for p in points {
            let inside = p.iter().all(|&c| c >= origin && c <= origin + 1_023_000);
            assert_eq!(
                field.solid_at(VolumeId(1_023), triple(&p)).is_ok(),
                inside,
                "origin {origin}, {p:?}"
            );
        }
    }
}

/// Spec 122 § 18 Q4: a plain wall on open ground pushes a disc by the missing clearance along the wall's normal
/// (spec 121 § 5.4). Next to a carved wall of a volume the probes give the same push along the normal. They also slide
/// a disc that is deep in the wall along it, because each slanted probe pushes against its own direction.
#[test]
fn disc_push_at_a_volume_wall_matches_open_ground() {
    // The largest slide, in thousandths of the radius, down to each depth (the same unit). The limits are the slide
    // of sixteen exact rays against an exact plane (0, 72, 297 and 1,338), plus room for millimeter rounding.
    let limits = [(75, 4), (250, 85), (500, 310), (1_000, 1_350)];
    let mut worst = [0; 4];
    for spec in [FINE, COARSE] {
        let (lo, hi) = spec.box_mm();
        let v = i64::from(spec.voxel_mm);
        // A hall that leaves rock past the frozen rim: 6 cells at its low x side, the rest open to the far rim.
        let wall = lo[0] + 6 * v;
        let hall = Shape::Box {
            min_mm: [small(wall), small(lo[1] + 5 * v), small(lo[2] + 5 * v)],
            max_mm: [small(hi[0] - 5 * v), small(hi[1] - 5 * v), small(hi[2] - 5 * v)],
        };
        let mut field = base();
        let carve = Op {
            mode: CsgMode::Carve,
            shape: hall,
        };
        field.apply(&carve, &mut OpReport::default()).expect("a valid op");
        let middle = [1, 2].map(|a| small((lo[a] + hi[a]) / 2));
        let band = [middle[0] - 500, middle[0] + 500];
        // The slide and one more radius stay under half the hall's length, so no probe meets another wall.
        for radius in [2, 3, 4].map(|voxels| small(voxels * v)) {
            for clearance in (0..=radius + 100).step_by(50) {
                let x = small(wall) + clearance;
                let push = field
                    .probe_disc(spec.id, [x, middle[0], middle[1]], radius, band, None)
                    .expect("a known volume");
                let slide = push.xz_mm[1] - middle[1];
                let normal = push.xz_mm[0] - x;
                let expected = (radius - clearance).max(0);
                assert!(
                    (normal - expected).abs() <= 2,
                    "radius {radius}, clearance {clearance}: pushed {normal}, open ground {expected}"
                );
                let depth = (radius - clearance).max(0) * 1_000 / radius;
                let step = limits
                    .iter()
                    .position(|&(d, _)| depth <= d)
                    .expect("a depth within the radius");
                worst[step] = worst[step].max(slide.abs() * 1_000 / radius);
            }
        }
    }
    println!("largest slide along the wall, in thousandths of the radius: {worst:?} for {limits:?}");
    for (slide, (depth, limit)) in worst.into_iter().zip(limits) {
        assert!(slide <= limit, "depth {depth}: slid {slide}, limit {limit}");
    }
    assert!(worst[3] >= 1_300, "the deepest disc slides by {}", worst[3]);
}
