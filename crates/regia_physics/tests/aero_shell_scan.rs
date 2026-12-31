// SPDX-License-Identifier: MPL-2.0
//! The aerodynamic shell scan: which surface counts, how thick the body is behind it, and that the
//! result depends on the shape alone.

mod aero_shell_support;

use aero_shell_support::{aircraft_parts, box_shell, boxes, sphere, sphere_shell};
use regia_core::math::{Quat, Vec3};
use regia_physics::aero::shell::{AeroShell, MAX_PATCHES, ShellCache, ShellError, ShellSource};
use std::sync::Arc;

const SIDES: [Vec3; 6] = [Vec3::X, Vec3::NEG_X, Vec3::Y, Vec3::NEG_Y, Vec3::Z, Vec3::NEG_Z];

/// Patch area facing `side`.
fn area_facing(shell: &AeroShell, side: Vec3) -> f32 {
    let facing = shell.patches().iter().filter(|p| p.normal.dot(side) > 0.999);
    facing.map(|p| p.area).sum()
}

fn assert_close(got: f32, want: f32, part: f32, what: &str) {
    assert!(
        (got - want).abs() <= want.abs() * part,
        "{what}: {got}, expected {want}"
    );
}

#[test]
fn shell_box_area_and_normals() {
    let size = Vec3::new(2.0, 1.0, 3.0);
    let shell = box_shell(&[(Vec3::new(0.3, -0.2, 5.0), size)]);
    for side in SIDES {
        let want = size.x * size.y * size.z / size.dot(side.abs());
        assert_close(area_facing(&shell, side), want, 0.02, "face area");
    }
    let total: f32 = SIDES.iter().map(|s| area_facing(&shell, *s)).sum();
    assert_close(shell.area(), total, 1e-5, "every patch lies on one of six faces");
    assert_close(shell.area(), 22.0, 0.02, "total area");
    assert!(shell.patches().len() <= MAX_PATCHES);
    assert!(shell.sections().is_empty(), "a block has no thin section");
    assert!(shell.patches().iter().all(|p| p.condition == 1.0));
}

#[test]
fn shell_drops_buried_faces() {
    let whole = box_shell(&[(Vec3::ZERO, Vec3::new(2.0, 1.0, 1.0))]);
    let halves = box_shell(&[
        (Vec3::new(-0.5, 0.0, 0.0), Vec3::ONE),
        (Vec3::new(0.5, 0.0, 0.0), Vec3::ONE),
    ]);
    assert_eq!(halves.patches().len(), whole.patches().len());
    for (half, one) in halves.patches().iter().zip(whole.patches()) {
        assert!(
            (half.center - one.center).length() < 1e-4,
            "{half:?} against {one:?}"
        );
        assert!(
            (half.normal - one.normal).length() < 1e-4,
            "{half:?} against {one:?}"
        );
        assert_close(half.area, one.area, 1e-3, "patch area");
        assert_close(half.thickness, one.thickness, 1e-3, "patch thickness");
        assert_eq!(half.section, one.section);
    }
}

/// Overlapping parts of different sizes: the outer area is that of the union.
#[test]
fn shell_overlap_counts_the_union() {
    let shell = box_shell(&[
        (Vec3::ZERO, Vec3::splat(2.0)),
        (Vec3::new(1.0, 0.0, 0.0), Vec3::new(2.0, 1.0, 1.0)),
    ]);
    // The small box sticks out by 1 m: four sides of 1 m² and an end that replaces what it covers.
    assert_close(shell.area(), 24.0 + 4.0, 0.02, "union area");
}

/// A sealed cavity changes neither the outer patches nor the thickness; an opening to it lets the
/// air at the walls.
#[test]
fn shell_drops_sealed_cavities_and_keeps_open_ones() {
    let wall = |center: Vec3, size: Vec3| (center, size);
    let sides = [
        wall(Vec3::new(-0.95, 0.0, 0.0), Vec3::new(0.1, 2.0, 2.0)),
        wall(Vec3::new(0.95, 0.0, 0.0), Vec3::new(0.1, 2.0, 2.0)),
        wall(Vec3::new(0.0, -0.95, 0.0), Vec3::new(1.8, 0.1, 2.0)),
        wall(Vec3::new(0.0, 0.95, 0.0), Vec3::new(1.8, 0.1, 2.0)),
        wall(Vec3::new(0.0, 0.0, -0.95), Vec3::new(1.8, 1.8, 0.1)),
        wall(Vec3::new(0.0, 0.0, 0.95), Vec3::new(1.8, 1.8, 0.1)),
    ];
    let sealed = box_shell(&sides);
    assert_close(sealed.area(), 24.0, 0.02, "sealed box");
    assert!(sealed.patches().iter().all(|p| (p.thickness - 2.0).abs() < 0.02));
    assert!(sealed.sections().is_empty());
    let open = box_shell(&sides[..5]);
    let inside = 4.0 * 1.8 * 1.9 + 1.8 * 1.8;
    assert_close(open.area(), 24.0 - 3.24 + inside, 0.02, "open box");
    assert!(!open.sections().is_empty(), "the walls of an open box are plates");
}

#[test]
fn shell_thickness_of_plate_is_plate_thickness() {
    for rotation in [Quat::IDENTITY, Quat::from_xyzw(0.36, 0.48, 0.0, 0.8)] {
        let mut source = ShellSource::new();
        source
            .add_box(Vec3::ZERO, Vec3::new(1.0, 0.025, 0.5), rotation)
            .expect("plate");
        let shell = AeroShell::scan(&source).expect("scan");
        let up = rotation * Vec3::Y;
        let faces: Vec<_> = shell
            .patches()
            .iter()
            .filter(|p| p.normal.dot(up).abs() > 0.999)
            .collect();
        assert!(!faces.is_empty());
        for patch in &faces {
            assert_close(patch.thickness, 0.05, 0.02, "plate thickness");
            assert_eq!(patch.section, Some(0));
        }
        let [section] = shell.sections() else {
            panic!("one section, got {:?}", shell.sections());
        };
        assert_close(section.area, 2.0, 0.02, "planform");
        assert_close(section.extents[0], 2.0, 0.03, "length");
        assert_close(section.extents[1], 1.0, 0.03, "width");
        assert_close(
            section.aspect_ratio(rotation * Vec3::Z).expect("in plane"),
            2.0,
            0.05,
            "aspect",
        );
        assert_close(
            section.aspect_ratio(rotation * Vec3::X).expect("in plane"),
            0.5,
            0.05,
            "aspect",
        );
        assert_eq!(section.aspect_ratio(Vec3::ZERO), None);
    }
}

/// The two halves of a wing carry lift as one; the tail surfaces stay apart from it.
#[test]
fn shell_joins_a_wing_through_the_fuselage() {
    let shell = box_shell(&aircraft_parts());
    let areas: Vec<f32> = shell.sections().iter().map(|s| s.area).collect();
    assert_eq!(areas.len(), 3, "wing, tailplane, fin: {areas:?}");
    let wing = shell
        .sections()
        .iter()
        .max_by(|a, b| a.area.total_cmp(&b.area))
        .expect("wing");
    assert_close(wing.area, 9.0 * 1.4, 0.05, "exposed wing area");
    assert_close(wing.extents[0], 10.0, 0.08, "wing span");
}

#[test]
fn shell_scan_ignores_part_order_and_threads() {
    let mut parts = aircraft_parts();
    let want = box_shell(&parts);
    for _ in 0..parts.len() {
        parts.rotate_left(1);
        let source = boxes(&parts);
        assert_eq!(source.shape_hash(), want.shape_hash());
        assert_eq!(AeroShell::scan(&source).expect("scan").digest(), want.digest());
    }
    parts.reverse();
    let source = boxes(&parts);
    for threads in [1, 4, 8] {
        std::thread::scope(|scope| {
            let scans: Vec<_> = (0..threads)
                .map(|_| scope.spawn(|| AeroShell::scan(&source).expect("scan").digest()))
                .collect();
            for scan in scans {
                assert_eq!(scan.join().expect("thread"), want.digest(), "{threads} threads");
            }
        });
    }
}

#[test]
fn shell_of_a_round_body_keeps_its_area_under_the_cap() {
    let shell = sphere_shell(0.5, 50, 51);
    assert!(shell.patches().len() <= MAX_PATCHES);
    assert_close(shell.area(), std::f32::consts::PI, 0.02, "sphere area");
    assert!(shell.sections().is_empty());
    for patch in shell.patches() {
        assert!(patch.normal.dot(patch.center.normalize()) > 0.95, "{patch:?}");
    }
}

#[test]
fn shell_cache_rebuilds_only_on_shape_change() {
    let mut cache = ShellCache::with_capacity(2);
    let plate = |width: f32| boxes(&[(Vec3::ZERO, Vec3::new(width, 0.05, 1.0))]);
    let kept = cache.get_or_scan(&plate(2.0)).expect("scan");
    assert_eq!(cache.scans(), 1);
    assert!(Arc::ptr_eq(&kept, &cache.get_or_scan(&plate(2.0)).expect("kept")));
    assert_eq!(cache.scans(), 1);

    let mut damaged = AeroShell::clone(&kept);
    assert!(damaged.set_condition(0, 0.25));
    assert!(!damaged.set_condition(usize::MAX, 0.25));
    assert!(!damaged.set_condition(0, f32::NAN));
    assert_eq!(damaged.patches()[0].condition, 0.25);
    assert_eq!(damaged.shape_hash(), kept.shape_hash());
    assert_ne!(damaged.digest(), kept.digest());
    assert_eq!(
        kept.patches()[0].condition,
        1.0,
        "other bodies of the shape stay whole"
    );
    assert_eq!(cache.scans(), 1);

    cache.get_or_scan(&plate(3.0)).expect("scan");
    assert_eq!((cache.scans(), cache.len()), (2, 2));
    // Full: the shape unused for longest goes.
    cache.get_or_scan(&plate(2.0)).expect("kept");
    cache.get_or_scan(&plate(4.0)).expect("scan");
    assert_eq!((cache.scans(), cache.len()), (3, 2));
    cache.get_or_scan(&plate(2.0)).expect("kept");
    assert_eq!(cache.scans(), 3);
    cache.get_or_scan(&plate(3.0)).expect("scan");
    assert_eq!(cache.scans(), 4);
}

#[test]
fn shell_refuses_bad_geometry() {
    let (positions, indices) = sphere(1.0, 8, 6);
    let mut source = ShellSource::new();
    assert_eq!(
        AeroShell::scan(&source).expect_err("empty").code(),
        "aero_shell_empty"
    );
    let mut refuse = |positions: &[Vec3], indices: &[u32]| source.add_triangles(positions, indices);
    assert_eq!(refuse(&positions, &indices[3..]), Err(ShellError::OpenSurface));
    assert_eq!(refuse(&positions, &indices[1..]), Err(ShellError::BadIndex));
    assert_eq!(refuse(&positions[1..], &indices), Err(ShellError::BadIndex));
    assert_eq!(refuse(&[Vec3::NAN; 3], &[0, 1, 2]), Err(ShellError::NonFinite));
    assert_eq!(refuse(&[Vec3::ONE; 3], &[0, 1, 2]), Err(ShellError::Degenerate));
    assert_eq!(
        source.add_convex(&[Vec3::ZERO, Vec3::X, Vec3::Y]),
        Err(ShellError::Degenerate)
    );
    assert_eq!(source.triangle_count(), 0, "a refused part leaves nothing behind");
    // A part wound the other way round is the same shape.
    source.add_triangles(&positions, &indices).expect("sphere");
    let flipped: Vec<u32> = indices.iter().rev().copied().collect();
    let mut other = ShellSource::new();
    other.add_triangles(&positions, &flipped).expect("sphere");
    assert_eq!(source.shape_hash(), other.shape_hash());
}

#[test]
fn thin_wing_touching_thick_block_stays_thin() {
    for rotation in [Quat::IDENTITY, Quat::from_xyzw(0.36, 0.48, 0.0, 0.8)] {
        let mut source = ShellSource::new();
        source
            .add_box(Vec3::ZERO, Vec3::new(0.5, 0.75, 1.0), rotation)
            .expect("block");
        source
            .add_box(
                rotation * Vec3::new(2.0, 0.0, 0.0),
                Vec3::new(2.0, 0.03, 0.5),
                rotation,
            )
            .expect("wing");
        let shell = AeroShell::scan(&source).expect("scan");
        let wing_area: f32 = shell.sections().iter().map(|s| s.area).sum();
        assert_close(wing_area, 3.5, 0.12, "exposed wing section area");
    }
}

#[test]
fn disjoint_cavity_floor_does_not_mask_coplanar_outer_face() {
    // A narrow outer strip whose top face (y = 0.0) lies in the exact same plane as the floor of a
    // sealed cavity inside a separate solid box.
    let add_common = |source: &mut ShellSource| {
        source
            .add_box(
                Vec3::new(3.0, -0.005, 0.0),
                Vec3::new(0.015, 0.005, 0.9),
                Quat::IDENTITY,
            )
            .expect("narrow strip");
    };
    let mut solid_src = ShellSource::new();
    solid_src
        .add_box(Vec3::new(0.0, 0.5, 0.0), Vec3::new(1.0, 1.0, 1.0), Quat::IDENTITY)
        .expect("solid block");
    add_common(&mut solid_src);
    let solid = AeroShell::scan(&solid_src).expect("solid scan");

    let mut hollow_src = ShellSource::new();
    let outer = [
        Vec3::new(-1.0, -0.5, -1.0),
        Vec3::new(1.0, -0.5, -1.0),
        Vec3::new(1.0, 1.5, -1.0),
        Vec3::new(-1.0, 1.5, -1.0),
        Vec3::new(-1.0, -0.5, 1.0),
        Vec3::new(1.0, -0.5, 1.0),
        Vec3::new(1.0, 1.5, 1.0),
        Vec3::new(-1.0, 1.5, 1.0),
    ];
    let inner = [
        Vec3::new(-0.8, 0.0, -0.8),
        Vec3::new(0.8, 0.0, -0.8),
        Vec3::new(0.8, 1.0, -0.8),
        Vec3::new(-0.8, 1.0, -0.8),
        Vec3::new(-0.8, 0.0, 0.8),
        Vec3::new(0.8, 0.0, 0.8),
        Vec3::new(0.8, 1.0, 0.8),
        Vec3::new(-0.8, 1.0, 0.8),
    ];
    let faces = [
        [0, 3, 2, 1],
        [4, 5, 6, 7],
        [0, 1, 5, 4],
        [3, 7, 6, 2],
        [0, 4, 7, 3],
        [1, 2, 6, 5],
    ];
    let mut points = outer.to_vec();
    points.extend_from_slice(&inner);
    let mut indices = Vec::new();
    for f in faces {
        indices.extend_from_slice(&[f[0], f[1], f[2], f[0], f[2], f[3]]);
        indices.extend_from_slice(&[f[0] + 8, f[2] + 8, f[1] + 8, f[0] + 8, f[3] + 8, f[2] + 8]);
    }
    hollow_src.add_triangles(&points, &indices).expect("hollow block");
    add_common(&mut hollow_src);
    let hollow = AeroShell::scan(&hollow_src).expect("hollow scan");
    assert_close(
        hollow.area(),
        solid.area(),
        1e-4,
        "outer area unchanged by coplanar cavity floor",
    );
}
