// SPDX-License-Identifier: MPL-2.0
//! Resolved material and scene-assigned texture accounting for [`super::SceneStats`] (ADR-16629).
//!
//! Computes GPU texture memory from actual `wgpu::TextureFormat` block dimensions and actual mip
//! level counts (including partial mip chains and 1-mip dynamic textures) instead of assuming an
//! RGBA8 4/3 full-mip-chain estimate from glTF files alone. Deduplicates shared images, dynamic
//! textures, counted asset images, shared compressed chains, shared material allocations and
//! shared file paths across entities and slots so each GPU texture counts once.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use regia_asset::{MaterialAssetRon, TextureSlot};
use regia_asset_pipeline::dds_import::{DdsFormat, parse_dds};
use regia_ecs::prelude::*;
use regia_render::{
    CompressedTexture, CompressedTextureError, CpuMaterial, DynamicTexture, GraphTexture, LabTexture,
    MaterialImage, MaterialLabel, MeshRenderer, MeshSource, SharedImage,
};
use regia_scene::entity_data::{EmbeddedAssets, embedded_name, embedded_text};

use super::TextureRow;
use crate::budget::ReportCache;
use crate::mesh_source::{ResolvedMesh, ResolvedPrimitive, resolve_asset_path};
use crate::model_report::{MapSlot, ModelReport};

/// Maximum mip levels of a `width`×`height` 2D image (`floor(log2(max(w, h))) + 1`).
#[must_use]
pub(super) fn full_mip_count(width: u32, height: u32) -> u32 {
    let edge = width.max(height).max(1);
    32 - edge.leading_zeros()
}

/// GPU bytes of a `width`×`height` 2D texture in `format` with `mips` mip levels.
///
/// Mirrors `wgpu::TextureDescriptor` block-aligned mip layout: level `l` occupies
/// `ceil(w_l / bw) * ceil(h_l / bh) * block_bytes`.
#[must_use]
pub(super) fn gpu_texture_bytes(format: wgpu::TextureFormat, width: u32, height: u32, mips: u32) -> u64 {
    if width == 0 || height == 0 {
        return 0;
    }
    let (bw, bh) = format.block_dimensions();
    let block = u64::from(format.block_copy_size(None).unwrap_or(4));
    let count = mips.max(1).min(full_mip_count(width, height));
    (0..count)
        .map(|l| {
            let w = width.checked_shr(l).unwrap_or(0).max(1);
            let h = height.checked_shr(l).unwrap_or(0).max(1);
            u64::from(w.div_ceil(bw)) * u64::from(h.div_ceil(bh)) * block
        })
        .sum()
}

fn format_name(format: wgpu::TextureFormat) -> String {
    format!("{format:?}")
}

/// Canonical deduplication identity of one GPU texture allocation.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TextureKey {
    /// A `SharedImage` allocation `(identity, generation, srgb)`, matching `ResidentTextures`.
    SharedImage(usize, u64, bool),
    /// A `DynamicTexture` allocation `(identity, generation)`, matching `ResidentTextures`.
    DynamicTexture(usize, u64),
    /// A counted `AssetImage` (`AssetId`), uploaded once with sibling views (ADR-8610).
    AssetImage(regia_asset::AssetId),
    /// A shared `Arc<CompressedTexture>` `(ptr, srgb)`, matching `bind_compressed`.
    CompressedArc(usize, bool),
    /// One slot `0..4` of a shared `Arc<CompressedMaps>` `(ptr, slot)`.
    CompressedMapsSlot(usize, usize),
    /// One private `LabTexture` slot of a shared `Arc<CpuMaterial>` `(ptr, slot_name)`.
    MaterialSlot(usize, &'static str),
    /// One texture file on disk referenced by scene-assigned materials or external glTF URIs.
    FilePath(PathBuf),
    /// One image embedded in a glTF/GLB binary buffer `(canonical_model_path, gltf_image_index)`.
    GltfImage(PathBuf, usize),
}

struct TextureAccum {
    model: String,
    image: usize,
    slots: BTreeSet<String>,
    width: u32,
    height: u32,
    format: String,
    mips: u32,
    bytes: u64,
    entities: Vec<Entity>,
    seen_entities: BTreeSet<Entity>,
}

struct TextureSpec {
    model: String,
    image: usize,
    slot: String,
    width: u32,
    height: u32,
    format: String,
    mips: u32,
    bytes: u64,
}

#[derive(Default)]
struct TextureCollector {
    rows: BTreeMap<TextureKey, TextureAccum>,
}

impl TextureCollector {
    fn record(&mut self, key: TextureKey, spec: TextureSpec, entity: Entity) {
        if spec.width == 0 || spec.height == 0 || spec.bytes == 0 {
            return;
        }
        let entry = self.rows.entry(key).or_insert_with(|| TextureAccum {
            model: spec.model,
            image: spec.image,
            slots: BTreeSet::new(),
            width: spec.width,
            height: spec.height,
            format: spec.format,
            mips: spec.mips,
            bytes: spec.bytes,
            entities: Vec::new(),
            seen_entities: BTreeSet::new(),
        });
        entry.slots.insert(spec.slot);
        if entry.seen_entities.insert(entity) {
            entry.entities.push(entity);
        }
    }

    fn record_many(&mut self, key: TextureKey, spec: TextureSpec, entities: &[Entity]) {
        if spec.width == 0 || spec.height == 0 || spec.bytes == 0 || entities.is_empty() {
            return;
        }
        let entry = self.rows.entry(key).or_insert_with(|| TextureAccum {
            model: spec.model,
            image: spec.image,
            slots: BTreeSet::new(),
            width: spec.width,
            height: spec.height,
            format: spec.format,
            mips: spec.mips,
            bytes: spec.bytes,
            entities: Vec::new(),
            seen_entities: BTreeSet::new(),
        });
        entry.slots.insert(spec.slot);
        for &entity in entities {
            if entry.seen_entities.insert(entity) {
                entry.entities.push(entity);
            }
        }
    }

    fn finish(self) -> Vec<TextureRow> {
        self.rows
            .into_values()
            .map(|accum| TextureRow {
                model: accum.model,
                image: accum.image,
                slots: accum.slots.into_iter().collect(),
                width: accum.width,
                height: accum.height,
                format: accum.format,
                mips: accum.mips,
                bytes: accum.bytes,
                entities: accum.entities,
            })
            .collect()
    }
}

#[derive(Clone, Debug)]
struct InspectedTexture {
    width: u32,
    height: u32,
    format: wgpu::TextureFormat,
    mips: u32,
    bytes: u64,
}

#[derive(Clone, Debug)]
struct AuthoredSlotRef {
    slot: String,
    source_path: String,
    resolved_path: PathBuf,
    srgb: bool,
    /// Bind slot of a material-graph texture: its index in the graph's declarations. `None` for a
    /// `.material.ron` slot, which is matched by name.
    graph_slot: Option<usize>,
}

/// The file a resolved material's slot was loaded from.
struct SlotFile {
    canonical: PathBuf,
    source_path: String,
    /// Authored slot name, shown in the row.
    slot: String,
}

#[derive(Default)]
struct FileInspector {
    textures: HashMap<(PathBuf, bool), Option<InspectedTexture>>,
    materials: HashMap<PathBuf, Option<(String, Vec<AuthoredSlotRef>)>>,
    gltf_uris: HashMap<PathBuf, Vec<Option<PathBuf>>>,
}

impl FileInspector {
    fn inspect_texture(&mut self, path: &Path, srgb_hint: bool) -> Option<InspectedTexture> {
        let canonical = canonicalize_or_norm(path);
        if let Some(cached) = self.textures.get(&(canonical.clone(), srgb_hint)) {
            return cached.clone();
        }
        let measured = inspect_texture_file(&canonical, srgb_hint);
        self.textures.insert((canonical, srgb_hint), measured.clone());
        measured
    }

    fn inspect_material_file(
        &mut self,
        root: Option<&Path>,
        material_path: &Path,
    ) -> Option<(String, Vec<AuthoredSlotRef>)> {
        let canonical = canonicalize_or_norm(material_path);
        if let Some(cached) = self.materials.get(&canonical) {
            return cached.clone();
        }
        let parsed = parse_material_file_slots(root, &canonical);
        self.materials.insert(canonical, parsed.clone());
        parsed
    }

    fn gltf_external_uris(&mut self, model_path: &Path) -> &[Option<PathBuf>] {
        let key = canonicalize_or_norm(model_path);
        self.gltf_uris
            .entry(key)
            .or_insert_with(|| read_gltf_external_image_paths(model_path))
    }
}

fn canonicalize_or_norm(path: &Path) -> PathBuf {
    path.canonicalize()
        .unwrap_or_else(|_| path.components().collect())
}

fn resolve_relative(root: Option<&Path>, from: &Path, path: &str) -> PathBuf {
    let normalized = path.replace('\\', "/");
    let sibling = from.parent().map(|dir| dir.join(&normalized));
    match sibling {
        Some(sibling) if sibling.exists() => sibling,
        _ => resolve_asset_path(root, &normalized),
    }
}

/// Computes a cheap state fingerprint for cache invalidation (`SceneStatsPanel`) covering every
/// scene entity's `MeshSource`, `ResolvedMesh`, `MeshRenderer`, `ResolvedPrimitive` and
/// `EmbeddedAssets`. Performs no file I/O.
#[must_use]
pub(super) fn material_state_hash(world: &World, entities: &[Entity]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for &entity in entities {
        entity.to_bits().hash(&mut hasher);
        if let Some(source) = world.get::<MeshSource>(entity) {
            1u8.hash(&mut hasher);
            source.mesh.hash(&mut hasher);
            source.material.hash(&mut hasher);
        }
        if let Some(resolved) = world.get::<ResolvedMesh>(entity) {
            2u8.hash(&mut hasher);
            resolved.source.mesh.hash(&mut hasher);
            resolved.source.material.hash(&mut hasher);
            resolved.error.is_some().hash(&mut hasher);
            resolved
                .material
                .as_ref()
                .map(|m| Arc::as_ptr(m) as usize)
                .hash(&mut hasher);
            resolved.parts.len().hash(&mut hasher);
            for &part in &resolved.parts {
                if let Some(renderer) = world.get::<MeshRenderer>(part) {
                    (Arc::as_ptr(&renderer.material) as usize).hash(&mut hasher);
                }
            }
        }
        if let Some(renderer) = world.get::<MeshRenderer>(entity) {
            3u8.hash(&mut hasher);
            (Arc::as_ptr(&renderer.material) as usize).hash(&mut hasher);
        }
        if let Some(primitive) = world.get::<ResolvedPrimitive>(entity)
            && let Some(part) = primitive.part
            && let Some(renderer) = world.get::<MeshRenderer>(part)
        {
            4u8.hash(&mut hasher);
            (Arc::as_ptr(&renderer.material) as usize).hash(&mut hasher);
        }
        if let Some(embedded) = world.get::<EmbeddedAssets>(entity) {
            5u8.hash(&mut hasher);
            embedded.assets.len().hash(&mut hasher);
            for doc in &embedded.assets {
                doc.name.hash(&mut hasher);
                doc.text.hash(&mut hasher);
            }
        }
    }
    hasher.finish()
}

/// Collects deduplicated texture rows for `entities` using resolved runtime materials, scene
/// material overrides, and model-file images (only for non-overridden unresolved model instances).
#[must_use]
pub(super) fn collect_textures(
    world: &World,
    entities: &[Entity],
    root: Option<&Path>,
    cache: &mut ReportCache,
    model_reports: &BTreeMap<PathBuf, (String, Arc<ModelReport>)>,
) -> Vec<TextureRow> {
    let mut collector = TextureCollector::default();
    let mut inspector = FileInspector::default();
    // Non-overridden, unresolved glTF model users: canonical model path -> (display mesh, users).
    let mut unresolved_gltf_users: BTreeMap<PathBuf, (String, Vec<Entity>)> = BTreeMap::new();

    for &entity in entities {
        if let Some(source) = world.get::<MeshSource>(entity) {
            let fresh_resolved = world
                .get::<ResolvedMesh>(entity)
                .filter(|resolved| resolved.source == *source);

            if let Some(resolved) = fresh_resolved {
                if !source.material.is_empty() {
                    // Scene-assigned override on a resolved mesh replaces the model's own maps.
                    if let Some(mat) = &resolved.material {
                        if material_has_runtime_overrides(mat) {
                            record_resolved_material(
                                &mut collector,
                                mat,
                                &source.material,
                                &material_label_from_source(&source.material),
                                entity,
                                None,
                            );
                        } else {
                            // Loaded from disk via `MeshLibrary::material`: combine resolved
                            // material slots with file-path keys and any container maps (KTX2/DDS)
                            // that the raster loader skipped.
                            record_resolved_override_with_file_metadata(
                                &mut collector,
                                &mut inspector,
                                world,
                                root,
                                entity,
                                &source.material,
                                mat,
                            );
                        }
                    }
                    // When `resolved.material` is None (failed override), the renderer draws a
                    // neutral fallback with zero textures and does not bind the model's maps.
                } else {
                    // Model's own resolved parts.
                    let mut seen_mats: BTreeSet<usize> = BTreeSet::new();
                    for &part in &resolved.parts {
                        let Some(renderer) = world.get::<MeshRenderer>(part) else {
                            continue;
                        };
                        let ptr = Arc::as_ptr(&renderer.material) as usize;
                        if !seen_mats.insert(ptr) {
                            continue;
                        }
                        let label = world
                            .get::<MaterialLabel>(part)
                            .map(|l| l.0.clone())
                            .unwrap_or_else(|| "material".to_owned());
                        record_resolved_material(
                            &mut collector,
                            &renderer.material,
                            &source.mesh,
                            &label,
                            entity,
                            None,
                        );
                    }
                }
                continue;
            }

            // No fresh `ResolvedMesh`: inspect `MeshSource::material` override directly if present.
            if !source.material.is_empty() {
                record_material_override(
                    &mut collector,
                    &mut inspector,
                    world,
                    root,
                    entity,
                    &source.material,
                );
                continue;
            }

            // Unresolved non-overridden model file.
            if !source.mesh.is_empty() && !source.mesh.starts_with("builtin:") {
                let path = canonicalize_or_norm(&resolve_asset_path(root, &source.mesh));
                unresolved_gltf_users
                    .entry(path)
                    .or_insert_with(|| (source.mesh.clone(), Vec::new()))
                    .1
                    .push(entity);
            }
            continue;
        }

        // Direct `MeshRenderer` on the scene entity itself (no `MeshSource`).
        if let Some(renderer) = world.get::<MeshRenderer>(entity) {
            let label = world
                .get::<MaterialLabel>(entity)
                .map(|l| l.0.clone())
                .unwrap_or_else(|| crate::outliner::display_name(world, entity));
            record_resolved_material(&mut collector, &renderer.material, &label, &label, entity, None);
            continue;
        }

        // Resolved greybox primitive, if its part carries a textured material.
        if let Some(primitive) = world.get::<ResolvedPrimitive>(entity)
            && let Some(part) = primitive.part
            && let Some(renderer) = world.get::<MeshRenderer>(part)
        {
            let label = world
                .get::<MaterialLabel>(part)
                .map(|l| l.0.clone())
                .unwrap_or_else(|| crate::outliner::display_name(world, entity));
            record_resolved_material(&mut collector, &renderer.material, &label, &label, entity, None);
        }
    }

    // Measure glTF model images for unresolved non-overridden instances.
    for (path, (mesh_name, users)) in unresolved_gltf_users {
        let report = match model_reports.get(&path) {
            Some((_, report)) => Arc::clone(report),
            None => match cache.report(&path) {
                Ok(report) => report,
                Err(_) => continue,
            },
        };
        record_gltf_model_textures(&mut collector, &mut inspector, &path, &mesh_name, &report, &users);
    }

    collector.finish()
}

/// Whether `mat` carries GPU-level runtime textures (`compressed`, `images`, `card_maps`, or a
/// `surface_graph` with compressed/shared/dynamic/asset slots) that supersede disk-file heuristics.
fn material_has_runtime_overrides(mat: &CpuMaterial) -> bool {
    if mat.compressed.is_some() || mat.images.iter().next().is_some() {
        return true;
    }
    if mat.hair.enabled && mat.card_maps.flags() != 0 {
        return true;
    }
    if let Some(graph) = &mat.surface_graph {
        return graph.textures.iter().flatten().any(|tex| {
            tex.compressed.is_some() || tex.shared.is_some() || tex.dynamic.is_some() || tex.asset.is_some()
        });
    }
    false
}

fn material_label_from_source(source: &str) -> String {
    let trimmed = source.trim();
    if let Some(name) = embedded_name(trimmed) {
        return strip_material_suffix(name).to_owned();
    }
    let file = Path::new(trimmed)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(trimmed);
    strip_material_suffix(file).to_owned()
}

fn strip_material_suffix(name: &str) -> &str {
    let lower = name.to_ascii_lowercase();
    for suffix in [".material.ron", ".matgraph.ron", ".matinst.ron"] {
        if lower.ends_with(suffix) {
            return &name[..name.len() - suffix.len()];
        }
    }
    name
}

fn record_resolved_override_with_file_metadata(
    collector: &mut TextureCollector,
    inspector: &mut FileInspector,
    world: &World,
    root: Option<&Path>,
    entity: Entity,
    material_source: &str,
    mat: &Arc<CpuMaterial>,
) {
    let Some((mat_label, slots)) =
        load_authored_override_slots(inspector, world, root, entity, material_source)
    else {
        let mat_label = material_label_from_source(material_source);
        record_resolved_material(collector, mat, material_source, &mat_label, entity, None);
        return;
    };
    let is_graph = mat.surface_graph.is_some();
    let mut slot_files: BTreeMap<&str, SlotFile> = BTreeMap::new();
    for slot_ref in &slots {
        let bound = match slot_ref.graph_slot {
            Some(idx) if is_graph => GRAPH_SLOTS.get(idx).copied(),
            None if !is_graph => Some(slot_ref.slot.as_str()),
            // The file changed kind after the material was loaded from it.
            _ => None,
        };
        if let Some(bound) = bound {
            slot_files.insert(
                bound,
                SlotFile {
                    canonical: canonicalize_or_norm(&slot_ref.resolved_path),
                    source_path: slot_ref.source_path.clone(),
                    slot: slot_ref.slot.clone(),
                },
            );
        }
    }
    record_resolved_material(
        collector,
        mat,
        material_source,
        &mat_label,
        entity,
        Some(&slot_files),
    );
    // A graph loads only when every texture it declares does, so its bound slots are all of it.
    if is_graph {
        return;
    }
    // Authored maps the raster loader did not bind (a KTX2/DDS container, a detail map) are still
    // inspected from disk so they count. Sources packed into a bound texture are already counted.
    for slot_ref in slots {
        let packed = matches!(
            slot_ref.slot.as_str(),
            "thin_film_coverage" | "thin_film_thickness"
        );
        if packed && mat.thin_film_map.is_some() {
            continue;
        }
        record_authored_slot(collector, inspector, &mat_label, slot_ref, entity);
    }
}

/// Records the texture file an authored slot names, measured from its header.
fn record_authored_slot(
    collector: &mut TextureCollector,
    inspector: &mut FileInspector,
    mat_label: &str,
    slot_ref: AuthoredSlotRef,
    entity: Entity,
) {
    let Some(inspected) = inspector.inspect_texture(&slot_ref.resolved_path, slot_ref.srgb) else {
        return;
    };
    collector.record(
        TextureKey::FilePath(canonicalize_or_norm(&slot_ref.resolved_path)),
        TextureSpec {
            model: slot_ref.source_path,
            image: 0,
            slot: format!("{mat_label}/{}", slot_ref.slot),
            width: inspected.width,
            height: inspected.height,
            format: format_name(inspected.format),
            mips: inspected.mips,
            bytes: inspected.bytes,
        },
        entity,
    );
}

/// Bind slots of a `surface_graph` material, in the graph's texture declaration order.
const GRAPH_SLOTS: [&str; 7] = [
    "graph0", "graph1", "graph2", "graph3", "graph4", "graph5", "graph6",
];

struct SlotContext<'a> {
    mat_ptr: usize,
    source_label: &'a str,
    mat_label: &'a str,
    slot_name: &'static str,
    slot_idx: usize,
    entity: Entity,
}

/// Inspects a resolved `Arc<CpuMaterial>` matching `regia_render::frame::materials::ensure_material`
/// slot precedence:
/// - When `surface_graph` is present, only the 7 graph slots (with hair card overrides on 4/5) bind.
/// - Otherwise: `images` > `compressed` > `LabTexture` on base slots 0..4 and packed slots 4..7,
///   with hair `card_maps` replacing slots 4/5 when enabled, plus `thin_film_map`.
fn record_resolved_material(
    collector: &mut TextureCollector,
    mat: &Arc<CpuMaterial>,
    source_label: &str,
    mat_label: &str,
    entity: Entity,
    slot_files: Option<&BTreeMap<&str, SlotFile>>,
) {
    let mat_ptr = Arc::as_ptr(mat) as usize;
    let card_flags = if mat.hair.enabled {
        mat.card_maps.flags()
    } else {
        0
    };

    if let Some(graph) = &mat.surface_graph {
        for (idx, default_slot) in GRAPH_SLOTS.iter().enumerate() {
            let (slot_name, card_tex) = match idx {
                4 if card_flags & regia_render::hair::cards::ALL != 0 => {
                    ("card_strand", mat.card_maps.strand.as_ref())
                }
                5 if card_flags & regia_render::hair::cards::FLOW != 0 => {
                    ("card_flow", mat.card_maps.flow.as_ref())
                }
                _ => (*default_slot, None),
            };
            if let Some(tex) = card_tex.or(graph.textures[idx].as_ref()) {
                let ctx = SlotContext {
                    mat_ptr,
                    source_label,
                    mat_label,
                    slot_name,
                    slot_idx: idx,
                    entity,
                };
                record_graph_texture(collector, tex, &ctx, slot_files);
            }
        }
        return;
    }

    struct BaseSlot<'a> {
        idx: usize,
        name: &'static str,
        srgb: bool,
        image: Option<&'a MaterialImage>,
        compressed: Option<&'a CompressedTexture>,
        rgba: Option<&'a LabTexture>,
    }

    // Standard material base slots 0..4.
    let base_slots = [
        BaseSlot {
            idx: 0,
            name: "base_color",
            srgb: true,
            image: mat.images.albedo.as_ref(),
            compressed: mat.compressed.as_ref().and_then(|c| c.albedo.as_ref()),
            rgba: mat.albedo.as_ref(),
        },
        BaseSlot {
            idx: 1,
            name: "normal",
            srgb: false,
            image: mat.images.normal.as_ref(),
            compressed: mat.compressed.as_ref().and_then(|c| c.normal.as_ref()),
            rgba: mat.normal_map.as_ref(),
        },
        BaseSlot {
            idx: 2,
            name: "orm",
            srgb: false,
            image: mat.images.occlusion.as_ref(),
            compressed: mat.compressed.as_ref().and_then(|c| c.occlusion.as_ref()),
            rgba: mat.occlusion_map.as_ref(),
        },
        BaseSlot {
            idx: 3,
            name: "emissive",
            srgb: true,
            image: mat.images.emissive.as_ref(),
            compressed: mat.compressed.as_ref().and_then(|c| c.emissive.as_ref()),
            rgba: mat.emissive_map.as_ref(),
        },
    ];

    let compressed_maps_ptr = mat.compressed.as_ref().map(|c| Arc::as_ptr(c) as usize);

    for slot in base_slots {
        let ctx = SlotContext {
            mat_ptr,
            source_label,
            mat_label,
            slot_name: slot.name,
            slot_idx: slot.idx,
            entity,
        };
        if let Some(image) = slot.image {
            record_material_image(collector, image, &ctx);
            continue;
        }
        if let (Some(ct), Some(maps_ptr)) = (slot.compressed, compressed_maps_ptr) {
            record_compressed_texture(
                collector,
                TextureKey::CompressedMapsSlot(maps_ptr, slot.idx),
                ct,
                &ctx,
            );
            continue;
        }
        if let Some(tex) = slot.rgba {
            record_lab_texture(collector, tex, slot.srgb, &ctx, slot_files);
        }
    }

    // Slot 4: hair card_strand (if active) or packed detail (detail_albedo + detail_roughness).
    if card_flags & regia_render::hair::cards::ALL != 0 {
        if let Some(strand) = mat.card_maps.strand.as_ref() {
            let ctx = SlotContext {
                mat_ptr,
                source_label,
                mat_label,
                slot_name: "card_strand",
                slot_idx: 4,
                entity,
            };
            record_graph_texture(collector, strand, &ctx, None);
        }
    } else {
        let ctx = SlotContext {
            mat_ptr,
            source_label,
            mat_label,
            slot_name: "detail",
            slot_idx: 4,
            entity,
        };
        record_packed_slot(
            collector,
            mat.images.detail.as_ref(),
            mat.compressed.as_ref().and_then(|c| c.detail.as_ref()),
            mat.detail_albedo.as_ref().or(mat.detail_roughness.as_ref()),
            &ctx,
        );
    }

    // Slot 5: hair card_flow (if active) or packed detail_normal (detail_normal + detail_mask).
    if card_flags & regia_render::hair::cards::FLOW != 0 {
        if let Some(flow) = mat.card_maps.flow.as_ref() {
            let ctx = SlotContext {
                mat_ptr,
                source_label,
                mat_label,
                slot_name: "card_flow",
                slot_idx: 5,
                entity,
            };
            record_graph_texture(collector, flow, &ctx, None);
        }
    } else {
        let ctx = SlotContext {
            mat_ptr,
            source_label,
            mat_label,
            slot_name: "detail_normal",
            slot_idx: 5,
            entity,
        };
        record_packed_slot(
            collector,
            mat.images.detail_normal.as_ref(),
            mat.compressed.as_ref().and_then(|c| c.detail_normal.as_ref()),
            mat.detail_normal.as_ref().or(mat.detail_mask.as_ref()),
            &ctx,
        );
    }

    // Slot 6: packed aux (height_map + curvature_map).
    let aux_ctx = SlotContext {
        mat_ptr,
        source_label,
        mat_label,
        slot_name: "aux",
        slot_idx: 6,
        entity,
    };
    record_packed_slot(
        collector,
        mat.images.aux.as_ref(),
        mat.compressed.as_ref().and_then(|c| c.aux.as_ref()),
        mat.height_map.as_ref().or(mat.curvature_map.as_ref()),
        &aux_ctx,
    );

    // Slot 7: thin-film coverage/thickness map.
    if let Some(tex) = mat.thin_film_map.as_ref() {
        let ctx = SlotContext {
            mat_ptr,
            source_label,
            mat_label,
            slot_name: "thin_film",
            slot_idx: 7,
            entity,
        };
        record_lab_texture(collector, tex, false, &ctx, slot_files);
    }
}

fn record_packed_slot(
    collector: &mut TextureCollector,
    image_override: Option<&MaterialImage>,
    compressed: Option<&Arc<CompressedTexture>>,
    rgba_primary: Option<&LabTexture>,
    ctx: &SlotContext<'_>,
) {
    if let Some(image) = image_override {
        record_material_image(collector, image, ctx);
        return;
    }
    if let Some(ct) = compressed {
        record_compressed_texture(
            collector,
            TextureKey::CompressedArc(Arc::as_ptr(ct) as usize, false),
            ct,
            ctx,
        );
        return;
    }
    if let Some(tex) = rgba_primary {
        if tex.width == 0 || tex.height == 0 {
            return;
        }
        let (width, height) = (tex.width, tex.height);
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mips = full_mip_count(width, height);
        let bytes = gpu_texture_bytes(format, width, height, mips);
        collector.record(
            TextureKey::MaterialSlot(ctx.mat_ptr, ctx.slot_name),
            TextureSpec {
                model: ctx.source_label.to_owned(),
                image: ctx.slot_idx,
                slot: format!("{}/{}", ctx.mat_label, ctx.slot_name),
                width,
                height,
                format: format_name(format),
                mips,
                bytes,
            },
            ctx.entity,
        );
    }
}

fn record_graph_texture(
    collector: &mut TextureCollector,
    tex: &GraphTexture,
    ctx: &SlotContext<'_>,
    slot_files: Option<&BTreeMap<&str, SlotFile>>,
) {
    if let Some(asset) = &tex.asset {
        // Counted asset texture (`AssetImage` carries only its id/serial without CPU pixel bytes;
        // dimensions are owned by the GPU upload table). Record only if we have a fallback size.
        if tex.image.width > 0 && tex.image.height > 0 {
            let format = if tex.srgb {
                wgpu::TextureFormat::Rgba8UnormSrgb
            } else {
                wgpu::TextureFormat::Rgba8Unorm
            };
            let mips = full_mip_count(tex.image.width, tex.image.height);
            let bytes = gpu_texture_bytes(format, tex.image.width, tex.image.height, mips);
            collector.record(
                TextureKey::AssetImage(asset.id()),
                TextureSpec {
                    model: ctx.source_label.to_owned(),
                    image: ctx.slot_idx,
                    slot: format!("{}/{}", ctx.mat_label, ctx.slot_name),
                    width: tex.image.width,
                    height: tex.image.height,
                    format: format_name(format),
                    mips,
                    bytes,
                },
                ctx.entity,
            );
        }
        return;
    }
    if let Some(dynamic) = &tex.dynamic {
        record_dynamic_texture(collector, dynamic, ctx);
        return;
    }
    if let Some(shared) = &tex.shared {
        record_shared_image(collector, shared, ctx);
        return;
    }
    if let Some(ct) = &tex.compressed {
        record_compressed_texture(
            collector,
            TextureKey::CompressedArc(Arc::as_ptr(ct) as usize, tex.srgb),
            ct,
            ctx,
        );
        return;
    }
    if tex.image.width > 0 && tex.image.height > 0 && rgba_buffer_complete(&tex.image) {
        record_lab_texture(collector, &tex.image, tex.srgb, ctx, slot_files);
    }
}

fn record_material_image(collector: &mut TextureCollector, image: &MaterialImage, ctx: &SlotContext<'_>) {
    match image {
        MaterialImage::Dynamic(dynamic) => record_dynamic_texture(collector, dynamic, ctx),
        MaterialImage::Shared(shared) => record_shared_image(collector, shared, ctx),
        MaterialImage::Asset(_) => {
            // Counted `AssetImage` uploads live on `AssetTextureUploads`; no dimensions on the handle.
        }
    }
}

fn record_shared_image(collector: &mut TextureCollector, shared: &SharedImage, ctx: &SlotContext<'_>) {
    let key = TextureKey::SharedImage(shared.identity(), shared.generation(), shared.is_srgb());
    if let Some(ct) = shared.compressed() {
        record_compressed_texture(collector, key, &ct, ctx);
        return;
    }
    let (width, height) = shared.size();
    if width == 0 || height == 0 {
        return;
    }
    let format = if shared.is_srgb() {
        wgpu::TextureFormat::Rgba8UnormSrgb
    } else {
        wgpu::TextureFormat::Rgba8Unorm
    };
    let mips = full_mip_count(width, height);
    let bytes = gpu_texture_bytes(format, width, height, mips);
    collector.record(
        key,
        TextureSpec {
            model: ctx.source_label.to_owned(),
            image: ctx.slot_idx,
            slot: format!("{}/{}", ctx.mat_label, ctx.slot_name),
            width,
            height,
            format: format_name(format),
            mips,
            bytes,
        },
        ctx.entity,
    );
}

fn record_dynamic_texture(collector: &mut TextureCollector, dynamic: &DynamicTexture, ctx: &SlotContext<'_>) {
    let (width, height) = dynamic.size();
    if width == 0 || height == 0 {
        return;
    }
    // `DynamicTexture::upload_new` creates a single-mip RGBA8 texture (`mip_level_count: 1`).
    let format = if dynamic.is_srgb() {
        wgpu::TextureFormat::Rgba8UnormSrgb
    } else {
        wgpu::TextureFormat::Rgba8Unorm
    };
    let mips = 1;
    let bytes = gpu_texture_bytes(format, width, height, mips);
    collector.record(
        TextureKey::DynamicTexture(dynamic.identity(), dynamic.generation()),
        TextureSpec {
            model: ctx.source_label.to_owned(),
            image: ctx.slot_idx,
            slot: format!("{}/{}", ctx.mat_label, ctx.slot_name),
            width,
            height,
            format: format_name(format),
            mips,
            bytes,
        },
        ctx.entity,
    );
}

fn record_compressed_texture(
    collector: &mut TextureCollector,
    key: TextureKey,
    ct: &CompressedTexture,
    ctx: &SlotContext<'_>,
) {
    if ct.width == 0 || ct.height == 0 || ct.levels.is_empty() {
        return;
    }
    let mips = (ct.levels.len() as u32)
        .max(1)
        .min(full_mip_count(ct.width, ct.height));
    let bytes = gpu_texture_bytes(ct.format, ct.width, ct.height, mips);
    collector.record(
        key,
        TextureSpec {
            model: ctx.source_label.to_owned(),
            image: ctx.slot_idx,
            slot: format!("{}/{}", ctx.mat_label, ctx.slot_name),
            width: ct.width,
            height: ct.height,
            format: format_name(ct.format),
            mips,
            bytes,
        },
        ctx.entity,
    );
}

fn rgba_buffer_complete(tex: &LabTexture) -> bool {
    u64::from(tex.width)
        .checked_mul(u64::from(tex.height))
        .and_then(|px| px.checked_mul(4))
        .is_some_and(|need| tex.rgba.len() as u64 >= need)
}

fn record_lab_texture(
    collector: &mut TextureCollector,
    tex: &LabTexture,
    srgb: bool,
    ctx: &SlotContext<'_>,
    slot_files: Option<&BTreeMap<&str, SlotFile>>,
) {
    if tex.width == 0 || tex.height == 0 {
        return;
    }
    let format = if srgb {
        wgpu::TextureFormat::Rgba8UnormSrgb
    } else {
        wgpu::TextureFormat::Rgba8Unorm
    };
    // `upload_material_texture` builds a full mip chain when the RGBA8 level 0 is complete, and
    // falls back to a 1-mip upload otherwise.
    let mips = if rgba_buffer_complete(tex) {
        full_mip_count(tex.width, tex.height)
    } else {
        1
    };
    let bytes = gpu_texture_bytes(format, tex.width, tex.height, mips);
    let (key, model, image, slot) = match slot_files.and_then(|files| files.get(ctx.slot_name)) {
        Some(file) => (
            TextureKey::FilePath(file.canonical.clone()),
            file.source_path.clone(),
            0,
            file.slot.as_str(),
        ),
        None => (
            TextureKey::MaterialSlot(ctx.mat_ptr, ctx.slot_name),
            ctx.source_label.to_owned(),
            ctx.slot_idx,
            ctx.slot_name,
        ),
    };
    collector.record(
        key,
        TextureSpec {
            model,
            image,
            slot: format!("{}/{slot}", ctx.mat_label),
            width: tex.width,
            height: tex.height,
            format: format_name(format),
            mips,
            bytes,
        },
        ctx.entity,
    );
}

// ---- scene-assigned material files & embedded materials ----------------------------------------

fn record_material_override(
    collector: &mut TextureCollector,
    inspector: &mut FileInspector,
    world: &World,
    root: Option<&Path>,
    entity: Entity,
    material_source: &str,
) {
    let Some((mat_label, slots)) =
        load_authored_override_slots(inspector, world, root, entity, material_source)
    else {
        return;
    };
    for slot_ref in slots {
        record_authored_slot(collector, inspector, &mat_label, slot_ref, entity);
    }
}

fn load_authored_override_slots(
    inspector: &mut FileInspector,
    world: &World,
    root: Option<&Path>,
    entity: Entity,
    material_source: &str,
) -> Option<(String, Vec<AuthoredSlotRef>)> {
    if let Some(name) = embedded_name(material_source) {
        if !name.to_ascii_lowercase().ends_with(".material.ron") {
            return None;
        }
        let text = embedded_text(world, entity, material_source)?;
        let asset = MaterialAssetRon::from_ron(text.as_bytes()).ok()?;
        let label = asset
            .name
            .clone()
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| strip_material_suffix(name).to_owned());
        let slots = collect_material_ron_slots(&asset, root, None);
        return Some((label, slots));
    }
    let path = resolve_asset_path(root, material_source);
    inspector.inspect_material_file(root, &path)
}

fn parse_material_file_slots(root: Option<&Path>, path: &Path) -> Option<(String, Vec<AuthoredSlotRef>)> {
    let name = path.to_string_lossy();
    let lower = name.to_ascii_lowercase();
    let bytes = std::fs::read(path).ok()?;
    let fallback_label = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(strip_material_suffix)
        .unwrap_or("material")
        .to_owned();

    if lower.ends_with(".material.ron") {
        let asset = MaterialAssetRon::from_ron(&bytes).ok()?;
        let label = asset
            .name
            .clone()
            .filter(|n| !n.is_empty())
            .unwrap_or(fallback_label);
        let slots = collect_material_ron_slots(&asset, root, Some(path));
        return Some((label, slots));
    }

    let text = String::from_utf8(bytes).ok()?;
    if lower.ends_with(".matgraph.ron") {
        let graph = regia_matgraph::MaterialGraph::from_ron(&text).ok()?;
        let label = if graph.name.is_empty() {
            fallback_label
        } else {
            graph.name.clone()
        };
        let slots = graph
            .textures
            .iter()
            .enumerate()
            .filter(|(_, decl)| !decl.path.is_empty())
            .map(|(idx, decl)| AuthoredSlotRef {
                slot: decl.name.clone(),
                source_path: decl.path.clone(),
                resolved_path: resolve_relative(root, path, &decl.path),
                srgb: matches!(decl.color_space, regia_matgraph::ColorSpace::Srgb),
                graph_slot: Some(idx),
            })
            .collect();
        return Some((label, slots));
    }

    if lower.ends_with(".matinst.ron") {
        let instance = regia_matgraph::MaterialInstance::from_ron(&text).ok()?;
        let resolved = resolve_matinst_chain(root, path, instance)?;
        let slots = resolved
            .graph
            .textures
            .iter()
            .enumerate()
            .filter_map(|(idx, decl)| {
                let (source, base_file) = match resolved.overrides.get(&decl.name) {
                    Some((overridden, from_inst)) => (overridden.as_str(), from_inst.as_path()),
                    None => (decl.path.as_str(), resolved.graph_path.as_path()),
                };
                if source.is_empty() {
                    return None;
                }
                let candidate = resolve_relative(root, base_file, source);
                let resolved_path = if candidate.exists() {
                    candidate
                } else {
                    resolve_relative(root, path, source)
                };
                Some(AuthoredSlotRef {
                    slot: decl.name.clone(),
                    source_path: source.to_owned(),
                    resolved_path,
                    srgb: matches!(decl.color_space, regia_matgraph::ColorSpace::Srgb),
                    graph_slot: Some(idx),
                })
            })
            .collect();
        return Some((fallback_label, slots));
    }

    None
}

struct ResolvedMatInst {
    graph: regia_matgraph::MaterialGraph,
    graph_path: PathBuf,
    overrides: BTreeMap<String, (String, PathBuf)>,
}

/// Resolves a `.matinst.ron` parent chain (up to 8 hops, refusing cycles) to its base
/// `.matgraph.ron` and the merged texture overrides (child wins over parent).
fn resolve_matinst_chain(
    root: Option<&Path>,
    inst_path: &Path,
    first: regia_matgraph::MaterialInstance,
) -> Option<ResolvedMatInst> {
    let mut visited: BTreeSet<PathBuf> = BTreeSet::new();
    visited.insert(canonicalize_or_norm(inst_path));
    let mut overrides: BTreeMap<String, (String, PathBuf)> = first
        .textures
        .into_iter()
        .map(|(k, v)| (k, (v, inst_path.to_path_buf())))
        .collect();
    let mut current_path = inst_path.to_path_buf();
    let mut next_parent = first.parent;
    for _ in 0..8 {
        let parent_path = resolve_relative(root, &current_path, &next_parent);
        let canonical_parent = canonicalize_or_norm(&parent_path);
        if !visited.insert(canonical_parent) {
            return None;
        }
        let parent_text = std::fs::read_to_string(&parent_path).ok()?;
        let parent_lower = parent_path.to_string_lossy().to_ascii_lowercase();
        if parent_lower.ends_with(".matinst.ron") {
            let parent_inst = regia_matgraph::MaterialInstance::from_ron(&parent_text).ok()?;
            for (k, v) in parent_inst.textures {
                overrides.entry(k).or_insert((v, parent_path.clone()));
            }
            current_path = parent_path;
            next_parent = parent_inst.parent;
        } else {
            let graph = regia_matgraph::MaterialGraph::from_ron(&parent_text).ok()?;
            return Some(ResolvedMatInst {
                graph,
                graph_path: parent_path,
                overrides,
            });
        }
    }
    None
}

fn collect_material_ron_slots(
    asset: &MaterialAssetRon,
    root: Option<&Path>,
    from_file: Option<&Path>,
) -> Vec<AuthoredSlotRef> {
    let mut out = Vec::new();
    let mut push = |slot: String, tex: &Option<TextureSlot>, srgb: bool| {
        let Some(TextureSlot::Path(path)) = tex else {
            return;
        };
        if path.is_empty() {
            return;
        }
        let resolved_path = match from_file {
            Some(file) => resolve_relative(root, file, path),
            None => resolve_asset_path(root, path),
        };
        out.push(AuthoredSlotRef {
            slot,
            source_path: path.clone(),
            resolved_path,
            srgb,
            graph_slot: None,
        });
    };

    push("base_color".to_owned(), &asset.base.base_color_map, true);
    push("normal".to_owned(), &asset.base.normal_map, false);
    push("orm".to_owned(), &asset.base.orm_map, false);
    push("emissive".to_owned(), &asset.base.emissive_map, true);

    if let Some(hs) = &asset.hard_surface {
        if let Some(detail) = &hs.detail {
            push("detail_albedo".to_owned(), &detail.albedo, false);
            push("detail_normal".to_owned(), &detail.normal, false);
            push("detail_roughness".to_owned(), &detail.roughness, false);
            push("detail_mask".to_owned(), &detail.mask, false);
        }
        if let Some(parallax) = &hs.parallax {
            push("height".to_owned(), &parallax.height_map, false);
        }
        if let Some(wear) = &hs.edge_wear {
            push("curvature".to_owned(), &wear.curvature_map, false);
        }
    }
    if let Some(film) = &asset.thin_film {
        push("thin_film_coverage".to_owned(), &film.factor_map, false);
        push("thin_film_thickness".to_owned(), &film.thickness_map, false);
    }
    if let Some(spec) = &asset.specular {
        push("specular_factor".to_owned(), &spec.factor_map, false);
        push("specular_color".to_owned(), &spec.color_map, true);
    }
    if let Some(sheen) = &asset.sheen {
        push("sheen_color".to_owned(), &sheen.color_map, true);
        push("sheen_roughness".to_owned(), &sheen.roughness_map, false);
    }
    for layer in &asset.layers {
        let mask_slot = Some(layer.mask.clone());
        push(format!("layer_{}_mask", layer.name), &mask_slot, false);
        push(format!("layer_{}_normal", layer.name), &layer.normal_map, false);
    }
    out
}

// ---- glTF model-file textures (for unresolved non-overridden instances) ------------------------

fn record_gltf_model_textures(
    collector: &mut TextureCollector,
    inspector: &mut FileInspector,
    model_path: &Path,
    mesh_name: &str,
    report: &ModelReport,
    users: &[Entity],
) {
    struct GltfImageUse {
        size: (u32, u32),
        slots: BTreeSet<String>,
        srgb: bool,
    }

    // Group used maps by glTF image index.
    let mut images: BTreeMap<usize, GltfImageUse> = BTreeMap::new();
    for map in report.maps.iter().filter(|m| m.used) {
        let Some(image) = map.image else {
            continue;
        };
        let is_srgb = matches!(map.slot, MapSlot::BaseColor | MapSlot::Emissive);
        let entry = images.entry(image).or_insert_with(|| GltfImageUse {
            size: map.size.unwrap_or((0, 0)),
            slots: BTreeSet::new(),
            srgb: false,
        });
        if entry.size == (0, 0)
            && let Some(size) = map.size
        {
            entry.size = size;
        }
        entry
            .slots
            .insert(format!("{}/{}", map.material, map.slot.name()));
        entry.srgb |= is_srgb;
    }

    let external_uris = inspector.gltf_external_uris(model_path).to_vec();
    let canonical_model = canonicalize_or_norm(model_path);

    for (
        image_idx,
        GltfImageUse {
            size: (width, height),
            slots,
            srgb: is_srgb,
        },
    ) in images
    {
        let external = external_uris.get(image_idx).and_then(|opt| opt.as_ref());
        if let Some(ext_path) = external
            && let Some(inspected) = inspector.inspect_texture(ext_path, is_srgb)
        {
            let canonical_ext = canonicalize_or_norm(ext_path);
            for slot in slots {
                collector.record_many(
                    TextureKey::FilePath(canonical_ext.clone()),
                    TextureSpec {
                        model: mesh_name.to_owned(),
                        image: image_idx,
                        slot,
                        width: inspected.width,
                        height: inspected.height,
                        format: format_name(inspected.format),
                        mips: inspected.mips,
                        bytes: inspected.bytes,
                    },
                    users,
                );
            }
            continue;
        }

        if width == 0 || height == 0 {
            continue;
        }
        let format = if is_srgb {
            wgpu::TextureFormat::Rgba8UnormSrgb
        } else {
            wgpu::TextureFormat::Rgba8Unorm
        };
        let mips = full_mip_count(width, height);
        let bytes = gpu_texture_bytes(format, width, height, mips);
        for slot in slots {
            collector.record_many(
                TextureKey::GltfImage(canonical_model.clone(), image_idx),
                TextureSpec {
                    model: mesh_name.to_owned(),
                    image: image_idx,
                    slot,
                    width,
                    height,
                    format: format_name(format),
                    mips,
                    bytes,
                },
                users,
            );
        }
    }
}

/// Reads relative in-directory external image URIs from a glTF document header without decoding
/// image payloads. Embedded buffer views and unsafe/data URIs yield `None`.
fn read_gltf_external_image_paths(model_path: &Path) -> Vec<Option<PathBuf>> {
    let Ok(bytes) = std::fs::read(model_path) else {
        return Vec::new();
    };
    let Ok(gltf) = regia_asset_pipeline::parse_gltf_document(&bytes) else {
        return Vec::new();
    };
    let dir = model_path.parent().unwrap_or(Path::new(""));
    gltf.document
        .images()
        .map(|img| match img.source() {
            gltf::image::Source::Uri { uri, .. } => {
                let rel = Path::new(uri);
                let inside = !uri.contains(':')
                    && rel
                        .components()
                        .all(|component| matches!(component, Component::Normal(_)));
                inside.then(|| dir.join(rel))
            }
            gltf::image::Source::View { .. } => None,
        })
        .collect()
}

// ---- texture container & raster header inspection ----------------------------------------------

/// Reads GPU dimensions, format, mip count and byte size from a texture file without decoding
/// uncompressed image pixels.
fn inspect_texture_file(path: &Path, srgb_hint: bool) -> Option<InspectedTexture> {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    match ext.as_str() {
        "ktx2" => inspect_ktx2_file(path),
        "dds" => inspect_dds_file(path, srgb_hint),
        "hdr" | "exr" => inspect_hdr_file(path),
        _ => inspect_raster_file(path, srgb_hint),
    }
}

fn inspect_ktx2_file(path: &Path) -> Option<InspectedTexture> {
    let bytes = std::fs::read(path).ok()?;
    if regia_asset::hostile_ktx2_dfd(&bytes).is_some() {
        return None;
    }
    match CompressedTexture::from_ktx2(&bytes) {
        Ok(ct) => {
            let mips = (ct.levels.len() as u32)
                .max(1)
                .min(full_mip_count(ct.width, ct.height));
            let gpu_bytes = gpu_texture_bytes(ct.format, ct.width, ct.height, mips);
            Some(InspectedTexture {
                width: ct.width,
                height: ct.height,
                format: ct.format,
                mips,
                bytes: gpu_bytes,
            })
        }
        Err(CompressedTextureError::Format(_)) => inspect_ktx2_header(&bytes),
        Err(CompressedTextureError::Ktx2(_) | CompressedTextureError::Truncated(_)) => None,
    }
}

/// Parses an uncompressed, BC2/BC6H or layered KTX2 file header and level index per the Khronos
/// KTX 2.0 specification (80-byte header + 24-byte level index entries).
fn inspect_ktx2_header(bytes: &[u8]) -> Option<InspectedTexture> {
    const KTX2_MAGIC: [u8; 12] = [
        0xAB, 0x4B, 0x54, 0x58, 0x20, 0x32, 0x30, 0xBB, 0x0D, 0x0A, 0x1A, 0x0A,
    ];
    const MAX_EDGE: u32 = 32_768;
    if bytes.len() < 80 || bytes.get(..12) != Some(&KTX2_MAGIC) {
        return None;
    }
    let u32_at = |offset: usize| -> Option<u32> {
        Some(u32::from_le_bytes(
            bytes.get(offset..offset + 4)?.try_into().ok()?,
        ))
    };
    let u64_at = |offset: usize| -> Option<u64> {
        Some(u64::from_le_bytes(
            bytes.get(offset..offset + 8)?.try_into().ok()?,
        ))
    };
    let vk_format = u32_at(12)?;
    let width = u32_at(20)?;
    let height = u32_at(24)?;
    let depth = u32_at(28)?;
    let layers = u32_at(32)?.max(1);
    let faces = u32_at(36)?.max(1);
    let level_count = u32_at(40)?.max(1);
    let supercompression = u32_at(44)?;

    if width == 0
        || height == 0
        || width > MAX_EDGE
        || height > MAX_EDGE
        || depth > 1
        || supercompression != 0
    {
        return None;
    }
    let max_mips = full_mip_count(width, height);
    if level_count > max_mips {
        return None;
    }
    let format = wgpu_format_from_vk(vk_format)?;
    let (bw, bh) = format.block_dimensions();
    let block = u64::from(format.block_copy_size(None)?);
    let slices = u64::from(layers).checked_mul(u64::from(faces))?;

    // Verify every level index entry fits in the file and meets its block-aligned byte size.
    let index_end = 80usize.checked_add((level_count as usize).checked_mul(24)?)?;
    if bytes.len() < index_end {
        return None;
    }
    let mut total_bytes = 0u64;
    for level in 0..level_count {
        let entry = 80 + (level as usize) * 24;
        let offset = u64_at(entry)?;
        let byte_len = u64_at(entry + 8)?;
        let end = offset.checked_add(byte_len)?;
        if end > bytes.len() as u64 {
            return None;
        }
        let w = width.checked_shr(level).unwrap_or(0).max(1);
        let h = height.checked_shr(level).unwrap_or(0).max(1);
        let need = u64::from(w.div_ceil(bw))
            .checked_mul(u64::from(h.div_ceil(bh)))?
            .checked_mul(block)?
            .checked_mul(slices)?;
        if byte_len < need {
            return None;
        }
        total_bytes = total_bytes.checked_add(need)?;
    }

    Some(InspectedTexture {
        width,
        height,
        format,
        mips: level_count,
        bytes: total_bytes,
    })
}

/// Maps Khronos Vulkan `VkFormat` numeric values to `wgpu::TextureFormat`.
fn wgpu_format_from_vk(vk: u32) -> Option<wgpu::TextureFormat> {
    use wgpu::{AstcBlock as B, AstcChannel as C, TextureFormat as W};
    let astc = |block, srgb: bool| W::Astc {
        block,
        channel: if srgb { C::UnormSrgb } else { C::Unorm },
    };
    Some(match vk {
        9 => W::R8Unorm,
        16 => W::Rg8Unorm,
        37 => W::Rgba8Unorm,
        43 => W::Rgba8UnormSrgb,
        44 => W::Bgra8Unorm,
        50 => W::Bgra8UnormSrgb,
        76 => W::R16Float,
        83 => W::Rg16Float,
        97 => W::Rgba16Float,
        100 => W::R32Float,
        103 => W::Rg32Float,
        109 => W::Rgba32Float,
        131 | 133 => W::Bc1RgbaUnorm,
        132 | 134 => W::Bc1RgbaUnormSrgb,
        135 => W::Bc2RgbaUnorm,
        136 => W::Bc2RgbaUnormSrgb,
        137 => W::Bc3RgbaUnorm,
        138 => W::Bc3RgbaUnormSrgb,
        139 => W::Bc4RUnorm,
        140 => W::Bc4RSnorm,
        141 => W::Bc5RgUnorm,
        142 => W::Bc5RgSnorm,
        143 => W::Bc6hRgbUfloat,
        144 => W::Bc6hRgbFloat,
        145 => W::Bc7RgbaUnorm,
        146 => W::Bc7RgbaUnormSrgb,
        147 => W::Etc2Rgb8Unorm,
        148 => W::Etc2Rgb8UnormSrgb,
        149 => W::Etc2Rgb8A1Unorm,
        150 => W::Etc2Rgb8A1UnormSrgb,
        151 => W::Etc2Rgba8Unorm,
        152 => W::Etc2Rgba8UnormSrgb,
        153 => W::EacR11Unorm,
        154 => W::EacR11Snorm,
        155 => W::EacRg11Unorm,
        156 => W::EacRg11Snorm,
        157 => astc(B::B4x4, false),
        158 => astc(B::B4x4, true),
        159 => astc(B::B5x4, false),
        160 => astc(B::B5x4, true),
        161 => astc(B::B5x5, false),
        162 => astc(B::B5x5, true),
        163 => astc(B::B6x5, false),
        164 => astc(B::B6x5, true),
        165 => astc(B::B6x6, false),
        166 => astc(B::B6x6, true),
        167 => astc(B::B8x5, false),
        168 => astc(B::B8x5, true),
        169 => astc(B::B8x6, false),
        170 => astc(B::B8x6, true),
        171 => astc(B::B8x8, false),
        172 => astc(B::B8x8, true),
        173 => astc(B::B10x5, false),
        174 => astc(B::B10x5, true),
        175 => astc(B::B10x6, false),
        176 => astc(B::B10x6, true),
        177 => astc(B::B10x8, false),
        178 => astc(B::B10x8, true),
        179 => astc(B::B10x10, false),
        180 => astc(B::B10x10, true),
        181 => astc(B::B12x10, false),
        182 => astc(B::B12x10, true),
        183 => astc(B::B12x12, false),
        184 => astc(B::B12x12, true),
        _ => return None,
    })
}

fn inspect_dds_file(path: &Path, srgb_hint: bool) -> Option<InspectedTexture> {
    let bytes = std::fs::read(path).ok()?;
    let dds = parse_dds(&bytes).ok()?;
    let srgb = dds.srgb.unwrap_or(srgb_hint);
    let format = match (dds.format, srgb) {
        (DdsFormat::Bc1, true) => wgpu::TextureFormat::Bc1RgbaUnormSrgb,
        (DdsFormat::Bc1, false) => wgpu::TextureFormat::Bc1RgbaUnorm,
        (DdsFormat::Bc2, true) => wgpu::TextureFormat::Bc2RgbaUnormSrgb,
        (DdsFormat::Bc2, false) => wgpu::TextureFormat::Bc2RgbaUnorm,
        (DdsFormat::Bc3, true) => wgpu::TextureFormat::Bc3RgbaUnormSrgb,
        (DdsFormat::Bc3, false) => wgpu::TextureFormat::Bc3RgbaUnorm,
        (DdsFormat::Bc4, _) => wgpu::TextureFormat::Bc4RUnorm,
        (DdsFormat::Bc4Snorm, _) => wgpu::TextureFormat::Bc4RSnorm,
        (DdsFormat::Bc5, _) => wgpu::TextureFormat::Bc5RgUnorm,
        (DdsFormat::Bc5Snorm, _) => wgpu::TextureFormat::Bc5RgSnorm,
        (DdsFormat::Bc6hUf16, _) => wgpu::TextureFormat::Bc6hRgbUfloat,
        (DdsFormat::Bc6hSf16, _) => wgpu::TextureFormat::Bc6hRgbFloat,
        (DdsFormat::Bc7, true) => wgpu::TextureFormat::Bc7RgbaUnormSrgb,
        (DdsFormat::Bc7, false) => wgpu::TextureFormat::Bc7RgbaUnorm,
        (DdsFormat::Rgba8, true) => wgpu::TextureFormat::Rgba8UnormSrgb,
        (DdsFormat::Rgba8, false) => wgpu::TextureFormat::Rgba8Unorm,
    };
    let mips = (dds.levels.len() as u32)
        .max(1)
        .min(full_mip_count(dds.width, dds.height));
    let slices = u64::from(dds.layers.max(1)).checked_mul(u64::from(dds.faces.max(1)))?;
    let gpu_bytes = gpu_texture_bytes(format, dds.width, dds.height, mips).checked_mul(slices)?;
    Some(InspectedTexture {
        width: dds.width,
        height: dds.height,
        format,
        mips,
        bytes: gpu_bytes,
    })
}

fn inspect_hdr_file(path: &Path) -> Option<InspectedTexture> {
    let (width, height) = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let format = wgpu::TextureFormat::Rgba16Float;
    let mips = full_mip_count(width, height);
    let bytes = gpu_texture_bytes(format, width, height, mips);
    Some(InspectedTexture {
        width,
        height,
        format,
        mips,
        bytes,
    })
}

fn inspect_raster_file(path: &Path, srgb_hint: bool) -> Option<InspectedTexture> {
    let (width, height) = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .into_dimensions()
        .ok()?;
    if width == 0 || height == 0 {
        return None;
    }
    let format = if srgb_hint {
        wgpu::TextureFormat::Rgba8UnormSrgb
    } else {
        wgpu::TextureFormat::Rgba8Unorm
    };
    let mips = full_mip_count(width, height);
    let bytes = gpu_texture_bytes(format, width, height, mips);
    Some(InspectedTexture {
        width,
        height,
        format,
        mips,
        bytes,
    })
}
