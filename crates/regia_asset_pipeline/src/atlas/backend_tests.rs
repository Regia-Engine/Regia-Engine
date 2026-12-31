// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests of the atlas backends (ADR-16899). Geometric checks and digests only: no golden
//! images and no wall-clock limits.

use super::tests::{assert_valid, chart_triangles, footprints, signed_area};
use super::*;

/// Positions and triangle indices.
type Geometry = (Vec<[f32; 3]>, Vec<u32>);

/// Point `i` of `n` (a multiple of four) on the unit circle. Uses only `+ - * /`, so every platform
/// builds the same meshes and one digest holds on all of them.
fn circle(i: u32, n: u32) -> [f32; 2] {
    let quarter = n / 4;
    let t = (i % quarter) as f32 / quarter as f32;
    let (x, y) = ((1.0 - t * t) / (1.0 + t * t), 2.0 * t / (1.0 + t * t));
    match (i / quarter) % 4 {
        0 => [x, y],
        1 => [-y, x],
        2 => [-x, -y],
        _ => [y, -x],
    }
}

/// A quad patch of `cells` around `origin`, facing `u × v`; cells `skip` accepts are left open.
fn patch(
    out: &mut Geometry,
    origin: [f32; 3],
    [u, v]: [[f32; 3]; 2],
    [nu, nv]: [u32; 2],
    skip: impl Fn(u32, u32) -> bool,
) {
    let base = out.0.len() as u32;
    for j in 0..=nv {
        for i in 0..=nu {
            let (s, t) = (i as f32 / nu as f32, j as f32 / nv as f32);
            out.0
                .push(std::array::from_fn(|k| origin[k] + u[k] * s + v[k] * t));
        }
    }
    for j in 0..nv {
        for i in 0..nu {
            if !skip(i, j) {
                let a = base + j * (nu + 1) + i;
                let d = a + nu + 1;
                out.1.extend_from_slice(&[a, a + 1, d + 1, a, d + 1, d]);
            }
        }
    }
}

/// A box from `lo` to `hi`, its faces pointing out, or in when `inward`. The `+x` face has a doorway
/// when `door`.
fn box_mesh(out: &mut Geometry, lo: [f32; 3], hi: [f32; 3], cells: u32, inward: bool, door: bool) {
    for axis in 0..3 {
        let (a, b) = ((axis + 1) % 3, (axis + 2) % 3);
        for high in [false, true] {
            let mut origin = lo;
            origin[axis] = if high { hi[axis] } else { lo[axis] };
            let edge =
                |k: usize| -> [f32; 3] { std::array::from_fn(|n| if n == k { hi[k] - lo[k] } else { 0.0 }) };
            let (u, v) = if high != inward { (a, b) } else { (b, a) };
            let open = door && high && axis == 0;
            patch(out, origin, [edge(u), edge(v)], [cells, cells], |i, j| {
                // The doorway: the middle columns from the floor to two thirds of the height (y).
                let (y, z) = if u == 1 { (i, j) } else { (j, i) };
                open && y * 3 < cells * 2 && z * 3 >= cells && z * 3 < cells * 2
            });
        }
    }
}

fn cube() -> Geometry {
    let mut out = (Vec::new(), Vec::new());
    box_mesh(&mut out, [0.0; 3], [1.0; 3], 1, false, false);
    out
}

/// A closed grid of `rings` × `segments` cells; `point(r, s)` places its vertices.
fn revolve(rings: u32, segments: u32, point: impl Fn(u32, u32) -> [f32; 3]) -> Geometry {
    let mut out: Geometry = (Vec::new(), Vec::new());
    for r in 0..=rings {
        for s in 0..=segments {
            out.0.push(point(r, s));
        }
    }
    let row = segments + 1;
    for r in 0..rings {
        for s in 0..segments {
            let (a, b) = (r * row + s, (r + 1) * row + s);
            out.1.extend_from_slice(&[a, a + 1, b, a + 1, b + 1, b]);
        }
    }
    out
}

/// A unit sphere, poles on `y`, without the zero-area pole triangles.
fn ball(rings: u32, segments: u32) -> Geometry {
    let (positions, indices) = revolve(rings, segments, |r, s| {
        let [c, h] = circle(r, rings * 2);
        let [x, z] = circle(s, segments);
        // The last ring is the pole itself, not a rounding error away from it.
        if r == 0 || r == rings {
            [0.0, c, 0.0]
        } else {
            [h * x, c, h * z]
        }
    });
    let kept = indices
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|t| {
            let p = |k: usize| positions[t[k] as usize];
            p(0) != p(1) && p(1) != p(2) && p(2) != p(0)
        })
        .flatten()
        .copied()
        .collect();
    (positions, kept)
}

fn torus(rings: u32, segments: u32) -> Geometry {
    revolve(rings, segments, |r, s| {
        let [c, h] = circle(r, rings);
        let [x, z] = circle(s, segments);
        [(1.0 + 0.35 * c) * x, -0.35 * h, (1.0 + 0.35 * c) * z]
    })
}

/// A room seen from inside: walls with a doorway, a pillar and a table.
fn room() -> Geometry {
    let mut out = (Vec::new(), Vec::new());
    box_mesh(&mut out, [0.0; 3], [6.0, 3.0, 4.0], 6, true, true);
    box_mesh(&mut out, [1.0, 0.0, 1.0], [1.4, 3.0, 1.4], 2, false, false);
    box_mesh(&mut out, [3.0, 0.7, 2.0], [4.5, 0.8, 3.0], 2, false, false);
    out
}

fn mesh_set() -> [(&'static str, Geometry); 4] {
    [
        ("cube", cube()),
        ("sphere", ball(16, 32)),
        ("torus", torus(16, 32)),
        ("room", room()),
    ]
}

/// FNV-1a over every field of a result that a caller can read.
fn digest(result: &AtlasResult) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut word = |value: u32| {
        for byte in value.to_le_bytes() {
            hash = (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    word(result.width);
    word(result.height);
    for v in &result.vertices {
        word(v.uv[0].to_bits());
        word(v.uv[1].to_bits());
        word(v.xref);
        word(v.chart.unwrap_or(u32::MAX));
    }
    result.indices.iter().for_each(|&i| word(i));
    for chart in &result.charts {
        chart.faces.iter().for_each(|&f| word(f));
        chart.kind.name().bytes().for_each(|b| word(u32::from(b)));
        word(u32::from(chart.rotated));
        chart.rect.iter().for_each(|&r| word(r));
    }
    word(result.texels_per_unit.to_bits());
    word(result.utilization.to_bits());
    word(result.pack_passes);
    word(result.warnings.len() as u32);
    hash
}

#[test]
fn xatlas_default_output_unchanged() {
    let recorded: [u64; 4] = [
        0x6d30_f714_8133_2ca0,
        0xa711_3b08_2b99_608d,
        0x9978_4982_ac6a_6cb9,
        0x0e20_7cf3_d19c_20ad,
    ];
    let mut found = Vec::new();
    for (_, (positions, indices)) in &mesh_set() {
        let options = AtlasOptions {
            resolution: 512,
            ..AtlasOptions::default()
        };
        let result = generate(&AtlasMesh::new(positions, indices), &options).expect("atlas");
        assert_valid(&result, indices.len() / 3);
        found.push(digest(&result));
    }
    assert_eq!(found, recorded, "found {found:#018x?}");
}

fn foil(resolution: u32) -> AtlasOptions {
    AtlasOptions {
        backend: AtlasBackend::Foil,
        resolution,
        ..AtlasOptions::default()
    }
}

#[test]
fn foil_unwrap_has_no_overlap() {
    for (name, (positions, indices)) in &mesh_set() {
        let result = generate(&AtlasMesh::new(positions, indices), &foil(1024)).expect(name);
        assert!(result.warnings.is_empty(), "{name}: {:?}", result.warnings);
        // No two triangles share area, whether of one chart or of two.
        assert_valid(&result, indices.len() / 3);
        let triangles = chart_triangles(&result);
        assert_eq!(
            triangles.len(),
            indices.len() / 3,
            "{name}: every face is in a chart"
        );
        assert!(triangles.iter().all(|(_, t)| signed_area(t) > 0.0), "{name}");
        // No two charts share a texel.
        footprints(&result);
    }
}

#[test]
fn foil_keeps_padding() {
    for padding in [2u32, 4] {
        for (name, (positions, indices)) in &mesh_set() {
            let options = AtlasOptions { padding, ..foil(512) };
            let result = generate(&AtlasMesh::new(positions, indices), &options).expect(name);
            let label = footprints(&result);
            let size = result.width as usize;
            let reach = padding as usize;
            for y in 0..size {
                for x in 0..size {
                    let chart = label[y * size + x];
                    if chart == u32::MAX {
                        continue;
                    }
                    for row in y..=(y + reach).min(size - 1) {
                        let near = x.saturating_sub(reach)..=(x + reach).min(size - 1);
                        for &other in &label[row * size..][near] {
                            assert!(
                                other == u32::MAX || other == chart,
                                "{name}: charts {chart} and {other} are closer than {padding} texels"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn foil_same_bytes_any_thread_count() {
    for (name, (positions, indices)) in &mesh_set() {
        let run = |threads| {
            let options = AtlasOptions { threads, ..foil(256) };
            generate(&AtlasMesh::new(positions, indices), &options).expect(name)
        };
        let first = run(1);
        for _ in 0..5 {
            for threads in [1, 8] {
                let again = run(threads);
                assert_eq!(digest(&again), digest(&first), "{name} at {threads} threads");
                assert_eq!(again, first, "{name} at {threads} threads");
            }
        }
    }
}

#[test]
fn foil_bad_input_never_panics() {
    let options = foil(128);
    let code = |positions: &[[f32; 3]], indices: &[u32]| {
        generate(&AtlasMesh::new(positions, indices), &options)
            .expect_err("bad input")
            .code()
    };
    let corners = [[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [2.0, 0.0, 0.0]];
    assert_eq!(code(&[], &[]), "atlas_no_triangles");
    assert_eq!(code(&corners, &[0, 1, 3]), "atlas_no_triangles");
    assert_eq!(code(&corners, &[0, 1]), "atlas_index_count");
    assert_eq!(code(&corners, &[0, 1, 9]), "atlas_index_out_of_range");
    for bad in [f32::NAN, f32::INFINITY] {
        let mut positions = corners;
        positions[2][1] = bad;
        assert_eq!(code(&positions, &[0, 1, 2]), "atlas_non_finite");
    }

    // A zero-area face beside a sound one is skipped and named.
    let result = generate(&AtlasMesh::new(&corners, &[0, 1, 2, 0, 1, 3]), &options).expect("one sound face");
    assert_eq!(result.warnings, [AtlasWarning::DegenerateTriangle { face: 1 }]);
    assert_eq!(result.charts.len(), 1);
    assert_eq!(result.charts[0].faces, [0]);

    // Five fins on one edge, the first one twice, once with each winding.
    let fins = [
        [0.0, 0.0, 0.0],
        [0.0, 1.0, 0.0],
        [1.0, 0.5, 0.0],
        [-1.0, 0.5, 0.0],
        [0.0, 0.5, 1.0],
    ];
    let indices = [0, 1, 2, 0, 1, 2, 1, 0, 2, 1, 0, 3, 0, 1, 4];
    let result = generate(&AtlasMesh::new(&fins, &indices), &options).expect("fins");
    assert!(result.warnings.is_empty(), "{:?}", result.warnings);
    assert_valid(&result, 5);
    assert_eq!(chart_triangles(&result).len(), 5);
}

#[test]
fn backend_names_round_trip() {
    for backend in AtlasBackend::ALL {
        assert_eq!(backend.name().parse(), Ok(backend));
    }
    assert_eq!(AtlasBackend::default(), AtlasBackend::Xatlas);
    let error = "Foil".parse::<AtlasBackend>().expect_err("names are lowercase");
    assert_eq!(error.code(), "atlas_backend_unknown");
}
