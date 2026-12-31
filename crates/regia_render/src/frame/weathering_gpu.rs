// SPDX-License-Identifier: MPL-2.0
//! GPU side of the runtime weathering ([`crate::weathering`], ADR-16670): the `WEATHERING` variant
//! of the forward shader and its group 3 (a uniform block, the weathering mask and the bent-normal
//! map).
//!
//! Only draws of a material with one of the two maps touch any of this. Every other draw keeps its
//! pipelines, bind groups and material block. A weathered draw takes the CPU colour loop (never the
//! GPU-driven batches or the visibility buffer), as a filmed draw does; its depth prepass and
//! shadows stay as they were. Group 3 bindings 19-21 do not collide with the refraction (0-2, 7, 8),
//! glass (3-6), mask-decal (9-11), lightmap (12-16) or film (17, 18) bindings declared in the same
//! shader file.
//!
//! The material's entry owns the maps and the block of its default scalars. An entity with its own
//! scalars ([`crate::Weathering`]) has a block and a bind group over the same maps, created once.

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use naga_oil::compose::ShaderDefValue;

use super::{
    Draw, FrameRenderer, GlassPipelineTarget, LabMaterial, PipelineKey, RenderError,
    lab_color_pipeline_entry, make_buffer, shader_module, storage_uniform, tex_entry,
};
use crate::RenderDevice;
use crate::pipeline_warm::DeferredPipeline;
use crate::weathering::{
    WEATHERING_BLOCK_BYTES, Weathering, WeatheringBlock, WeatheringInstance, WeatheringStats,
};

/// Group 3 binding of the weathering block (`weathering`).
const BLOCK_BINDING: u32 = 19;
/// Group 3 binding of the weathering mask (`weathering_mask`).
const MASK_BINDING: u32 = 20;
/// Group 3 binding of the bent-normal map (`bent_normal_map`).
const BENT_BINDING: u32 = 21;

/// The `WEATHERING` forward variants of one target configuration.
#[derive(Clone)]
pub(super) struct WeatherSet {
    /// Opaque and alpha-tested colour (`fs_main`, depth equal to the prepass).
    opaque: DeferredPipeline<wgpu::RenderPipeline>,
    /// Alpha-blended colour.
    blend: DeferredPipeline<wgpu::RenderPipeline>,
    /// Premultiplied colour.
    premul: DeferredPipeline<wgpu::RenderPipeline>,
    /// Additive colour.
    add: DeferredPipeline<wgpu::RenderPipeline>,
}

impl WeatherSet {
    /// The variant a draw of `alpha_mode` uses.
    fn for_alpha(&self, alpha_mode: u32) -> &DeferredPipeline<wgpu::RenderPipeline> {
        match alpha_mode {
            mode if mode < super::ALPHA_BLEND => &self.opaque,
            super::ALPHA_PREMULTIPLIED => &self.premul,
            super::ALPHA_ADDITIVE => &self.add,
            _ => &self.blend,
        }
    }
}

/// Group 3 layout, the pipeline layout and the variant sets (kept in [`super::Pipes`], so a
/// renderer that adopts warmed pipelines adopts these too).
#[derive(Default)]
pub(super) struct WeatherPipes {
    /// The layout and a process-unique id: a binding built against another layout rebuilds.
    bgl: Option<(wgpu::BindGroupLayout, u64)>,
    layout: Option<wgpu::PipelineLayout>,
    /// `(encode, sun_rt, per-frame blocks, BRDF model tag)` → the module.
    modules: HashMap<(bool, bool, crate::ForwardExtras, u8), Arc<OnceLock<wgpu::ShaderModule>>>,
    sets: HashMap<PipelineKey, WeatherSet>,
    /// The mask of a material that binds only a bent normal: black, no layer anywhere.
    black: Option<(wgpu::Texture, wgpu::TextureView)>,
}

fn next_layout_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

impl WeatherPipes {
    /// The mask of a material without one (created on first use).
    fn black(&mut self, d: &wgpu::Device, q: &crate::device::TrackedQueue) -> wgpu::TextureView {
        self.black
            .get_or_insert_with(|| super::gpu_upload::solid_rgba(d, q, [0; 4]))
            .1
            .clone()
    }

    /// Group 3 layout (created on first use) and its id.
    fn bgl(&mut self, d: &wgpu::Device) -> (wgpu::BindGroupLayout, u64) {
        self.bgl
            .get_or_insert_with(|| {
                let bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                    label: Some("lab weathering bgl"),
                    entries: &[
                        storage_uniform(BLOCK_BINDING, wgpu::ShaderStages::FRAGMENT),
                        tex_entry(MASK_BINDING),
                        tex_entry(BENT_BINDING),
                    ],
                });
                (bgl, next_layout_id())
            })
            .clone()
    }

    /// Game-frame warms: the other forward module (ADR-2035) of every set, built where the set's
    /// own variant is. Returns how many sets it asked for.
    pub(super) fn warm_sun_twins(&mut self, d: &wgpu::Device, groups: [&wgpu::BindGroupLayout; 3]) -> usize {
        let twins: Vec<(PipelineKey, WeatherSet)> = self
            .sets
            .iter()
            .map(|(key, set)| {
                (
                    PipelineKey {
                        sun_rt: !key.sun_rt,
                        ..*key
                    },
                    set.clone(),
                )
            })
            .collect();
        let asked = twins.len();
        for (key, built) in twins {
            let set = self.set(d, groups, key);
            for (drawn, twin) in [
                (&built.opaque, &set.opaque),
                (&built.blend, &set.blend),
                (&built.premul, &set.premul),
                (&built.add, &set.add),
            ] {
                if drawn.is_built() {
                    twin.get();
                }
            }
        }
        asked
    }

    /// The variants for `key`. Creating them registers background builds (no compile here while
    /// warm workers run; without workers they build now, like every deferred variant).
    fn set(&mut self, d: &wgpu::Device, groups: [&wgpu::BindGroupLayout; 3], key: PipelineKey) -> WeatherSet {
        // The weathering module is keyed by (encode, sun_rt, per-frame blocks) and never reads the
        // studio axis (ADR-2308), so both `studio_off` values build the same pipelines: cache them
        // under one key, or a frame whose studio is dormant misses the set `prewarm_weathering`
        // built. The blocks are the frame's as the weathering family fits them (ADR-10861; idempotent).
        let family_extras = crate::family_extras(key.extras, crate::ForwardFamily::Weathering).0;
        // The family compiles only `fs_main` and never reads `FORWARD_NO_PANE_TRACE` (ADR-10861),
        // so in per-frame mode both reflection-occlusion states share one cache key (keeping
        // `ForwardExtras::ALL` untouched in full mode).
        let extras = if family_extras == crate::ForwardExtras::ALL {
            family_extras
        } else {
            family_extras.without(crate::ForwardExtras::PANE_TRACE)
        };
        let key = PipelineKey {
            studio_off: false,
            restir_di: false,
            extras,
            ..key
        };
        if let Some(set) = self.sets.get(&key) {
            return set.clone();
        }
        let (bgl, _) = self.bgl(d);
        let layout = self
            .layout
            .get_or_insert_with(|| {
                // The material texture table (group 4) on the table path (ADR-863).
                let table = crate::texture_table::table_layout(d);
                d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                    label: Some("lab weathering layout"),
                    bind_group_layouts: &crate::texture_table::with_table(
                        &[Some(groups[0]), Some(groups[1]), Some(groups[2]), Some(&bgl)],
                        table.as_ref(),
                    ),
                    immediate_size: 0,
                })
            })
            .clone();
        let module = self
            .modules
            .entry((
                key.encode,
                key.sun_rt,
                key.extras,
                crate::brdf_energy::module_cache_tag(key.brdf),
            ))
            .or_default()
            .clone();
        let multisample = wgpu::MultisampleState {
            count: key.samples,
            mask: u64::MAX,
            alpha_to_coverage_enabled: false,
        };
        let variant = |label: &'static str, blend: Option<wgpu::BlendState>, depth_write: bool| {
            let (device, layout, module) = (wgpu::Device::clone(d), layout.clone(), module.clone());
            DeferredPipeline::new(label, move || {
                let module =
                    module.get_or_init(|| compile(&device, key.encode, key.sun_rt, key.extras, key.brdf));
                lab_color_pipeline_entry(
                    &device,
                    &layout,
                    module,
                    label,
                    "fs_main",
                    blend,
                    depth_write,
                    key.format,
                    key.double_sided,
                    multisample,
                )
            })
        };
        let add = wgpu::BlendComponent {
            src_factor: wgpu::BlendFactor::One,
            dst_factor: wgpu::BlendFactor::One,
            operation: wgpu::BlendOperation::Add,
        };
        let set = WeatherSet {
            opaque: variant("lab weathering", None, true),
            blend: variant(
                "lab weathering blend",
                Some(wgpu::BlendState::ALPHA_BLENDING),
                false,
            ),
            premul: variant(
                "lab weathering premul",
                Some(wgpu::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
                false,
            ),
            add: variant(
                "lab weathering additive",
                Some(wgpu::BlendState {
                    color: add,
                    alpha: add,
                }),
                false,
            ),
        };
        self.sets.insert(key, set.clone());
        set
    }
}

/// The `WEATHERING` forward module (alpha test compiled in, like the CPU-path forward module) with
/// the per-frame blocks `extras` (ADR-10861).
fn compile(
    d: &wgpu::Device,
    encode: bool,
    sun_rt: bool,
    extras: crate::ForwardExtras,
    brdf: crate::BrdfEnergy,
) -> wgpu::ShaderModule {
    crate::brdf_energy::compose_with_model(brdf, || {
        let mut defs = HashMap::new();
        defs.insert("ALPHA_TEST".to_string(), ShaderDefValue::Bool(true));
        defs.insert("WEATHERING".to_string(), ShaderDefValue::Bool(true));
        if !encode {
            defs.insert("skip_srgb_encode".to_string(), ShaderDefValue::Bool(true));
        }
        super::add_sun_rt_def(&mut defs, sun_rt);
        crate::forward_variants::add_extras_defs(&mut defs, extras);
        // The engine's own shader with a fixed define set: `shader_check` validates this combination,
        // so a failure here is a build defect, as for the other forward variants.
        shader_module(
            d,
            "lab_forward_weathering",
            include_str!("../../shaders/lab_forward.wgsl"),
            "lab_forward.wgsl",
            defs,
        )
        .expect("WEATHERING forward variant")
    })
}

/// Ids of the material bindings, so an entity's bind group knows when its material rebuilt the
/// views under it.
fn next_binding_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Group 3 over `buf` and the two maps.
fn bind_group(
    d: &wgpu::Device,
    bgl: &wgpu::BindGroupLayout,
    buf: &wgpu::Buffer,
    mask: &wgpu::TextureView,
    bent: &wgpu::TextureView,
) -> wgpu::BindGroup {
    crate::device::TrackedDevice::observe(d).create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("weathering bg"),
        layout: bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: BLOCK_BINDING,
                resource: buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: MASK_BINDING,
                resource: wgpu::BindingResource::TextureView(mask),
            },
            wgpu::BindGroupEntry {
                binding: BENT_BINDING,
                resource: wgpu::BindingResource::TextureView(bent),
            },
        ],
    })
}

/// A new uniform block buffer.
fn block_buffer(d: &wgpu::Device) -> wgpu::Buffer {
    make_buffer(
        d,
        "weathering block",
        WEATHERING_BLOCK_BYTES as u64,
        wgpu::BufferUsages::UNIFORM,
    )
}

/// A weathered material's group 3 with its default scalars. Held by its [`super::MaterialEntry`],
/// so it goes with the entry; the textures sit in the entry's own `fixed` and `shares` lists.
pub(super) struct WeatherBinding {
    buf: wgpu::Buffer,
    bg: wgpu::BindGroup,
    uploaded: WeatheringBlock,
    mask: wgpu::TextureView,
    bent: wgpu::TextureView,
    /// [`WeatherPipes::bgl`] id `bg` was built against.
    layout_id: u64,
    /// This binding ([`next_binding_id`]).
    id: u64,
}

impl WeatherBinding {
    /// The group 3 of a draw without its own scalars.
    pub(super) fn bind_group(&self) -> &wgpu::BindGroup {
        &self.bg
    }
}

/// An entity's own scalars on the GPU.
struct EntityEntry {
    buf: wgpu::Buffer,
    bg: wgpu::BindGroup,
    uploaded: WeatheringBlock,
    /// The [`WeatherBinding::id`] whose maps `bg` binds.
    binding: u64,
}

/// Per-renderer state: the entities' scalars, their GPU entries and the frame's counts.
#[derive(Default)]
pub(crate) struct WeatheringState {
    instances: HashMap<u64, Weathering>,
    entries: HashMap<u64, EntityEntry>,
    /// Hash of the instance table (screen-space cache key; 0 without instances).
    content_key: u64,
    /// Draws the variant cannot shade, this frame.
    unsupported: usize,
    stats: WeatheringStats,
}

impl WeatheringState {
    /// Starts a frame's draw list.
    pub(super) fn begin_frame(&mut self) {
        self.unsupported = 0;
        self.stats.block_writes = 0;
    }

    /// Counts a draw of a weathered material the variant cannot shade.
    pub(super) fn note_unsupported(&mut self) {
        self.unsupported += 1;
    }

    /// Changes whenever any entity's scalars change (0 without instances).
    pub(super) fn content_key(&self) -> u64 {
        self.content_key
    }

    /// The bind group of an entity with its own scalars, once prepared.
    pub(super) fn bind_group(&self, object_key: u64) -> Option<&wgpu::BindGroup> {
        self.entries.get(&object_key).map(|entry| &entry.bg)
    }

    /// The instance table without GPU entries (a shader reload rebuilds the layouts).
    pub(super) fn carry_instances(&mut self) -> Self {
        Self {
            instances: std::mem::take(&mut self.instances),
            content_key: self.content_key,
            ..Self::default()
        }
    }
}

/// The frame's `WEATHERING` variants, cull-on and cull-off.
pub(super) struct WeatherFrame {
    sets: [Option<WeatherSet>; 2],
}

impl WeatherFrame {
    /// The built pipeline of a weathered draw.
    pub(super) fn pipeline(&self, cull_off: bool, alpha_mode: u32) -> Option<&wgpu::RenderPipeline> {
        self.sets[usize::from(cull_off)]
            .as_ref()?
            .for_alpha(alpha_mode)
            .try_get()
    }
}

/// The `WEATHERING` variants of the frame's weathered draws, resolved like the film variants:
/// built here where this thread may wait; mid-play a draw whose variant is not built yet keeps the
/// plain surface this frame (its `weathering` is cleared). Records the frame's [`WeatheringStats`].
pub(super) fn resolve_weathering_sets(
    pipes: &mut WeatherPipes,
    groups: [&wgpu::BindGroupLayout; 3],
    state: &mut WeatheringState,
    d: &wgpu::Device,
    (key, key_ds): (PipelineKey, PipelineKey),
    draws: &mut [Draw],
) -> WeatherFrame {
    let mut frame = WeatherFrame { sets: [None, None] };
    state.stats.unsupported = state.unsupported;
    state.stats.drawn = 0;
    state.stats.fallback = 0;
    if !draws.iter().any(|draw| draw.weathering) {
        return frame;
    }
    let _span = tracing::info_span!("weathering_resolve").entered();
    let _crumb = crate::breadcrumbs::frame_pass("weathering_resolve");
    frame.sets[0] = Some(pipes.set(d, groups, key));
    if draws.iter().any(|draw| draw.weathering && draw.cull_off) {
        frame.sets[1] = Some(pipes.set(d, groups, key_ds));
    }
    let variant = |draw: &Draw| -> Option<DeferredPipeline<wgpu::RenderPipeline>> {
        let set = frame.sets[usize::from(draw.cull_off)].as_ref()?;
        Some(set.for_alpha(draw.alpha_mode).clone())
    };
    if crate::pipeline_warm::may_block() {
        let mut need: Vec<DeferredPipeline<wgpu::RenderPipeline>> = Vec::new();
        for v in draws.iter().filter(|draw| draw.weathering).filter_map(variant) {
            if !v.is_built() && !need.iter().any(|n| n.same(&v)) {
                need.push(v);
            }
        }
        let jobs: Vec<_> = need
            .into_iter()
            .map(|p| {
                move || {
                    p.get();
                }
            })
            .collect();
        crate::pipeline_warm::join_all(jobs);
    }
    let (mut drawn, mut fallback) = (0, 0);
    for draw in draws.iter_mut().filter(|draw| draw.weathering) {
        if variant(draw).is_none_or(|v| v.try_get().is_none()) {
            draw.weathering = false;
            if draw.visible {
                fallback += 1;
            }
        } else if draw.visible {
            drawn += 1;
        }
    }
    state.stats.drawn = drawn;
    state.stats.fallback = fallback;
    frame
}

impl FrameRenderer {
    /// Replaces the per-entity weathering ([`crate::Weathering`]) for subsequent frames. Instances
    /// are matched to draws by [`crate::FrameMesh::object_key`]; pass
    /// [`crate::ExtractedFrame::weathering`] every frame. A draw without an instance uses its
    /// material's scalars. An instance that leaves the list releases its block and bind group.
    pub fn set_weathering(&mut self, instances: &[WeatheringInstance]) {
        use std::hash::{Hash, Hasher};
        let state = &mut self.weathering;
        if instances.is_empty() && state.instances.is_empty() {
            return;
        }
        state.instances.clear();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        for instance in instances {
            let Weathering { wear, dirt, age } = instance.weathering;
            (instance.object_key, wear.to_bits(), dirt.to_bits(), age.to_bits()).hash(&mut hasher);
            state.instances.insert(instance.object_key, instance.weathering);
        }
        state.content_key = if instances.is_empty() {
            0
        } else {
            hasher.finish() | 1
        };
        let WeatheringState {
            instances, entries, ..
        } = state;
        entries.retain(|key, _| instances.contains_key(key));
        state.stats.instances = state.instances.len();
    }

    /// What the forward pass did with weathered materials in the last frame.
    #[must_use]
    pub fn weathering_stats(&self) -> WeatheringStats {
        WeatheringStats {
            materials: self.materials.values().filter(|e| e.weather.is_some()).count(),
            gpu_entries: self.weathering.entries.len(),
            ..self.weathering.stats
        }
    }

    /// Ensures the group 3 of the weathered material `key` (its entry already exists) and of
    /// `object_key` when that entity has its own scalars. A block is rewritten when its values
    /// changed; a binding is built once per layout. `false` when the pipelines or the entry do not
    /// exist.
    pub(super) fn prepare_weathering(
        &mut self,
        d: &wgpu::Device,
        q: &crate::device::TrackedQueue,
        key: u64,
        mat: &LabMaterial,
        object_key: u64,
        now: u64,
    ) -> bool {
        let Some(pipes) = self.pipes.as_mut() else {
            return false;
        };
        let (bgl, layout_id) = pipes.weathering.bgl(d);
        let Some(entry) = self.materials.get_mut(&key) else {
            return false;
        };
        let has_bent = mat.bent_normal_map.is_some();
        let block = mat.weathering.pack(has_bent);
        match entry.weather.as_mut() {
            Some(binding) if binding.layout_id == layout_id => {
                if binding.uploaded != block {
                    self.belt.defer(d, &binding.buf, 0, bytemuck::bytes_of(&block));
                    binding.uploaded = block;
                    // The held-view key has to miss, as after a change of the standard block.
                    self.material_epoch = self.material_epoch.wrapping_add(1);
                }
            }
            _ => {
                let _span = tracing::info_span!("weathering_upload").entered();
                let env = crate::texture_residency::UploadEnv {
                    features: d.features(),
                    material_key: key,
                    name: entry.name.as_ref(),
                    now,
                    device: d,
                    queue: q,
                };
                let black = pipes.weathering.black(d, q);
                let mut bind = |map: Option<&crate::LabTexture>, slot: &'static str| {
                    super::materials::keep_slot(
                        crate::texture_residency::bind_packed_slot(
                            &mut self.shared_textures,
                            &env,
                            crate::texture_residency::PackedSource {
                                image: None,
                                compressed: None,
                                rgba: map,
                                slot,
                                // No mask: no layer. No bent normal: the block's flag is off and
                                // the map is not read.
                                fallback: &black,
                            },
                        ),
                        &mut entry.fixed,
                        &mut entry.shares,
                    )
                };
                let mask = bind(mat.weathering_mask.as_ref(), "weathering_mask");
                let bent = bind(mat.bent_normal_map.as_ref(), "bent_normal");
                let buf = entry
                    .weather
                    .take()
                    .map_or_else(|| block_buffer(d), |old| old.buf);
                let bg = bind_group(d, &bgl, &buf, &mask, &bent);
                self.belt.defer(d, &buf, 0, bytemuck::bytes_of(&block));
                entry.weather = Some(WeatherBinding {
                    buf,
                    bg,
                    uploaded: block,
                    mask,
                    bent,
                    layout_id,
                    id: next_binding_id(),
                });
            }
        }
        let state = &mut self.weathering;
        let (Some(&scalars), Some(material)) = (state.instances.get(&object_key), entry.weather.as_ref())
        else {
            return true;
        };
        let block = mat.weathering.with_scalars(scalars).pack(has_bent);
        if let Some(entity) = state.entries.get_mut(&object_key) {
            if entity.binding != material.id {
                entity.bg = bind_group(d, &bgl, &entity.buf, &material.mask, &material.bent);
                entity.binding = material.id;
            }
            if entity.uploaded != block {
                self.belt.defer(d, &entity.buf, 0, bytemuck::bytes_of(&block));
                entity.uploaded = block;
                state.stats.block_writes += 1;
            }
            return true;
        }
        let buf = block_buffer(d);
        let bg = bind_group(d, &bgl, &buf, &material.mask, &material.bent);
        self.belt.defer(d, &buf, 0, bytemuck::bytes_of(&block));
        state.stats.blocks_created += 1;
        state.stats.block_writes += 1;
        state.entries.insert(
            object_key,
            EntityEntry {
                buf,
                bg,
                uploaded: block,
                binding: material.id,
            },
        );
        true
    }

    /// Builds the `WEATHERING` pipelines `materials` draw with for `target`, so a level's weathered
    /// material does not fall back to the plain surface on its first frames. [`Self::prewarm`]
    /// calls this for the HDR targets.
    ///
    /// # Errors
    ///
    /// The warm queue running this shut down ([`crate::warm_cancelled`]).
    pub(super) fn prewarm_weathering(
        &mut self,
        device: &RenderDevice,
        target: GlassPipelineTarget,
        materials: &[&LabMaterial],
    ) -> Result<(), RenderError> {
        let d = &device.device;
        // The per-frame forward blocks the next frame composes (ADR-10861).
        let extras = self.forward_extras_next();
        let Some(pipes) = self.pipes.as_mut() else {
            return Ok(());
        };
        let samples = if target.samples >= 4 { 4 } else { 1 };
        for mat in materials {
            let key = PipelineKey {
                format: target.format,
                encode: target.encode,
                double_sided: mat.double_sided,
                samples,
                sun_rt: self.culler.forward_sun_rt(),
                studio_off: false,
                restir_di: false,
                extras,
                brdf: crate::brdf_energy::stamp_brdf(),
            };
            let groups = [&pipes.view_bgl, &pipes.object_bgl, &pipes.mat_bgl];
            let set = pipes.weathering.set(d, groups, key);
            crate::pipeline_warm::warm_checkpoint()?;
            set.for_alpha(mat.alpha_mode).get();
        }
        Ok(())
    }
}
