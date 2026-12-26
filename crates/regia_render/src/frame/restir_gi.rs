// SPDX-License-Identifier: MPL-2.0
//! ReSTIR GI in the production frame (ADR-3349).
//!
//! The probe update and its ordinary screen lookup run first. When ReSTIR GI is active this
//! state replaces that lookup's texels before the forward pass; the existing forward and terrain
//! shaders therefore need no new permutation. Every fallback leaves the ordinary lookup intact.

use regia_core::glam::{Mat4, Vec3};

use super::{Draw, FrameRenderer, FrameScene, MaterialEntry, MeshEntry};
use crate::restir_di::{DepthGBuffer, DepthGBufferInputs};
use crate::restir_gi::{
    HitMaterialSource, RestirGiAllocation, RestirGiAllocationKind, RestirGiError, RestirGiFallback,
    RestirGiGpu, RestirGiInputs, RestirGiMemory, RestirGiReport, RestirGiSettings, RestirGiSupport,
    restir_gi_fallback,
};
use crate::{RenderError, TrackedDevice};

const SEED: u32 = 0x3302_2021;
const TARGET_MATERIAL: [f32; 4] = [0.8, 0.8, 0.8, 0.5];
const MATERIALS_LABEL: &str = "restir gi hit materials";

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
struct HitMaterialGpu {
    base_color: [f32; 4],
    emissive: [f32; 4],
}

impl Default for HitMaterialGpu {
    fn default() -> Self {
        Self {
            base_color: [0.8, 0.8, 0.8, 1.0],
            emissive: [0.0; 4],
        }
    }
}

/// What one frame's ReSTIR GI record reads.
pub(super) struct RestirGiRecord<'a> {
    pub(super) scene: &'a FrameScene<'a>,
    pub(super) view_pass: bool,
    pub(super) linear_hdr: bool,
    pub(super) depth_view: &'a wgpu::TextureView,
    pub(super) size: (u32, u32),
    pub(super) view_proj: Mat4,
    pub(super) unjittered_vp: Mat4,
    pub(super) unjittered_proj: Mat4,
    pub(super) viewport: [f32; 4],
    pub(super) meshes: &'a crate::key_hash::KeyMap<u64, MeshEntry>,
    pub(super) draws: &'a [Draw],
    pub(super) materials: &'a crate::key_hash::KeyMap<u64, MaterialEntry>,
    pub(super) ddgi_active: bool,
    pub(super) ddgi_uniform: &'a wgpu::Buffer,
    pub(super) ddgi_data: &'a wgpu::Buffer,
    pub(super) ddgi_settings: &'a crate::DdgiSettings,
    pub(super) lookup: crate::ddgi::GiLookupResolution,
}

/// Renderer-owned ReSTIR GI state; empty until the profile asks on a capable device.
#[derive(Default)]
pub(super) struct RestirGiState {
    gbuffer: Option<DepthGBuffer>,
    sampler: Option<RestirGiGpu>,
    settings: RestirGiSettings,
    report: RestirGiReport,
    reset_pending: bool,
    material_records: Vec<HitMaterialGpu>,
    material_previous: Vec<u8>,
    material_buffer: Option<wgpu::Buffer>,
    material_capacity: usize,
    material_builds: u64,
}

impl RestirGiState {
    pub(super) fn graph_buffers(&self) -> ([u64; 3], u64) {
        self.sampler
            .as_ref()
            .map_or(([0; 3], 0), RestirGiGpu::graph_buffers)
    }

    pub(super) fn reset(&mut self) {
        self.reset_pending = true;
    }

    /// Every buffer and texture this state created and still holds (ADR-10164): the sampler's
    /// fixed and per-size buffers, the hit-material table, then the depth G-buffer. Built on
    /// request (a report read), never on the frame path.
    fn memory(&self) -> RestirGiMemory {
        let mut allocations = Vec::new();
        if let Some(sampler) = self.sampler.as_ref() {
            sampler.allocations(&mut allocations);
        }
        if let Some(buffer) = self.material_buffer.as_ref() {
            allocations.push(RestirGiAllocation::new(
                MATERIALS_LABEL,
                RestirGiAllocationKind::Buffer,
                buffer.size(),
                false,
            ));
        }
        if let Some(gbuffer) = self.gbuffer.as_ref() {
            let (label, bytes) = gbuffer.params_allocation();
            allocations.push(RestirGiAllocation::new(
                label,
                RestirGiAllocationKind::Buffer,
                bytes,
                false,
            ));
            for (label, bytes) in gbuffer.target_allocations().into_iter().flatten() {
                allocations.push(RestirGiAllocation::new(
                    label,
                    RestirGiAllocationKind::Texture,
                    bytes,
                    true,
                ));
            }
        }
        RestirGiMemory::new(allocations)
    }

    /// Grows the hit-material table to hold `records` (a power of two; never shrinks).
    fn ensure_material_capacity(&mut self, d: &TrackedDevice, records: usize) {
        if self.material_capacity < records {
            self.material_capacity = records.next_power_of_two();
            self.material_buffer = Some(d.create_buffer(&wgpu::BufferDescriptor {
                label: Some(MATERIALS_LABEL),
                size: (self.material_capacity * size_of::<HitMaterialGpu>()) as u64,
                usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            }));
            self.material_previous.clear();
            self.material_builds += 1;
        }
    }

    fn settings(&self) -> &RestirGiSettings {
        &self.settings
    }

    fn set_settings(&mut self, settings: RestirGiSettings) -> Result<(), RestirGiError> {
        settings.validate()?;
        if let Some(sampler) = self.sampler.as_mut() {
            sampler.set_settings(settings.clone())?;
        }
        self.settings = settings;
        self.reset();
        Ok(())
    }

    fn fallback(&mut self, reason: RestirGiFallback) {
        if self.report.active {
            self.reset();
        }
        self.report.active = false;
        self.report.fallback = Some(reason);
        self.report.history_valid = false;
        self.report.work = None;
    }

    fn fail(&mut self, error: String) {
        tracing::warn!(target: "regia_render", %error, "ReSTIR GI skipped this frame");
        self.report.last_error = Some(error);
        self.fallback(RestirGiFallback::InvalidInput);
    }

    fn upload_materials(
        &mut self,
        d: &TrackedDevice,
        belt: &mut crate::staging::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        inputs: &RestirGiRecord<'_>,
    ) {
        self.material_records.clear();
        self.material_records.reserve(inputs.draws.len().max(1));
        for draw in inputs.draws {
            let params = inputs.materials.get(&draw.material).map(|entry| &entry.params);
            self.material_records
                .push(params.map_or_else(HitMaterialGpu::default, |p| HitMaterialGpu {
                    // The hit reads the surface's real response, not the flat base factor. Bindless
                    // textures are off in every preset, so the per-material average albedo (the same
                    // mean the probe tier reads) is the response, folded into base_color once here.
                    base_color: hit_material_base_color(inputs.scene, draw),
                    emissive: p.emissive,
                }));
        }
        if self.material_records.is_empty() {
            self.material_records.push(HitMaterialGpu::default());
        }
        self.ensure_material_capacity(d, self.material_records.len());
        if let Some(buffer) = self.material_buffer.as_ref() {
            belt.write_if_changed(
                d,
                encoder,
                buffer,
                bytemuck::cast_slice(&self.material_records),
                &mut self.material_previous,
            );
        }
    }

    /// Builds/uses the traced scene, then records ReSTIR GI and its screen composite.
    pub(super) fn record(
        &mut self,
        d: &TrackedDevice,
        q: &crate::device::TrackedQueue,
        belt: &mut crate::staging::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        sun_trace: &mut super::sun_trace::SunTraceState,
        inputs: &RestirGiRecord<'_>,
    ) -> Result<(), RenderError> {
        if inputs.view_pass {
            return Ok(());
        }
        self.report.requested = inputs.scene.quality.restir_gi;
        let features = d.features();
        let support = RestirGiSupport {
            requested: inputs.scene.quality.restir_gi,
            ray_query: features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY),
            vertex_return: features.contains(wgpu::Features::EXPERIMENTAL_RAY_HIT_VERTEX_RETURN),
            main_view: !inputs.view_pass,
            single_sample: inputs.scene.quality.msaa_samples == 1 && inputs.scene.depth_prepass,
            linear_hdr: inputs.linear_hdr,
            probes_active: inputs.ddgi_active,
            tlas: true,
        };
        if let Some(reason) = restir_gi_fallback(support) {
            self.fallback(reason);
            return Ok(());
        }
        let Some((tlas, hit_bindings, scene_epoch)) = sun_trace.restir_scene(
            d,
            q,
            encoder,
            &super::sun_trace::SunTraceInputs {
                scene: inputs.scene,
                variant: crate::hwrt::SunShadowVariant::RayQuery,
                depth_view: inputs.depth_view,
                size: inputs.size,
                view_proj: inputs.view_proj,
                viewport: inputs.viewport,
                meshes: inputs.meshes,
                draws: inputs.draws,
            },
        ) else {
            self.fallback(RestirGiFallback::NoTlas);
            return Ok(());
        };
        let Some((screen_w, screen_h, screen_step)) = lookup_size(inputs) else {
            self.fallback(RestirGiFallback::NoProbes);
            return Ok(());
        };
        if self.gbuffer.is_none() {
            self.gbuffer = Some(DepthGBuffer::new(d));
        }
        if self.sampler.is_none() {
            match RestirGiGpu::new(d, self.settings.clone(), SEED) {
                Ok(sampler) => self.sampler = Some(sampler),
                Err(error) => {
                    self.fail(error.to_string());
                    return Ok(());
                }
            }
        }
        // Rebuilding the material records scans each albedo texture for its linear mean, so this
        // per-frame step owns a span (it may cost more than 0.1 ms on a textured scene).
        let material_span = tracing::debug_span!("restir_gi_material_upload").entered();
        self.upload_materials(d, belt, encoder, inputs);
        drop(material_span);
        let (Some(gbuffer), Some(sampler), Some(materials)) = (
            self.gbuffer.as_mut(),
            self.sampler.as_mut(),
            self.material_buffer.as_ref(),
        ) else {
            self.fail("ReSTIR GI resources were not created".into());
            return Ok(());
        };
        if self.reset_pending {
            sampler.reset_history();
            gbuffer.reset_motion();
            self.reset_pending = false;
            self.report.resets += 1;
        }
        let view_from_world = inputs.unjittered_proj.inverse() * inputs.unjittered_vp;
        let forward = view_from_world
            .inverse()
            .transform_vector3(Vec3::NEG_Z)
            .normalize_or(Vec3::NEG_Z);
        if let Err(error) = gbuffer.prepare(
            d,
            &DepthGBufferInputs {
                depth: inputs.depth_view,
                viewport: [0.0, 0.0, inputs.size.0 as f32, inputs.size.1 as f32],
                color_size: inputs.size,
                clip_from_world: inputs.unjittered_vp,
                eye: inputs.scene.eye,
                forward: forward.to_array(),
                material: TARGET_MATERIAL,
                pre_exposure: 1.0,
            },
        ) {
            self.fail(error.to_string());
            return Ok(());
        }
        let Some(views) = gbuffer.views().cloned() else {
            self.fail("ReSTIR GI has no depth G-buffer".into());
            return Ok(());
        };
        let prepared = sampler.prepare(
            d,
            &RestirGiInputs {
                size: inputs.size,
                screen_size: (screen_w, screen_h),
                screen_step,
                depth: &views[0],
                normal_roughness: &views[1],
                motion: &views[3],
                scene_depth: inputs.depth_view,
                world_from_clip: inputs.view_proj.inverse(),
                tlas,
                scene_epoch,
                ddgi_uniform: inputs.ddgi_uniform,
                ddgi_data: inputs.ddgi_data,
                materials,
                material_count: self.material_records.len() as u32,
                hit_records: hit_bindings.records,
                hit_indices: hit_bindings.indices,
                hit_vertices: hit_bindings.vertices,
                eye: inputs.scene.eye,
                far: inputs.scene.far,
            },
        );
        if let Err(error) = prepared {
            self.fail(error.to_string());
            return Ok(());
        }
        let (buffer, bytes) = gbuffer.params_upload();
        q.write_buffer(buffer, 0, bytes);
        let (buffer, bytes) = sampler.params_upload();
        q.write_buffer(buffer, 0, bytes);
        let (buffer, bytes) = sampler.denoise_params_upload();
        q.write_buffer(buffer, 0, bytes);
        gbuffer.encode(encoder);
        sampler.encode(encoder);
        self.report.active = true;
        self.report.fallback = None;
        self.report.frames = u64::from(sampler.frames());
        self.report.resource_builds = gbuffer.builds() + sampler.resource_builds() + self.material_builds;
        self.report.bind_group_builds = sampler.bind_group_builds();
        self.report.size = (screen_w, screen_h);
        self.report.history_valid = sampler.has_history();
        self.report.work = sampler.work();
        self.report.total_work = sampler.total_work();
        self.report.hit_material = HitMaterialSource::AverageAlbedo;
        self.report.last_error = None;
        Ok(())
    }
}

/// The per-material average albedo a ReSTIR GI hit reads when bindless textures are off (every
/// preset): the base-color factor times the linear mean of the albedo texture, the same mean the
/// probe tier's `mean_albedo_of` reads. sRGB texels are decoded before averaging, so the response
/// matches the sampled value's mean; a material without a plain albedo map keeps its factor alone.
fn hit_material_base_color(scene: &FrameScene<'_>, draw: &Draw) -> [f32; 4] {
    let Some(mesh) = scene.meshes.get(draw.src) else {
        return [0.8, 0.8, 0.8, 1.0];
    };
    let base = mesh.material.base_color;
    let tex = mesh
        .material
        .albedo
        .as_ref()
        .and_then(|t| crate::ddgi_bake::mean_linear_rgb(&t.rgba))
        .unwrap_or([1.0, 1.0, 1.0]);
    [base[0] * tex[0], base[1] * tex[1], base[2] * tex[2], base[3]]
}

fn lookup_size(inputs: &RestirGiRecord<'_>) -> Option<(u32, u32, u32)> {
    let region = inputs.ddgi_settings.screen_region();
    let fits = |w, h| w <= region.0 && h <= region.1;
    crate::ddgi::fit_lookup(inputs.size, inputs.lookup, fits).or_else(|| {
        let (w, h) = crate::ddgi::GiLookupResolution::Quarter.lookup_size(inputs.size.0, inputs.size.1);
        (w > 0 && h > 0 && fits(w, h)).then_some((w, h, crate::ddgi::GiLookupResolution::Quarter.step()))
    })
}

impl FrameRenderer {
    /// Last main-view ReSTIR GI state (`render.restir_gi`).
    #[must_use]
    pub fn restir_gi_report(&self) -> RestirGiReport {
        self.restir_gi.report.clone()
    }

    /// Every buffer and texture ReSTIR GI created and still holds, with exact sizes
    /// (`render.restir_gi` `frame.memory`, ADR-10164). Empty until the feature first runs; it
    /// stays filled while a later frame falls back, because the objects are kept. Builds a
    /// list: read it for a report, not every frame.
    #[must_use]
    pub fn restir_gi_memory(&self) -> RestirGiMemory {
        self.restir_gi.memory()
    }

    /// ReSTIR GI settings in use.
    #[must_use]
    pub fn restir_gi_settings(&self) -> RestirGiSettings {
        self.restir_gi.settings().clone()
    }

    /// Replaces ReSTIR GI settings and resets its history on the next active frame.
    ///
    /// # Errors
    /// [`RestirGiError::InvalidSetting`]; the old settings stay.
    pub fn set_restir_gi_settings(&mut self, settings: RestirGiSettings) -> Result<(), RestirGiError> {
        self.restir_gi.set_settings(settings)
    }

    /// Drops ReSTIR GI reservoir and denoiser history (also done by the frame on a camera cut).
    pub fn reset_restir_gi_history(&mut self) {
        self.restir_gi.reset();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame_stats::counters;

    fn depth_view(d: &TrackedDevice, size: (u32, u32)) -> wgpu::TextureView {
        d.create_texture(&wgpu::TextureDescriptor {
            label: Some("memory report test depth"),
            size: wgpu::Extent3d {
                width: size.0,
                height: size.1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Depth32Float,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        })
        .create_view(&wgpu::TextureViewDescriptor::default())
    }

    fn prepare_gbuffer(
        state: &mut RestirGiState,
        d: &TrackedDevice,
        depth: &wgpu::TextureView,
        size: (u32, u32),
    ) {
        state
            .gbuffer
            .as_mut()
            .expect("the G-buffer exists")
            .prepare(
                d,
                &DepthGBufferInputs {
                    depth,
                    viewport: [0.0, 0.0, size.0 as f32, size.1 as f32],
                    color_size: size,
                    clip_from_world: Mat4::IDENTITY,
                    eye: [0.0; 3],
                    forward: [0.0, 0.0, -1.0],
                    material: TARGET_MATERIAL,
                    pre_exposure: 1.0,
                },
            )
            .expect("prepare the G-buffer");
    }

    /// KI-RN-029 (ADR-10164): the report lists every buffer and texture ReSTIR GI creates. The
    /// device wrapper counts each `create_buffer` / `create_texture` and its bytes on this
    /// thread; the report's counts and byte sums must equal those counters, after the first
    /// build, after a resize and after the hit-material table grows.
    #[test]
    fn restir_gi_buffer_report_matches_allocations() {
        let device = crate::RenderDevice::headless_with_ray_queries().expect("lavapipe device required");
        let d = device.tracked();
        let features = d.features();
        let ray_queries = features.contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
            && features.contains(wgpu::Features::SHADER_F16);
        let (small, large) = ((48, 32), (80, 48));
        // Test-owned inputs are created before the first snapshot.
        let depth_small = depth_view(&d, small);
        let depth_large = depth_view(&d, large);
        let mut state = RestirGiState::default();
        assert_eq!(
            state.memory(),
            RestirGiMemory::default(),
            "nothing is held before use"
        );

        let before = counters();
        state.gbuffer = Some(DepthGBuffer::new(&d));
        if ray_queries {
            let mut sampler =
                RestirGiGpu::new(&d, state.settings.clone(), SEED).expect("ReSTIR GI pipelines");
            assert!(sampler.ensure_size(&d, small));
            state.sampler = Some(sampler);
        } else {
            eprintln!(
                "restir_gi_buffer_report_matches_allocations: {} has no ray queries with hit-vertex \
                 return, so the sampler cannot be created here; its rows are checked by \
                 per_size_allocations_match_the_device_counters and on a ray-query device. \
                 Checking the G-buffer and hit-material rows only.",
                device.capabilities.adapter_name
            );
        }
        prepare_gbuffer(&mut state, &d, &depth_small, small);
        state.ensure_material_capacity(&d, 3);
        let created = counters().since(before);
        let first = state.memory();
        eprintln!("ReSTIR GI memory at {small:?}: {first:#?}\nallocator: {created:?}");
        assert_eq!(
            (first.buffers(), first.buffer_bytes()),
            (created.buffers, created.buffer_bytes),
            "the report's buffers differ from the device's buffer counters: {first:#?}"
        );
        assert_eq!(
            (first.textures(), first.texture_bytes()),
            (created.textures, created.texture_bytes),
            "the report's textures differ from the device's texture counters: {first:#?}"
        );
        assert_eq!(first.total_bytes(), created.buffer_bytes + created.texture_bytes);
        let expected_buffers = if ray_queries { 4 + 11 + 1 + 1 } else { 1 + 1 };
        assert_eq!(first.buffers(), expected_buffers);
        assert_eq!(first.textures(), 4);
        let mut labels: Vec<_> = first.allocations.iter().map(|a| a.label).collect();
        labels.sort_unstable();
        labels.dedup();
        assert_eq!(
            labels.len(),
            first.allocations.len(),
            "every row has its own label"
        );

        // A resize replaces every per-size object and nothing else.
        let before = counters();
        if let Some(sampler) = state.sampler.as_mut() {
            assert!(sampler.ensure_size(&d, large));
            assert!(!sampler.ensure_size(&d, large), "a held size builds nothing");
        }
        prepare_gbuffer(&mut state, &d, &depth_large, large);
        let rebuilt = counters().since(before);
        let second = state.memory();
        assert_eq!(
            second.per_size_bytes(),
            rebuilt.buffer_bytes + rebuilt.texture_bytes
        );
        assert_eq!(
            second.total_bytes() - second.per_size_bytes(),
            first.total_bytes() - first.per_size_bytes(),
            "fixed objects survive a resize"
        );
        assert_eq!(
            (second.buffers(), second.textures()),
            (first.buffers(), first.textures())
        );
        assert_eq!(second.textures(), rebuilt.textures);
        assert!(second.per_size_bytes() > first.per_size_bytes());

        // Growing the hit-material table replaces one buffer; holding it creates nothing.
        let before = counters();
        state.ensure_material_capacity(&d, 4);
        assert_eq!(
            counters().since(before).buffers,
            0,
            "capacity 4 already holds 4 records"
        );
        state.ensure_material_capacity(&d, 9);
        let grown = counters().since(before);
        let third = state.memory();
        let materials = |m: &RestirGiMemory| {
            m.allocations
                .iter()
                .find(|a| a.label == MATERIALS_LABEL)
                .map(|a| a.bytes)
        };
        assert_eq!(grown.buffers, 1);
        assert_eq!(materials(&third), Some(grown.buffer_bytes));
        assert_eq!(
            third.buffer_bytes(),
            second.buffer_bytes() - materials(&second).expect("materials row") + grown.buffer_bytes
        );
    }
}
