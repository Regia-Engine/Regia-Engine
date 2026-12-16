// SPDX-License-Identifier: MPL-2.0
//! Acceptance tests for runtime box-cut chunk generation, heat steps, cache eviction,
//! upload-ahead pinning, and `HostChunk` drawing.

#![cfg(feature = "client")]

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use regia_app::prelude::*;
use regia_core::math::{Quat, Vec3};
use regia_framework::destruction_draw::box_cut::{
    BoxCutCache, BoxCutPart, BoxCutSet, DEFAULT_IDLE_SECONDS, DEFAULT_UPLOAD_BUDGET_TRIS, HeatSteps,
    PieceBox, cut_mesh,
};
use regia_framework::destruction_draw::{
    BreakHeat, DestructionDrawPlugin, DestructionMeshes, HostChunk, HostChunkDraw, HostChunkHeat,
};
use regia_render::{CpuMaterial, CpuMesh, FrameRenderer, LabVertex, MeshRenderer, MeshUv1};
use regia_scene::{GlobalTransform, ScenePlugin, Transform};

/// Builds a closed axis-aligned box mesh spanning `lo..hi` with outward normals, UVs, and
/// distinct linear vertex colors and UV1 coordinates per corner.
fn box_mesh_with_attrs(lo: Vec3, hi: Vec3) -> (Arc<CpuMesh>, Arc<Vec<[f32; 2]>>) {
    let faces: [([Vec3; 4], Vec3); 6] = [
        (
            [
                Vec3::new(lo.x, lo.y, hi.z),
                Vec3::new(hi.x, lo.y, hi.z),
                Vec3::new(hi.x, hi.y, hi.z),
                Vec3::new(lo.x, hi.y, hi.z),
            ],
            Vec3::Z,
        ),
        (
            [
                Vec3::new(hi.x, lo.y, lo.z),
                Vec3::new(lo.x, lo.y, lo.z),
                Vec3::new(lo.x, hi.y, lo.z),
                Vec3::new(hi.x, hi.y, lo.z),
            ],
            Vec3::NEG_Z,
        ),
        (
            [
                Vec3::new(hi.x, lo.y, hi.z),
                Vec3::new(hi.x, lo.y, lo.z),
                Vec3::new(hi.x, hi.y, lo.z),
                Vec3::new(hi.x, hi.y, hi.z),
            ],
            Vec3::X,
        ),
        (
            [
                Vec3::new(lo.x, lo.y, lo.z),
                Vec3::new(lo.x, lo.y, hi.z),
                Vec3::new(lo.x, hi.y, hi.z),
                Vec3::new(lo.x, hi.y, lo.z),
            ],
            Vec3::NEG_X,
        ),
        (
            [
                Vec3::new(lo.x, hi.y, hi.z),
                Vec3::new(hi.x, hi.y, hi.z),
                Vec3::new(hi.x, hi.y, lo.z),
                Vec3::new(lo.x, hi.y, lo.z),
            ],
            Vec3::Y,
        ),
        (
            [
                Vec3::new(lo.x, lo.y, lo.z),
                Vec3::new(hi.x, lo.y, lo.z),
                Vec3::new(hi.x, lo.y, hi.z),
                Vec3::new(lo.x, lo.y, hi.z),
            ],
            Vec3::NEG_Y,
        ),
    ];

    let mut vertices = Vec::new();
    let mut indices = Vec::new();
    let mut uv1 = Vec::new();
    let size = (hi - lo).max(Vec3::splat(1e-5));
    let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];

    for (quad, normal) in faces {
        let base = vertices.len() as u32;
        let tangent_dir = (quad[1] - quad[0]).normalize_or_zero();
        for (corner, &pos) in quad.iter().enumerate() {
            let frac = (pos - lo) / size;
            vertices.push(LabVertex {
                position: pos.to_array(),
                normal: normal.to_array(),
                uv: uvs[corner],
                tangent: [tangent_dir.x, tangent_dir.y, tangent_dir.z, 1.0],
                color: [frac.x, frac.y, frac.z, 1.0],
                joints: [0; 4],
                weights: [0.0; 4],
            });
            uv1.push([frac.x * 2.0, frac.y * 3.0]);
        }
        indices.extend_from_slice(&[base, base + 1, base + 2, base, base + 2, base + 3]);
    }

    (Arc::new(CpuMesh { vertices, indices }), Arc::new(uv1))
}

fn mesh_area(mesh: &CpuMesh) -> f64 {
    let (tris, _) = mesh.indices.as_chunks::<3>();
    tris.iter()
        .map(|tri| {
            let a = Vec3::from_array(mesh.vertices[tri[0] as usize].position).as_dvec3();
            let b = Vec3::from_array(mesh.vertices[tri[1] as usize].position).as_dvec3();
            let c = Vec3::from_array(mesh.vertices[tri[2] as usize].position).as_dvec3();
            (b - a).cross(c - a).length() * 0.5
        })
        .sum()
}

fn set_outer_area(set: &BoxCutSet) -> f64 {
    set.pieces
        .iter()
        .flat_map(|piece| piece.surface_parts.iter())
        .map(|part| mesh_area(&part.mesh))
        .sum()
}

fn octant_boxes(lo: Vec3, hi: Vec3) -> Vec<PieceBox> {
    let mid = (lo + hi) * 0.5;
    let half = (hi - lo) * 0.25;
    let mut boxes = Vec::with_capacity(8);
    for sx in [-1.0_f32, 1.0] {
        for sy in [-1.0_f32, 1.0] {
            for sz in [-1.0_f32, 1.0] {
                boxes.push(PieceBox {
                    center: mid + Vec3::new(sx * half.x, sy * half.y, sz * half.z),
                    half_extents: half,
                    rotation: Quat::IDENTITY,
                });
            }
        }
    }
    boxes
}

#[test]
fn box_cut_covers_every_source_triangle_once_or_clipped() {
    let lo = Vec3::new(-2.0, 0.0, -3.0);
    let hi = Vec3::new(2.0, 2.0, 3.0);
    let (mesh, uv1) = box_mesh_with_attrs(lo, hi);
    let mat = Arc::new(CpuMaterial::default());
    let parts = vec![BoxCutPart::new(Arc::clone(&mesh), mat).with_uv1(uv1)];
    let boxes = octant_boxes(lo, hi);

    let set = cut_mesh(&parts, &boxes, 0).expect("cut set");
    assert_eq!(set.pieces.len(), boxes.len());

    let src_area = mesh_area(&mesh);
    let out_area = set_outer_area(&set);
    let rel_err = (src_area - out_area).abs() / src_area;
    assert!(
        rel_err < 1e-4,
        "outer area mismatch: src={src_area}, out={out_area}, rel_err={rel_err}"
    );
    for (idx, piece) in set.pieces.iter().enumerate() {
        assert!(!piece.surface_parts.is_empty(), "piece {idx} has no surface");
        assert!(piece.inner_shell.is_some(), "piece {idx} has no inner shell");
    }
}

#[test]
fn box_cut_empty_box_borrows_nearest_slices() {
    let (mesh, _) = box_mesh_with_attrs(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
    let mat = Arc::new(CpuMaterial::default());
    let parts = vec![BoxCutPart::new(mesh, mat)];
    let boxes = vec![
        PieceBox::axis_aligned(Vec3::new(-0.5, 1.0, 0.0), Vec3::new(0.5, 1.0, 1.0)),
        PieceBox::axis_aligned(Vec3::new(0.5, 1.0, 0.0), Vec3::new(0.5, 1.0, 1.0)),
        // Box far outside the mesh catches zero clipped triangles and must borrow nearest slices.
        PieceBox::axis_aligned(Vec3::new(10.0, 1.0, 0.0), Vec3::new(0.5, 0.5, 0.5)),
    ];

    let set = cut_mesh(&parts, &boxes, 0).expect("cut set");
    assert_eq!(set.pieces.len(), 3);
    for (idx, piece) in set.pieces.iter().enumerate() {
        let outer_tris: usize = piece.surface_parts.iter().map(|p| p.mesh.indices.len() / 3).sum();
        assert!(outer_tris > 0, "piece {idx} has zero outer triangles");
        let inner_tris = piece
            .inner_shell
            .as_ref()
            .map_or(0, |inner| inner.indices.len() / 3);
        assert_eq!(inner_tris, outer_tris, "piece {idx} inner shell matches outer");
    }
}

fn vertex_bytes(vertices: &[LabVertex]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vertices.len() * 96);
    for v in vertices {
        for f in v.position {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in v.normal {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in v.uv {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in v.tangent {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for f in v.color {
            out.extend_from_slice(&f.to_le_bytes());
        }
        for j in v.joints {
            out.extend_from_slice(&j.to_le_bytes());
        }
        for w in v.weights {
            out.extend_from_slice(&w.to_le_bytes());
        }
    }
    out
}

fn index_bytes(indices: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(indices.len() * 4);
    for &i in indices {
        out.extend_from_slice(&i.to_le_bytes());
    }
    out
}

fn uv1_bytes(uv1: &[[f32; 2]]) -> Vec<u8> {
    let mut out = Vec::with_capacity(uv1.len() * 8);
    for &[u, v] in uv1 {
        out.extend_from_slice(&u.to_le_bytes());
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

#[test]
fn box_cut_is_bit_stable() {
    let lo = Vec3::new(-1.5, -0.5, -2.0);
    let hi = Vec3::new(1.5, 1.5, 2.0);
    let (mesh_a, uv1_a) = box_mesh_with_attrs(lo, hi);
    let (mesh_b, uv1_b) = box_mesh_with_attrs(Vec3::new(-0.5, 1.5, -0.5), Vec3::new(0.5, 2.5, 0.5));
    let mat_a = Arc::new(CpuMaterial {
        base_color: [0.8, 0.2, 0.2, 1.0],
        ..CpuMaterial::default()
    });
    let mat_b = Arc::new(CpuMaterial {
        base_color: [0.2, 0.4, 0.8, 1.0],
        ..CpuMaterial::default()
    });
    let parts = vec![
        BoxCutPart::new(mesh_a, mat_a).with_uv1(uv1_a),
        BoxCutPart::new(mesh_b, mat_b).with_uv1(uv1_b),
    ];
    let mut boxes = octant_boxes(lo, Vec3::new(1.5, 2.5, 2.0));
    boxes.push(PieceBox::axis_aligned(Vec3::new(8.0, 0.0, 0.0), Vec3::splat(0.5)));

    let first = cut_mesh(&parts, &boxes, 0).expect("first cut");
    let second = cut_mesh(&parts, &boxes, 0).expect("second cut");

    assert_eq!(first.pieces.len(), second.pieces.len());
    for (i, (pa, pb)) in first.pieces.iter().zip(&second.pieces).enumerate() {
        assert_eq!(pa.surface_parts.len(), pb.surface_parts.len(), "piece {i}");
        for (j, (sa, sb)) in pa.surface_parts.iter().zip(&pb.surface_parts).enumerate() {
            assert_eq!(
                vertex_bytes(&sa.mesh.vertices),
                vertex_bytes(&sb.mesh.vertices),
                "piece {i} part {j} vertex bytes differ"
            );
            assert_eq!(
                index_bytes(&sa.mesh.indices),
                index_bytes(&sb.mesh.indices),
                "piece {i} part {j} index bytes differ"
            );
            let ua = sa.uv1.as_deref().map(|u| uv1_bytes(u));
            let ub = sb.uv1.as_deref().map(|u| uv1_bytes(u));
            assert_eq!(ua, ub, "piece {i} part {j} uv1 bytes differ");
        }
        let ia = pa.inner_shell.as_ref().expect("inner a");
        let ib = pb.inner_shell.as_ref().expect("inner b");
        assert_eq!(
            vertex_bytes(&ia.vertices),
            vertex_bytes(&ib.vertices),
            "piece {i} inner vertex bytes differ"
        );
        assert_eq!(
            index_bytes(&ia.indices),
            index_bytes(&ib.indices),
            "piece {i} inner index bytes differ"
        );
    }
}

#[test]
fn box_cut_interpolates_uv1_and_color() {
    // Single right triangle spanning x in [0, 2] with linear attributes along x and y.
    let v0 = LabVertex {
        position: [0.0, 0.0, 0.0],
        normal: [0.0, 0.0, 1.0],
        uv: [0.0, 0.0],
        tangent: [1.0, 0.0, 0.0, 1.0],
        color: [0.0, 0.2, 0.4, 1.0],
        joints: [0; 4],
        weights: [0.0; 4],
    };
    let v1 = LabVertex {
        position: [2.0, 0.0, 0.0],
        normal: [0.0, 0.0, 1.0],
        uv: [1.0, 0.0],
        tangent: [1.0, 0.0, 0.0, 1.0],
        color: [1.0, 0.6, 0.8, 0.5],
        joints: [0; 4],
        weights: [0.0; 4],
    };
    let v2 = LabVertex {
        position: [0.0, 2.0, 0.0],
        normal: [0.0, 0.0, 1.0],
        uv: [0.0, 1.0],
        tangent: [1.0, 0.0, 0.0, 1.0],
        color: [0.2, 1.0, 0.0, 0.75],
        joints: [0; 4],
        weights: [0.0; 4],
    };
    let mesh = Arc::new(CpuMesh {
        vertices: vec![v0, v1, v2],
        indices: vec![0, 1, 2],
    });
    let uv1 = Arc::new(vec![[0.1, 0.2], [0.9, 0.6], [0.3, 1.0]]);
    let mat = Arc::new(CpuMaterial::default());
    let parts = vec![BoxCutPart::new(mesh, mat).with_uv1(uv1)];

    // Cut plane at x = 1.0 hits the midpoint of (v0, v1) at (1, 0, 0) and (v1, v2) at (1, 1, 0).
    let boxes = vec![
        PieceBox::axis_aligned(Vec3::new(0.5, 1.0, 0.0), Vec3::new(0.5, 1.5, 1.0)),
        PieceBox::axis_aligned(Vec3::new(1.5, 1.0, 0.0), Vec3::new(0.5, 1.5, 1.0)),
    ];
    let set = cut_mesh(&parts, &boxes, 0).expect("cut set");
    let right_part = &set.pieces[1].surface_parts[0];
    let right_uv1 = right_part.uv1.as_ref().expect("interpolated uv1");
    assert_eq!(right_uv1.len(), right_part.mesh.vertices.len());

    // Find the cut vertex at (1.0, 0.0, 0.0) = midpoint of v0 and v1 (t = 0.5).
    let idx_bottom = right_part
        .mesh
        .vertices
        .iter()
        .position(|v| (Vec3::from_array(v.position) - Vec3::new(1.0, 0.0, 0.0)).length() < 1e-5)
        .expect("cut vertex at (1, 0, 0)");
    let vb = &right_part.mesh.vertices[idx_bottom];
    let ub = right_uv1[idx_bottom];
    for c in 0..4 {
        let expected = 0.5 * (v0.color[c] + v1.color[c]);
        assert!((vb.color[c] - expected).abs() < 1e-5, "color[{c}]");
    }
    assert!((ub[0] - 0.5).abs() < 1e-5, "uv1.x = {}", ub[0]);
    assert!((ub[1] - 0.4).abs() < 1e-5, "uv1.y = {}", ub[1]);
    assert!((vb.uv[0] - 0.5).abs() < 1e-5);
    assert!((vb.uv[1] - 0.0).abs() < 1e-5);

    // Find the cut vertex at (1.0, 1.0, 0.0) = midpoint of v1 and v2 (t = 0.5).
    let idx_diag = right_part
        .mesh
        .vertices
        .iter()
        .position(|v| (Vec3::from_array(v.position) - Vec3::new(1.0, 1.0, 0.0)).length() < 1e-5)
        .expect("cut vertex at (1, 1, 0)");
    let vd = &right_part.mesh.vertices[idx_diag];
    let ud = right_uv1[idx_diag];
    for c in 0..4 {
        let expected = 0.5 * (v1.color[c] + v2.color[c]);
        assert!((vd.color[c] - expected).abs() < 1e-5, "diag color[{c}]");
    }
    assert!((ud[0] - 0.6).abs() < 1e-5, "diag uv1.x = {}", ud[0]);
    assert!((ud[1] - 0.8).abs() < 1e-5, "diag uv1.y = {}", ud[1]);
}

#[test]
fn host_chunk_draws_a_box_cut_set() {
    let (mesh, uv1) = box_mesh_with_attrs(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
    let surface_mat = Arc::new(CpuMaterial {
        base_color: [0.3, 0.6, 0.9, 1.0],
        ..CpuMaterial::default()
    });
    let parts = vec![BoxCutPart::new(mesh, Arc::clone(&surface_mat)).with_uv1(uv1)];
    let boxes = vec![
        PieceBox::axis_aligned(Vec3::new(-0.5, 1.0, 0.0), Vec3::new(0.5, 1.0, 1.0)),
        PieceBox::axis_aligned(Vec3::new(0.5, 1.0, 0.0), Vec3::new(0.5, 1.0, 1.0)),
    ];
    let set = cut_mesh(&parts, &boxes, 0).expect("cut set");
    let cut_mat = Arc::clone(&set.cut_material);

    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    app.add_plugins((ScenePlugin, DestructionDrawPlugin));
    app.world_mut()
        .resource_mut::<DestructionMeshes>()
        .register_box_cut("hull_fallback", set);

    for chunk in 0..2u32 {
        app.world_mut().spawn((
            HostChunk {
                asset: "hull_fallback".into(),
                chunk,
                lod: 0,
                broken_at: Duration::ZERO,
            },
            Transform::from_translation(Vec3::new(chunk as f32 * 3.0, 0.0, 0.0)),
        ));
    }

    app.update();

    let world = app.world_mut();
    let mut query = world.query::<(&HostChunkDraw, &MeshRenderer, Option<&MeshUv1>, &GlobalTransform)>();
    let rows: Vec<_> = query.iter(world).collect();
    assert_eq!(rows.len(), 4, "two chunks x (surface + cut)");

    let mut surface_count = 0;
    let mut cut_count = 0;
    for (draw, mr, mesh_uv1, _global) in rows {
        assert!(!mr.mesh.indices.is_empty());
        if draw.cut {
            cut_count += 1;
            assert!(Arc::ptr_eq(&mr.material, &cut_mat));
        } else {
            surface_count += 1;
            assert!(Arc::ptr_eq(&mr.material, &surface_mat));
            let uv1_buf = mesh_uv1.expect("surface draw keeps interpolated uv1");
            assert_eq!(uv1_buf.0.len(), mr.mesh.vertices.len());
        }
    }
    assert_eq!(surface_count, 2);
    assert_eq!(cut_count, 2);
}

#[test]
fn upload_ahead_uses_mesh_renderer_keys() {
    let (mesh, _) = box_mesh_with_attrs(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
    let surface_mat = Arc::new(CpuMaterial {
        base_color: [0.5, 0.5, 0.5, 1.0],
        ..CpuMaterial::default()
    });
    let parts = vec![BoxCutPart::new(mesh, surface_mat)];
    let boxes = vec![
        PieceBox::axis_aligned(Vec3::new(-0.5, 1.0, 0.0), Vec3::new(0.5, 1.0, 1.0)),
        PieceBox::axis_aligned(Vec3::new(0.5, 1.0, 0.0), Vec3::new(0.5, 1.0, 1.0)),
    ];
    let set = cut_mesh(&parts, &boxes, 0).expect("cut set");

    let mut expected_keys = BTreeSet::new();
    let mut arc_addr_keys = BTreeSet::new();
    for piece in &set.pieces {
        for part in &piece.surface_parts {
            expected_keys.insert(regia_render::mesh_key(&part.mesh));
            expected_keys.insert(regia_render::shading_model::material_key(&part.material));
            arc_addr_keys.insert(Arc::as_ptr(&part.mesh) as u64);
            arc_addr_keys.insert(Arc::as_ptr(&part.material) as u64);
        }
        if let Some(inner) = &piece.inner_shell {
            expected_keys.insert(regia_render::mesh_key(inner));
            expected_keys.insert(regia_render::shading_model::material_key(&set.cut_material));
            arc_addr_keys.insert(Arc::as_ptr(inner) as u64);
            arc_addr_keys.insert(Arc::as_ptr(&set.cut_material) as u64);
        }
    }

    let mut cache = BoxCutCache::new();
    let key = regia_framework::destruction_draw::box_cut::BoxCutKey::new("hull", 0, &boxes);
    cache.insert_ready(key, set);

    let mut renderer = FrameRenderer::new();
    let pinned: BTreeSet<u64> = cache
        .upload_ahead(&mut renderer, DEFAULT_UPLOAD_BUDGET_TRIS)
        .into_iter()
        .collect();

    assert_eq!(pinned, expected_keys);
    assert_eq!(renderer.cache_stats().pinned, expected_keys.len());
    // Arc addresses must never match the renderer's generation-tagged cache keys.
    assert!(
        pinned.is_disjoint(&arc_addr_keys),
        "pinned keys must not be Arc addresses"
    );
    assert_ne!(
        arc_addr_keys, expected_keys,
        "a key set built from Arc addresses fails the MeshRenderer key check"
    );
}

#[test]
fn box_cut_cache_drops_idle_sets() {
    let (mesh, _) = box_mesh_with_attrs(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
    let parts = vec![BoxCutPart::new(mesh, Arc::new(CpuMaterial::default()))];
    let boxes = vec![PieceBox::axis_aligned(Vec3::new(0.0, 1.0, 0.0), Vec3::ONE)];
    let set = cut_mesh(&parts, &boxes, 0).expect("cut set");

    let mut cache = BoxCutCache::new();
    assert_eq!(cache.idle_seconds, DEFAULT_IDLE_SECONDS);
    cache.set_clock(10.0);

    let key = regia_framework::destruction_draw::box_cut::BoxCutKey::new("crate", 0, &boxes);
    cache.insert_ready(key.clone(), set);
    assert!(cache.get(&key).is_some());

    // Just before idle_seconds expires: still cached.
    cache.set_clock(10.0 + f64::from(DEFAULT_IDLE_SECONDS) - 1.0);
    cache.evict_idle();
    assert!(cache.peek(&key).is_some());

    // Touching via get refreshes last-used timestamp.
    assert!(cache.get(&key).is_some());
    cache.advance_clock(f64::from(DEFAULT_IDLE_SECONDS) - 1.0);
    cache.evict_idle();
    assert!(cache.peek(&key).is_some());

    // Advancing past idle_seconds drops the idle set.
    cache.advance_clock(2.0);
    cache.evict_idle();
    assert!(cache.peek(&key).is_none());
    assert_eq!(cache.stats().sets_cached, 0);
}

#[test]
fn box_cut_oriented_boxes_cover_rotated_mesh_and_preserve_materials() {
    let (mesh_a, _) = box_mesh_with_attrs(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
    let (mesh_b, _) = box_mesh_with_attrs(Vec3::new(-1.0, 1.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
    let mat_a = Arc::new(CpuMaterial {
        base_color: [0.9, 0.1, 0.1, 1.0],
        ..CpuMaterial::default()
    });
    let mat_b = Arc::new(CpuMaterial {
        base_color: [0.1, 0.9, 0.1, 1.0],
        ..CpuMaterial::default()
    });
    let rot = Quat::from_rotation_y(std::f32::consts::FRAC_PI_4);
    let parts = vec![
        BoxCutPart::new(Arc::clone(&mesh_a), Arc::clone(&mat_a)).with_transform(rot, Vec3::ZERO),
        BoxCutPart::new(Arc::clone(&mesh_b), Arc::clone(&mat_b)).with_transform(rot, Vec3::ZERO),
    ];

    // Two oriented halves rotated by the same 45 degrees about Y.
    let half = Vec3::new(0.5, 1.0, 1.0);
    let boxes = vec![
        PieceBox {
            center: rot * Vec3::new(-0.5, 1.0, 0.0),
            half_extents: half,
            rotation: rot,
        },
        PieceBox {
            center: rot * Vec3::new(0.5, 1.0, 0.0),
            half_extents: half,
            rotation: rot,
        },
    ];
    let set = cut_mesh(&parts, &boxes, 0).expect("oriented cut");
    let src_area = mesh_area(&mesh_a) + mesh_area(&mesh_b);
    let out_area = set_outer_area(&set);
    assert!(
        (src_area - out_area).abs() / src_area < 1e-4,
        "oriented area src={src_area} out={out_area}"
    );
    // Both halves span both materials, so each piece preserves 2 distinct surface parts.
    assert_eq!(set.pieces[0].surface_parts.len(), 2);
    assert_eq!(set.pieces[1].surface_parts.len(), 2);

    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    app.add_plugins((ScenePlugin, DestructionDrawPlugin));
    app.world_mut()
        .resource_mut::<DestructionMeshes>()
        .register_box_cut("two_mat", set);
    app.world_mut().spawn(HostChunk {
        asset: "two_mat".into(),
        chunk: 0,
        lod: 0,
        broken_at: Duration::ZERO,
    });
    app.update();

    let world = app.world_mut();
    let mut draws = world.query::<(&HostChunkDraw, &MeshRenderer)>();
    let mut saw_a = false;
    let mut saw_b = false;
    let mut saw_cut = false;
    for (draw, mr) in draws.iter(world) {
        if draw.cut {
            saw_cut = true;
        } else if Arc::ptr_eq(&mr.material, &mat_a) {
            saw_a = true;
        } else if Arc::ptr_eq(&mr.material, &mat_b) {
            saw_b = true;
        }
    }
    assert!(saw_a && saw_b && saw_cut, "all parts and inner shell drawn");
}

#[test]
fn heat_steps_interns_fixed_material_palette_and_drives_host_cooling() {
    let base = Arc::new(CpuMaterial {
        base_color: [0.05, 0.04, 0.04, 1.0],
        ..CpuMaterial::default()
    });
    let heat = BreakHeat {
        heat_emissive: [1.0, 0.25, 0.05],
        heat_seconds: 10.0,
    };
    let steps = HeatSteps { levels: 8 };

    assert_eq!(steps.level(1.0), 7);
    assert_eq!(steps.level(0.0), 0);
    assert!(steps.level(0.5) > 0 && steps.level(0.5) < 7);

    // Cold returns the base material Arc unchanged.
    assert!(Arc::ptr_eq(&steps.material(&base, &heat, 0.0), &base));

    // Sampling 100 time points across the fade produces at most 8 distinct interned materials.
    let mut unique_ptrs = BTreeSet::new();
    for i in 0..=100 {
        let frac = i as f32 / 100.0;
        let m = steps.material(&base, &heat, frac);
        unique_ptrs.insert(Arc::as_ptr(&m) as usize);
    }
    assert!(
        unique_ptrs.len() <= usize::from(steps.levels),
        "expected <= 8 interned materials, got {}",
        unique_ptrs.len()
    );

    // Integration with HostChunk + DestructionDrawPlugin: cooling swaps among interned materials.
    let (mesh, _) = box_mesh_with_attrs(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 1.0, 1.0));
    let set = cut_mesh(
        &[BoxCutPart::new(mesh, Arc::new(CpuMaterial::default()))],
        &[PieceBox::axis_aligned(Vec3::new(0.0, 0.5, 0.0), Vec3::ONE)],
        0,
    )
    .expect("cut");
    let cut_base = Arc::clone(&set.cut_material);

    let mut app = App::new();
    app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::ZERO));
    app.insert_resource(steps);
    app.add_plugins((ScenePlugin, DestructionDrawPlugin));
    app.world_mut()
        .resource_mut::<DestructionMeshes>()
        .register_box_cut("hot_hull", set);
    app.world_mut()
        .resource_mut::<HostChunkHeat>()
        .0
        .insert("hot_hull".into(), heat);
    app.world_mut().spawn(HostChunk {
        asset: "hot_hull".into(),
        chunk: 0,
        lod: 0,
        broken_at: Duration::ZERO,
    });

    // At t = 0: hottest interned material.
    app.update();
    let hot_mat = {
        let world = app.world_mut();
        let mut q = world.query::<(&HostChunkDraw, &MeshRenderer)>();
        let (_, mr) = q.iter(world).find(|(d, _)| d.cut).expect("cut draw");
        assert!(mr.material.emissive[0] > 0.5);
        Arc::clone(&mr.material)
    };

    // At t = 0.01 s: same step, exact same Arc!
    app.world_mut()
        .resource_mut::<Time>()
        .set_clocks(Duration::from_millis(10), Duration::from_millis(10));
    app.update();
    {
        let world = app.world_mut();
        let mut q = world.query::<(&HostChunkDraw, &MeshRenderer)>();
        let (_, mr) = q.iter(world).find(|(d, _)| d.cut).expect("cut draw");
        assert!(Arc::ptr_eq(&mr.material, &hot_mat));
    }

    // At t = 12 s (past heat_seconds = 10 s): back to base cut material.
    app.world_mut()
        .resource_mut::<Time>()
        .set_clocks(Duration::from_secs(12), Duration::from_secs(12));
    app.update();
    {
        let world = app.world_mut();
        let mut q = world.query::<(&HostChunkDraw, &MeshRenderer)>();
        let (_, mr) = q.iter(world).find(|(d, _)| d.cut).expect("cut draw");
        assert!(Arc::ptr_eq(&mr.material, &cut_base));
    }
}

#[test]
fn box_cut_cache_worker_completes_request_and_reports_stats() {
    let (mesh, _) = box_mesh_with_attrs(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
    let parts = vec![BoxCutPart::new(mesh, Arc::new(CpuMaterial::default()))];
    let boxes = octant_boxes(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));

    let mut cache = BoxCutCache::new();
    let key = cache.request("unit_hull", 0, parts.clone(), boxes.clone());
    // Duplicate request while pending or cached returns the same key without extra work.
    let dup = cache.request("unit_hull", 0, parts, boxes);
    assert_eq!(key, dup);

    // Wait on the worker using bounded deterministic yields (no wall-clock assert).
    let mut ready = None;
    for _ in 0..10_000 {
        if let Some(set) = cache.get(&key) {
            ready = Some(set);
            break;
        }
        std::thread::yield_now();
    }
    let set = ready.expect("worker finished box cut");
    assert_eq!(set.pieces.len(), 8);

    let stats = cache.stats();
    assert_eq!(stats.sets_cached, 1);
    assert_eq!(stats.pending, 0);
    assert!(stats.triangles > 0);
    assert!(stats.last_cut_ms >= 0.0);
}

#[test]
fn upload_ahead_respects_triangle_budget_and_unpins_evicted_sets() {
    let (mesh, _) = box_mesh_with_attrs(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
    let parts = vec![BoxCutPart::new(mesh, Arc::new(CpuMaterial::default()))];
    let boxes = octant_boxes(Vec3::new(-1.0, 0.0, -1.0), Vec3::new(1.0, 2.0, 1.0));
    let set = cut_mesh(&parts, &boxes, 0).expect("cut set");

    let mut cache = BoxCutCache::new();
    cache.idle_seconds = 5.0;
    cache.set_clock(0.0);
    let key = regia_framework::destruction_draw::box_cut::BoxCutKey::new("budget", 0, &boxes);
    cache.insert_ready(key.clone(), set);

    let mut renderer = FrameRenderer::new();
    // Budget of 1 triangle admits one part per call so work is sliced across frames.
    let first_batch = cache.upload_ahead(&mut renderer, 1);
    assert!(!first_batch.is_empty());
    assert!(cache.pending_upload_parts() > 0);

    // Drain remaining parts with full budget.
    let rest = cache.upload_ahead(&mut renderer, DEFAULT_UPLOAD_BUDGET_TRIS);
    assert!(!rest.is_empty());
    assert_eq!(cache.pending_upload_parts(), 0);
    assert!(renderer.cache_stats().pinned > 0);

    // Evict after idle_seconds and verify upload_ahead unpins the evicted keys.
    cache.set_clock(10.0);
    cache.evict_idle();
    assert!(cache.peek(&key).is_none());
    let after_evict = cache.upload_ahead(&mut renderer, DEFAULT_UPLOAD_BUDGET_TRIS);
    assert!(after_evict.is_empty());
    assert_eq!(renderer.cache_stats().pinned, 0);
}
