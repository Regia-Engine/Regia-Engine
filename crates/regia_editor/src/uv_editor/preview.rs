// SPDX-License-Identifier: MPL-2.0
//! Per-entity editor-only UV preview overrides in the 3D level viewport and background async
//! unwrap job management for large meshes (ADR-14893).
//!
//! - [`LevelUvPreviews`] applies **Original**, **Checker** (numbered 4×4 cells with density and
//!   channel choice) or **Texture** overrides to any mesh entity in the level without modifying
//!   saved materials, entity components, the undo stack or the level dirty flag.
//! - [`UvAsyncJob`] runs heavy `auto_unwrap` operations off the UI thread (for meshes above
//!   [`ASYNC_UNWRAP_TRIANGLE_THRESHOLD`]) with deterministic progress reporting and cancellation.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use regia_ecs::prelude::*;
use regia_gen::edit::EditMesh;
use regia_render::uv_tiles::{UvTileSet, UvTileSlot, sample_atlas_srgb_u8};
use regia_render::{CpuMaterial, CpuMesh, ExtractedMesh, LabMaterial, LabTexture};

use super::{
    DEFAULT_CHECKER_TILES, MAX_CHECKER_TILES, MIN_CHECKER_TILES, ModelUvData, UnwrapMethod, UnwrapReport,
    UvError, codes, ops,
};

/// Meshes above this triangle count dispatch `auto_unwrap` to a cancellable background job.
pub const ASYNC_UNWRAP_TRIANGLE_THRESHOLD: usize = 50_000;

// ---------------------------------------------------------------------------------------------
// Numbered 4×4 checker texture (orientation-legible glyphs 0..F in every cell)

/// Compact 5×7 monochrome bitmap glyphs for hexadecimal digits `'0'..='F'`.
const HEX_GLYPHS_5X7: [[u8; 7]; 16] = [
    [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E], // 0
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E], // 1
    [0x0E, 0x11, 0x01, 0x06, 0x08, 0x10, 0x1F], // 2
    [0x1E, 0x01, 0x01, 0x0E, 0x01, 0x01, 0x1E], // 3
    [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02], // 4
    [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E], // 5
    [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E], // 6
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08], // 7
    [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E], // 8
    [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C], // 9
    [0x0E, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11], // A
    [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E], // B
    [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E], // C
    [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C], // D
    [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F], // E
    [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10], // F
];

/// Builds a deterministic 128×128 RGBA 4×4 checker texture with U/V directional tinting,
/// crisp borders and centered hexadecimal cell labels (`0..F`) so UV scale, orientation and
/// horizontal/vertical flips are immediately readable in the 3D level viewport.
#[must_use]
pub fn build_numbered_checker_texture() -> LabTexture {
    const SIZE: u32 = 128;
    const CELL: u32 = SIZE / 4; // 32 px per cell
    let mut rgba = Vec::with_capacity((SIZE * SIZE * 4) as usize);
    for y in 0..SIZE {
        for x in 0..SIZE {
            let (cx, cy) = (x / CELL, y / CELL);
            let (lx, ly) = (x % CELL, y % CELL);
            let light_cell = (cx + cy).is_multiple_of(2);
            let base = if light_cell { 0.88 } else { 0.34 };
            let (tu, tv) = (x as f32 / SIZE as f32, y as f32 / SIZE as f32);
            let border = lx == 0 || ly == 0;
            let k = if border { 0.52 } else { 1.0 };

            // Draw 2× scaled 5×7 glyph (10×14 px) centered inside the 32×32 cell.
            let cell_idx = ((cy * 4 + cx) & 0x0F) as usize;
            let glyph_on = if (11..21).contains(&lx) && (9..23).contains(&ly) {
                let gx = (lx - 11) / 2;
                let gy = (ly - 9) / 2;
                let row = HEX_GLYPHS_5X7[cell_idx][gy as usize];
                ((row >> (4 - gx)) & 1) != 0
            } else {
                false
            };

            let (r, g, b) = if glyph_on {
                if light_cell {
                    (0.10, 0.12, 0.16)
                } else {
                    (0.95, 0.96, 0.98)
                }
            } else {
                (
                    (base * (0.76 + 0.24 * tu) * k).clamp(0.0, 1.0),
                    (base * (0.76 + 0.24 * tv) * k).clamp(0.0, 1.0),
                    (base * 0.82 * k).clamp(0.0, 1.0),
                )
            };
            rgba.extend_from_slice(&[(r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8, 255]);
        }
    }
    LabTexture {
        width: SIZE,
        height: SIZE,
        rgba,
    }
}

/// Shared unlit numbered checker material for level entity previews.
#[must_use]
pub fn numbered_checker_material() -> &'static Arc<CpuMaterial> {
    static MATERIAL: OnceLock<Arc<CpuMaterial>> = OnceLock::new();
    MATERIAL.get_or_init(|| {
        Arc::new(LabMaterial {
            base_color: [1.0; 4],
            unlit: true,
            albedo: Some(build_numbered_checker_texture()),
            ..LabMaterial::default()
        })
    })
}

// ---------------------------------------------------------------------------------------------
// Per-entity level UV preview overrides (editor memory only)

/// Preview override mode for a level mesh entity.
#[derive(Debug, Clone, PartialEq)]
pub enum EntityUvPreviewMode {
    /// Render the entity's original material (removes any override).
    Original,
    /// Render the numbered UV checker with `density` cells per UV unit on `channel`.
    Checker {
        /// Checker cells per UV unit (`1..=128`).
        density: f32,
        /// UV channel (`0` = UV0, `1` = UV1 when present on the mesh).
        channel: usize,
    },
    /// Render a texture asset from disk on `channel`.
    Texture {
        /// Project-relative texture asset path (e.g. `assets/textures/grid.png`).
        path: String,
        /// UV channel (`0` = UV0, `1` = UV1 when present on the mesh).
        channel: usize,
    },
    /// Render a 1001-based multi-tile (UDIM) texture set from disk on `channel` (ADR-16593).
    MultiTile {
        /// Map of 1001-based tile ids (`1001`, `1002`, ...) to project-relative texture paths.
        tiles: BTreeMap<u32, String>,
        /// UV channel (`0` = UV0, `1` = UV1 when present on the mesh).
        channel: usize,
    },
}

/// Stored editor-only preview override for one entity.
#[derive(Debug, Clone)]
pub struct EntityUvPreviewOverride {
    /// Active override mode (`Checker` or `Texture`).
    pub mode: EntityUvPreviewMode,
    /// Cached override material (`CpuMaterial`) ready for frame extraction.
    pub material: Arc<CpuMaterial>,
}

/// Editor-memory-only resource mapping level entities to temporary UV preview overrides.
///
/// Never persisted, never pushes onto the undo stack, and never dirties the open level or any
/// material asset. Cleared when the editor closes, when a new level loads, or on "Clear previews".
#[derive(Resource, Debug, Default, Clone)]
pub struct LevelUvPreviews {
    /// Active per-entity preview overrides.
    pub overrides: BTreeMap<Entity, EntityUvPreviewOverride>,
    /// Cached decoded texture override materials keyed by resolved path string.
    texture_cache: BTreeMap<String, Arc<CpuMaterial>>,
}

impl LevelUvPreviews {
    /// Returns true when no level entity has an active preview override.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.overrides.is_empty()
    }

    /// Number of entities currently carrying a preview override.
    #[must_use]
    pub fn len(&self) -> usize {
        self.overrides.len()
    }

    /// Clears every active level preview override.
    pub fn clear(&mut self) {
        self.overrides.clear();
    }
}

fn load_texture_override_material(resolved: &Path) -> Result<Arc<CpuMaterial>, UvError> {
    let img = image::open(resolved)
        .map_err(|e| UvError::new(codes::IO_ERROR, format!("{}: {e}", resolved.display())))?;
    let rgba8 = img.to_rgba8();
    let (width, height) = rgba8.dimensions();
    if width == 0 || height == 0 {
        return Err(UvError::invalid_input(
            "texture override image has zero dimensions",
        ));
    }
    Ok(Arc::new(LabMaterial {
        base_color: [1.0; 4],
        unlit: true,
        albedo: Some(LabTexture {
            width,
            height,
            rgba: rgba8.into_raw(),
        }),
        ..LabMaterial::default()
    }))
}

fn load_multi_tile_override_material(
    resolved_tiles: &BTreeMap<u32, PathBuf>,
) -> Result<Arc<CpuMaterial>, UvError> {
    if resolved_tiles.is_empty() {
        return Err(UvError::invalid_input(
            "multi_tile preview requires at least one 1001-based tile texture",
        ));
    }
    let mut tile_set = UvTileSet::new();
    for (&tile_id, disk_path) in resolved_tiles {
        let img = image::open(disk_path)
            .map_err(|e| UvError::new(codes::IO_ERROR, format!("{}: {e}", disk_path.display())))?;
        let rgba8 = img.to_rgba8();
        let (width, height) = rgba8.dimensions();
        if width == 0 || height == 0 {
            return Err(UvError::invalid_input(format!(
                "tile {tile_id} texture has zero dimensions"
            )));
        }
        tile_set
            .insert_albedo(
                tile_id,
                LabTexture {
                    width,
                    height,
                    rgba: rgba8.into_raw(),
                },
            )
            .map_err(|e| UvError::invalid_input(e.to_string()))?;
    }
    let mut mat = LabMaterial {
        base_color: [1.0; 4],
        unlit: true,
        ..LabMaterial::default()
    };
    tile_set
        .apply_to_material(&mut mat)
        .map_err(|e| UvError::invalid_input(e.to_string()))?;
    Ok(Arc::new(mat))
}

/// Sets an editor-only 1001-based multi-tile UV preview override on `entity`. Does not modify
/// saved materials, entity components, the undo stack or the level dirty flag.
///
/// # Errors
///
/// [`codes::INVALID_INPUT`] for a missing entity, empty tile map or invalid tile id;
/// [`codes::IO_ERROR`] when any tile texture fails to decode.
pub fn set_entity_multi_tile_preview(
    world: &mut World,
    entity: Entity,
    tiles: &BTreeMap<u32, (String, PathBuf)>,
    channel: usize,
) -> Result<Vec<u32>, UvError> {
    if world.get_entity(entity).is_err() {
        return Err(UvError::invalid_input(format!(
            "entity {entity:?} does not exist in the edit world"
        )));
    }
    let mut resolved = BTreeMap::new();
    let mut rel_map = BTreeMap::new();
    let mut cache_key = String::from("multi_tile:");
    for (&tile_id, (rel, disk)) in tiles {
        resolved.insert(tile_id, disk.clone());
        rel_map.insert(tile_id, rel.clone());
        cache_key.push_str(&format!("{tile_id}={};", disk.display()));
    }
    let cached = world
        .get_resource::<LevelUvPreviews>()
        .and_then(|p| p.texture_cache.get(&cache_key).cloned());
    let mat = match cached {
        Some(m) => m,
        None => load_multi_tile_override_material(&resolved)?,
    };
    let tile_ids: Vec<u32> = rel_map.keys().copied().collect();
    let mut previews = world.get_resource_or_insert_with(LevelUvPreviews::default);
    previews.texture_cache.insert(cache_key, Arc::clone(&mat));
    previews.overrides.insert(
        entity,
        EntityUvPreviewOverride {
            mode: EntityUvPreviewMode::MultiTile {
                tiles: rel_map,
                channel,
            },
            material: mat,
        },
    );
    Ok(tile_ids)
}

/// Evaluates the RGBA8 albedo sample of `entity`'s active editor UV preview override at `uv`
/// using the exact runtime multi-tile atlas sampler (`regia_render::uv_tiles::sample_atlas_srgb_u8`),
/// ensuring editor and runtime material samples match on every tile (1001, 1002, ...).
#[must_use]
pub fn sample_entity_uv_preview(world: &World, entity: Entity, uv: [f32; 2]) -> Option<[u8; 4]> {
    let previews = world.get_resource::<LevelUvPreviews>()?;
    let ov = previews.overrides.get(&entity)?;
    let albedo = ov.material.albedo.as_ref()?;
    let sample_uv = match ov.mode {
        EntityUvPreviewMode::Checker { density, .. } => {
            let scale = density / 4.0;
            [uv[0] * scale, uv[1] * scale]
        }
        EntityUvPreviewMode::Original => return None,
        EntityUvPreviewMode::Texture { .. } | EntityUvPreviewMode::MultiTile { .. } => uv,
    };
    Some(sample_atlas_srgb_u8(
        albedo,
        ov.material.uv_tile_grid,
        UvTileSlot::Albedo,
        sample_uv,
    ))
}

/// Sets or removes an editor-only UV preview override on `entity`. Does not modify the entity,
/// any saved material, the undo stack or the level dirty flag.
///
/// # Errors
///
/// [`codes::INVALID_INPUT`] for non-finite/out-of-range density or missing entity,
/// [`codes::IO_ERROR`] when a texture override fails to decode.
pub fn set_entity_uv_preview(
    world: &mut World,
    entity: Entity,
    mode: EntityUvPreviewMode,
    resolved_texture: Option<&Path>,
) -> Result<(), UvError> {
    if world.get_entity(entity).is_err() {
        return Err(UvError::invalid_input(format!(
            "entity {entity:?} does not exist in the edit world"
        )));
    }
    match mode {
        EntityUvPreviewMode::Original => {
            if let Some(mut previews) = world.get_resource_mut::<LevelUvPreviews>() {
                previews.overrides.remove(&entity);
            }
            Ok(())
        }
        EntityUvPreviewMode::Checker { density, channel } => {
            if !(density.is_finite() && (MIN_CHECKER_TILES..=MAX_CHECKER_TILES).contains(&density)) {
                return Err(UvError::invalid_input(format!(
                    "density {density} must be finite in {MIN_CHECKER_TILES}..={MAX_CHECKER_TILES}"
                )));
            }
            let mat = Arc::clone(numbered_checker_material());
            let mut previews = world.get_resource_or_insert_with(LevelUvPreviews::default);
            previews.overrides.insert(
                entity,
                EntityUvPreviewOverride {
                    mode: EntityUvPreviewMode::Checker { density, channel },
                    material: mat,
                },
            );
            Ok(())
        }
        EntityUvPreviewMode::Texture { path, channel } => {
            let Some(disk_path) = resolved_texture else {
                return Err(UvError::invalid_input(
                    "texture override requires a resolved texture path",
                ));
            };
            let cache_key = disk_path.to_string_lossy().into_owned();
            let cached = world
                .get_resource::<LevelUvPreviews>()
                .and_then(|p| p.texture_cache.get(&cache_key).cloned());
            let mat = match cached {
                Some(m) => m,
                None => load_texture_override_material(disk_path)?,
            };
            let mut previews = world.get_resource_or_insert_with(LevelUvPreviews::default);
            previews.texture_cache.insert(cache_key, Arc::clone(&mat));
            previews.overrides.insert(
                entity,
                EntityUvPreviewOverride {
                    mode: EntityUvPreviewMode::Texture { path, channel },
                    material: mat,
                },
            );
            Ok(())
        }
        EntityUvPreviewMode::MultiTile { .. } => Err(UvError::invalid_input(
            "use set_entity_multi_tile_preview for multi-tile preview overrides",
        )),
    }
}

/// Clears every editor-only level UV preview override (and turns off modeling checker preview).
pub fn clear_all_level_previews(world: &mut World) {
    if let Some(mut previews) = world.get_resource_mut::<LevelUvPreviews>() {
        previews.clear();
    }
    if let Some(mut state) = world.get_resource_mut::<super::UvEditorState>() {
        state.checker_preview = false;
    }
}

/// Applies active per-entity UV preview overrides to `meshes` in the editor viewport extraction
/// pass. Returns immediately with zero allocations when no overrides are active.
pub fn apply_level_uv_previews(world: &World, meshes: &mut [ExtractedMesh]) {
    let Some(previews) = world.get_resource::<LevelUvPreviews>() else {
        return;
    };
    if previews.is_empty() {
        return;
    }
    let _span = tracing::trace_span!(
        target: "regia_editor",
        "uv_editor.apply_level_previews",
        overrides = previews.len()
    )
    .entered();
    for draw in meshes.iter_mut() {
        let Some(ov) = previews.overrides.get(&draw.entity) else {
            continue;
        };
        draw.material = Arc::clone(&ov.material);
        let (uv_scale, channel) = match ov.mode {
            EntityUvPreviewMode::Original => continue,
            EntityUvPreviewMode::Checker { density, channel } => (density / 4.0, channel),
            EntityUvPreviewMode::Texture { channel, .. } | EntityUvPreviewMode::MultiTile { channel, .. } => {
                (1.0, channel)
            }
        };
        let needs_uv1 = channel == 1 && draw.uv1.is_some();
        let needs_scale = (uv_scale - 1.0).abs() > 1e-4;
        if needs_uv1 || needs_scale {
            let mut verts = draw.mesh.vertices.clone();
            if needs_uv1
                && let Some(uv1) = &draw.uv1
                && uv1.len() == verts.len()
            {
                for (v, &uv) in verts.iter_mut().zip(uv1.iter()) {
                    v.uv = uv;
                }
            }
            if needs_scale {
                for v in &mut verts {
                    v.uv[0] *= uv_scale;
                    v.uv[1] *= uv_scale;
                }
            }
            draw.mesh = Arc::new(CpuMesh {
                vertices: verts,
                indices: draw.mesh.indices.clone(),
            });
            // Mix density and channel into `lod_key` so the GPU mesh cache distinguishes preview
            // variants without colliding with the original mesh.
            let salt = (u64::from(uv_scale.to_bits()) << 16) ^ (channel as u64) ^ 0x5556_5052;
            draw.lod_key ^= salt;
        }
    }
}

/// Default density for entity checker preview overrides.
#[must_use]
pub const fn default_preview_density() -> f32 {
    DEFAULT_CHECKER_TILES
}

// ---------------------------------------------------------------------------------------------
// Background worker job for large-mesh auto unwrap (> 50k triangles)

type AsyncUnwrapOutcome = Result<(EditMesh, ModelUvData, UnwrapReport), UvError>;

struct RunningUnwrap {
    document_id: u64,
    channel: usize,
    cancel: Arc<AtomicBool>,
    progress_permille: Arc<AtomicU32>,
    result: Arc<Mutex<Option<AsyncUnwrapOutcome>>>,
}

/// World resource tracking an optional background `auto_unwrap` job for large meshes
/// (`> ASYNC_UNWRAP_TRIANGLE_THRESHOLD` triangles) with progress and cancellation.
#[derive(Resource, Default)]
pub struct UvAsyncJob {
    running: Option<RunningUnwrap>,
}

impl std::fmt::Debug for UvAsyncJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UvAsyncJob")
            .field("active", &self.running.is_some())
            .field("progress", &self.progress())
            .finish()
    }
}

impl UvAsyncJob {
    /// True while a background UV unwrap job is running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Progress in `0.0..=1.0` when a job is active.
    #[must_use]
    pub fn progress(&self) -> f32 {
        self.running.as_ref().map_or(0.0, |r| {
            (r.progress_permille.load(Ordering::Relaxed).min(1000) as f32) / 1000.0
        })
    }

    /// Requests cancellation of the active background job.
    pub fn cancel(&mut self) {
        if let Some(r) = self.running.take() {
            r.cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Launches a cancellable background `auto_unwrap` job on the open modeling document.
///
/// # Errors
///
/// [`codes::NO_DOCUMENT`], [`codes::INVALID_CHANNEL`].
pub fn start_async_auto_unwrap(
    world: &mut World,
    channel: Option<usize>,
    method: UnwrapMethod,
    angle_limit_deg: f32,
    margin: f32,
) -> Result<(), UvError> {
    let (doc_id, mesh, uv_data, target_ch) = {
        let doc = world
            .get_resource::<crate::modeling::ModelingDocument>()
            .ok_or_else(UvError::no_document)?;
        let count = doc.uv_channel_count();
        let ch = channel.unwrap_or_else(|| {
            world
                .get_resource::<super::UvEditorState>()
                .map_or(0, |s| s.active_channel)
        });
        if ch >= count && !(count == 0 && ch == 0) {
            return Err(UvError::invalid_channel(ch, count));
        }
        let mut m = doc.mesh().clone();
        if count == 0 && ch == 0 {
            m.uvs = vec![[0.0, 0.0]; m.positions.len()];
        }
        (doc.identity(), m, doc.uv_data().clone(), ch)
    };
    let cancel = Arc::new(AtomicBool::new(false));
    let progress_permille = Arc::new(AtomicU32::new(100));
    let result: Arc<Mutex<Option<AsyncUnwrapOutcome>>> = Arc::new(Mutex::new(None));

    let cancel_bg = Arc::clone(&cancel);
    let progress_bg = Arc::clone(&progress_permille);
    let result_bg = Arc::clone(&result);

    std::thread::Builder::new()
        .name("regia-uv-unwrap".to_owned())
        .spawn(move || {
            progress_bg.store(250, Ordering::Relaxed);
            if cancel_bg.load(Ordering::Relaxed) {
                return;
            }
            let outcome = ops::run_auto_unwrap(&mesh, &uv_data, target_ch, method, angle_limit_deg, margin);
            progress_bg.store(1000, Ordering::Relaxed);
            if !cancel_bg.load(Ordering::Relaxed)
                && let Ok(mut guard) = result_bg.lock()
            {
                *guard = Some(outcome);
            }
        })
        .map_err(|e| UvError::new(codes::IO_ERROR, format!("failed to spawn unwrap worker: {e}")))?;

    let mut job = world.get_resource_or_insert_with(UvAsyncJob::default);
    job.cancel();
    job.running = Some(RunningUnwrap {
        document_id: doc_id,
        channel: target_ch,
        cancel,
        progress_permille,
        result,
    });
    Ok(())
}

/// Polls any running [`UvAsyncJob`] and commits its finished result as one undo step when the
/// same document is still open. Does zero work when no job is active.
pub fn poll_async_unwrap(world: &mut World) {
    let finished = {
        let Some(mut job) = world.get_resource_mut::<UvAsyncJob>() else {
            return;
        };
        let Some(running) = job.running.as_ref() else {
            return;
        };
        let taken = running.result.lock().ok().and_then(|mut guard| guard.take());
        match taken {
            Some(outcome) => {
                let doc_id = running.document_id;
                let ch = running.channel;
                job.running = None;
                Some((doc_id, ch, outcome))
            }
            None => None,
        }
    };
    let Some((doc_id, ch, outcome)) = finished else {
        return;
    };
    let same_doc = world
        .get_resource::<crate::modeling::ModelingDocument>()
        .is_some_and(|d| d.identity() == doc_id);
    if !same_doc {
        return;
    }
    match outcome {
        Ok((next_mesh, next_uv, _report)) => {
            let selection = world
                .resource::<crate::modeling::ModelingDocument>()
                .selection
                .clone();
            crate::modeling::commit_with_uv(
                world,
                format!("auto unwrap UV channel {ch}"),
                next_mesh,
                next_uv,
                selection,
                None,
            );
            if let Some(mut state) = world.get_resource_mut::<super::UvEditorState>() {
                state.selection.clear();
                state.last_error = None;
            }
        }
        Err(err) => {
            world
                .get_resource_or_insert_with(super::UvEditorState::default)
                .last_error = Some(err);
        }
    }
}
