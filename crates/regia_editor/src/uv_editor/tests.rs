// SPDX-License-Identifier: MPL-2.0
//! Unit tests for the UV editor data model, deterministic unwrap/pack/align/distribute/transform
//! ops, channel management, seam preservation, undo coalescing, 2D picking and 3D checker preview.

use regia_asset_pipeline::modeling_document::{MAX_UV_CHANNELS, PrimitiveShape};
use regia_core::math::Vec2;
use regia_ecs::prelude::*;

use crate::command::UndoStack;
use crate::modeling::{ModelingDocument, ModelingMode, open_document, preview_mesh};

use super::*;

fn box_world() -> World {
    let mut world = World::new();
    let doc = ModelingDocument::seed(PrimitiveShape::Box, [1.0, 2.0, 1.0]).expect("box");
    open_document(&mut world, doc);
    let mut mode = ModelingMode::default();
    mode.active = true;
    world.insert_resource(mode);
    world.insert_resource(UndoStack::new());
    world
}

fn undo_depth(world: &World) -> usize {
    world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth)
}

fn undo(world: &mut World) {
    let mut stack = world.remove_resource::<UndoStack>().expect("undo stack");
    assert!(stack.undo(world), "expected undo to succeed");
    world.insert_resource(stack);
}

fn redo(world: &mut World) {
    let mut stack = world.remove_resource::<UndoStack>().expect("undo stack");
    assert!(stack.redo(world), "expected redo to succeed");
    world.insert_resource(stack);
}

#[test]
fn uv_channel_add_copy_delete_and_undo_redo() {
    let mut world = box_world();
    assert_eq!(world.resource::<ModelingDocument>().uv_channel_count(), 1);

    // Add zero-initialized channel 1, copy it to channel 2, add box-projected channel 3.
    assert_eq!(add_channel(&mut world, UvChannelInit::Zero).expect("add 1"), 1);
    assert_eq!(world.resource::<ModelingDocument>().uv_channel_count(), 2);
    assert_eq!(world.resource::<UvEditorState>().active_channel, 1);

    // Modify channel 1 directly so copy is distinguishable from UV0.
    let v_count = world.resource::<ModelingDocument>().mesh().positions.len();
    let custom: Vec<[f32; 2]> = (0..v_count).map(|i| [i as f32 * 0.01, 0.25]).collect();
    set_uvs(&mut world, Some(1), None, &custom).expect("set custom");

    assert_eq!(copy_channel(&mut world, Some(1)).expect("copy 1->2"), 2);
    assert_eq!(
        world.resource::<ModelingDocument>().uv_channel(2),
        Some(custom.as_slice())
    );

    assert_eq!(add_channel(&mut world, UvChannelInit::Box).expect("add box"), 3);
    assert_eq!(world.resource::<ModelingDocument>().uv_channel_count(), 4);

    // Deleting channel 1 shifts channel 2 down to index 1.
    assert_eq!(delete_channel(&mut world, Some(1)).expect("delete 1"), 3);
    assert_eq!(
        world
            .resource::<ModelingDocument>()
            .uv_channel(1)
            .expect("shifted")
            .len(),
        world.resource::<ModelingDocument>().mesh().positions.len()
    );

    // Undo restores channel 1; redo deletes it again.
    undo(&mut world);
    assert_eq!(world.resource::<ModelingDocument>().uv_channel_count(), 4);
    redo(&mut world);
    assert_eq!(world.resource::<ModelingDocument>().uv_channel_count(), 3);

    // Respect MAX_UV_CHANNELS cap.
    while world.resource::<ModelingDocument>().uv_channel_count() < MAX_UV_CHANNELS {
        add_channel(&mut world, UvChannelInit::Zero).expect("fill up to cap");
    }
    let err = add_channel(&mut world, UvChannelInit::Zero).expect_err("over cap");
    assert_eq!(err.code, codes::LIMIT_REACHED);
}

#[test]
fn uv_seams_mark_clear_from_islands_and_survive_unwrap() {
    let mut world = box_world();
    let extracted = seams_from_islands(&mut world, Some(0)).expect("seams from islands");
    assert!(extracted > 0, "box UV0 islands have seam edges");

    // Clear all seams and undo restores them.
    assert_eq!(clear_seams(&mut world, None, true).expect("clear all"), 0);
    assert!(world.resource::<ModelingDocument>().uv_seams().is_empty());
    undo(&mut world);
    assert_eq!(world.resource::<ModelingDocument>().uv_seams().len(), extracted);

    // Mark an explicit edge and verify it survives auto unwrap.
    let first_tri = world.resource::<ModelingDocument>().mesh().triangles[0];
    let edge = (first_tri[0], first_tri[1]);
    clear_seams(&mut world, None, true).expect("clear");
    assert_eq!(mark_seams(&mut world, Some(&[edge])).expect("mark one"), 1);

    let report = auto_unwrap(
        &mut world,
        Some(0),
        UnwrapMethod::AngleBased,
        DEFAULT_UNWRAP_ANGLE_DEG,
        DEFAULT_UV_MARGIN,
    )
    .expect("unwrap");
    assert!(report.islands >= 6);
    assert_eq!(
        world.resource::<ModelingDocument>().uv_seams().len(),
        1,
        "marked seam survives vertex splitting during auto unwrap"
    );
}

#[test]
fn uv_auto_unwrap_angle_and_conformal_respect_seams_and_are_deterministic() {
    // Cylinder seeded primitive has curved sides + two caps.
    let mut world_a = World::new();
    open_document(
        &mut world_a,
        ModelingDocument::seed(PrimitiveShape::Cylinder, [1.0, 1.0, 2.0]).expect("cyl"),
    );
    world_a.insert_resource(UndoStack::new());
    let mut world_b = World::new();
    open_document(
        &mut world_b,
        ModelingDocument::seed(PrimitiveShape::Cylinder, [1.0, 1.0, 2.0]).expect("cyl"),
    );
    world_b.insert_resource(UndoStack::new());

    let ra = auto_unwrap(&mut world_a, Some(0), UnwrapMethod::AngleBased, 60.0, 0.01).expect("angle a");
    let rb = auto_unwrap(&mut world_b, Some(0), UnwrapMethod::AngleBased, 60.0, 0.01).expect("angle b");
    assert_eq!(ra, rb);
    assert_eq!(
        world_a.resource::<ModelingDocument>().mesh().uvs,
        world_b.resource::<ModelingDocument>().mesh().uvs,
        "angle auto unwrap must be bit-deterministic"
    );

    // Conformal (LSCM) unwrap on an open mesh (annulus has natural boundary) + closed mesh fallback.
    let mut world_c = World::new();
    open_document(
        &mut world_c,
        ModelingDocument::seed(PrimitiveShape::Tube, [1.0, 1.0, 2.0]).expect("tube"),
    );
    world_c.insert_resource(UndoStack::new());
    // Cut one seam along the tube's length using existing UV island boundaries, then run conformal LSCM.
    seams_from_islands(&mut world_c, Some(0)).expect("tube seams");
    let rc = auto_unwrap(&mut world_c, Some(0), UnwrapMethod::Conformal, 66.0, 0.01).expect("lscm");
    assert!(rc.islands >= 1);
    assert!(rc.fill_ratio > 0.0);
    let uvs = world_c.resource::<ModelingDocument>().uv_channel(0).expect("uv0");
    for &[u, v] in uvs {
        assert!(u.is_finite() && v.is_finite());
        assert!(
            (-1e-4..=1.0 + 1e-4).contains(&u) && (-1e-4..=1.0 + 1e-4).contains(&v),
            "unwrapped UV [{u}, {v}] must stay inside [0, 1]^2"
        );
    }
}

#[test]
fn uv_pack_islands_non_overlapping_within_unit_square_with_margin() {
    let mut world = box_world();
    // Unwrap the 6 orthogonal faces of the box so each face is its own island, then pack.
    auto_unwrap(&mut world, Some(0), UnwrapMethod::AngleBased, 45.0, 0.01).expect("unwrap");
    let margin = 0.02f32;
    let report = pack(&mut world, Some(0), None, margin, true, true).expect("pack");
    assert_eq!(report.islands, 6);
    assert!(report.fill_ratio > 0.1);

    let doc = world.resource::<ModelingDocument>();
    let uvs = doc.uv_channel(0).expect("uv0");
    let islands = ops::find_islands(doc.mesh(), uvs);
    assert_eq!(islands.len(), 6);
    // Every island stays inside [0, 1]^2 and pairs have disjoint bounding boxes.
    for isl in &islands {
        assert!(isl.bounds_min[0] >= -1e-4 && isl.bounds_min[1] >= -1e-4);
        assert!(isl.bounds_max[0] <= 1.0 + 1e-4 && isl.bounds_max[1] <= 1.0 + 1e-4);
    }
    for i in 0..islands.len() {
        for j in (i + 1)..islands.len() {
            let a = &islands[i];
            let b = &islands[j];
            let sep_x =
                a.bounds_max[0] <= b.bounds_min[0] + 1e-4 || b.bounds_max[0] <= a.bounds_min[0] + 1e-4;
            let sep_y =
                a.bounds_max[1] <= b.bounds_min[1] + 1e-4 || b.bounds_max[1] <= a.bounds_min[1] + 1e-4;
            assert!(
                sep_x || sep_y,
                "packed islands {i} ({:?}..{:?}) and {j} ({:?}..{:?}) overlap",
                a.bounds_min,
                a.bounds_max,
                b.bounds_min,
                b.bounds_max
            );
        }
    }
}

#[test]
fn uv_align_and_distribute_islands_exact_positions_and_refusals() {
    let mut world = box_world();
    pack(&mut world, Some(0), None, 0.02, false, false).expect("pack");

    // Align 3 islands to their bottom edge.
    assert_eq!(
        align(&mut world, Some(0), Some(&[0, 1, 2]), UvAlign::Bottom, false).expect("align"),
        3
    );
    let islands = {
        let doc = world.resource::<ModelingDocument>();
        ops::find_islands(doc.mesh(), doc.uv_channel(0).expect("uv0"))
    };
    let b0 = islands[0].bounds_min[1];
    assert!((islands[1].bounds_min[1] - b0).abs() < 1e-5);
    assert!((islands[2].bounds_min[1] - b0).abs() < 1e-5);

    // Align single island 0 to [0, 1] left edge.
    align(&mut world, Some(0), Some(&[0]), UvAlign::Left, true).expect("align left");
    let islands = {
        let doc = world.resource::<ModelingDocument>();
        ops::find_islands(doc.mesh(), doc.uv_channel(0).expect("uv0"))
    };
    assert!(islands[0].bounds_min[0].abs() < 1e-5);

    // Distribute requires at least 3 islands.
    let err = distribute(&mut world, Some(0), Some(&[0, 1]), UvDistribute::Horizontal).expect_err("<3");
    assert_eq!(err.code, codes::BAD_SELECTION);

    // Place islands 0, 1, 2 at distinct horizontal positions then distribute centers evenly.
    transform(
        &mut world,
        Some(0),
        Some(&[0]),
        None,
        UvTransformParams {
            translate: [-0.2, 0.0],
            ..Default::default()
        },
        None,
    )
    .expect("t0");
    transform(
        &mut world,
        Some(0),
        Some(&[2]),
        None,
        UvTransformParams {
            translate: [0.8, 0.0],
            ..Default::default()
        },
        None,
    )
    .expect("t2");
    distribute(
        &mut world,
        Some(0),
        Some(&[0, 1, 2]),
        UvDistribute::HorizontalCenters,
    )
    .expect("dist");
    let islands = {
        let doc = world.resource::<ModelingDocument>();
        ops::find_islands(doc.mesh(), doc.uv_channel(0).expect("uv0"))
    };
    let mut centers: Vec<f32> = [0, 1, 2]
        .iter()
        .map(|&id| 0.5 * (islands[id].bounds_min[0] + islands[id].bounds_max[0]))
        .collect();
    centers.sort_by(f32::total_cmp);
    let d01 = centers[1] - centers[0];
    let d12 = centers[2] - centers[1];
    assert!(
        (d01 - d12).abs() < 1e-4,
        "centers should be equally spaced: {centers:?} (gaps {d01}, {d12})"
    );
}

#[test]
fn uv_transform_and_drag_coalescing_on_global_undo_stack() {
    let mut world = box_world();
    let initial_uvs = world.resource::<ModelingDocument>().mesh().uvs.clone();
    let depth0 = undo_depth(&world);

    // Three consecutive drag steps with the same drag id coalesce into ONE undo entry.
    for _ in 0..3 {
        transform(
            &mut world,
            Some(0),
            Some(&[0]),
            None,
            UvTransformParams {
                translate: [0.1, 0.0],
                ..Default::default()
            },
            Some(42),
        )
        .expect("drag step");
    }
    assert_eq!(
        undo_depth(&world),
        depth0 + 1,
        "consecutive drag transforms must coalesce into one undo step"
    );

    // One undo reverts all three steps back to exact initial UVs.
    undo(&mut world);
    assert_eq!(world.resource::<ModelingDocument>().mesh().uvs, initial_uvs);
}

#[test]
fn uv_view_2d_transforms_snapping_and_picking() {
    let mut view = UvView2D {
        grid_subdivisions: 4,
        snap_to_grid: true,
        ..UvView2D::default()
    };
    let rect_min = Vec2::new(10.0, 20.0);
    let rect_size = Vec2::new(400.0, 400.0);
    let uv = [0.25, 0.75];
    let screen = view.uv_to_screen(uv, rect_min, rect_size);
    let back = view.screen_to_uv(screen, rect_min, rect_size);
    assert!((back[0] - uv[0]).abs() < 1e-5 && (back[1] - uv[1]).abs() < 1e-5);

    // Grid snapping at 4 subdivisions rounds to multiples of 0.25.
    assert_eq!(view.snap([0.13, 0.62]), [0.25, 0.5]);

    // Zooming around an anchor keeps that UV point stationary on screen.
    let anchor = [0.3, 0.8];
    let before = view.uv_to_screen(anchor, rect_min, rect_size);
    view.zoom_at(2.0, anchor);
    let after = view.uv_to_screen(anchor, rect_min, rect_size);
    assert!((before - after).length() < 1e-4);

    // Vertex and island picking in 2D view.
    let world = box_world();
    let doc = world.resource::<ModelingDocument>();
    let uvs = doc.uv_channel(0).expect("uv0");
    let islands = ops::find_islands(doc.mesh(), uvs);
    let p0 = view.uv_to_screen(uvs[0], rect_min, rect_size);
    let picked_v = ops::pick_uv_vertex(uvs, &view, rect_min, rect_size, p0, 8.0);
    assert!(picked_v.is_some());

    let isl0 = &islands[0];
    let mid_uv = [
        0.5 * (isl0.bounds_min[0] + isl0.bounds_max[0]),
        0.5 * (isl0.bounds_min[1] + isl0.bounds_max[1]),
    ];
    let mid_screen = view.uv_to_screen(mid_uv, rect_min, rect_size);
    assert!(ops::pick_uv_island(doc.mesh(), uvs, &islands, &view, rect_min, rect_size, mid_screen).is_some());
    let summary = ops::channel_summary(doc.mesh(), uvs, 0);
    view.frame_bounds(summary.bounds_min, summary.bounds_max);
    let boxed = ops::box_select_uv_vertices(uvs, &view, rect_min, rect_size, rect_min, rect_min + rect_size);
    assert_eq!(
        boxed.len(),
        uvs.len(),
        "framing the channel bounds puts every UV vertex inside the canvas"
    );
}

#[test]
fn uv_preview_mesh_uses_active_channel_and_checker_material() {
    let mut world = box_world();
    add_channel(&mut world, UvChannelInit::Zero).expect("add ch1");
    let v_count = world.resource::<ModelingDocument>().mesh().positions.len();
    let ch1: Vec<[f32; 2]> = vec![[0.75, 0.25]; v_count];
    set_uvs(&mut world, Some(1), None, &ch1).expect("set ch1");

    // Active channel is 1: preview mesh vertices must carry channel 1's UVs.
    let (key_ch1, mesh_ch1) = preview_mesh(&mut world).expect("preview ch1");
    assert_eq!(mesh_ch1.0[0].uv, [0.75, 0.25]);

    // Enabling checker preview scales preview UVs by checker_tiles / 4 and activates checker material.
    assert!(!is_checker_preview_active(&world));
    set_checker_preview(&mut world, true, Some(16.0)).expect("checker on");
    assert!(is_checker_preview_active(&world));
    let (key_chk, mesh_chk) = preview_mesh(&mut world).expect("preview checker");
    assert_ne!(key_ch1, key_chk);
    assert_eq!(mesh_chk.0[0].uv, [0.75 * 4.0, 0.25 * 4.0]);

    let mat = checker_preview_material();
    assert!(mat.unlit);
    let tex = mat.albedo.as_ref().expect("checker texture");
    assert_eq!(tex.width, 128);
    assert_eq!(tex.height, 128);
    assert_eq!(tex.rgba.len(), 128 * 128 * 4);
}

#[test]
fn uv_multi_channel_preserves_other_channels_when_splitting_vertices() {
    let mut world = box_world();
    // Create channel 1 with distinct per-vertex sentinel UVs.
    add_channel(&mut world, UvChannelInit::Zero).expect("add ch1");
    let v_count = world.resource::<ModelingDocument>().mesh().positions.len();
    let sentinel: Vec<[f32; 2]> = vec![[0.42, 0.84]; v_count];
    set_uvs(&mut world, Some(1), None, &sentinel).expect("set sentinel");

    // Unwrap channel 0 (may split vertices): channel 1 must stay valid and keep its sentinel values.
    auto_unwrap(&mut world, Some(0), UnwrapMethod::AngleBased, 45.0, 0.02).expect("unwrap ch0");
    let doc = world.resource::<ModelingDocument>();
    let ch1_after = doc.uv_channel(1).expect("ch1 still present");
    assert_eq!(ch1_after.len(), doc.mesh().positions.len());
    assert!(
        ch1_after.iter().all(|&uv| uv == [0.42, 0.84]),
        "unwrapping channel 0 must preserve channel 1's UVs across split vertices"
    );
}

// ---------------------------------------------------------------------------------------------
// Part b acceptance criteria & UI panel tests (WLD-19, ADR-14893)

#[test]
fn uv_ac2_cut_edge_loop_increases_islands_and_sew_restores_bit_identical() {
    // Build a 2-face planar quad strip of a cube side (or 3×1 connected strip) forming 1 UV island
    // plus an untouched second island so we verify both anchor and untouched islands stay bit-exact.
    let mut world = World::new();
    let mesh = regia_gen::edit::EditMesh {
        positions: vec![
            // Island A (2×1 quad strip = 2 quads, 4 triangles, shared interior edge (1, 4))
            [0.0, 0.0, 0.0], // 0
            [1.0, 0.0, 0.0], // 1
            [2.0, 0.0, 0.0], // 2
            [0.0, 1.0, 0.0], // 3
            [1.0, 1.0, 0.0], // 4
            [2.0, 1.0, 0.0], // 5
            // Untouched Island B (separate quad)
            [5.0, 0.0, 0.0], // 6
            [6.0, 0.0, 0.0], // 7
            [6.0, 1.0, 0.0], // 8
            [5.0, 1.0, 0.0], // 9
        ],
        uvs: vec![
            [0.0, 0.0],
            [0.4, 0.0],
            [0.8, 0.0],
            [0.0, 0.4],
            [0.4, 0.4],
            [0.8, 0.4],
            [0.1, 0.6],
            [0.3, 0.6],
            [0.3, 0.9],
            [0.1, 0.9],
        ],
        triangles: vec![[0, 1, 4], [0, 4, 3], [1, 2, 5], [1, 5, 4], [6, 7, 8], [6, 8, 9]],
        materials: vec![0; 6],
    };
    let file = regia_asset_pipeline::modeling_document::ModelingDocumentFile::new(
        regia_asset_pipeline::modeling_document::ModelSeed::Empty,
        None,
        mesh,
    );
    open_document(&mut world, ModelingDocument::from_file(file).expect("doc"));
    world.insert_resource(UndoStack::new());

    let before_islands = {
        let doc = world.resource::<ModelingDocument>();
        ops::find_islands(doc.mesh(), doc.uv_channel(0).expect("uv0")).len()
    };
    assert_eq!(before_islands, 2);
    // Capture untouched island B's exact UV bits before cut/sew.
    let untouched_before: Vec<[u32; 2]> = {
        let doc = world.resource::<ModelingDocument>();
        let uvs = doc.uv_channel(0).expect("uv0");
        (6..=9).map(|i| uvs[i].map(f32::to_bits)).collect()
    };

    // Cut along interior edge (1, 4): island count increases 2 -> 3.
    let after_cut = cut_seams(&mut world, Some(0), Some(&[(1, 4)])).expect("cut");
    assert_eq!(
        after_cut, 3,
        "cutting across the strip splits it into two islands"
    );

    // Sew the same edge back: island count returns 3 -> 2, untouched island B stays bit-identical.
    let seam_edge = *world
        .resource::<ModelingDocument>()
        .uv_seams()
        .iter()
        .next()
        .expect("cut seam recorded");
    let sew_report = sew_seams(&mut world, Some(0), Some(&[seam_edge])).expect("sew");
    assert_eq!(sew_report.sewn_edges, 1);
    assert_eq!(sew_report.islands_before, 3);
    assert_eq!(sew_report.islands_after, 2);

    // Untouched vertices (those at positions x >= 5.0) must match bit-for-bit.
    let doc = world.resource::<ModelingDocument>();
    let uvs = doc.uv_channel(0).expect("uv0");
    let mut untouched_after = Vec::new();
    for (i, pos) in doc.mesh().positions.iter().enumerate() {
        if pos[0] >= 4.5 {
            untouched_after.push(uvs[i].map(f32::to_bits));
        }
    }
    assert_eq!(
        untouched_after, untouched_before,
        "untouched vertices must be bit-identical after cut + sew"
    );
}

#[test]
fn uv_ac3_sew_border_edge_warns_and_leaves_document_hash_unchanged() {
    let mut world = World::new();
    // Single triangle: all 3 edges are mesh borders (1 incident triangle each).
    let mesh = regia_gen::edit::EditMesh {
        positions: vec![[0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]],
        uvs: vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0]],
        triangles: vec![[0, 1, 2]],
        materials: vec![0],
    };
    let file = regia_asset_pipeline::modeling_document::ModelingDocumentFile::new(
        regia_asset_pipeline::modeling_document::ModelSeed::Empty,
        None,
        mesh,
    );
    open_document(&mut world, ModelingDocument::from_file(file).expect("doc"));
    world.insert_resource(UndoStack::new());

    let hash_before = world.resource::<ModelingDocument>().mesh().hash();
    let depth_before = undo_depth(&world);
    let report = sew_seams(&mut world, Some(0), Some(&[(0, 1)])).expect("sew border");
    assert_eq!(report.sewn_edges, 0);
    assert!(
        report.warnings.iter().any(|w| w.contains("no edge to sew")),
        "{report:?}"
    );
    assert_eq!(
        world.resource::<ModelingDocument>().mesh().hash(),
        hash_before,
        "document hash must be unchanged"
    );
    assert_eq!(
        undo_depth(&world),
        depth_before,
        "border sew must add no undo step"
    );
}

#[test]
fn uv_ac4_split_bowties_eliminates_both_bowtie_vertices() {
    let mut world = World::new();
    // Construct 4 triangles forming TWO bowtie pinch points at UV (0.3, 0.5) and UV (0.7, 0.5).
    let mesh = regia_gen::edit::EditMesh {
        positions: vec![
            // Bowtie 1 (vertex 0 shared by two edge-disjoint triangles)
            [0.0, 0.0, 0.0],   // 0 -> bowtie A
            [-1.0, -1.0, 0.0], // 1
            [-1.0, 1.0, 0.0],  // 2
            [1.0, -1.0, 0.0],  // 3
            [1.0, 1.0, 0.0],   // 4
            // Bowtie 2 (vertex 5 shared by two edge-disjoint triangles)
            [4.0, 0.0, 0.0],  // 5 -> bowtie B
            [3.0, -1.0, 0.0], // 6
            [3.0, 1.0, 0.0],  // 7
            [5.0, -1.0, 0.0], // 8
            [5.0, 1.0, 0.0],  // 9
        ],
        uvs: vec![
            [0.3, 0.5],  // 0 bowtie A
            [0.1, 0.3],  // 1
            [0.1, 0.7],  // 2
            [0.5, 0.3],  // 3
            [0.5, 0.7],  // 4
            [0.7, 0.5],  // 5 bowtie B
            [0.55, 0.3], // 6
            [0.55, 0.7], // 7
            [0.9, 0.3],  // 8
            [0.9, 0.7],  // 9
        ],
        triangles: vec![[0, 1, 2], [0, 4, 3], [5, 6, 7], [5, 9, 8]],
        materials: vec![0; 4],
    };
    let file = regia_asset_pipeline::modeling_document::ModelingDocumentFile::new(
        regia_asset_pipeline::modeling_document::ModelSeed::Empty,
        None,
        mesh,
    );
    open_document(&mut world, ModelingDocument::from_file(file).expect("doc"));
    world.insert_resource(UndoStack::new());

    let before = {
        let doc = world.resource::<ModelingDocument>();
        tools::find_bowtie_vertices(doc.mesh(), doc.uv_channel(0).expect("uv0"))
    };
    assert_eq!(
        before.len(),
        2,
        "fixture must start with exactly 2 bowtie vertices: {before:?}"
    );

    let resolved = split_bowties(&mut world, Some(0), None).expect("split bowties");
    assert_eq!(resolved, 2);

    let after = {
        let doc = world.resource::<ModelingDocument>();
        tools::find_bowtie_vertices(doc.mesh(), doc.uv_channel(0).expect("uv0"))
    };
    assert!(
        after.is_empty(),
        "all bowtie vertices must be eliminated: {after:?}"
    );
}

#[test]
fn uv_ac5_auto_unwrap_fast_zero_overlap_and_inside_tile_1001() {
    let methods = [UnwrapMethod::Fast, UnwrapMethod::Foil];
    for (shape, method) in PrimitiveShape::ALL
        .into_iter()
        .flat_map(|shape| methods.map(|method| (shape, method)))
    {
        let mut world = World::new();
        open_document(
            &mut world,
            ModelingDocument::seed(shape, [1.0, 1.5, 1.0]).expect("seed"),
        );
        world.insert_resource(UndoStack::new());

        let report = auto_unwrap(&mut world, Some(0), method, 66.0, 0.01).expect("fast");
        assert!(report.islands >= 1, "{shape} {method:?}: {report:?}");

        let doc = world.resource::<ModelingDocument>();
        let uvs = doc.uv_channel(0).expect("uv0");
        let overlap = tools::compute_overlap_stats(doc.mesh(), uvs);
        assert!(
            overlap.overlapping_triangles.is_empty(),
            "{shape}: {method:?} auto unwrap produced {} overlapping triangles (area {})",
            overlap.overlapping_triangles.len(),
            overlap.overlap_area
        );
        for &[u, v] in uvs {
            assert!(
                (-1e-4..=1.0 + 1e-4).contains(&u) && (-1e-4..=1.0 + 1e-4).contains(&v),
                "{shape}: UV [{u}, {v}] outside tile 1001"
            );
        }
        assert_eq!(tools::tiles_used(doc.mesh(), uvs), vec![1001]);
    }
}

#[test]
fn uv_ac6_conformal_unwrap_lowers_distorted_cylinder_stretch_by_golden_margin() {
    let mut world = World::new();
    open_document(
        &mut world,
        ModelingDocument::seed(PrimitiveShape::Tube, [1.0, 1.0, 2.0]).expect("tube"),
    );
    world.insert_resource(UndoStack::new());

    // Deliberately distort the tube's UV channel by non-linearly compressing one half and
    // stretching the other half along V while keeping its seam/island topology intact.
    let distorted: Vec<[f32; 2]> = {
        let doc = world.resource::<ModelingDocument>();
        doc.uv_channel(0)
            .expect("uv0")
            .iter()
            .map(|&[u, v]| {
                let v_clamped = v.clamp(0.0, 1.0);
                // Cubic warp creates severe stretch near v=1 and compression near v=0.
                [u * 0.25, v_clamped * v_clamped * v_clamped]
            })
            .collect()
    };
    set_uvs(&mut world, Some(0), None, &distorted).expect("distort");

    let report = unwrap_islands(&mut world, Some(0), None, UnwrapMethod::Conformal).expect("unwrap");
    // Recorded golden improvement on the cubically distorted 16x8 Tube primitive:
    // before mean stretch deviation > 0.35, after conformal unwrap < 0.08 (reduction >= 0.30).
    let reduction = report.mean_stretch_before - report.mean_stretch_after;
    assert!(
        report.mean_stretch_before > 0.35,
        "distorted tube must start heavily stretched: {report:?}"
    );
    assert!(
        report.mean_stretch_after < 0.08,
        "conformal unwrap must produce near-even stretch: {report:?}"
    );
    assert!(
        reduction >= 0.30,
        "conformal unwrap must lower mean stretch by at least 0.30 (got {reduction:.4}): {report:?}"
    );
}

#[test]
fn uv_ac7_repack_uniform_density_zero_overlap_and_stack_touches_bounds() {
    let mut world = box_world();
    auto_unwrap(&mut world, Some(0), UnwrapMethod::AngleBased, 45.0, 0.01).expect("unwrap");

    // Deliberately scale island 0 to 4x its size so texel densities are wildly unequal before Repack.
    transform(
        &mut world,
        Some(0),
        Some(&[0]),
        None,
        UvTransformParams {
            scale: [4.0, 4.0],
            ..Default::default()
        },
        None,
    )
    .expect("skew density");

    let repacked = pack_extended(
        &mut world,
        Some(0),
        None,
        PackExtendedOptions {
            mode: PackMode::Repack,
            margin: 0.01,
            rotate: true,
            rescale: true,
            ..Default::default()
        },
    )
    .expect("repack");
    assert_eq!(repacked.report.islands, 6);

    let (overlap_count, densities) = {
        let doc = world.resource::<ModelingDocument>();
        let uvs = doc.uv_channel(0).expect("uv0");
        let ov = tools::compute_overlap_stats(doc.mesh(), uvs);
        let isls = ops::find_islands(doc.mesh(), uvs);
        let dens: Vec<f32> = isls
            .iter()
            .map(|i| (i.area_uv / i.area_3d.max(1e-12)).sqrt())
            .collect();
        (ov.overlapping_triangles.len(), dens)
    };
    assert_eq!(overlap_count, 0, "Repack must produce zero overlapping triangles");
    let mean_d = densities.iter().sum::<f32>() / densities.len() as f32;
    for (idx, d) in densities.iter().enumerate() {
        let rel = (d - mean_d).abs() / mean_d.max(1e-6);
        assert!(
            rel <= 0.05,
            "island {idx} density {d} deviates by {:.2}% from mean {mean_d} (limit 5%)",
            rel * 100.0
        );
    }

    // Stack mode with margin 0: every island touches tile bounds [0, 1]^2.
    pack_extended(
        &mut world,
        Some(0),
        None,
        PackExtendedOptions {
            mode: PackMode::Stack,
            margin: 0.0,
            ..Default::default()
        },
    )
    .expect("stack");
    let doc = world.resource::<ModelingDocument>();
    let uvs = doc.uv_channel(0).expect("uv0");
    for isl in ops::find_islands(doc.mesh(), uvs) {
        let touches_u = isl.bounds_min[0].abs() < 1e-4 && (isl.bounds_max[0] - 1.0).abs() < 1e-4;
        let touches_v = isl.bounds_min[1].abs() < 1e-4 && (isl.bounds_max[1] - 1.0).abs() < 1e-4;
        assert!(
            touches_u || touches_v,
            "stacked island {} must touch [0, 1] tile bounds: {:?}..{:?}",
            isl.id,
            isl.bounds_min,
            isl.bounds_max
        );
    }
}

#[test]
fn uv_ac8_align_min_u_and_distribute_gaps_to_1e_6() {
    let mut world = box_world();
    auto_unwrap(&mut world, Some(0), UnwrapMethod::AngleBased, 45.0, 0.02).expect("unwrap");

    // Place 3 islands at arbitrary U positions, then align min-U.
    align(&mut world, Some(0), Some(&[0, 1, 2]), UvAlign::Left, false).expect("align min-U");
    let islands = {
        let doc = world.resource::<ModelingDocument>();
        ops::find_islands(doc.mesh(), doc.uv_channel(0).expect("uv0"))
    };
    let u0 = islands[0].bounds_min[0];
    assert!((islands[1].bounds_min[0] - u0).abs() <= 1e-6);
    assert!((islands[2].bounds_min[0] - u0).abs() <= 1e-6);

    // Spread island 2 to the right, then distribute horizontally by equal gaps.
    transform(
        &mut world,
        Some(0),
        Some(&[2]),
        None,
        UvTransformParams {
            translate: [1.5, 0.0],
            ..Default::default()
        },
        None,
    )
    .expect("spread");
    distribute(&mut world, Some(0), Some(&[0, 1, 2]), UvDistribute::Horizontal).expect("dist");
    let mut three: Vec<UvIsland> = {
        let doc = world.resource::<ModelingDocument>();
        let all = ops::find_islands(doc.mesh(), doc.uv_channel(0).expect("uv0"));
        [0, 1, 2].into_iter().map(|i| all[i].clone()).collect()
    };
    three.sort_by(|a, b| a.bounds_min[0].total_cmp(&b.bounds_min[0]));
    let gap01 = three[1].bounds_min[0] - three[0].bounds_max[0];
    let gap12 = three[2].bounds_min[0] - three[1].bounds_max[0];
    assert!(
        (gap01 - gap12).abs() <= 1e-6,
        "distribute gaps must match to 1e-6: gap01={gap01}, gap12={gap12}"
    );
}

#[test]
fn uv_ac9_channels_round_trip_v2_refuse_delete_0_and_migrate_v1() {
    let dir = regia_test_utils::unique_temp_dir("uv_ac9_v2");
    std::fs::create_dir_all(dir.join("assets/models")).expect("dir");
    let mut world = box_world();

    // Deleting channel 0 (render channel) must be refused.
    let err = delete_channel(&mut world, Some(0)).expect_err("delete 0 refused");
    assert_eq!(err.code, codes::INVALID_CHANNEL);

    // Add channel 1 (box), copy to channel 2, mark a seam, save `.model.ron` v2 and reload.
    assert_eq!(add_channel(&mut world, UvChannelInit::Box).expect("add 1"), 1);
    assert_eq!(copy_channel(&mut world, Some(1)).expect("copy 1->2"), 2);
    seams_from_islands(&mut world, Some(0)).expect("seams");
    let expected_seams = world.resource::<ModelingDocument>().uv_seams().clone();
    let expected_ch1 = world
        .resource::<ModelingDocument>()
        .uv_channel(1)
        .expect("ch1")
        .to_vec();
    let expected_ch2 = world
        .resource::<ModelingDocument>()
        .uv_channel(2)
        .expect("ch2")
        .to_vec();

    let rel = "assets/models/multi_uv.model.ron";
    let disk = dir.join(rel);
    let report = save_model_ron(&mut world, rel, &disk).expect("save v2");
    assert_eq!(report.format_version, 2);
    assert_eq!(report.saved_channels, 3);
    assert_eq!(report.extra_channels_omitted, 0);

    // Reload from disk and assert all 3 channels + seams survived bit-for-bit.
    let reloaded = ModelingDocument::open(&disk).expect("reload v2");
    assert_eq!(reloaded.uv_channel_count(), 3);
    assert_eq!(reloaded.uv_channel(1), Some(expected_ch1.as_slice()));
    assert_eq!(reloaded.uv_channel(2), Some(expected_ch2.as_slice()));
    assert_eq!(reloaded.uv_seams(), &expected_seams);

    // Deleting channel 1 shifts channel 2 down; set_render_channel swaps channel 1 into channel 0.
    assert_eq!(delete_channel(&mut world, Some(1)).expect("delete 1"), 2);
    assert_eq!(set_render_channel(&mut world, 1).expect("set render"), 0);
    assert_eq!(
        world.resource::<ModelingDocument>().uv_channel(0),
        Some(expected_ch2.as_slice())
    );

    // Old v1 document loads cleanly through the migrator as 1 channel.
    let v1 = include_str!("../../../regia_agent/tests/fixtures/format-corpus/modeling-document/v1.ron");
    let migrated = ModelingDocument::from_ron(v1).expect("v1 migrates on load");
    assert_eq!(migrated.uv_channel_count(), 1);
    assert!(migrated.uv_seams().is_empty());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn uv_ac10_level_entity_checker_preview_never_dirties_and_clears() {
    let mut world = World::new();
    let open = crate::level_io::new_level(&mut world);
    world.insert_resource(open);
    let mut stack = UndoStack::new();
    stack.mark_saved();
    world.insert_resource(stack);

    let entity = world.spawn_empty().id();
    let orig_mat = Arc::new(LabMaterial::default());
    let orig_mesh = Arc::new(regia_render::CpuMesh {
        vertices: vec![regia_render::LabVertex::from_pos_normal_uv(
            [0.0; 3],
            [0.0, 1.0, 0.0],
            [0.5, 0.5],
        )],
        indices: vec![0, 0, 0],
    });
    let mut extracted = vec![regia_render::ExtractedMesh {
        entity,
        mesh: Arc::clone(&orig_mesh),
        material: Arc::clone(&orig_mat),
        layer: 0,
        model: regia_core::math::Mat4::IDENTITY.to_cols_array_2d(),
        joints: Vec::new(),
        decal_layer: 0,
        uv1: None,
        shadow: regia_render::ShadowCast::All,
        draw_indices: None,
        lod_key: 0,
        object_key_xor: 0,
        gi_proxy: false,
        lod_dither: 0.0,
        is_static: false,
    }];

    assert!(!world.resource::<UndoStack>().is_dirty());
    let undo_before = undo_depth(&world);

    // Enable numbered checker preview on the level entity.
    set_entity_uv_preview(
        &mut world,
        entity,
        EntityUvPreviewMode::Checker {
            density: 16.0,
            channel: 0,
        },
        None,
    )
    .expect("set checker");
    assert!(!world.resource::<UndoStack>().is_dirty(), "level must stay clean");
    assert_eq!(
        undo_depth(&world),
        undo_before,
        "preview must stay off undo stack"
    );

    apply_level_uv_previews(&world, &mut extracted);
    assert!(
        Arc::ptr_eq(&extracted[0].material, numbered_checker_material()),
        "extracted mesh material must be swapped to numbered checker"
    );
    assert_eq!(extracted[0].mesh.vertices[0].uv, [2.0, 2.0]);

    // Level reset clears previews automatically; original material is untouched.
    crate::level_io::reset_edit_state(&mut world);
    assert!(world.resource::<LevelUvPreviews>().is_empty());
    let mut fresh = vec![regia_render::ExtractedMesh {
        material: Arc::clone(&orig_mat),
        mesh: Arc::clone(&orig_mesh),
        ..extracted[0].clone()
    }];
    apply_level_uv_previews(&world, &mut fresh);
    assert!(Arc::ptr_eq(&fresh[0].material, &orig_mat));
}

#[test]
fn uv_ac11_every_tool_is_one_undo_step_and_full_undo_restores_byte_for_byte() {
    let mut world = box_world();
    let original_ron = world
        .resource::<ModelingDocument>()
        .to_file()
        .to_ron()
        .expect("initial ron");
    let start_depth = undo_depth(&world);

    add_channel(&mut world, UvChannelInit::Box).expect("step 1");
    assert_eq!(undo_depth(&world), start_depth + 1);

    auto_unwrap(&mut world, Some(1), UnwrapMethod::Fast, 66.0, 0.01).expect("step 2");
    assert_eq!(undo_depth(&world), start_depth + 2);

    pack_extended(
        &mut world,
        Some(1),
        None,
        PackExtendedOptions {
            mode: PackMode::Fit,
            ..Default::default()
        },
    )
    .expect("step 3");
    assert_eq!(undo_depth(&world), start_depth + 3);

    align(&mut world, Some(1), None, UvAlign::Left, true).expect("step 4");
    assert_eq!(undo_depth(&world), start_depth + 4);

    // Undo all 4 steps: document RON bytes must match byte for byte.
    for _ in 0..4 {
        undo(&mut world);
    }
    assert_eq!(undo_depth(&world), start_depth);
    let restored_ron = world
        .resource::<ModelingDocument>()
        .to_file()
        .to_ron()
        .expect("restored ron");
    assert_eq!(
        restored_ron, original_ron,
        "undoing every UV tool must restore the saved document byte for byte"
    );
}

#[test]
fn uv_panel_renders_islands_channels_and_stays_zero_work_on_idle_frames() {
    // 1. Empty world (no open ModelingDocument): zero cache recomputes and zero canvas paints.
    let mut empty_world = World::new();
    let ctx = egui::Context::default();
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            panel::uv_editor_panel(ui, &mut empty_world);
        });
    });
    out.textures_delta.clear();
    assert!(empty_world.get_resource::<panel::UvPanelCache>().is_none());

    // 2. Open box document: first frame computes cache once; 5 idle frames do ZERO extra recomputes.
    let mut world = box_world();
    for _ in 0..6 {
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                panel::uv_editor_panel(ui, &mut world);
            });
        });
        out.textures_delta.clear();
    }
    let cache = world.resource::<panel::UvPanelCache>();
    assert_eq!(
        cache.recomputes(),
        1,
        "idle frames must reuse cached UV islands/stretch/overlap without recomputing"
    );
    assert_eq!(cache.canvas_paints(), 6);

    // 3. Adding a channel bumps revision and causes exactly one more cache recompute.
    add_channel(&mut world, UvChannelInit::Box).expect("add");
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        egui::CentralPanel::default().show(ui, |ui| {
            panel::uv_editor_panel(ui, &mut world);
        });
    });
    out.textures_delta.clear();
    assert_eq!(world.resource::<panel::UvPanelCache>().recomputes(), 2);
}

#[test]
fn kib_editor_model_uv_channels_0_to_7_v1_migrate_save_export_undo() {
    let dir = regia_test_utils::unique_temp_dir("kib_uv_channels_0_7");
    std::fs::create_dir_all(dir.join("assets/models")).expect("models dir");

    // 1. Frozen v1 document migrates cleanly on load.
    let v1_ron = include_str!("../../../regia_agent/tests/fixtures/format-corpus/modeling-document/v1.ron");
    let v1_doc = ModelingDocument::from_ron(v1_ron).expect("v1 migrates");
    assert_eq!(v1_doc.uv_channel_count(), 1);
    assert!(v1_doc.uv_seams().is_empty());

    // 2. Open box document and populate all 8 UV channels (0..=7) with distinct coordinates.
    let mut world = box_world();
    let v_count = world.resource::<ModelingDocument>().mesh().positions.len();
    for ch in 1..8usize {
        let added = add_channel(&mut world, UvChannelInit::Zero).expect("add channel");
        assert_eq!(added, ch);
        let distinct: Vec<[f32; 2]> = (0..v_count)
            .map(|vi| [ch as f32 + (vi as f32) * 0.01, (ch as f32) * 0.1 + 0.05])
            .collect();
        set_uvs(&mut world, Some(ch), None, &distinct).expect("set channel uvs");
    }
    assert_eq!(world.resource::<ModelingDocument>().uv_channel_count(), 8);
    // Adding a 9th channel is refused with uv_limit_reached.
    let over = add_channel(&mut world, UvChannelInit::Zero).expect_err("cap 8");
    assert_eq!(over.code, codes::LIMIT_REACHED);

    let expected_channels: Vec<Vec<[f32; 2]>> = (0..8)
        .map(|ch| {
            world
                .resource::<ModelingDocument>()
                .uv_channel(ch)
                .expect("ch")
                .to_vec()
        })
        .collect();

    // 3. Save .model.ron v2 and reload: all 8 channels survive bit-for-bit.
    let ron_rel = "assets/models/all8.model.ron";
    let ron_disk = dir.join(ron_rel);
    let saved = save_model_ron(&mut world, ron_rel, &ron_disk).expect("save v2");
    assert_eq!(saved.format_version, 2);
    assert_eq!(saved.saved_channels, 8);
    assert_eq!(saved.extra_channels_omitted, 0);

    let reloaded = ModelingDocument::open(&ron_disk).expect("reload v2");
    assert_eq!(reloaded.uv_channel_count(), 8);
    for (ch, want) in expected_channels.iter().enumerate() {
        assert_eq!(
            reloaded.uv_channel(ch),
            Some(want.as_slice()),
            "channel {ch} must survive .model.ron v2 round-trip"
        );
    }

    // 4. Export .glb with all 8 UV channels (TEXCOORD_0..TEXCOORD_7) and re-import.
    let glb_bytes = {
        let doc = world.resource::<ModelingDocument>();
        regia_asset_pipeline::modeling_document::model_glb_with_uv_channels(
            "all8",
            doc.mesh(),
            doc.extra_uv_channels(),
        )
        .expect("export glb")
    };
    let glb_disk = dir.join("assets/models/all8.glb");
    std::fs::write(&glb_disk, &glb_bytes).expect("write glb");
    let (seeded, extra) = regia_asset_pipeline::modeling_document::seed_from_gltf_with_uv_channels(
        "assets/models/all8.glb",
        &glb_disk,
    )
    .expect("reimport glb");
    assert!(!seeded.mesh.uvs.is_empty());
    assert_eq!(extra.len(), 7, "all 7 extra UV channels must survive GLB export");

    // 5. Undo/redo restores channel 7 edits while retaining channels 0..6.
    let before_ch7 = expected_channels[7].clone();
    let edited_ch7: Vec<[f32; 2]> = vec![[1.25, 0.75]; v_count];
    set_uvs(&mut world, Some(7), None, &edited_ch7).expect("edit ch7");
    assert_eq!(
        world.resource::<ModelingDocument>().uv_channel(7),
        Some(edited_ch7.as_slice())
    );
    let mut stack = world.remove_resource::<UndoStack>().expect("undo");
    assert!(stack.undo(&mut world));
    assert_eq!(
        world.resource::<ModelingDocument>().uv_channel(7),
        Some(before_ch7.as_slice())
    );
    assert!(stack.redo(&mut world));
    assert_eq!(
        world.resource::<ModelingDocument>().uv_channel(7),
        Some(edited_ch7.as_slice())
    );
    for (ch, want) in expected_channels.iter().enumerate().take(7) {
        assert_eq!(
            world.resource::<ModelingDocument>().uv_channel(ch),
            Some(want.as_slice()),
            "untouched channel {ch} must stay intact across undo/redo"
        );
    }

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn kib_editor_model_uv_projection_gizmo_draw_drag_cancel_and_undo() {
    let mut world = box_world();
    let camera = crate::viewport::EditorCamera {
        target: regia_core::math::Vec3::ZERO,
        distance: 5.0,
        yaw: 0.4,
        pitch: 0.3,
        ..crate::viewport::EditorCamera::default()
    };
    let size = regia_core::math::Vec2::new(640.0, 480.0);
    let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(size.x, size.y));

    // Activate 3D projection gizmo (Planar, fit = false) and verify drawn cage & all 10 handles.
    let opened =
        open_projection_gizmo(&mut world, UvProjectMode::Planar, Some(0), None, false).expect("open gizmo");
    assert!(opened.active);
    let ctx = egui::Context::default();
    let mut report = None;
    let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
        report = paint_projection_gizmo_overlay(ui, &world, &camera, rect);
    });
    out.textures_delta.clear();
    let report = report.expect("active gizmo must draw");
    assert!(
        !report.cage_segments.is_empty(),
        "planar projection cage segments must be drawn"
    );
    assert_eq!(
        report.handles.len(),
        ProjectionGizmoHandle::ALL.len(),
        "all 10 3D projection handles must project and draw on screen"
    );

    // Interactive pointer drag on MoveX handle changes projected UVs in ONE undo step.
    let move_x_screen = report
        .handles
        .iter()
        .find(|(h, _)| *h == ProjectionGizmoHandle::MoveX)
        .map(|(_, p)| regia_core::math::Vec2::new(p[0], p[1]))
        .expect("MoveX screen pos");
    let uvs_before = world
        .resource::<ModelingDocument>()
        .uv_channel(0)
        .expect("uv0")
        .to_vec();
    let frame_before = world.resource::<UvEditorState>().projection_gizmo.frame;
    let undo_before = undo_depth(&world);

    // Hover + press + drag + release on MoveX.
    assert!(handle_projection_gizmo_pointer(
        &mut world,
        &camera,
        size,
        crate::modeling::PointerInput {
            pos: Some(move_x_screen),
            pressed: true,
            down: true,
            ..Default::default()
        },
    ));
    assert!(handle_projection_gizmo_pointer(
        &mut world,
        &camera,
        size,
        crate::modeling::PointerInput {
            pos: Some(move_x_screen + regia_core::math::Vec2::new(60.0, 0.0)),
            down: true,
            ..Default::default()
        },
    ));
    assert!(handle_projection_gizmo_pointer(
        &mut world,
        &camera,
        size,
        crate::modeling::PointerInput {
            pos: Some(move_x_screen + regia_core::math::Vec2::new(60.0, 0.0)),
            released: true,
            ..Default::default()
        },
    ));

    assert_eq!(
        undo_depth(&world),
        undo_before + 1,
        "a complete handle drag must record exactly one undo step"
    );
    let uvs_after = world
        .resource::<ModelingDocument>()
        .uv_channel(0)
        .expect("uv0")
        .to_vec();
    let frame_after = world.resource::<UvEditorState>().projection_gizmo.frame;
    assert_ne!(uvs_after, uvs_before, "MoveX handle drag must change UVs");
    assert_ne!(
        frame_after, frame_before,
        "MoveX handle drag must move gizmo frame"
    );

    // Undo restores BOTH UVs and gizmo frame byte-for-byte; redo reapplies BOTH.
    let mut stack = world.remove_resource::<UndoStack>().expect("undo");
    assert!(stack.undo(&mut world));
    assert_eq!(
        world.resource::<ModelingDocument>().uv_channel(0),
        Some(uvs_before.as_slice())
    );
    assert_eq!(
        world.resource::<UvEditorState>().projection_gizmo.frame,
        frame_before
    );
    assert!(stack.redo(&mut world));
    assert_eq!(
        world.resource::<ModelingDocument>().uv_channel(0),
        Some(uvs_after.as_slice())
    );
    assert_eq!(
        world.resource::<UvEditorState>().projection_gizmo.frame,
        frame_after
    );
    world.insert_resource(stack);

    // Drag + Alt cancel restores pre-drag state with ZERO extra undo entries.
    let undo_pre_cancel = undo_depth(&world);
    assert!(handle_projection_gizmo_pointer(
        &mut world,
        &camera,
        size,
        crate::modeling::PointerInput {
            pos: Some(move_x_screen),
            pressed: true,
            down: true,
            ..Default::default()
        },
    ));
    assert!(handle_projection_gizmo_pointer(
        &mut world,
        &camera,
        size,
        crate::modeling::PointerInput {
            pos: Some(move_x_screen + regia_core::math::Vec2::new(40.0, 0.0)),
            down: true,
            ..Default::default()
        },
    ));
    handle_projection_gizmo_pointer(
        &mut world,
        &camera,
        size,
        crate::modeling::PointerInput {
            pos: Some(move_x_screen + regia_core::math::Vec2::new(40.0, 0.0)),
            alt: true,
            ..Default::default()
        },
    );
    assert_eq!(undo_depth(&world), undo_pre_cancel);
    assert_eq!(
        world.resource::<ModelingDocument>().uv_channel(0),
        Some(uvs_after.as_slice())
    );
    assert_eq!(
        world.resource::<UvEditorState>().projection_gizmo.frame,
        frame_after
    );

    // Box and Cylinder modes draw valid cages and programmatic RotateZ / ScaleX drags update UVs.
    for mode in [UvProjectMode::Box, UvProjectMode::Cylinder] {
        open_projection_gizmo(&mut world, mode, Some(0), None, false).expect("mode");
        let mut r = None;
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            r = paint_projection_gizmo_overlay(ui, &world, &camera, rect);
        });
        out.textures_delta.clear();
        assert!(!r.expect("drawn").cage_segments.is_empty());
        drag_projection_gizmo_handle(&mut world, ProjectionGizmoHandle::RotateZ, 30.0).expect("rotate_z");
        drag_projection_gizmo_handle(&mut world, ProjectionGizmoHandle::ScaleX, 0.5).expect("scale_x");
    }

    // Closing the gizmo makes programmatic drag fail cleanly.
    close_projection_gizmo(&mut world);
    let closed_err =
        drag_projection_gizmo_handle(&mut world, ProjectionGizmoHandle::MoveX, 0.5).expect_err("closed");
    assert_eq!(closed_err.code, codes::INVALID_INPUT);
}

#[test]
fn kib_editor_model_uv_runtime_and_editor_matching_multi_tile_samples() {
    use regia_render::uv_tiles::{UvTileSet, UvTileSlot, sample_atlas_srgb_u8};

    let dir = regia_test_utils::unique_temp_dir("kib_uv_match_samples");
    let tex_dir = dir.join("assets/textures");
    std::fs::create_dir_all(&tex_dir).expect("textures dir");

    let tile_1001_rgba = [224u8, 32, 32, 255];
    let tile_1002_rgba = [32u8, 64, 224, 255];
    let write_png = |path: &std::path::Path, rgba: [u8; 4]| {
        let mut img = image::RgbaImage::new(8, 8);
        for px in img.pixels_mut() {
            *px = image::Rgba(rgba);
        }
        img.save(path).expect("save png");
    };
    let p1001 = tex_dir.join("prop.1001.png");
    let p1002 = tex_dir.join("prop.1002.png");
    write_png(&p1001, tile_1001_rgba);
    write_png(&p1002, tile_1002_rgba);

    let mut world = World::new();
    let open = crate::level_io::new_level(&mut world);
    world.insert_resource(open);
    let mut stack = UndoStack::new();
    stack.mark_saved();
    world.insert_resource(stack);
    let entity = world.spawn_empty().id();

    let mut tiles_arg = std::collections::BTreeMap::new();
    tiles_arg.insert(1001, ("assets/textures/prop.1001.png".to_owned(), p1001.clone()));
    tiles_arg.insert(1002, ("assets/textures/prop.1002.png".to_owned(), p1002.clone()));

    let ids = set_entity_multi_tile_preview(&mut world, entity, &tiles_arg, 0).expect("set multi_tile");
    assert_eq!(ids, vec![1001, 1002]);
    assert!(!world.resource::<UndoStack>().is_dirty());

    // Build the matching runtime UvTileSet + LabMaterial independently and verify editor and
    // runtime samples match on tile 1001, tile 1002, tile borders, and missing tile 1003.
    let mut runtime_set = UvTileSet::new();
    let solid = |rgba: [u8; 4]| regia_render::LabTexture {
        width: 8,
        height: 8,
        rgba: rgba.iter().copied().cycle().take(8 * 8 * 4).collect(),
    };
    runtime_set
        .insert_albedo(1001, solid(tile_1001_rgba))
        .expect("1001");
    runtime_set
        .insert_albedo(1002, solid(tile_1002_rgba))
        .expect("1002");
    let mut runtime_mat = LabMaterial::default();
    let grid = runtime_set.apply_to_material(&mut runtime_mat).expect("apply");
    let runtime_atlas = runtime_mat.albedo.as_ref().expect("atlas");

    for uv in [[0.5, 0.5], [0.999, 0.5], [1.001, 0.5], [1.5, 0.5], [2.5, 0.5]] {
        let ed = sample_entity_uv_preview(&world, entity, uv).expect("editor sample");
        let rt_set = runtime_set.sample_slot_srgb_u8(UvTileSlot::Albedo, uv);
        let rt_atlas = sample_atlas_srgb_u8(runtime_atlas, grid, UvTileSlot::Albedo, uv);
        assert_eq!(ed, rt_set, "editor and runtime UvTileSet mismatch at uv={uv:?}");
        assert_eq!(ed, rt_atlas, "editor and runtime atlas mismatch at uv={uv:?}");
    }
    assert_eq!(
        sample_entity_uv_preview(&world, entity, [0.5, 0.5]),
        Some(tile_1001_rgba)
    );
    assert_eq!(
        sample_entity_uv_preview(&world, entity, [1.5, 0.5]),
        Some(tile_1002_rgba)
    );
    assert_eq!(
        sample_entity_uv_preview(&world, entity, [2.5, 0.5]),
        Some([255, 255, 255, 255])
    );

    let _ = std::fs::remove_dir_all(dir);
}
