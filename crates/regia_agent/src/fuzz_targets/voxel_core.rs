// SPDX-License-Identifier: MPL-2.0
//! The voxel core's byte readers (spec 122 §§ 7.1 and 13, ADR-16833): `voxfield_decode`, the `.voxfield` v1 file
//! (`docs/formats/voxel-field.md`), and `oplog_decode`, the `VXOL` v1 op log. Both readers accept only what their
//! writer writes, so a good input encodes back to the same bytes.

use regia_voxel_core::{
    BRICK_VOXELS, BrickCoord, CsgMode, Material, OPLOG_VERSION, Op, OpLog, Shape, VOXFIELD_FORMAT,
    VOXFIELD_VERSION, VolumeId, VolumeSpec, Voxel, VoxelField,
};

use super::{FuzzInput, FuzzTarget};

/// Two bricks per axis: the smallest volume whose rims leave voxels an op may write.
const VOLUME: VolumeSpec = VolumeSpec {
    id: VolumeId(1),
    voxel_mm: 250,
    origin_mm: [0, 0, 0],
    bricks: [2, 2, 2],
    rim: 4,
    below: Material(1),
    above: Material::AIR,
};

/// One volume with solid slots, an air slot and one dense brick, so mutations reach every slot tag and the voxel
/// checks. A fixture that cannot be built comes back empty, which the reader refuses and the fixture check reports.
fn field_fixture() -> Vec<u8> {
    let brick = |x, voxels: &[Voxel; BRICK_VOXELS], field: &mut VoxelField| {
        let at = BrickCoord {
            volume: VOLUME.id,
            x,
            y: 1,
            z: 0,
        };
        field.write_brick(at, voxels)
    };
    let mut ramp = [Voxel::AIR; BRICK_VOXELS];
    for (voxel, dist) in ramp.iter_mut().zip((-8192..8192i16).step_by(32)) {
        *voxel = Voxel {
            dist,
            material: if dist < 0 { Material(2) } else { Material::AIR },
        };
    }
    let mut out = Vec::new();
    if let Ok(mut field) = VoxelField::new(&[VOLUME], Material(1))
        && brick(0, &ramp, &mut field).is_ok()
        && brick(1, &[Voxel::AIR; BRICK_VOXELS], &mut field).is_ok()
    {
        field.encode(&mut out);
    }
    out
}

fn load_field(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let field = VoxelField::decode(bytes).map_err(|err| format!("{}: {err}", err.code()))?;
    let mut out = Vec::new();
    field.encode(&mut out);
    Ok(out)
}

/// 100 ops that cycle through the modes and, at another pace, the shapes, so every pair of them is in the log.
fn log_fixture() -> Vec<u8> {
    let ops = (0..100i32).map(|i| {
        let at = 1000 + 16 * i;
        Op {
            mode: match i % 3 {
                0 => CsgMode::Carve,
                1 => CsgMode::Fill(Material(3)),
                _ => CsgMode::Paint(Material(9)),
            },
            shape: match i / 3 % 3 {
                0 => Shape::Sphere {
                    center_mm: [at, 1875, 1875],
                    radius_mm: 700,
                },
                1 => Shape::Capsule {
                    a_mm: [at, 1500, 1800],
                    b_mm: [2400, at, 1800],
                    radius_mm: 400,
                },
                _ => Shape::Box {
                    min_mm: [at, 1000, 1000],
                    max_mm: [at + 500, 2500, 2750],
                },
            },
        }
    });
    let mut out = Vec::new();
    ops.collect::<OpLog>().encode(&mut out);
    out
}

fn load_log(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let log = OpLog::decode(bytes).map_err(|err| format!("{}: {err}", err.code()))?;
    let mut out = Vec::new();
    log.encode(&mut out);
    Ok(out)
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        FuzzTarget {
            name: "voxfield_decode",
            format: Some(VOXFIELD_FORMAT),
            format_version: VOXFIELD_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: field_fixture,
                load: load_field,
            },
        },
        // The op log is a tool and test file, not a frozen content format (spec 122 § 7), so it has no format name.
        FuzzTarget {
            name: "oplog_decode",
            format: None,
            format_version: OPLOG_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: log_fixture,
                load: load_log,
            },
        },
    ]
}
