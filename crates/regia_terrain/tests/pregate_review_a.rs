// SPDX-License-Identifier: MPL-2.0
//! Regression checks for terrain tile atlas packing defects.
//!
//! CPU only: `TileAtlas::pack` is what `TerrainGpu::set_tile_atlas` and the `terrain.tile_atlas`
//! agent method run on host or map data before any GPU work.

use regia_terrain::{Rgba8Image, TileAtlas, TileRect};

/// An 8 × 8 grey albedo image.
fn grey() -> Rgba8Image {
    Rgba8Image {
        width: 8,
        height: 8,
        data: vec![128; 8 * 8 * 4],
    }
}

/// One tile over a 5 × 5 sample map (`samples_per_tile` 4).
fn one_tile(rect: [f32; 4]) -> TileAtlas {
    TileAtlas {
        albedo: grey(),
        normal: None,
        params: None,
        samples_per_tile: 4,
        tiles: vec![TileRect { rect, orientation: 0 }],
        max_texels: 0,
    }
}

/// `validate` accepts a rectangle that starts on the far edge of the image (`u0` or `v0` of 1.0,
/// inside its 1e-4 slack). `resample` then floors the start to the image size, one past the last
/// texel, and indexes `image.data` out of bounds: a panic (an abort in a shipping build) on data
/// the validation let through. Either a refusal (`tile_atlas_bad_tile`) or a packed atlas is fine.
#[test]
fn pregate_review_a_a_far_edge_rect_inside_the_slack_does_not_panic() {
    for rect in [[0.0, 1.0, 1.0, 0.000_05], [1.0, 0.0, 0.000_05, 1.0]] {
        match one_tile(rect).pack(5, 5, 256, 2048) {
            Ok(packed) => assert!(!packed.layers.is_empty(), "{rect:?}"),
            Err(err) => assert_eq!(err.code(), "tile_atlas_bad_tile", "{rect:?}: {err}"),
        }
    }
}

/// `max_texels` is a public `u32` cap: `max_texels.next_power_of_two()` overflows above 2^31
/// (a debug panic; a wrap to 0 in release, which clamps the layer side to the 4-texel minimum
/// instead of leaving the 8-texel image uncapped).
#[test]
fn pregate_review_a_a_huge_max_texels_is_a_cap_not_an_overflow() {
    let mut atlas = one_tile([0.0, 0.0, 1.0, 1.0]);
    atlas.max_texels = u32::MAX;
    let packed = atlas.pack(5, 5, 256, 2048).expect("packs");
    assert_eq!(packed.side, 8, "an uncapped 8-texel rectangle keeps 8 texels");
}
