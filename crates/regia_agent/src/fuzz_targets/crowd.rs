// SPDX-License-Identifier: MPL-2.0
//! The crowd formats, version 1 (spec 146, ADR-15606, `docs/formats/crowds.md`): `.crowdbrain.ron`,
//! `.motiontree.ron`, `.crowdplace.ron`, `.crowdarchetype.ron` and `.crowdbake.bin`. A bad file is an error with a
//! stable code. A good file is written back to the same canonical form.

use regia_ai::crowd_brain::{CROWD_BRAIN_FORMAT, CROWD_BRAIN_FORMAT_VERSION, CrowdBrainDef};
use regia_animation::crowd_archetype::{
    CROWD_ARCHETYPE_FORMAT, CROWD_ARCHETYPE_FORMAT_VERSION, CrowdArchetypeDef,
};
use regia_animation::crowd_motion::{CROWD_MOTION_FORMAT, CROWD_MOTION_FORMAT_VERSION, CrowdMotionTreeDef};
use regia_asset::crowd_bake::{
    CROWD_BAKE_FORMAT, CROWD_BAKE_FORMAT_VERSION, CrowdBake, CrowdBakeClip, CrowdBakeClipTexture,
    CrowdBakeCompression, CrowdBakeImpostor, CrowdBakeTexelFormat,
};
use regia_framework::crowd_placement::{CROWD_PLACE_FORMAT, CROWD_PLACE_FORMAT_VERSION, CrowdPlacementDef};

use super::formats::text;
use super::{FuzzInput, FuzzTarget};

macro_rules! authored {
    ($format:expr, $version:expr, $def:ty, $file:literal) => {
        text(
            $format,
            Some($format),
            $version,
            true,
            || include_str!($file).to_owned(),
            |text| {
                <$def>::from_ron(text)
                    .and_then(|def| def.to_ron_string())
                    .map_err(|err| err.to_string())
            },
        )
    };
}

/// Two joints, three clips and a small uncompressed atlas with a tint mask: every optional part is present.
fn bake_fixture() -> Vec<u8> {
    const LAYERS: usize = 3;
    // Two mips of a 2 x 2 grid of 16-pixel views.
    const TEXELS: usize = LAYERS * (32 * 32 + 16 * 16);
    let clip = |name: &str, additive, rows, layers| CrowdBakeClip {
        name: name.to_owned(),
        duration_s: 1.25,
        ground_speed: if additive { 0.0 } else { 1.4 },
        additive,
        looping: !additive,
        clip_tex_frames: rows,
        impostor_frames: layers,
    };
    let ramp = |len: usize, salt: u8| -> Vec<u8> { (0..=250).cycle().map(|b| b ^ salt).take(len).collect() };
    let bake = CrowdBake {
        source_hash: [0x5a; 32],
        archetype: "trooper".to_owned(),
        joint_count: 2,
        hips_joint: Some(0),
        bound_center_y: 0.9,
        bound_radius: 1.1,
        clips: vec![
            clip("idle", false, 2, 2),
            clip("walk", false, 3, 1),
            clip("flinch", true, 1, 0),
        ],
        // 2 joints x 3 texels x 6 rows of 8 bytes.
        clip_texture: Some(CrowdBakeClipTexture {
            format: CrowdBakeTexelFormat::Rgba16Float,
            data: ramp(2 * 3 * 6 * 8, 0),
        }),
        impostor: Some(CrowdBakeImpostor {
            grid: 2,
            cell: 16,
            mip_count: 2,
            compression: CrowdBakeCompression::Rgba8,
            albedo: ramp(TEXELS * 4, 1),
            normal_depth: ramp(TEXELS * 4, 2),
            tint_mask: Some(ramp(TEXELS, 3)),
        }),
    };
    bake.to_bytes().unwrap_or_default()
}

fn load_bake(bytes: &[u8]) -> Result<Vec<u8>, String> {
    CrowdBake::from_bytes(bytes)
        .and_then(|bake| bake.to_bytes())
        .map_err(|err| format!("{}: {err}", err.code()))
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![
        authored!(
            CROWD_BRAIN_FORMAT,
            CROWD_BRAIN_FORMAT_VERSION,
            CrowdBrainDef,
            "fixtures/crowd.crowdbrain.ron"
        ),
        authored!(
            CROWD_MOTION_FORMAT,
            CROWD_MOTION_FORMAT_VERSION,
            CrowdMotionTreeDef,
            "fixtures/crowd.motiontree.ron"
        ),
        authored!(
            CROWD_PLACE_FORMAT,
            CROWD_PLACE_FORMAT_VERSION,
            CrowdPlacementDef,
            "fixtures/crowd.crowdplace.ron"
        ),
        authored!(
            CROWD_ARCHETYPE_FORMAT,
            CROWD_ARCHETYPE_FORMAT_VERSION,
            CrowdArchetypeDef,
            "fixtures/crowd.crowdarchetype.ron"
        ),
        FuzzTarget {
            name: CROWD_BAKE_FORMAT,
            format: Some(CROWD_BAKE_FORMAT),
            format_version: CROWD_BAKE_FORMAT_VERSION,
            round_trip: true,
            input: FuzzInput::Bytes {
                fixture: bake_fixture,
                load: load_bake,
            },
        },
    ]
}
