// SPDX-License-Identifier: MPL-2.0
//! Tests of height maps, name matching, skew correction, banding, the GPU path and batches.

use std::path::Path;

use regia_test_utils::TempDir;
use serde_json::{Value, json};

use super::*;

const CPU: Option<engine::GpuDevice<'static>> = None;

fn ok<T>(result: Result<T, BakeError>) -> T {
    match result {
        Ok(v) => v,
        Err(e) => panic!("{e}"),
    }
}

fn code<T>(result: Result<T, BakeError>) -> &'static str {
    match result {
        Ok(_) => panic!("expected an error"),
        Err(e) => e.code,
    }
}

/// Square at height `z` with side `2 * half` around `center`, facing +Z, UV over the unit square.
fn plane(center: [f32; 2], half: f32, z: f32) -> BakeMesh {
    let [x, y] = center;
    BakeMesh {
        positions: vec![
            [x - half, y - half, z],
            [x + half, y - half, z],
            [x + half, y + half, z],
            [x - half, y + half, z],
        ],
        normals: vec![[0.0, 0.0, 1.0]; 4],
        uvs: vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]],
        indices: vec![0, 1, 2, 0, 2, 3],
        ..Default::default()
    }
}

/// Add `src` to `dst` as the part `name`, with its UVs scaled into `[u, v, size]`.
fn add_part(dst: &mut BakeMesh, name: &str, src: &BakeMesh, [u, v, size]: [f32; 3]) {
    let base = dst.positions.len() as u32;
    let part = dst.parts.len() as u32;
    dst.positions.extend(&src.positions);
    dst.normals.extend(&src.normals);
    dst.uvs
        .extend(src.uvs.iter().map(|t| [u + t[0] * size, v + t[1] * size]));
    dst.indices.extend(src.indices.iter().map(|i| i + base));
    dst.parts.push(name.to_string());
    dst.triangle_parts
        .extend(std::iter::repeat_n(part, src.indices.len() / 3));
}

/// Outward axis and in-plane axes of the six cube faces.
const FACES: [[[f32; 3]; 3]; 6] = [
    [[0.0, 0.0, 1.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
    [[0.0, 0.0, -1.0], [0.0, 1.0, 0.0], [1.0, 0.0, 0.0]],
    [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
    [[-1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]],
    [[0.0, 1.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]],
    [[0.0, -1.0, 0.0], [1.0, 0.0, 0.0], [0.0, 0.0, 1.0]],
];

/// UV origin and size of the +Z face's island in [`cube`].
const TOP_ISLAND: ([f32; 2], f32) = ([0.02, 0.02], 0.29);

/// Cube with side `size`, flat face normals and one UV island per face.
pub(super) fn cube(size: f32) -> BakeMesh {
    let mut mesh = BakeMesh::default();
    for (i, [n, u, v]) in FACES.into_iter().enumerate() {
        let base = mesh.positions.len() as u32;
        let cell = [(i % 3) as f32 / 3.0 + 0.02, (i / 3) as f32 / 3.0 + 0.02];
        for (s, t) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
            let p = add(n, add(scale(u, s * 2.0 - 1.0), scale(v, t * 2.0 - 1.0)));
            mesh.positions.push(scale(p, size * 0.5));
            mesh.normals.push(n);
            mesh.uvs
                .push([cell[0] + s * TOP_ISLAND.1, cell[1] + t * TOP_ISLAND.1]);
        }
        mesh.indices
            .extend([base, base + 1, base + 2, base, base + 2, base + 3]);
    }
    mesh
}

/// Bumpy closed surface with shading normals, colors and materials: every map has content.
fn blob(rings: u32, slices: u32, radius: f32, bumps: f32) -> BakeMesh {
    let mut mesh = BakeMesh::default();
    for ring in 0..=rings {
        let v = ring as f32 / rings as f32;
        let (sin_v, cos_v) = (v * std::f32::consts::PI).sin_cos();
        for slice in 0..=slices {
            let u = slice as f32 / slices as f32;
            let (sin_u, cos_u) = (u * std::f32::consts::TAU).sin_cos();
            let n = [sin_v * cos_u, cos_v, sin_v * sin_u];
            let wave = (u * std::f32::consts::TAU * 5.0).sin() * sin_v * sin_v;
            mesh.positions.push(scale(n, radius + bumps * wave));
            mesh.uvs.push([u, v]);
            mesh.colors.push([u, v, 0.25, 1.0]);
        }
    }
    let stride = slices + 1;
    for ring in 0..rings {
        for slice in 0..slices {
            let a = ring * stride + slice;
            let b = a + stride;
            // Skip the zero-area triangles at the poles.
            if ring > 0 {
                mesh.indices.extend([a, a + 1, b]);
                mesh.material_ids.push(ring % 7);
            }
            if ring + 1 < rings {
                mesh.indices.extend([b, a + 1, b + 1]);
                mesh.material_ids.push(ring % 7);
            }
        }
    }
    mesh
}

const ALL_MAPS: [MapKind; 10] = [
    MapKind::Normal,
    MapKind::AmbientOcclusion,
    MapKind::Curvature,
    MapKind::Thickness,
    MapKind::WorldPosition,
    MapKind::ObjectPosition,
    MapKind::MaterialId,
    MapKind::VertexColor,
    MapKind::BentNormal,
    MapKind::Height,
];

fn blob_settings(resolution: u32, format: MapFormat) -> BakeSettings {
    BakeSettings {
        maps: ALL_MAPS.to_vec(),
        resolution,
        format,
        front: 0.4,
        rear: 0.4,
        padding: 5,
        ao_rays: 32,
        ao_distance: 1.0,
        ..BakeSettings::default()
    }
}

fn image(output: &BakeOutput, kind: MapKind) -> &BakeImage {
    output
        .images
        .iter()
        .find(|i| i.kind == kind)
        .unwrap_or_else(|| panic!("no {} map", kind.as_str()))
}

#[test]
fn the_band_height_does_not_change_the_bytes() {
    let (low, high) = (blob(6, 10, 1.0, 0.0), blob(20, 40, 1.0, 0.1));
    let cfg = blob_settings(70, MapFormat::Unorm8);
    let bake = |rows: u32| {
        let mut sink = output::MemorySink::new(&cfg);
        let summary = ok(engine::run_banded(&low, &high, &cfg, None, CPU, &mut sink, rows));
        BakeOutput::new(sink.images, summary, false)
    };
    let whole = bake(70);
    assert!(whole.covered_texels > 3000, "{}", whole.covered_texels);
    for rows in [1, 7, 64] {
        let banded = bake(rows);
        assert_eq!(banded.missed, whole.missed);
        assert_eq!(banded.height, whole.height);
        for (a, b) in banded.images.iter().zip(&whole.images) {
            assert!(a.bytes == b.bytes, "{} differs with {rows} rows", a.kind.as_str());
        }
    }
}

#[test]
fn a_bake_to_files_writes_the_bytes_of_an_in_memory_bake() {
    let (low, high) = (blob(6, 10, 1.0, 0.0), blob(20, 40, 1.0, 0.1));
    let dir = TempDir::new("mesh-map-bake-files");
    for format in [MapFormat::Unorm8, MapFormat::Unorm16, MapFormat::Float] {
        let cfg = blob_settings(33, format);
        let (a, b) = (
            dir.path().join(format!("memory-{}", format.as_str())),
            dir.path().join(format!("stream-{}", format.as_str())),
        );
        let output = ok(bake_cpu(&low, &high, &cfg, None));
        let memory = ok(write_outputs(
            &a,
            "blob.obj",
            "high.obj",
            &high.positions,
            &output,
        ));
        let target = BakeTarget {
            dir: &b,
            mesh_path: "blob.obj",
            high_path: "high.obj",
        };
        let (_, stream) = ok(bake_to_dir(&low, &high, &cfg, None, CPU, &target));
        assert_eq!(memory.hashes, stream.hashes);
        for ((_, one), (_, two)) in memory.textures.iter().zip(&stream.textures) {
            assert!(read(one) == read(two), "{}", one.display());
        }
        assert!(read(&memory.link_path) == read(&stream.link_path));
        let files = std::fs::read_dir(&b).unwrap_or_else(|e| panic!("{}: {e}", b.display()));
        assert_eq!(
            files.count(),
            ALL_MAPS.len() + 1,
            "the maps and the sidecar, no temporary file"
        );
    }
}

fn read(path: &Path) -> Vec<u8> {
    std::fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

#[test]
fn height_is_signed_and_the_range_is_recorded() {
    let low = plane([0.0, 0.0], 1.0, 0.0);
    let mut cfg = BakeSettings {
        maps: vec![MapKind::Height],
        resolution: 8,
        padding: 0,
        front: 0.5,
        rear: 0.25,
        ..BakeSettings::default()
    };
    for z in [0.125, -0.125] {
        let output = ok(bake_cpu(&low, &plane([0.0, 0.0], 2.0, z), &cfg, None));
        for h in output.images[0].samples_f32() {
            assert!((h - z).abs() < 1.0e-6, "{h} for a surface at {z}");
        }
        let Some(info) = output.height else {
            panic!("no height range")
        };
        assert_eq!(info.range, [-0.25, 0.5]);
        assert!(
            info.measured
                .is_some_and(|m| (m[0] - z).abs() < 1.0e-6 && (m[1] - z).abs() < 1.0e-6)
        );
    }

    cfg.format = MapFormat::Unorm8;
    cfg.height_range = Some([-0.5, 0.5]);
    let output = ok(bake_cpu(&low, &plane([0.0, 0.0], 2.0, 0.125), &cfg, None));
    assert!(output.images[0].bytes.iter().all(|b| *b == 159), "0.625 * 255");

    let dir = TempDir::new("mesh-map-bake-height");
    let written = ok(write_outputs(
        dir.path(),
        "low.obj",
        "high.obj",
        &low.positions,
        &output,
    ));
    let link = ok(read_link(&written.link_path));
    assert_eq!(link.ranges, [("height".to_string(), -0.5, 0.5)]);

    for range in [[0.5, 0.5], [1.0, -1.0], [f32::NAN, 1.0]] {
        cfg.height_range = Some(range);
        assert_eq!(code(bake_cpu(&low, &low, &cfg, None)), ERR_BAD_PARAMS);
    }
}

/// A plate with a bolt head floating above it, both in one bake.
fn plate_and_bolt() -> (BakeMesh, BakeMesh) {
    let (left, right) = ([0.02, 0.02, 0.46], [0.52, 0.02, 0.46]);
    let mut low = BakeMesh::default();
    add_part(&mut low, "plate_low", &plane([0.0, 0.0], 1.0, 0.0), left);
    add_part(&mut low, "bolt_low", &plane([0.0, 0.0], 0.25, 0.1), right);
    let mut high = BakeMesh::default();
    add_part(&mut high, "bolt_high", &plane([0.0, 0.0], 0.3, 0.12), left);
    add_part(&mut high, "plate_high", &plane([0.0, 0.0], 1.1, 0.01), right);
    (low, high)
}

#[test]
fn matched_parts_do_not_bleed_into_each_other() {
    let (low, high) = plate_and_bolt();
    let mut cfg = BakeSettings {
        maps: vec![MapKind::Height],
        resolution: 64,
        padding: 0,
        front: 0.3,
        rear: 0.05,
        ..BakeSettings::default()
    };
    // Texel columns 2..30 are the plate, 34..62 the bolt.
    let split = |output: &BakeOutput| {
        let values = output.images[0].samples_f32();
        let pick = |x0: usize, x1: usize| -> Vec<f32> {
            (3..29)
                .flat_map(|y| values[y * 64 + x0..y * 64 + x1].to_vec())
                .collect()
        };
        (pick(3, 29), pick(35, 61))
    };
    let (plate, _) = split(&ok(bake_cpu(&low, &high, &cfg, None)));
    let bled = plate.iter().filter(|h| (**h - 0.12).abs() < 1.0e-4).count();
    assert!(
        bled > 20,
        "the plate sees the bolt without matching ({bled} texels)"
    );

    cfg.match_by_name = Some(NameMatch::default());
    let output = ok(bake_cpu(&low, &high, &cfg, None));
    let (plate, bolt) = split(&output);
    assert!(plate.iter().all(|h| (h - 0.01).abs() < 1.0e-4));
    assert!(bolt.iter().all(|h| (h - 0.02).abs() < 1.0e-4));
    assert_eq!(output.missed_texels, 0);
    let Some(parts) = output.parts else {
        panic!("no part report")
    };
    assert_eq!(parts.matched, ["bolt", "plate"]);
    assert!(parts.unmatched_low.is_empty() && parts.unmatched_high.is_empty());

    cfg.match_by_name = Some(NameMatch {
        low_suffix: "_game".to_string(),
        high_suffix: "_sculpt".to_string(),
    });
    assert_eq!(code(bake_cpu(&low, &high, &cfg, None)), ERR_BAD_PARAMS);
}

#[test]
fn obj_objects_and_groups_become_parts() {
    let text = "v 0 0 0\nv 1 0 0\nv 0 1 0\no bolt_low\nf 1 2 3\ng rim\nf 1 2 3\no plate_low\nf 1 2 3\n";
    let mesh = ok(parse_obj(text));
    let names: Vec<&str> = mesh
        .triangle_parts
        .iter()
        .map(|p| mesh.parts[*p as usize].as_str())
        .collect();
    assert_eq!(names, ["bolt_low", "bolt_low", "plate_low"]);
    let grouped = ok(parse_obj(
        "v 0 0 0\nv 1 0 0\nv 0 1 0\ng a_low\nf 1 2 3\ng b_low\nf 1 2 3\n",
    ));
    let names: Vec<&str> = grouped
        .triangle_parts
        .iter()
        .map(|p| grouped.parts[*p as usize].as_str())
        .collect();
    assert_eq!(names, ["a_low", "b_low"]);
}

/// Low position and baked height of every texel center on the +Z face of a 2.0 cube below a 2.2
/// cube. A straight ray measures 0.1 everywhere.
fn cube_heights(skew: Option<SkewCorrection>) -> Vec<([f32; 2], f32)> {
    let cfg = BakeSettings {
        maps: vec![MapKind::Height],
        resolution: 128,
        padding: 0,
        front: 0.2,
        rear: 0.02,
        ray_direction: RayDirection::Averaged,
        skew,
        ..BakeSettings::default()
    };
    let output = ok(bake_cpu(&cube(2.0), &cube(2.2), &cfg, None));
    assert_eq!(output.missed_texels, 0);
    let values = output.images[0].samples_f32();
    let ([u0, v0], size) = TOP_ISLAND;
    let mut face = Vec::new();
    for y in 0..128 {
        for x in 0..128 {
            let s = ((x as f32 + 0.5) / 128.0 - u0) / size;
            let t = ((y as f32 + 0.5) / 128.0 - v0) / size;
            if (0.001..0.999).contains(&s) && (0.001..0.999).contains(&t) {
                face.push(([s * 2.0 - 1.0, t * 2.0 - 1.0], values[y * 128 + x]));
            }
        }
    }
    assert!(face.len() > 1000);
    face
}

#[test]
fn skew_correction_straightens_averaged_rays() {
    let worst = |face: &[([f32; 2], f32)]| face.iter().map(|(_, h)| (h - 0.1).abs()).fold(0.0, f32::max);
    let averaged = worst(&cube_heights(None));
    let corrected = worst(&cube_heights(Some(SkewCorrection {
        edge_protection: false,
        ..SkewCorrection::default()
    })));
    // The shares are of a 0.2 height range.
    assert!(averaged > 0.05 * 0.2, "averaged rays lean: {averaged}");
    assert!(corrected < 0.01 * 0.2, "corrected rays are straight: {corrected}");
}

#[test]
fn edge_protection_keeps_averaged_rays_at_hard_edges() {
    let averaged = cube_heights(None);
    let protected = cube_heights(Some(SkewCorrection {
        edge_distance: 0.1,
        edge_contrast: 0.0,
        ..SkewCorrection::default()
    }));
    let reach = 0.1 * 2.0 * 3.0f32.sqrt();
    let (mut inside, mut edge) = (0, 0);
    for ((p, a), (_, c)) in averaged.iter().zip(&protected) {
        let to_edge = (1.0 - p[0].abs()).min(1.0 - p[1].abs());
        if to_edge > reach * 1.05 {
            assert!((c - 0.1).abs() < 0.01 * 0.2, "straight at {p:?}: {c}");
            inside += 1;
        } else if to_edge < reach * 0.1 {
            // At most a tenth of the correction applies here.
            assert!(
                (c - a).abs() < 0.3 * (a - 0.1).abs() + 1.0e-4,
                "at {p:?}: {c} vs {a}"
            );
            edge += 1;
        }
    }
    assert!(inside > 100 && edge > 50, "{inside} inside, {edge} at the edge");
}

#[test]
fn skew_and_averaged_rays_need_the_auto_cage() {
    let low = cube(2.0);
    let averaged = BakeSettings {
        cage: CageMode::User(Box::new(cube(2.3))),
        ray_direction: RayDirection::Averaged,
        resolution: 8,
        ..BakeSettings::default()
    };
    assert_eq!(code(bake_cpu(&low, &low, &averaged, None)), ERR_BAD_PARAMS);
    let shading = BakeSettings {
        skew: Some(SkewCorrection::default()),
        resolution: 8,
        ..BakeSettings::default()
    };
    assert_eq!(code(bake_cpu(&low, &low, &shading, None)), ERR_BAD_PARAMS);
}

#[test]
fn limits_are_checked() {
    let low = plane([0.0, 0.0], 1.0, 0.0);
    let cases = [
        BakeSettings {
            resolution: MAX_RESOLUTION + 1,
            ..BakeSettings::default()
        },
        BakeSettings {
            padding: MAX_PADDING + 1,
            ..BakeSettings::default()
        },
        BakeSettings {
            maps: vec![MapKind::Height, MapKind::Height],
            ..BakeSettings::default()
        },
    ];
    for cfg in cases {
        assert_eq!(code(bake_cpu(&low, &low, &cfg, None)), ERR_BAD_PARAMS);
    }
}

/// Largest mean difference, and largest share of texels that differ by more than 0.02, between
/// the CPU and GPU map of one kind. A ray that grazes a triangle edge may take either side, so
/// single texels can differ by more than rounding.
#[test]
fn gpu_maps_match_the_cpu_reference() {
    let device =
        regia_render::RenderDevice::shared_headless().unwrap_or_else(|e| panic!("headless GPU: {e}"));
    // The bumps are deep, and still inside the 0.4 cage, so that the valleys are occluded.
    let (low, high) = (blob(8, 14, 1.0, 0.0), blob(24, 48, 1.0, 0.3));
    let cfg = blob_settings(48, MapFormat::Float);
    let cpu = ok(bake_cpu(&low, &high, &cfg, None));
    let start = std::time::Instant::now();
    let gpu = ok(bake_gpu(&device.device, &device.queue, &low, &high, &cfg, None));
    println!(
        "GPU bake: {} maps at {} square, {} covered, {:?} including readback",
        ALL_MAPS.len(),
        cfg.resolution,
        gpu.covered_texels,
        start.elapsed()
    );
    assert_eq!(cpu.covered_texels, gpu.covered_texels);
    assert_eq!(cpu.missed_texels, gpu.missed_texels);
    for kind in ALL_MAPS {
        let (a, b) = (image(&cpu, kind).samples_f32(), image(&gpu, kind).samples_f32());
        assert_eq!(a.len(), b.len());
        let (mut sum, mut off, mut lo, mut hi) = (0.0f64, 0usize, f32::MAX, f32::MIN);
        for (x, y) in a.iter().zip(&b) {
            let d = (x - y).abs();
            sum += f64::from(d);
            off += usize::from(d > 0.02);
            lo = lo.min(*x);
            hi = hi.max(*x);
        }
        let mean = sum / a.len() as f64;
        let share = off as f64 / a.len() as f64;
        println!(
            "{}: mean {mean:.6}, off {share:.4}, range {lo}..{hi}",
            kind.as_str()
        );
        assert!(hi - lo > 0.02, "{} has no content", kind.as_str());
        assert!(mean < 2.0e-3, "{}: mean difference {mean}", kind.as_str());
        assert!(share < 5.0e-3, "{}: {share} of the samples differ", kind.as_str());
    }
}

#[test]
fn gpu_name_matching_does_not_bleed() {
    let device =
        regia_render::RenderDevice::shared_headless().unwrap_or_else(|e| panic!("headless GPU: {e}"));
    let (low, high) = plate_and_bolt();
    let cfg = BakeSettings {
        maps: vec![MapKind::Height],
        resolution: 64,
        front: 0.3,
        rear: 0.05,
        match_by_name: Some(NameMatch::default()),
        ..BakeSettings::default()
    };
    let cpu = ok(bake_cpu(&low, &high, &cfg, None));
    let gpu = ok(bake_gpu(&device.device, &device.queue, &low, &high, &cfg, None));
    assert_eq!(gpu.missed_texels, 0);
    for (a, b) in cpu.images[0]
        .samples_f32()
        .iter()
        .zip(gpu.images[0].samples_f32())
    {
        assert!((a - b).abs() < 1.0e-4, "cpu {a} gpu {b}");
    }
}

fn obj(mesh: &BakeMesh) -> String {
    use std::fmt::Write as _;
    let mut text = String::new();
    for p in &mesh.positions {
        let _ = writeln!(text, "v {} {} {}", p[0], p[1], p[2]);
    }
    for t in &mesh.uvs {
        let _ = writeln!(text, "vt {} {}", t[0], t[1]);
    }
    for n in &mesh.normals {
        let _ = writeln!(text, "vn {} {} {}", n[0], n[1], n[2]);
    }
    let mut part = u32::MAX;
    for (i, tri) in mesh.indices.as_chunks::<3>().0.iter().enumerate() {
        if let Some(&p) = mesh.triangle_parts.get(i)
            && p != part
        {
            part = p;
            let _ = writeln!(text, "o {}", mesh.parts[p as usize]);
        }
        let [a, b, c] = tri.map(|v| v + 1);
        let _ = writeln!(text, "f {a}/{a}/{a} {b}/{b}/{b} {c}/{c}/{c}");
    }
    text
}

fn write(path: &Path, text: &str) {
    std::fs::write(path, text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
}

fn manifest(out_dir: &str) -> Value {
    json!({
        "format": "meshbakebatch",
        "version": 1,
        "out_dir": out_dir,
        "defaults": { "resolution": 40, "maps": ["height", "normal"], "format": "unorm8", "front": 0.3 },
        "items": [
            { "name": "parts", "low_path": "low.obj", "high_path": "high.obj",
              "settings": { "match_by_name": true, "height_range": [-0.1, 0.1] } },
            { "name": "gone", "low_path": "missing.obj", "high_path": "high.obj" },
            { "name": "cube", "low_path": "cube.obj", "high_path": "big.obj",
              "settings": { "maps": ["height"], "resolution": 32, "ray_direction": "averaged", "skew": {} } }
        ]
    })
}

#[test]
fn a_batch_gives_the_same_report_and_files_twice() {
    let dir = TempDir::new("mesh-map-bake-batch");
    let base = dir.path();
    let (low, high) = plate_and_bolt();
    write(&base.join("low.obj"), &obj(&low));
    write(&base.join("high.obj"), &obj(&high));
    write(&base.join("cube.obj"), &obj(&cube(2.0)));
    write(&base.join("big.obj"), &obj(&cube(2.2)));
    let run = |out: &str| {
        let manifest = ok(parse_batch_manifest(&manifest(out).to_string()));
        let control = BakeControl::new();
        let report = ok(run_batch(&manifest, base, Some(&control)));
        let total = control.total.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(total, 40 * 40 * 2 + 32 * 32);
        assert_eq!(control.done.load(std::sync::atomic::Ordering::Relaxed), total);
        let path = base.join(format!("{out}.json"));
        ok(report.write(&path));
        (report, read(&path))
    };
    let (report, first) = run("one");
    let (_, second) = run("two");
    assert!(first == second, "the reports differ");
    assert_eq!((report.baked, report.failed), (2, 1));
    let [parts, gone, cube] = report.items.as_slice() else {
        panic!("three items")
    };
    assert_eq!(parts.parts["matched"], json!(["bolt", "plate"]));
    assert_eq!(parts.missed_texels, 0);
    assert_eq!(gone.code, Some(ERR_IO));
    assert_eq!(cube.outputs.len(), 1);
    for output in parts.outputs.iter().chain(&cube.outputs) {
        let bytes = read(&base.join("one").join(&output.path));
        assert_eq!(output.blake3, blake3::hash(&bytes).to_hex().as_str());
        assert!(bytes == read(&base.join("two").join(&output.path)));
    }
}

#[test]
fn bad_batch_manifests_are_refused() {
    let cases: [(&str, Value); 7] = [
        ("/version", json!(2)),
        ("/format", json!("other")),
        ("/out_dir", json!("../out")),
        ("/items", json!([])),
        ("/items/1/name", json!("PARTS")),
        ("/items/1/name", json!("a/b")),
        ("/defaults/resolutoin", json!(8)),
    ];
    for (pointer, value) in cases {
        let mut m = manifest("out");
        match pointer {
            "/defaults/resolutoin" => m["defaults"]["resolutoin"] = value,
            _ => {
                let slot = m
                    .pointer_mut(pointer)
                    .unwrap_or_else(|| panic!("no field {pointer}"));
                *slot = value;
            }
        }
        assert_eq!(
            code(parse_batch_manifest(&m.to_string())),
            ERR_BAD_PARAMS,
            "{pointer}"
        );
    }
    assert_eq!(code(parse_batch_manifest("{")), ERR_BAD_PARAMS);
}

#[test]
fn a_cancelled_batch_stops() {
    let manifest = ok(parse_batch_manifest(&manifest("out").to_string()));
    let control = BakeControl::new();
    control.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    let dir = TempDir::new("mesh-map-bake-batch-cancel");
    assert_eq!(
        code(run_batch(&manifest, dir.path(), Some(&control))),
        ERR_CANCELLED
    );
}

fn agent(params: &Value) -> Result<Value, String> {
    agent_bake(params, Arc::default(), Arc::default(), Arc::default()).map_err(|(code, _)| code.to_string())
}

#[test]
fn the_agent_bake_reads_the_new_settings() {
    let dir = TempDir::new("mesh-map-bake-agent");
    let (low, high) = plate_and_bolt();
    let mesh = |m: &BakeMesh| {
        json!({ "positions": m.positions, "normals": m.normals, "uvs": m.uvs, "indices": m.indices,
                "parts": m.parts, "triangle_parts": m.triangle_parts })
    };
    let request = json!({
        "low": mesh(&low), "high": mesh(&high), "maps": ["height"], "resolution": 32,
        "front": 0.3, "rear": 0.05, "match_by_name": true, "height_range": [-0.25, 0.25],
    });
    let result = agent(&request).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(result["height"]["range"], json!([-0.25, 0.25]));
    assert_eq!(result["parts"]["matched"], json!(["bolt", "plate"]));
    assert_eq!(result["maps"][0]["kind"], "height");
    assert_eq!(result["outputs"], json!([]));

    let bad = [
        ("resolution", json!(4097)),
        ("low_suffix", json!(3)),
        ("height_range", json!([1.0])),
        ("ray_direction", json!("sideways")),
        ("skew", json!({ "bse": "mesh" })),
        ("skew", json!({})),
        ("match_by_name", json!("yes")),
    ];
    for (key, value) in bad {
        let mut params = request.clone();
        params[key] = value;
        assert_eq!(agent(&params), Err(ERR_BAD_PARAMS.to_string()), "{key}");
    }

    write(&dir.path().join("low.obj"), &obj(&low));
    let missing = json!({ "manifest": { "format": "meshbakebatch", "version": 1,
        "out_dir": dir.path().join("out"),
        "items": [{ "name": "a", "low_path": dir.path().join("low.obj"),
                    "high_path": dir.path().join("none.obj") }] } });
    let report = agent_bake_batch(&missing, Arc::default(), Arc::default(), Arc::default())
        .unwrap_or_else(|(code, message)| panic!("{code}: {message}"));
    assert_eq!((&report["baked"], &report["failed"]), (&json!(0), &json!(1)));
    assert_eq!(report["report"]["items"][0]["code"], ERR_IO);
}

#[test]
fn publishing_keeps_an_existing_sibling_tmp_file_intact() {
    let dir = TempDir::new("mesh_publish");
    let report = dir.join("report.json");
    let other = dir.join("report.json.tmp");
    std::fs::write(&other, b"unrelated").unwrap_or_else(|e| panic!("{e}"));
    ok(write_atomic(&report, b"complete"));
    assert_eq!(std::fs::read(&report).unwrap_or_default(), b"complete");
    assert_eq!(std::fs::read(&other).unwrap_or_default(), b"unrelated");
}
