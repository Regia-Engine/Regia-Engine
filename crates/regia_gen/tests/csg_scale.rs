// SPDX-License-Identifier: MPL-2.0
//! Large booleans with source provenance (ADR-15413): the `regia_mesh_bool` path of `regia_gen`.

use regia_gen::{
    BoolOp, CpuMesh, ExtrudeOptions, GenError, LatheOptions, Profile, boolean_with_provenance, extrude,
    lathe, mesh_hash, mesh_stats, translate,
};

fn prism(profile: Vec<[f32; 2]>, depth: f32) -> CpuMesh {
    extrude(&Profile::new(profile), &ExtrudeOptions { depth, bevel: None }).expect("prism")
}

/// A box `[0, sx] x [0, sy] x [0, sz]`.
fn cuboid(sx: f32, sy: f32, sz: f32) -> CpuMesh {
    prism(vec![[0.0, 0.0], [sx, 0.0], [sx, sy], [0.0, sy]], sz)
}

fn sphere(radius: f32, rings: u32, segments: u32) -> CpuMesh {
    let profile: Vec<[f32; 2]> = (0..=rings)
        .map(|j| {
            let (s, c) = regia_core::math::det::sin_cos(
                -std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * j as f32 / rings as f32,
            );
            [if j == 0 || j == rings { 0.0 } else { radius * c }, radius * s]
        })
        .collect();
    lathe(&profile, &LatheOptions { segments }).expect("sphere")
}

/// Asserts a closed mesh of the given volume (absolute tolerance `tol`).
fn assert_solid(what: &str, mesh: &CpuMesh, volume: f64, tol: f64) {
    let stats = mesh_stats(mesh);
    assert!(
        stats.watertight,
        "{what}: not closed ({} boundary, {} non-manifold, {} degenerate, {} triangles)",
        stats.boundary_edges, stats.non_manifold_edges, stats.degenerate_triangles, stats.triangles
    );
    assert!(
        (stats.volume - volume).abs() <= tol,
        "{what}: volume {} instead of {volume}",
        stats.volume
    );
    mesh.validate().expect("CpuMesh::validate");
}

#[test]
fn source_triangles_transfer_uvs_and_cutter_normals() {
    let mut a = cuboid(2., 2., 2.);
    let mut b = translate(&cuboid(2., 2., 2.), [1.; 3]);
    for mesh in [&mut a, &mut b] {
        mesh.uvs = mesh.positions.iter().map(|p| [p[0], p[1]]).collect();
    }
    let output = boolean_with_provenance(&a, &b, BoolOp::Difference).expect("difference");
    assert_solid("source result", &output.mesh, 7., 1e-5);
    assert_eq!(output.sources.len(), output.mesh.indices.len() / 3);
    assert!(!output.seam_edges.is_empty());
    for (p, uv) in output.mesh.positions.iter().zip(&output.mesh.uvs) {
        assert!((p[0] - uv[0]).abs() < 1e-5 && (p[1] - uv[1]).abs() < 1e-5);
    }
    for (t, source) in output.mesh.indices.as_chunks::<3>().0.iter().zip(&output.sources) {
        assert!(source.operand < 2);
        assert_eq!(source.face, source.triangle);
        let p = t.map(|i| regia_core::math::Vec3::from_array(output.mesh.positions[i as usize]));
        let normal = (p[1] - p[0]).cross(p[2] - p[0]).normalize();
        for &i in t {
            assert!(
                normal.dot(regia_core::math::Vec3::from_array(
                    output.mesh.normals[i as usize]
                )) > 0.99
            );
        }
    }
    for edge in output.seam_edges {
        assert!(edge.iter().all(|&v| (v as usize) < output.mesh.positions.len()));
    }
}

#[test]
#[ignore = "release profiling of the attribute-preserving f32 API"]
fn procedural_hull_scale_profile() {
    for (count, rings) in [(50_000, 51), (200_000, 201), (500_000, 501)] {
        let a = sphere(1., rings, 500);
        let b = translate(&a, [0.75, 0.125, 0.25]);
        assert_eq!(a.indices.len() / 3, count);
        assert_eq!(b.indices.len() / 3, count);
        let mut volumes = Vec::new();
        for op in [BoolOp::Union, BoolOp::Difference, BoolOp::Intersection] {
            let start = std::time::Instant::now();
            let result = boolean_with_provenance(&a, &b, op).expect("large procedural boolean");
            let seconds = start.elapsed().as_secs_f64();
            let stats = mesh_stats(&result.mesh);
            assert!(stats.watertight, "{op:?}: {stats:?}");
            result.mesh.validate().expect("finite attributes");
            assert_eq!(result.sources.len(), stats.triangles);
            assert!(
                result
                    .sources
                    .iter()
                    .all(|s| s.operand < 2 && (s.triangle as usize) < count)
            );
            volumes.push(stats.volume);
            println!(
                "PROCEDURAL triangles={count} op={op:?} seconds={seconds:.6} output={} seams={} hash={}",
                stats.triangles,
                result.seam_edges.len(),
                stats.hash
            );
        }
        let va = mesh_stats(&a).volume;
        let vb = mesh_stats(&b).volume;
        assert!((volumes[0] + volumes[2] - va - vb).abs() < 1e-4);
        assert!((volumes[1] + volumes[2] - va).abs() < 1e-4);
    }
}

#[test]
fn csg_thread_hash_child() {
    if std::env::var_os("REGIA_CSG_HASH_CHILD").is_none() {
        return;
    }
    let a = cuboid(2., 2., 2.);
    let b = translate(&sphere(1.1, 16, 32), [1.5, 1., 1.]);
    for op in [BoolOp::Union, BoolOp::Difference, BoolOp::Intersection] {
        let result = boolean_with_provenance(&a, &b, op).expect("closed boolean");
        assert!(mesh_stats(&result.mesh).watertight);
        let mut hash = blake3::Hasher::new();
        hash.update(mesh_hash(&result.mesh).as_bytes());
        hash.update(&(result.sources.len() as u64).to_le_bytes());
        for source in result.sources {
            for field in [source.operand, source.face, source.triangle] {
                hash.update(&field.to_le_bytes());
            }
        }
        hash.update(&(result.seam_edges.len() as u64).to_le_bytes());
        for edge in result.seam_edges {
            for vertex in edge {
                hash.update(&vertex.to_le_bytes());
            }
        }
        println!("CSG_HASH {}", hash.finalize());
    }
}

#[test]
fn csg_attributes_match_at_one_two_and_eight_threads() -> Result<(), Box<dyn std::error::Error>> {
    let executable = std::env::current_exe()?;
    let mut reference = None;
    for threads in [1, 2, 8] {
        let output = std::process::Command::new(&executable)
            .args(["--exact", "csg_thread_hash_child", "--nocapture"])
            .env("REGIA_CSG_HASH_CHILD", "1")
            .env("RAYON_NUM_THREADS", threads.to_string())
            .output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout)?;
        let hashes: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with("CSG_HASH "))
            .map(str::to_owned)
            .collect();
        assert_eq!(hashes.len(), 3);
        if let Some(reference) = &reference {
            assert_eq!(&hashes, reference);
        } else {
            reference = Some(hashes);
        }
    }
    Ok(())
}

#[test]
fn malformed_attributes_and_incomplete_triangles_are_refused() {
    let a = cuboid(2., 2., 2.);
    let mut b = a.clone();
    b.indices.push(0);
    assert!(boolean_with_provenance(&a, &b, BoolOp::Union).is_err());
    b = a.clone();
    b.normals[0][0] = f32::NAN;
    assert!(boolean_with_provenance(&a, &b, BoolOp::Union).is_err());
    b = a.clone();
    b.uvs.pop();
    assert!(boolean_with_provenance(&a, &b, BoolOp::Union).is_err());
}

#[test]
fn open_inverted_empty_and_oversized_operands_are_refused() {
    let a = cuboid(2.0, 2.0, 2.0);
    let mut open = a.clone();
    open.indices.truncate(open.indices.len() - 3);
    let mut inside_out = a.clone();
    for t in inside_out.indices.as_chunks_mut::<3>().0 {
        t.swap(1, 2);
    }
    for (what, bad) in [
        ("open", open),
        ("inverted", inside_out),
        ("empty", CpuMesh::default()),
    ] {
        let err = boolean_with_provenance(&a, &bad, BoolOp::Union).expect_err(what);
        assert_eq!(err.code(), "gen_invalid_input", "{what}: {err}");
    }
    // The resource guard rejects before topology work or backend construction.
    let mut big = a.clone();
    big.indices.resize((regia_gen::MAX_BOOLEAN_TRIANGLES + 1) * 3, 0);
    assert!(matches!(
        boolean_with_provenance(&a, &big, BoolOp::Union),
        Err(GenError::TooLarge { .. })
    ));
}

#[test]
fn operands_above_the_exact_predicate_limit_are_supported() {
    let big = sphere(1.0, 90, 90);
    assert!(big.indices.len() / 3 > regia_gen::MAX_CSG_TRIANGLES);
    const { assert!(regia_gen::MAX_BOOLEAN_TRIANGLES >= 500_000) };
    let cutter = translate(&cuboid(1.0, 1.0, 1.0), [0.25; 3]);
    for op in [BoolOp::Union, BoolOp::Difference, BoolOp::Intersection] {
        let result = boolean_with_provenance(&big, &cutter, op).expect("large closed operation");
        assert!(mesh_stats(&result.mesh).watertight);
        result.mesh.validate().expect("attributes");
    }
}

/// Both boolean paths build the same solid from the same operands.
#[test]
fn both_boolean_paths_agree_on_volume() {
    let a = cuboid(2.0, 2.0, 2.0);
    let b = translate(&sphere(1.1, 6, 12), [1.5, 1.0, 1.0]);
    for (op, exact) in [
        (BoolOp::Union, regia_gen::union(&a, &b)),
        (BoolOp::Difference, regia_gen::difference(&a, &b)),
        (BoolOp::Intersection, regia_gen::intersection(&a, &b)),
    ] {
        let exact = mesh_stats(&exact.expect("exact path"));
        let large = boolean_with_provenance(&a, &b, op).expect("large path");
        assert_solid("large path", &large.mesh, exact.volume, 1.0e-4);
    }
}
