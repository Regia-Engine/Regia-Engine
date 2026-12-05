// SPDX-License-Identifier: MPL-2.0
//! ADR-10127 (the v0.8 support layout, prototype): `SupportPages::support` returns what
//! `WorldGeom::support` returns, bit for bit, and answers the common column from its own tables:
//! on the four T3 vector fixtures (every bench point, every triangle vertex, edge midpoint and
//! centroid, their one-ulp neighbours, scattered, non-finite and off-map points), on the cooked
//! Switchbacks, Cinder Steps and Atacama Rail maps, after D1 craters, and with blocker plugs
//! clear and active.
#![cfg(all(feature = "support_pages", feature = "stats", feature = "fixtures"))]
#![allow(clippy::unwrap_used)]
pub mod native_mouths;
pub mod native_support;
use regia_world_geom::blockers::BlockerId;
use regia_world_geom::support_pages::Miss;
use regia_world_geom::{GeomState, GroundEdit, Span, SupportPages, SurfaceHit, WorldGeom, m_to_mm};

/// A small deterministic generator (SplitMix64).
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// Uniform in `[-1, 1)`.
    fn unit(&mut self) -> f32 {
        (self.next() >> 40) as f32 / (1u64 << 23) as f32 - 1.0
    }
}

/// A hit as comparable bits: height, normal, and the rest as text.
type HitBits = (u32, [u32; 3], String);

fn hit_bits(h: &SurfaceHit) -> HitBits {
    (
        h.y.to_bits(),
        h.normal.map(f32::to_bits),
        format!("{:?} {:?} {:?} {}", h.kind, h.tri, h.section, h.material),
    )
}

fn span_bits(s: &Span) -> (HitBits, Option<HitBits>) {
    (hit_bits(&s.floor), s.ceiling.as_ref().map(hit_bits))
}

/// What one comparison covered.
#[derive(Debug, Default)]
struct Seen {
    calls: u64,
    /// Calls the pages answered from their own tables.
    paged: u64,
    /// Calls answered with a layer floor, and with a lid.
    layer_floors: u64,
    lids: u64,
    /// Calls the general query answered, by reason.
    misses: std::collections::BTreeMap<Miss, u64>,
    /// Columns whose directory cell was checked against a walk of the whole mirror.
    audited: u64,
}

/// Compares `support` at `(x, z)` for `heights` and for heights around every floor and lid of the
/// column.
fn compare(
    geom: &WorldGeom,
    pages: &SupportPages,
    state: &GeomState,
    x: f32,
    z: f32,
    heights: &[f32],
    seen: &mut Seen,
) {
    // The directory against the whole mirror at this column, at its one-ulp neighbours and at a
    // point nearby (every third column: the walk reads every triangle).
    if seen.calls.is_multiple_of(3) {
        for (px, pz) in [
            (x, z),
            (x.next_up(), z.next_down()),
            (x.next_down(), z.next_up()),
            (x + 0.37, z - 0.21),
        ] {
            assert!(pages.audit(px, pz), "directory x={px} z={pz}");
            seen.audited += 1;
        }
    }
    let mut ys: Vec<f32> = heights.to_vec();
    let mut spans = regia_world_geom::SpanBuf::default();
    geom.floors_at(state, x, z, &mut spans);
    for span in spans.spans() {
        ys.extend([span.floor.y, span.floor.y + 0.9, span.floor.y - 0.01]);
        if let Some(lid) = &span.ceiling {
            ys.extend([lid.y, lid.y + 0.3, lid.y - 0.02]);
        }
    }
    for y in ys {
        let want = geom.support(state, x, z, y);
        let got = pages.support(geom, state, x, z, y);
        assert_eq!(span_bits(&got), span_bits(&want), "support x={x} z={z} y={y}");
        seen.calls += 1;
        match pages.miss(geom, state, x, z, y) {
            None => seen.paged += 1,
            Some(miss) => *seen.misses.entry(miss).or_default() += 1,
        }
        assert_eq!(
            pages.answers(geom, state, x, z, y),
            pages.miss(geom, state, x, z, y).is_none()
        );
        assert_eq!(
            pages.path(geom, state, x, z, y).is_some(),
            pages.answers(geom, state, x, z, y)
        );
        seen.layer_floors += u64::from(want.floor.tri.is_some());
        seen.lids += u64::from(want.ceiling.is_some());
    }
}

/// The points of one map: every triangle vertex and edge midpoint (edge and corner ownership),
/// their one-ulp neighbours, a centroid, points scattered around each, and the non-finite and
/// off-map cases.
fn map_points(geom: &WorldGeom, seed: u64, per_vertex: usize) -> Vec<(f32, f32)> {
    let mut rng = Rng(seed);
    let mut points = Vec::new();
    for tri in geom.triangles() {
        for k in 0..3 {
            let (a, b) = (tri.v[k], tri.v[(k + 1) % 3]);
            points.push((a[0], a[2]));
            points.push(((a[0] + b[0]) * 0.5, (a[2] + b[2]) * 0.5));
            if k == 0 {
                points.push((a[0].next_up(), a[2]));
                points.push((a[0], a[2].next_down()));
                let c = tri.v[2];
                points.push(((a[0] + b[0] + c[0]) / 3.0, (a[2] + b[2] + c[2]) / 3.0));
            }
            for _ in 0..per_vertex {
                points.push((a[0] + rng.unit() * 6.0, a[2] + rng.unit() * 6.0));
            }
        }
    }
    for _ in 0..2_000 {
        points.push((rng.unit() * 700.0, rng.unit() * 700.0));
    }
    points.extend([
        (f32::NAN, 0.0),
        (0.0, f32::INFINITY),
        (1.0e9, 3.0),
        (-17_000.0, 16_500.0),
        (640.0, 640.0),
        (-640.0, -640.0),
    ]);
    points
}

const HEIGHTS: [f32; 5] = [0.0, -256.0, 40.0, f32::NAN, -1.0e6];

#[test]
fn pages_equal_support_on_the_t3_fixtures() {
    for name in native_support::FIXTURES {
        let file = native_support::read(name);
        let geom = native_support::native(&file, name, 16.0);
        let pages = SupportPages::build(&geom);
        let state = geom.new_state();
        // The bench's points (`benches/column.rs`).
        let mut bench = Seen::default();
        for row in file["columns"].as_array().unwrap() {
            let x = native_support::hex(&row["x"]);
            let z = native_support::hex(&row["z"]);
            let mut ats: Vec<f32> = vec![0.0];
            ats.extend(
                row["at"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|at| native_support::hex(&at[0])),
            );
            compare(&geom, &pages, &state, x, z, &ats, &mut bench);
        }
        // The canyon cook holds a 33 MB lattice; its triangles are the Switchbacks mesh's.
        let per_vertex = if name == "switchbacks_canyon" { 0 } else { 2 };
        let mut all = Seen::default();
        for (x, z) in map_points(&geom, 5, per_vertex) {
            compare(&geom, &pages, &state, x, z, &HEIGHTS, &mut all);
        }
        eprintln!(
            "SUPPORT_PAGES_EQUAL {name} bench {bench:?} map {all:?} bytes={} parts={:?}",
            pages.resident_bytes(),
            pages.parts()
        );
        assert!(bench.layer_floors > 0 && bench.lids > 0, "{name}: {bench:?}");
        // The pages answer the bench's columns themselves: at least 98 calls in 100 (the rest are
        // cut cells with no layer under them, on the canyon).
        assert!(bench.paged * 100 >= bench.calls * 98, "{name}: {bench:?}");
        assert!(bench.audited > 0 && all.audited > 0, "{name}: {bench:?} {all:?}");
        assert!(all.paged * 2 >= all.calls, "{name}: {all:?}");
    }
}

/// ADR-10159: the floors and roofs standing over one XZ triangle share a footprint (one edge
/// evaluation answers for the stack), and a call that the pages answer without reading the ground
/// reports a layer floor.
#[test]
fn footprints_share_stacked_triangles() {
    use regia_world_geom::support_pages::{PATH_GROUND, PATH_SEAM, PATH_SEVERAL};
    // Crossing triangles and footprints: every floor of switchbacks_mesh has a roof over its XZ
    // triangle; four_decks_mesh stacks its 30 triangles over 6.
    for (name, triangles, footprints) in [
        ("switchbacks_mesh", 1796, 898),
        ("cinder_steps_mesh", 1706, 994),
        ("four_decks_mesh", 30, 6),
    ] {
        let file = native_support::read(name);
        let geom = native_support::native(&file, name, 16.0);
        let pages = SupportPages::build(&geom);
        let parts = pages.parts();
        assert_eq!((parts[3], parts[4]), (triangles, footprints), "{name}: {parts:?}");
        let state = geom.new_state();
        let (mut paged, mut ground, mut seam, mut several) = (0u32, 0u32, 0u32, 0u32);
        for row in file["columns"].as_array().unwrap() {
            let x = native_support::hex(&row["x"]);
            let z = native_support::hex(&row["z"]);
            let ats = row["at"].as_array().unwrap();
            for y in std::iter::once(0.0).chain(ats.iter().map(|at| native_support::hex(&at[0]))) {
                let path = pages.path(&geom, &state, x, z, y);
                assert_eq!(path.is_some(), pages.answers(&geom, &state, x, z, y));
                let Some(path) = path else {
                    continue;
                };
                paged += 1;
                ground += u32::from(path & PATH_GROUND != 0);
                seam += u32::from(path & PATH_SEAM != 0);
                several += u32::from(path & PATH_SEVERAL != 0);
                if path & PATH_GROUND == 0 {
                    let span = geom.support(&state, x, z, y);
                    assert!(span.floor.tri.is_some(), "{name}: x={x} z={z} y={y}: {span:?}");
                }
            }
        }
        eprintln!(
            "SUPPORT_PAGES_PATHS {name} paged={paged} ground_read={ground} on_a_seam={seam} several={several}"
        );
        assert!(
            ground > 0 && ground < paged,
            "{name}: {ground} of {paged} read the ground"
        );
        assert!(seam > 0 && several > 0, "{name}: seam={seam} several={several}");
    }
}

#[test]
fn pages_equal_support_on_the_cooked_maps() {
    for map in ["switchbacks", "cinder_steps", "atacama_rail"] {
        let (_, geom, _, sampled) = native_mouths::world(map);
        let pages = SupportPages::build(&geom);
        let points = map_points(&geom, 9, 1);
        let mut state = geom.new_state();
        let mut clear = Seen::default();
        for &(x, z) in &points {
            compare(&geom, &pages, &state, x, z, &HEIGHTS, &mut clear);
        }
        eprintln!(
            "SUPPORT_PAGES_EQUAL {map} clear {clear:?} bytes={} parts={:?} geom_bytes={}",
            pages.resident_bytes(),
            pages.parts(),
            geom.resident_bytes()
        );
        assert!(clear.layer_floors > 0, "{map}: {clear:?}");
        assert!(clear.paged * 2 >= clear.calls, "{map}: {clear:?}");
        // Craters along every passage: the ground is read through the state's overrides (the
        // general lookup), the layers still from the mirror.
        let mut craters = 0;
        for passage in &sampled.passages {
            for sample in passage.samples.iter().step_by(9) {
                let edit = GroundEdit::Crater {
                    x_mm: m_to_mm(sample.p[0]),
                    z_mm: m_to_mm(sample.p[2]),
                    radius_mm: 6_000,
                    depth_mm: 1_500,
                };
                craters += u32::from(state.apply_ground_edit(&geom, &edit).is_ok());
            }
        }
        let mut edited = Seen::default();
        for &(x, z) in &points {
            compare(&geom, &pages, &state, x, z, &HEIGHTS, &mut edited);
        }
        eprintln!("SUPPORT_PAGES_EQUAL {map} craters={craters} {edited:?}");
        assert!(craters > 0, "{map}: no crater applied");
        assert!(edited.paged * 2 >= edited.calls, "{map}: {edited:?}");
    }
}

/// The Switchbacks fixture cooked with two collapsible runs (as `tests/blockers.rs` cooks it).
fn plugged_switchbacks() -> WorldGeom {
    use regia_world_geom::checks::{only_ramp_facet_failures, waive_ramp_facets};
    use regia_world_geom::compat::fixtures::for_map;
    use regia_world_geom::compat::sampler::{HeightGrid, TerrainSampler};
    use regia_world_geom::cook::{CookError, CookInputs, GroundInput, cook};
    use regia_world_geom::passages::PassagesDocument;
    let passages = PassagesDocument::from_layout(for_map("switchbacks").unwrap())
        .to_ron()
        .unwrap();
    let doc = "(version: 1, ground_tile_cells: 16, layers: [(id: \"tubes\", source: Passages(path: \"map.passages.ron\"), blockers: [(passage: \"gallery\", from_s_m: 40.0, to_s_m: 70.0), (passage: \"tube\", from_s_m: 200.0, to_s_m: 230.0)])])";
    let read = |p: &str| {
        if p == "map.passages.ron" {
            Ok(passages.as_bytes().to_vec())
        } else {
            Err(format!("{p}: not found"))
        }
    };
    let terrain =
        TerrainSampler::new(HeightGrid::square(4, vec![8192; 16]).unwrap(), 1280.0).with_zero_counts(16384);
    let ground = GroundInput {
        lattice_n: 4,
        width_m: 1280.0,
        offset_m: -512.0,
        step_m: 1.0 / 32.0,
        counts: vec![8192; 16],
    };
    let run = |document: &str| {
        cook(&CookInputs {
            document: document.as_bytes(),
            ground: &ground,
            terrain: Some(&terrain),
            read_file: &read,
        })
    };
    let out = match run(doc) {
        Err(CookError::Checks(report)) if only_ramp_facet_failures(&report) => {
            run(&waive_ramp_facets(doc, &report).unwrap())
        }
        other => other,
    }
    .unwrap();
    WorldGeom::from_cooked(&out.file.encode().unwrap()).unwrap()
}

/// An active plug sends every call to the general query (the plug's faces join the column
/// there); with the plugs clear again the pages answer as before.
#[test]
fn pages_equal_support_with_plugs_active() {
    let geom = plugged_switchbacks();
    let pages = SupportPages::build(&geom);
    let plugs: Vec<u16> = geom.blockers().iter().map(|p| p.id).collect();
    assert_eq!(plugs.len(), 2);
    let points = map_points(&geom, 21, 1);
    let mut state = geom.new_state();
    let run = |state: &GeomState| {
        let mut seen = Seen::default();
        for &(x, z) in &points {
            compare(&geom, &pages, state, x, z, &HEIGHTS, &mut seen);
        }
        seen
    };
    let clear = run(&state);
    state.set_blocker(&geom, BlockerId(plugs[0]), true).unwrap();
    let one = run(&state);
    state.set_blocker(&geom, BlockerId(plugs[1]), true).unwrap();
    let both = run(&state);
    state.set_blocker(&geom, BlockerId(plugs[0]), false).unwrap();
    state.set_blocker(&geom, BlockerId(plugs[1]), false).unwrap();
    let again = run(&state);
    eprintln!("SUPPORT_PAGES_EQUAL plugs clear {clear:?} one {one:?} both {both:?} again {again:?}");
    assert!(clear.paged * 2 >= clear.calls, "{clear:?}");
    assert_eq!((one.paged, both.paged), (0, 0));
    assert_eq!(again.paged, clear.paged);
}

/// ADR-10407: the pages a cooked-then-loaded file holds answer as the pages built from that
/// value. The load copies the body; it does not build it.
#[test]
fn cooked_pages_answer_as_built_pages() {
    use regia_world_geom::cook::{CookInputs, GroundInput, cook};
    use regia_world_geom::cooked::{COOKED_FORMAT_VERSION, encode_canonical};
    assert_eq!(
        COOKED_FORMAT_VERSION, 3,
        "support pages are the version 3 canonical section"
    );
    let n = 17u32;
    let ground = GroundInput {
        lattice_n: n,
        width_m: 16.0,
        offset_m: 0.0,
        step_m: 1.0 / 32.0,
        counts: (0..n * n).map(|i| (1000 + (i % 50)) as u16).collect(),
    };
    let out = cook(&CookInputs {
        document: b"(version:1, ground_tile_cells:16, layers:[])",
        ground: &ground,
        terrain: None,
        read_file: &|_| Err("no source".into()),
    })
    .unwrap();
    let section = encode_canonical(&out.file.canonical).unwrap();
    assert_eq!(section[0], 3, "the canonical section is version 3");
    let geom = WorldGeom::from_cooked(&out.file.encode().unwrap()).unwrap();
    let built = SupportPages::build(&geom);
    let loaded = SupportPages::from_loaded(&geom);
    let state = geom.new_state();
    let mut seen = Seen::default();
    for k in 0..32u32 {
        let x = -8.0 + (k % 8) as f32 * 2.0;
        let z = -8.0 + (k / 8) as f32 * 4.0;
        compare(&geom, &built, &state, x, z, &HEIGHTS, &mut seen);
        compare(&geom, &loaded, &state, x, z, &HEIGHTS, &mut seen);
    }
    assert!(seen.calls > 0, "{seen:?}");
}
