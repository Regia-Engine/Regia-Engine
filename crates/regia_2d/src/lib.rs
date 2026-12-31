// SPDX-License-Identifier: MPL-2.0
//! The 2D toolkit (`docs/specs/22-tier2.md` § T2.10): sprites from packed atlases (pivot, trim,
//! 9-slice), sprite-sheet animation, Tiled tilemaps, the orthographic pixel-perfect camera math and
//! an instanced sprite pass.
//!
//! - [`atlas`]: the `.atlas.ron` source format (frozen v1) and the cooked [`atlas::SpriteAtlas`]
//!   (`regia_asset_pipeline` packs it with `texture_packer`).
//! - [`tilemap`]: the `.tilemap.ron` format (frozen, v2 since ADR-2597; what the Tiled importer produces), tile
//!   queries, flips, animated tiles and the collision grid the platformer reads.
//! - [`polygon_consumers`]: runtime physics, navigation and occlusion consumers for authored
//!   `regia.*_polygons` (ADR-15808).
//! - [`sprite`]: the [`Sprite`] and [`TileMap`] components, the [`SpriteAssets`] store and the
//!   [`View2d`] settings.
//! - [`autotile`]: the `.autotile.ron` rules (frozen, ADR-1889; v2 since ADR-2597) and the terrain
//!   painter (Edge16, Blob47, Wang corner and 3×3 pattern rules; `docs/specs/86-2d-toolkit.md`).
//! - [`animation`]: [`AnimatedSprite`] (port of macroquad's sheet animation).
//! - [`camera`]: [`camera::Camera2dView`] conversions (port of macroquad's `Camera2D`),
//!   [`camera::OrthoCamera`] and the [`camera::PixelPerfect`] integer-scale letterbox.
//!   `regia_framework::camera::ortho` drives it from an ECS camera component.
//! - [`game2d_config`]: the `[game2d]` table of `Regia.toml` ([`Game2dConfig`], spec 86 § 15.1):
//!   a 2D project's virtual resolution, pixel-art defaults, sort layers, grid, gravity and audio range.
//! - [`batch`] + [`render`]: quads sorted back to front, one instanced draw per texture, drawn as a
//!   `regia_render::WindowOverlay` layer before the UI.
//!
//! The world is +X right, +Y up; one world unit is one source pixel at scale 1 and zoom 1. A
//! sprite's world pose (`GlobalTransform`, after `TransformPropagate`) z orders it (higher in front).
//!
//! Books: `book/user-guide/2d.md` (workflow) and `book/agents/2d.md` (agent methods).

pub mod animation;
pub mod atlas;
pub mod autotile;
pub mod batch;
pub mod camera;
pub mod frame_clip;
pub mod game2d_config;
pub mod grid;
pub mod light;
mod light_pass;
pub mod light_shadow;
mod plugin;
pub mod polygon_consumers;
pub mod render;
pub mod scene_tiles;
pub mod sprite;
pub mod stamp;
pub mod tile_data;
pub mod tilemap;
pub mod tilepatterns;

pub use animation::{AnimatedSprite, Animation, AnimationFrame, animate_sprites};
pub use atlas::{
    ATLAS_FORMAT_VERSION, AtlasSource, NineSlice, RgbaImage, SpriteAtlas, atlas_migration_sources,
    atlas_schema_fingerprint,
};
pub use atlas::{
    ATLAS_PAGE_CAP_DESKTOP, ATLAS_PAGE_CAP_MOBILE, AtlasFilter, AtlasPackReport, atlas_page_cap_for,
    box_mip_chain, largest_free_rect, pack_report,
};
pub use autotile::{
    AUTOTILE_FORMAT_VERSION, AUTOTILE_TYPE_PATH, AutoTileSet, AutoTiles, COOKED_AUTOTILE_VERSION,
    CookedAutoTileSet, autotile_migration_sources, autotile_schema_fingerprint,
};
pub use batch::{DrawHint, sort_layer_index, sort_layer_unknown_count, sort_layer_unknown_logged};
pub use camera::{Camera2dView, Letterbox, OrthoCamera, PixelPerfect, Rect2};
pub use camera::{
    FractionalLetterbox, positive_fract, smooth_scroll_blit_offset, smooth_scroll_viewport_shift,
};
pub use frame_clip::{
    ClipFrame, SpriteClip, SpriteClipError, SpriteClipPlayer, play_sprite_clips, resolve_sprite_clips,
};
pub use game2d_config::{
    DEFAULT_VIEW_WIDTH_PX, Filter2d, GAME2D_KEYS, Game2dConfig, Game2dKeyError, Game2dProjectRoot,
    Game2dResolved, Game2dSource, ScaleMode2d, UiResolution2d, active_tile_size, read_project_game2d,
};
pub use light::Occluder2d;
pub use light_shadow::{
    OCCLUDER_CHUNK_SIZE, OccluderCache, OccluderPolygonError, OccluderSegment, SHADOW_BIAS, SHADOW_RES,
    TileOccluderChunk,
};
pub use plugin::SPRITE_BLIT_OVERLAY_ORDER;
pub use plugin::{
    Frame2dStats, LightExtractParams, SPRITE_OVERLAY_ORDER, Sprite2dPlugin, SpritePass, SpritePassState,
    decode_atlas, decode_tilemap, extract_2d_frame, load_2d_assets, sprite_overlay,
};
pub use polygon_consumers::{
    Aabb2d, AuthoredWorldPolygon, CASTS_SHADOWS_KEY, CollisionPolygonEntry, ConvexPolygon2d,
    NAVIGATION_ADAPTER_ID, NavPolygonConsumer, NavPolygonEntry, NormalizedPolygon, OCCLUSION_ADAPTER_ID,
    OccluderSegment2d, OcclusionPolygonConsumer, OcclusionPolygonEntry, OcclusionRayHit2d,
    PHYSICS_ADAPTER_ID, POLYGON_CHUNK_SIZE, PhysicsPolygonConsumer, PhysicsRayHit2d, PolygonConsumerAdapter,
    PolygonConsumerError, PolygonSourceKey, PolygonSyncDiagnostic, TilePolygonConsumers, signed_area_2d,
    sync_tile_polygons, tile_polygon_to_world,
};
pub use scene_tiles::{
    MAX_SCENE_TILE_INSTANCES, SceneTileInstance, SceneTilePrefabs, resolve_scene_tile_path,
    scene_tile_transform, sync_scene_tiles,
};
pub use sprite::{SortLayer2d, SpriteFilter, SpriteFilterMode, YSort2d};
pub use sprite::{Sprite, SpriteAssets, SpriteSource, TileMap, View2d};
pub use tilemap::{
    CookedTileMap, TILEMAP_FORMAT_VERSION, TileCollision, TileMapAsset, tilemap_migration_sources,
    tilemap_schema_fingerprint,
};

/// Rust and WGSL struct rows of the 2D light and shadow shaders: the host type of each uniform
/// struct (`regia_render::shader_contract`).
#[must_use]
pub fn shader_contract_rows() -> Vec<regia_render::ContractRow> {
    light_pass::contract_rows()
}
