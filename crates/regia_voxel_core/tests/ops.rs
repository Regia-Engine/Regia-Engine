// SPDX-License-Identifier: MPL-2.0
//! Spec 122 § 6 and § 8.2: what ops write, what they leave alone, and that the hashes follow the voxels.

mod common;

use std::num::NonZeroUsize;

use common::{COARSE, FINE, SplitMix64, all_bricks, all_voxels, base, gen_op, spec_of};
use regia_voxel_core::{
    BRICK_VOXELS, BrickView, CsgMode, Material, Op, OpError, OpReport, Shape, VolumeId, VolumeSpec, Voxel,
    VoxelCoord, VoxelField,
};

fn threads(n: usize) -> NonZeroUsize {
    NonZeroUsize::new(n).expect("a positive thread count")
}

fn apply(field: &mut VoxelField, op: Op) -> OpReport {
    let mut report = OpReport::default();
    field.apply(&op, &mut report).expect("a valid op");
    report
}

fn sphere(mode: CsgMode, c: [i32; 3], r: i32) -> Op {
    Op {
        mode,
        shape: Shape::Sphere {
            center_mm: c,
            radius_mm: r,
        },
    }
}

/// The centre of a fixture volume's box, millimetres.
fn middle(spec: &VolumeSpec) -> [i32; 3] {
    let (lo, hi) = spec.box_mm();
    [0, 1, 2].map(|a| i32::try_from((lo[a] + hi[a]) / 2).expect("fits"))
}

/// True when lattice point `p` of `spec` lies in the rim.
fn in_rim(spec: &VolumeSpec, p: [u16; 3]) -> bool {
    let n = spec.points();
    let rim = u32::from(spec.rim);
    (0..3).any(|a| u32::from(p[a]) < rim || u32::from(p[a]) >= n[a] - rim)
}

/// Copies every voxel of `from` into a fresh base field with `write_brick`.
fn rebuilt(from: &VoxelField) -> VoxelField {
    let mut out = base();
    for at in all_bricks(from) {
        let view = from.brick(at).expect("a brick of the field");
        let voxels: [Voxel; BRICK_VOXELS] = std::array::from_fn(|i| view.voxel(i));
        out.write_brick(at, &voxels).expect("canonical voxels");
    }
    out
}

#[test]
fn state_term_depends_on_state_not_history() {
    let (f, c) = (middle(&FINE), middle(&COARSE));
    let a = sphere(CsgMode::Carve, f, 1_500);
    let b = Op {
        mode: CsgMode::Carve,
        shape: Shape::Capsule {
            a_mm: c,
            b_mm: [c[0] + 3_000, c[1], c[2]],
            radius_mm: 2_000,
        },
    };
    let fill = sphere(CsgMode::Fill(Material(3)), [f[0] + 600, f[1], f[2]], 700);
    let paint = Op {
        mode: CsgMode::Paint(Material(2)),
        shape: Shape::Box {
            min_mm: [c[0] - 4_000, c[1] - 4_000, c[2] - 4_000],
            max_mm: [c[0] - 1_000, c[1] + 4_000, c[2] + 4_000],
        },
    };

    let mut one = base();
    for op in [a, b, paint, fill] {
        apply(&mut one, op);
    }
    // The carves commute, the paint touches only the coarse volume and the fill only the fine one.
    let mut two = base();
    for op in [b, paint, a, fill] {
        apply(&mut two, op);
    }
    // A longer history that ends in the same voxels: an extra carve that the later fill makes solid again.
    let mut three = base();
    let detour = sphere(CsgMode::Carve, [f[0], f[1], f[2] + 1_000], 300);
    let detour_fill = sphere(
        CsgMode::Fill(Material(1)),
        [f[0], f[1], f[2] + 1_000],
        300 + 8 * 250,
    );
    for op in [detour, detour_fill, b, a, paint, fill] {
        apply(&mut three, op);
    }
    // The same voxels written brick by brick onto a fresh base.
    let four = rebuilt(&one);

    assert_ne!(one.state_term(), 0);
    for (name, other) in [("reordered", &two), ("detour", &three), ("rebuilt", &four)] {
        assert_eq!(all_voxels(other), all_voxels(&one), "{name}: voxels");
        assert_eq!(other.field_hash(), one.field_hash(), "{name}: field_hash");
        assert_eq!(other.state_term(), one.state_term(), "{name}: state_term");
    }
}

#[test]
fn carve_then_fill_back_is_the_fresh_field() {
    let fresh = base();
    for n in [1, 3] {
        let mut field = base();
        let mut report = OpReport::default();
        for spec in [FINE, COARSE] {
            let c = middle(&spec);
            let v = i32::try_from(spec.voxel_mm).expect("fits");
            field
                .apply_threads(&sphere(CsgMode::Carve, c, 3 * v), threads(n), &mut report)
                .expect("valid");
            assert!(report.changed_voxels > 0);
            assert_ne!(field.field_hash(), fresh.field_hash());
            // Every point the carve changed is closer than four voxels to its surface, so a ball eight voxels
            // larger puts all of them past the clamp band again.
            field
                .apply_threads(
                    &sphere(CsgMode::Fill(Material(1)), c, 3 * v + 8 * v),
                    threads(n),
                    &mut report,
                )
                .expect("valid");
        }
        assert_eq!(field.field_hash(), fresh.field_hash(), "{n} threads");
        assert_eq!(field.state_term(), 0, "{n} threads");
        assert_eq!(
            field.brick_counts(),
            fresh.brick_counts(),
            "{n} threads: every brick collapsed to Solid"
        );
    }
}

#[test]
fn ops_never_write_the_rim() {
    let fresh = base();
    let mut field = base();
    let mut rng = SplitMix64::new(0x0000_0000_0000_0B1D);
    let mut clipped = 0;
    let check = |field: &VoxelField| {
        for ((at, now), (_, was)) in all_voxels(field).into_iter().zip(all_voxels(&fresh)) {
            if in_rim(&spec_of(at.volume), [at.x, at.y, at.z]) {
                assert_eq!(now, was, "rim voxel {at:?} changed");
            }
        }
    };
    for i in 0..1_000 {
        let report = apply(&mut field, gen_op(&mut rng));
        clipped += u32::from(report.clipped_by_rim);
        if i % 100 == 99 {
            check(&field);
        }
    }
    assert!(clipped > 100, "the generated ops reach the rim often ({clipped})");

    // A carve larger than the whole volume empties exactly the editable points.
    let mut field = base();
    let report = apply(
        &mut field,
        Op {
            mode: CsgMode::Carve,
            shape: Shape::Box {
                min_mm: [-1_000, -1_000, -1_000],
                max_mm: [9_000, 7_000, 9_000],
            },
        },
    );
    assert!(report.clipped_by_rim);
    for (at, now) in all_voxels(&field) {
        let expect = if in_rim(&FINE, [at.x, at.y, at.z]) || at.volume != FINE.id {
            Voxel::solid(Material(1))
        } else {
            Voxel::AIR
        };
        assert_eq!(now, expect, "{at:?}");
    }
}

#[test]
fn op_outside_the_extent_changes_nothing() {
    let mut field = base();
    let mut rng = SplitMix64::new(0x0000_0000_0000_0E87);
    for _ in 0..50 {
        apply(&mut field, gen_op(&mut rng));
    }
    for i in 0..1_000u32 {
        let op = gen_op(&mut rng);
        if i.is_multiple_of(2) {
            // Moved 100 m up: past both volumes' boxes and their clamp bands.
            let moved = match op.shape {
                Shape::Sphere { center_mm, radius_mm } => Shape::Sphere {
                    center_mm: [center_mm[0], center_mm[1] + 100_000, center_mm[2]],
                    radius_mm,
                },
                Shape::Capsule {
                    a_mm,
                    b_mm,
                    radius_mm,
                } => Shape::Capsule {
                    a_mm: [a_mm[0], a_mm[1] + 100_000, a_mm[2]],
                    b_mm: [b_mm[0], b_mm[1] + 100_000, b_mm[2]],
                    radius_mm,
                },
                Shape::Box { min_mm, max_mm } => Shape::Box {
                    min_mm: [min_mm[0], min_mm[1] + 100_000, min_mm[2]],
                    max_mm: [max_mm[0], max_mm[1] + 100_000, max_mm[2]],
                },
            };
            let (hash, term) = (field.field_hash(), field.state_term());
            let report = apply(
                &mut field,
                Op {
                    mode: op.mode,
                    shape: moved,
                },
            );
            assert_eq!(report, OpReport::default(), "op {i}");
            assert_eq!((field.field_hash(), field.state_term()), (hash, term), "op {i}");
            continue;
        }
        let before = field.clone();
        let report = apply(&mut field, op);
        let (lo, hi) = op.shape.bounds_mm();
        let mut changed = 0u32;
        let mut dirty = Vec::new();
        for at in all_bricks(&field) {
            let (was, now) = (before.brick(at).expect("brick"), field.brick(at).expect("brick"));
            let spec = spec_of(at.volume);
            let v = i64::from(spec.voxel_mm);
            let mut brick_changed = false;
            for local in 0..BRICK_VOXELS {
                if was.voxel(local) == now.voxel(local) {
                    continue;
                }
                changed += 1;
                brick_changed = true;
                let l = [local % 8, (local / 8) % 8, local / 64];
                let p = [at.x, at.y, at.z].map(u16::from);
                let lattice = [0, 1, 2].map(|a| p[a] * 8 + u16::try_from(l[a]).expect("fits"));
                let world = [0, 1, 2].map(|a| i64::from(spec.origin_mm[a]) + i64::from(lattice[a]) * v);
                assert!(
                    (0..3).all(|a| lo[a] - 4 * v <= world[a] && world[a] <= hi[a] + 4 * v),
                    "op {i} changed {world:?}, outside its extent"
                );
                assert!(!in_rim(&spec, lattice), "op {i} changed rim point {lattice:?}");
            }
            if brick_changed {
                dirty.push(at);
            }
        }
        assert_eq!(report.changed_voxels, changed, "op {i}: changed_voxels");
        assert_eq!(report.dirty, dirty, "op {i}: dirty bricks");
    }
}

#[test]
fn copy_on_write_shares_untouched_bricks() {
    let mut original = base();
    // Dense bricks in both corners of the fine volume.
    apply(&mut original, sphere(CsgMode::Carve, [1_500, 1_500, 1_500], 700));
    apply(&mut original, sphere(CsgMode::Carve, [6_250, 4_250, 6_250], 700));
    let hash = original.field_hash();
    let mut copy = original.clone();
    let report = apply(
        &mut copy,
        sphere(CsgMode::Fill(Material(2)), [6_250, 4_250, 6_250], 400),
    );
    assert!(!report.dirty.is_empty());
    let mut shared = 0;
    for at in all_bricks(&original) {
        match (original.brick(at).expect("brick"), copy.brick(at).expect("brick")) {
            (BrickView::Dense(a), BrickView::Dense(b)) => {
                let same = std::ptr::eq(a, b);
                assert_eq!(
                    same,
                    !report.dirty.contains(&at),
                    "{at:?}: shared exactly when untouched"
                );
                shared += u32::from(same);
            }
            (a, b) => assert!(
                report.dirty.contains(&at) || format!("{a:?}") == format!("{b:?}"),
                "{at:?}"
            ),
        }
    }
    assert!(shared > 0, "the first carve's bricks stay shared");
    assert_eq!(
        original.field_hash(),
        hash,
        "the write did not reach the original"
    );
}

#[test]
fn too_large_is_checked_at_its_exact_bound() {
    let spec = VolumeSpec {
        id: VolumeId(7),
        voxel_mm: 125,
        origin_mm: [0, 0, 0],
        bricks: [40, 40, 48],
        rim: 4,
        below: Material(1),
        above: Material::AIR,
    };
    let mut field = VoxelField::new(&[spec], Material(1)).expect("valid");
    // Lattice 96..=223 on x and y and 96..=351 on z: 128 * 128 * 256 = 2^22 points once the clamp band is added.
    let at_bound = Op {
        mode: CsgMode::Carve,
        shape: Shape::Box {
            min_mm: [12_500; 3],
            max_mm: [27_375, 27_375, 43_375],
        },
    };
    let over = Op {
        mode: CsgMode::Carve,
        shape: Shape::Box {
            min_mm: [12_500; 3],
            max_mm: [27_500, 27_375, 43_375],
        },
    };
    let hash = field.field_hash();
    let mut report = OpReport::default();
    assert_eq!(field.apply(&over, &mut report), Err(OpError::TooLarge));
    assert_eq!(field.field_hash(), hash, "a refused op writes nothing");
    assert_eq!(field.apply(&at_bound, &mut report), Ok(()));
    assert!(report.changed_voxels > 0);
    let inside = VoxelCoord {
        volume: VolumeId(7),
        x: 150,
        y: 150,
        z: 200,
    };
    assert_eq!(field.voxel(inside), Ok(Voxel::AIR));
}

/// An authored op writes the rim of its own volume and no voxel of another one. Off the rim, its volume is the
/// one the run-time op gives.
#[test]
fn an_authored_op_writes_the_rim_of_its_volume_only() {
    let ((f_lo, f_hi), (c_lo, c_hi)) = (FINE.box_mm(), COARSE.box_mm());
    let mm = |v: i64| i32::try_from(v).expect("fits");
    // A box over both volumes whole, 2 m past them: 31.5 m on its long side, under `MAX_EXTENT_MM`.
    // A carve: the base field is solid, where a fill changes nothing.
    let op = Op {
        mode: CsgMode::Carve,
        shape: Shape::Box {
            min_mm: [0, 1, 2].map(|a| mm(f_lo[a].min(c_lo[a]) - 2000)),
            max_mm: [0, 1, 2].map(|a| mm(f_hi[a].max(c_hi[a]) + 2000)),
        },
    };
    let volume = FINE.id;
    let fresh = base();
    let (mut played, mut authored) = (base(), base());
    apply(&mut played, op);
    let mut report = OpReport::default();
    authored
        .apply_authored(volume, &op, threads(1), &mut report)
        .expect("a valid op");
    let mut rim_written = 0_usize;
    for (at, old) in all_voxels(&fresh) {
        let new = authored.voxel(at).expect("in");
        if at.volume != volume {
            assert_eq!(new, old, "{at:?} is in another volume");
        } else if in_rim(&spec_of(volume), [at.x, at.y, at.z]) {
            rim_written += usize::from(new != old);
        } else {
            assert_eq!(new, played.voxel(at).expect("in"), "{at:?} is off the rim");
        }
    }
    assert!(rim_written > 0, "the rim is open to an authored op");
    assert_eq!(authored.field_hash(), rebuilt(&authored).field_hash());

    let mut wide = base();
    wide.apply_authored(volume, &op, threads(4), &mut OpReport::default())
        .expect("a valid op");
    assert_eq!(
        wide.field_hash(),
        authored.field_hash(),
        "the thread count is no input"
    );

    let mut other = base();
    other
        .apply_authored(VolumeId(u16::MAX), &op, threads(1), &mut OpReport::default())
        .expect("no such volume is no change");
    assert_eq!(other.field_hash(), fresh.field_hash());
}
