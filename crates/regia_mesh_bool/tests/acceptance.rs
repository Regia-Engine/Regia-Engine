// SPDX-License-Identifier: MPL-2.0
//! Independent analytic acceptance suite.
mod support;
pub use support::*;
mod tests {
    use super::*;

    macro_rules! fixture {
        ($name:ident, $index:expr) => {
            #[test]
            fn $name() -> Result<(), String> {
                check_case::<Selected>(&fixtures::cases()[$index]).map(|_| ())
            }
        };
    }
    fixture!(overlap, 0);
    fixture!(coplanar_same, 1);
    fixture!(coplanar_opposite, 2);
    fixture!(touching_face, 3);
    fixture!(touching_edge, 4);
    fixture!(touching_vertex, 5);
    fixture!(flush_cutter, 6);
    fixture!(nested, 7);
    fixture!(disjoint, 8);
    fixture!(identical, 9);
    fixture!(thin_sliver, 10);
    fixture!(through_hole, 11);
    fixture!(cross_cut, 12);
    fixture!(small_scale, 13);
    fixture!(translated, 14);
    fixture!(retriangulated, 15);
    fixture!(hollow_shell, 16);
    fixture!(disconnected, 17);
    fixture!(oblique, 18);
    fixture!(shared_diagonal, 19);

    #[test]
    fn source_regions_preserved() -> Result<(), String> {
        for mut case in fixtures::cases() {
            for m in [&mut case.a, &mut case.b] {
                m.faces = (0..m.triangles.len()).map(|i| i as u32 + 1000).collect();
            }
            for op in [Op::Union, Op::Difference, Op::Intersection] {
                let output = Selected::boolean(&case.a, &case.b, op)?;
                validation::contained_sources(&output, [&case.a, &case.b])?;
            }
        }
        Ok(())
    }

    #[test]
    #[ignore = "release timing for two 200,000-triangle hulls"]
    fn hull_200k_pair() -> Result<(), String> {
        let case = fixtures::large();
        for (op, expected) in [Op::Union, Op::Difference, Op::Intersection]
            .into_iter()
            .zip(case.volumes)
        {
            let start = std::time::Instant::now();
            let digest = check_operation::<Selected>(&case, op, expected)?;
            println!(
                "200k {op:?}: two calls plus independent validation {:.6}s digest {digest:016x}",
                start.elapsed().as_secs_f64()
            );
        }
        Ok(())
    }
}

fn borrowed(mesh: &Mesh) -> regia_mesh_bool::Mesh<'_> {
    regia_mesh_bool::Mesh {
        positions: &mesh.positions,
        triangles: &mesh.triangles,
        source_ids: Some(&mesh.faces),
    }
}

#[test]
fn malformed_inputs_name_faces_and_operands() {
    use regia_mesh_bool::{BoolError, BoolOp, MeshIssueKind, MeshLocation, boolean};
    let valid = fixtures::grid_box([0.; 3], [1.; 3], [1; 3]);
    let cases: Vec<(MeshIssueKind, Mesh)> = [
        MeshIssueKind::OpenEdge,
        MeshIssueKind::InconsistentWinding,
        MeshIssueKind::InvalidIndex,
        MeshIssueKind::NonFinite,
        MeshIssueKind::Degenerate,
        MeshIssueKind::NumericRange,
    ]
    .into_iter()
    .map(|kind| {
        let mut mesh = valid.clone();
        match kind {
            MeshIssueKind::OpenEdge => {
                mesh.triangles.pop();
                mesh.faces.pop();
            }
            MeshIssueKind::InconsistentWinding => mesh.triangles[0].swap(1, 2),
            MeshIssueKind::InvalidIndex => mesh.triangles[0][0] = u32::MAX,
            MeshIssueKind::NonFinite => mesh.positions[0][0] = f64::NAN,
            MeshIssueKind::Degenerate => mesh.triangles[0][1] = mesh.triangles[0][0],
            MeshIssueKind::NumericRange => mesh.positions[0][0] = f64::MAX,
            _ => unreachable!(),
        }
        (kind, mesh)
    })
    .collect();
    for (kind, mesh) in cases {
        let error = boolean(&borrowed(&valid), &borrowed(&mesh), BoolOp::Union).expect_err("invalid operand");
        let BoolError::InvalidMesh { location, issues } = error else {
            panic!("wrong error: {error}")
        };
        assert_eq!(location, MeshLocation::Input(1));
        let relevant: Vec<_> = issues.iter().filter(|i| i.kind == kind).collect();
        assert!(!relevant.is_empty(), "missing {kind:?}: {issues:?}");
        assert!(relevant.iter().all(|i| !i.faces.is_empty()));
        for issue in relevant {
            for face in &issue.faces {
                assert_eq!(face.face, mesh.faces[face.triangle as usize]);
            }
        }
    }
}

#[test]
fn rejects_inverted_shell_bow_tie_and_degenerate_only_input() {
    use regia_mesh_bool::{BoolError, MeshIssueKind, verify_closed};
    let base = fixtures::grid_box([0.; 3], [1.; 3], [1; 3]);
    let mut inverted = base.clone();
    for t in &mut inverted.triangles {
        t.swap(1, 2);
    }
    let BoolError::InvalidMesh { issues, .. } =
        verify_closed(&borrowed(&inverted)).expect_err("inward shell")
    else {
        panic!("mesh diagnostic")
    };
    assert!(issues.iter().any(|i| i.kind == MeshIssueKind::NonPositiveVolume));
    let flat = Mesh {
        positions: vec![[0.; 3]],
        triangles: vec![[0; 3]],
        faces: vec![999],
    };
    assert!(verify_closed(&borrowed(&flat)).is_err());
    // Two closed shells share one indexed vertex: edge closure alone would accept it.
    let mut bow = base.clone();
    let other = fixtures::grid_box([1.; 3], [2.; 3], [1; 3]);
    let shared_a = bow.positions.iter().position(|p| *p == [1.; 3]).expect("corner");
    let shared_b = other
        .positions
        .iter()
        .position(|p| *p == [1.; 3])
        .expect("corner");
    let offset = bow.positions.len() as u32;
    bow.positions.extend(&other.positions);
    bow.triangles.extend(other.triangles.iter().map(|t| {
        t.map(|v| {
            if v as usize == shared_b {
                shared_a as u32
            } else {
                v + offset
            }
        })
    }));
    bow.faces.extend(&other.faces);
    let BoolError::InvalidMesh { issues, .. } = verify_closed(&borrowed(&bow)).expect_err("bow-tie vertex")
    else {
        panic!("mesh diagnostic")
    };
    assert!(issues.iter().any(|i| i.kind == MeshIssueKind::NonManifoldVertex));
}

#[test]
fn optional_source_ids_empty_solids_and_invalid_late_batch_operand() -> Result<(), regia_mesh_bool::BoolError>
{
    use regia_mesh_bool::{BoolError, BoolOp, MeshLocation, boolean, boolean_many};
    let base = fixtures::grid_box([0.; 3], [1.; 3], [1; 3]);
    let empty = regia_mesh_bool::Mesh::default();
    let mesh = regia_mesh_bool::Mesh {
        source_ids: None,
        ..borrowed(&base)
    };
    let copied = boolean(&empty, &mesh, BoolOp::Union)?;
    for source in copied.sources {
        assert_eq!(source.operand, 1);
        assert_eq!(source.face, source.triangle);
    }
    for op in [BoolOp::Union, BoolOp::Difference, BoolOp::Intersection] {
        assert!(boolean(&empty, &empty, op)?.triangles.is_empty());
        assert!(boolean_many(&[], op)?.triangles.is_empty());
    }
    assert!(boolean(&mesh, &empty, BoolOp::Intersection)?.triangles.is_empty());
    assert!(boolean(&empty, &mesh, BoolOp::Difference)?.triangles.is_empty());
    assert_eq!(
        boolean(&mesh, &empty, BoolOp::Difference)?.triangles,
        base.triangles
    );
    assert_eq!(boolean_many(&[mesh], BoolOp::Union)?.triangles, base.triangles);
    let invalid = regia_mesh_bool::Mesh {
        source_ids: Some(&[]),
        ..mesh
    };
    assert!(matches!(
        boolean_many(&[empty, mesh, invalid], BoolOp::Intersection),
        Err(BoolError::InvalidMesh {
            location: MeshLocation::Input(2),
            ..
        })
    ));
    Ok(())
}

#[test]
fn batches_compose_original_regions_and_seams() -> Result<(), Box<dyn std::error::Error>> {
    use regia_mesh_bool::{BoolOp, boolean_many, verify_closed};
    let inputs = [
        fixtures::grid_box([0.; 3], [3.; 3], [1; 3]),
        fixtures::grid_box([0.5, 0.5, -1.], [1., 2.5, 4.], [1; 3]),
        fixtures::grid_box([2., 0.5, -1.], [2.5, 2.5, 4.], [1; 3]),
    ];
    let mesh = inputs.each_ref().map(borrowed);
    let out = boolean_many(&mesh, BoolOp::Difference)?;
    verify_closed(&out.as_mesh())?;
    assert_eq!(out, boolean_many(&mesh, BoolOp::Difference)?);
    let converted = Output {
        seam_edges: out.seam_edges.clone(),
        mesh: Mesh {
            positions: out.positions.clone(),
            triangles: out.triangles.clone(),
            faces: Vec::new(),
        },
        sources: out
            .sources
            .iter()
            .map(|s| Source {
                operand: s.operand,
                face: s.face,
                triangle: s.triangle,
            })
            .collect(),
    };
    assert!((validation::volume(&converted.mesh) - 21.).abs() < 1e-10);
    for operand in 0..3 {
        assert!(out.sources.iter().any(|s| s.operand == operand));
    }
    for (triangle, source) in out.triangles.iter().zip(&out.sources) {
        let original = &inputs[source.operand as usize];
        let single = Output {
            seam_edges: Vec::new(),
            mesh: Mesh {
                positions: out.positions.clone(),
                triangles: vec![*triangle],
                faces: vec![],
            },
            sources: vec![Source {
                operand: 0,
                face: source.face,
                triangle: source.triangle,
            }],
        };
        validation::contained_sources(&single, [original, original])?;
    }
    let mut edges = std::collections::BTreeMap::<[u32; 2], Vec<u32>>::new();
    for (triangle, source) in out.triangles.iter().zip(&out.sources) {
        let [a, b, c] = *triangle;
        for (u, v) in [(a, b), (b, c), (c, a)] {
            edges
                .entry([u.min(v), u.max(v)])
                .or_default()
                .push(source.operand);
        }
    }
    let expected: Vec<_> = edges
        .into_iter()
        .filter_map(|(edge, operands)| (operands[0] != operands[1]).then_some(edge))
        .collect();
    assert!(!expected.is_empty());
    assert_eq!(out.seam_edges, expected);
    Ok(())
}

#[test]
fn extended_oblique_cases() -> Result<(), String> {
    for case in fixtures::extended() {
        check_case::<Selected>(&case)?;
    }
    Ok(())
}

#[test]
fn digest_child() -> Result<(), String> {
    if std::env::var_os("REGIA_BOOL_DIGEST_CHILD").is_none() {
        return Ok(());
    }
    for case in fixtures::cases().into_iter().chain(fixtures::extended()) {
        let digests = check_case::<Selected>(&case)?;
        println!("BOOL_DIGEST {} {digests:016x?}", case.name);
    }
    Ok(())
}

#[test]
fn process_and_thread_counts_produce_identical_digests() -> Result<(), Box<dyn std::error::Error>> {
    let exe = std::env::current_exe()?;
    let mut reference = None;
    for threads in [1, 2, 8, 1] {
        let output = std::process::Command::new(&exe)
            .args(["--exact", "digest_child", "--nocapture"])
            .env("REGIA_BOOL_DIGEST_CHILD", "1")
            .env("RAYON_NUM_THREADS", threads.to_string())
            .output()?;
        assert!(
            output.status.success(),
            "child failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let text = String::from_utf8(output.stdout)?;
        let digests: Vec<_> = text
            .lines()
            .filter(|l| l.starts_with("BOOL_DIGEST "))
            .map(str::to_owned)
            .collect();
        assert_eq!(digests.len(), 41);
        assert_eq!(
            digests.join("\n") + "\n",
            include_str!("fixtures/serial-digests.txt"),
            "serial reference differs"
        );
        if let Some(reference) = &reference {
            assert_eq!(&digests, reference);
        } else {
            reference = Some(digests);
        }
    }
    Ok(())
}

/// Single-call wall times include validation, construction, kernel and provenance mapping.
#[test]
#[ignore = "release profiling for 50k, 200k and 500k triangles per operand"]
fn hull_scale_profile() -> Result<(), Box<dyn std::error::Error>> {
    let subscriber = tracing_subscriber::fmt()
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for (count, steps) in [
        (50_000, [50, 50, 100]),
        (200_000, [100, 100, 200]),
        (500_000, [250, 250, 125]),
    ] {
        let a = fixtures::grid_box([0.; 3], [1.; 3], steps);
        let b = fixtures::grid_box([0.25, 0.375, 0.5], [1.25, 1.375, 1.5], steps);
        assert_eq!(a.triangles.len(), count);
        assert_eq!(b.triangles.len(), count);
        for (op, expected) in [Op::Union, Op::Difference, Op::Intersection]
            .into_iter()
            .zip([1.765625, 0.765625, 0.234375])
        {
            let start = std::time::Instant::now();
            let output = Selected::boolean(&a, &b, op)?;
            let seconds = start.elapsed().as_secs_f64();
            validation::closed(&output.mesh)?;
            validation::provenance(&output, [&a, &b], op)?;
            assert!((validation::volume(&output.mesh) - expected).abs() < 1e-7);
            println!(
                "SCALE triangles={count} op={op:?} seconds={seconds:.6} output={} hash={:016x}",
                output.mesh.triangles.len(),
                validation::hash(&full_bytes(&output))
            );
        }
    }
    Ok(())
}

fn curved_pair(steps: [u32; 3]) -> (Mesh, Mesh) {
    let mut a = fixtures::grid_box([-1.; 3], [1.; 3], steps);
    for p in &mut a.positions {
        let length = ((p[0] * p[0] + p[1] * p[1]) + p[2] * p[2]).sqrt();
        *p = p.map(|x| x / length);
    }
    let mut b = a.clone();
    for p in &mut b.positions {
        *p = [p[0] + 0.75, p[1] + 0.125, p[2] + 0.25];
    }
    (a, b)
}

#[test]
#[ignore = "release profiling for curved 50k, 200k and 500k operands"]
fn curved_hull_scale_profile() -> Result<(), String> {
    let subscriber = tracing_subscriber::fmt()
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_max_level(tracing::Level::INFO)
        .with_ansi(false)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    for (count, steps) in [
        (50_000, [50, 50, 100]),
        (200_000, [100, 100, 200]),
        (500_000, [250, 250, 125]),
    ] {
        let (a, b) = curved_pair(steps);
        let mut volumes = Vec::new();
        for op in [Op::Union, Op::Difference, Op::Intersection] {
            let start = std::time::Instant::now();
            let output = Selected::boolean(&a, &b, op)?;
            let seconds = start.elapsed().as_secs_f64();
            validation::closed(&output.mesh)?;
            validation::provenance(&output, [&a, &b], op)?;
            volumes.push(validation::volume(&output.mesh));
            println!(
                "CURVED triangles={count} op={op:?} seconds={seconds:.6} output={} hash={:016x}",
                output.mesh.triangles.len(),
                validation::hash(&full_bytes(&output))
            );
        }
        assert!((volumes[0] + volumes[2] - validation::volume(&a) - validation::volume(&b)).abs() < 1e-7);
        assert!((volumes[1] + volumes[2] - validation::volume(&a)).abs() < 1e-7);
    }
    Ok(())
}

#[test]
fn scale_digest_child() -> Result<(), String> {
    if std::env::var_os("REGIA_BOOL_SCALE_DIGEST_CHILD").is_none() {
        return Ok(());
    }
    let (a, b) = curved_pair([50, 50, 100]);
    for op in [Op::Union, Op::Difference, Op::Intersection] {
        let output = Selected::boolean(&a, &b, op)?;
        validation::closed(&output.mesh)?;
        validation::provenance(&output, [&a, &b], op)?;
        println!(
            "SCALE_DIGEST {op:?} {:016x}",
            validation::hash(&full_bytes(&output))
        );
    }
    Ok(())
}

#[test]
#[ignore = "release thread-count check over curved 50k-triangle operands"]
fn scale_thread_counts_produce_identical_hashes() -> Result<(), Box<dyn std::error::Error>> {
    let executable = std::env::current_exe()?;
    let mut reference = None;
    for threads in [1, 2, 8] {
        let output = std::process::Command::new(&executable)
            .args(["--exact", "scale_digest_child", "--nocapture"])
            .env("REGIA_BOOL_SCALE_DIGEST_CHILD", "1")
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
            .filter(|line| line.starts_with("SCALE_DIGEST "))
            .map(str::to_owned)
            .collect();
        assert_eq!(hashes.len(), 3);
        println!("THREADS={threads} {hashes:?}");
        if let Some(reference) = &reference {
            assert_eq!(&hashes, reference);
        } else {
            reference = Some(hashes);
        }
    }
    Ok(())
}
