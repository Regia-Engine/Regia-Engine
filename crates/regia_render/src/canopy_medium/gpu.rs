// SPDX-License-Identifier: MPL-2.0
//! GPU state and compute passes for the far-field canopy density clipmap (ADR-16450).

use std::sync::Arc;

use bytemuck::{Pod, Zeroable};

use super::{
    CANOPY_CLIPMAP_XZ, CANOPY_CLIPMAP_Y, CANOPY_LEVEL0_CELL_M, CANOPY_LEVEL1_CELL_M, CanopyMediumSettings,
    CanopyMediumState, CanopyMediumUniform, CanopyProxyInstance, CanopyRebuildReason, CanopySplatVoxel,
    LevelTrack, canopy_medium_vram_bytes, canopy_sun_key,
};
use crate::TrackedDevice;

/// Row stride in bytes for `Rg8Unorm` `copy_buffer_to_texture` (`128 * 2 = 256`, exact alignment).
const DERIVE_BYTES_PER_ROW: u32 = 256;
/// Reusable GPU scratch buffer size in bytes (`256 KiB`).
/// Holds `16,384` atomic fill voxels (`128 x 32 x 4 x 16 B`), `32` derived Z-slices of an
/// X-slab (`256 B/row x 32 rows x 32 slices`), or `16` full Z-slices (`128 KiB`).
const SCRATCH_BYTES: u64 = 256 * 1024;
/// Reusable GPU splat staging buffer capacity in voxels (`2,048 x 32 B = 64 KiB`).
const SPLAT_BATCH_CAP: usize = 2048;
/// Maximum accumulation voxels that fit inside `SCRATCH_BYTES` (`256 KiB / 16 B = 16,384`).
const ACCUM_MAX_VOXELS: u32 = (SCRATCH_BYTES / 16) as u32;
/// Maximum Z-slices per X-slab derive chunk (`256 B/row x 32 rows x 32 slices = 256 KiB`).
const DERIVE_XSLAB_Z_CHUNK: u32 = 32;
/// Uniform alignment stride for dynamic-offset dispatch parameter slots (256 bytes).
const DISPATCH_STRIDE: u64 = 256;

/// GPU dispatch uniform layout matching `CanopyDispatchParams` in `canopy_medium.wgsl` (80 bytes).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Pod, Zeroable)]
struct CanopyDispatchParams {
    origin_slice: [i32; 4],
    box_min_layer: [i32; 4],
    box_dims_count: [u32; 4],
    sun_cell: [f32; 4],
    splat_range: [u32; 4],
}

/// Stand-in resources bound when the canopy medium is disabled (0 active clipmap VRAM).
struct StandIn {
    uniform_buf: wgpu::Buffer,
    tv_view: wgpu::TextureView,
    col_view: wgpu::TextureView,
    sampler: wgpu::Sampler,
}

/// Active GPU textures, buffers, and compute pipelines allocated when `active_levels > 0`.
struct ActiveGpu {
    levels: u8,
    _density_tex: wgpu::Texture,
    density_storage_view: wgpu::TextureView,
    _density_sampled_view: wgpu::TextureView,
    derived_tex: wgpu::Texture,
    derived_view: wgpu::TextureView,
    _column_tex: wgpu::Texture,
    _column_storage_view: wgpu::TextureView,
    column_sampled_view: wgpu::TextureView,
    splat_buf: wgpu::Buffer,
    scratch_buf: wgpu::Buffer,
    dispatch_buf: wgpu::Buffer,
    dispatch_cap: usize,
    params_bgl: wgpu::BindGroupLayout,
    params_bg: wgpu::BindGroup,
    empty_bg: wgpu::BindGroup,
    fill_bgl: wgpu::BindGroupLayout,
    fill_bg: wgpu::BindGroup,
    derive_bg: wgpu::BindGroup,
    column_bg: wgpu::BindGroup,
    fill_clear_pipe: wgpu::ComputePipeline,
    fill_splat_pipe: wgpu::ComputePipeline,
    fill_resolve_pipe: wgpu::ComputePipeline,
    derive_pipe: wgpu::ComputePipeline,
    column_pipe: wgpu::ComputePipeline,
}

/// One queued fill sub-box with its direct range inside the bound splat buffer.
struct QueuedFill {
    clear_slot: u32,
    resolve_slot: u32,
    dims: [u32; 3],
    /// Active vertical slice span (`max_canopy_ly - min_canopy_ly`) stored in `accum`.
    active_h: u32,
    /// Optional `(dispatch_param_slot, splat_count)` for `cs_fill_splat`.
    splat_dispatch: Option<(u32, u32)>,
}

/// One queued derive + copy + column chunk.
struct QueuedDerive {
    derive_slot: u32,
    column_slot: u32,
    tex_origin: [u32; 3],
    dims: [u32; 3],
}

/// Per-frame recorded work prepared on CPU and encoded into the frame encoder before passes.
struct PreparedFrame {
    fills: Vec<QueuedFill>,
    derives: Vec<QueuedDerive>,
    dispatch_bytes: Vec<u8>,
    /// Transient bind group (for overflow splat buffer) used only on full-rebuild frames
    /// whose splat list exceeds `SPLAT_BATCH_CAP`; steady-state frames reuse `act.fill_bg`.
    transient_fill_bg: Option<wgpu::BindGroup>,
}

/// Per-frame scalar parameters passed to [`CanopyMediumGpu::prepare`].
pub(crate) struct CanopyPrepareParams {
    pub(crate) eye: [f32; 3],
    pub(crate) to_sun: [f32; 3],
    pub(crate) frame_index: u64,
    pub(crate) camera_cut: bool,
    pub(crate) allow_on_device: bool,
}

/// Runtime GPU driver for the far-field canopy density clipmap owned by `FrameRenderer`.
pub(crate) struct CanopyMediumGpu {
    settings: CanopyMediumSettings,
    stand_in: Option<StandIn>,
    active: Option<ActiveGpu>,
    tracks: Vec<LevelTrack>,
    sun_key: Option<[u32; 3]>,
    proxies: Vec<CanopyProxyInstance>,
    proxies_dirty: bool,
    view_generation: u64,
    last_uniform: CanopyMediumUniform,
    prepared: Option<PreparedFrame>,
    encoded_work_this_frame: bool,
    state: CanopyMediumState,
}

impl Default for CanopyMediumGpu {
    fn default() -> Self {
        Self::new()
    }
}

impl CanopyMediumGpu {
    /// Creates an inactive canopy medium driver (allocates nothing until first frame/enable).
    pub(crate) fn new() -> Self {
        Self {
            settings: CanopyMediumSettings::default(),
            stand_in: None,
            active: None,
            tracks: Vec::new(),
            sun_key: None,
            proxies: Vec::new(),
            proxies_dirty: false,
            view_generation: 1,
            last_uniform: CanopyMediumUniform::default(),
            prepared: None,
            encoded_work_this_frame: false,
            state: CanopyMediumState::default(),
        }
    }

    /// Current settings.
    pub(crate) fn settings(&self) -> CanopyMediumSettings {
        self.settings
    }

    /// Updates settings; triggers texture reallocation and rebuild on the next frame if active
    /// level count changed. Returns `true` if effective settings changed.
    pub(crate) fn set_settings(&mut self, settings: CanopyMediumSettings) -> bool {
        let next = settings.sanitized();
        if self.settings == next {
            return false;
        }
        let prev_levels = self.settings.active_levels();
        self.settings = next;
        let next_levels = next.active_levels();
        if prev_levels != next_levels {
            self.active = None;
            self.tracks = make_tracks(next_levels);
            self.sun_key = None;
            self.view_generation = self.view_generation.wrapping_add(1);
            self.state.enabled = next_levels > 0;
            self.state.levels = next_levels;
            self.state.bytes = canopy_medium_vram_bytes(next_levels);
            if next_levels > 0 {
                self.state.last_rebuild = CanopyRebuildReason::SettingsChanged;
            }
        }
        true
    }

    /// Replaces the resident canopy proxy list and schedules a rebuild.
    pub(crate) fn set_proxies(&mut self, proxies: Vec<CanopyProxyInstance>) {
        self.state.proxies = proxies.len() as u32;
        self.proxies = proxies;
        self.proxies_dirty = true;
    }

    /// Copies settings and resident proxies to a stand-in or rebuilt renderer without sharing
    /// GPU resources.
    pub(crate) fn copy_settings_and_proxies_to(&self, dst: &mut Self) {
        dst.set_settings(self.settings);
        if !self.proxies.is_empty() {
            dst.set_proxies(self.proxies.clone());
        }
    }

    /// Shifts tracked clipmap origins and proxy AABBs/splats on a floating-origin rebase.
    pub(crate) fn shift_origin(&mut self, delta: [f32; 3]) {
        for proxy in &mut self.proxies {
            for (k, &d) in delta.iter().enumerate() {
                proxy.aabb_min[k] += d;
                proxy.aabb_max[k] += d;
            }
            let shift_slice = |slice: &Arc<[CanopySplatVoxel]>| -> Arc<[CanopySplatVoxel]> {
                let shifted: Vec<CanopySplatVoxel> = slice
                    .iter()
                    .map(|s| {
                        let mut out = *s;
                        out.pos_half[0] += delta[0];
                        out.pos_half[1] += delta[1];
                        out.pos_half[2] += delta[2];
                        out
                    })
                    .collect();
                Arc::from(shifted)
            };
            proxy.fine = shift_slice(&proxy.fine);
            proxy.coarse = shift_slice(&proxy.coarse);
        }
        // Re-anchor on next frame to keep toroidal alignment exact after arbitrary rebase deltas.
        for track in &mut self.tracks {
            track.initialized = false;
        }
    }

    /// Current observable state.
    pub(crate) fn state(&self) -> CanopyMediumState {
        self.state
    }

    /// Updates reported GPU pass times from the latest resolved timestamp sample.
    pub(crate) fn note_gpu_timings(&mut self, fill_ms: f32, derive_ms: f32) {
        self.state.fill_ms = fill_ms;
        self.state.derive_ms = derive_ms;
    }

    /// Generation counter incremented whenever bound texture views change (for bind group caches).
    pub(crate) fn view_generation(&self) -> u64 {
        self.view_generation
    }

    /// Ensures the stand-in uniform, textures, and sampler exist.
    pub(crate) fn ensure_stand_in(&mut self, d: &TrackedDevice, q: &crate::device::TrackedQueue) {
        if self.stand_in.is_some() {
            return;
        }
        let uniform_buf = d.create_buffer(&wgpu::BufferDescriptor {
            label: Some("canopy medium uniform"),
            size: size_of::<CanopyMediumUniform>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        q.write_buffer(
            &uniform_buf,
            0,
            bytemuck::bytes_of(&CanopyMediumUniform::default()),
        );

        let tv_tex = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("canopy medium stand-in tv"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D3,
            format: wgpu::TextureFormat::Rg8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        q.write_texture(
            tv_tex.as_image_copy(),
            &[255u8, 255u8],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(2),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let tv_view = tv_tex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D3),
            ..Default::default()
        });

        let col_tex = d.create_texture(&wgpu::TextureDescriptor {
            label: Some("canopy medium stand-in col"),
            size: wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        q.write_texture(
            col_tex.as_image_copy(),
            &[31u8, 56, 15, 255],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(4),
                rows_per_image: Some(1),
            },
            wgpu::Extent3d {
                width: 1,
                height: 1,
                depth_or_array_layers: 1,
            },
        );
        let col_view = col_tex.create_view(&wgpu::TextureViewDescriptor {
            dimension: Some(wgpu::TextureViewDimension::D2Array),
            ..Default::default()
        });

        let sampler = d.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("canopy medium sampler"),
            address_mode_u: wgpu::AddressMode::Repeat,
            address_mode_v: wgpu::AddressMode::Repeat,
            address_mode_w: wgpu::AddressMode::Repeat,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        self.stand_in = Some(StandIn {
            uniform_buf,
            tv_view,
            col_view,
            sampler,
        });
    }

    /// Returns `(uniform_buf, tv_view, col_view, sampler)` for binding in forward and terrain passes.
    pub(crate) fn bindings(
        &self,
    ) -> Option<(
        &wgpu::Buffer,
        &wgpu::TextureView,
        &wgpu::TextureView,
        &wgpu::Sampler,
    )> {
        let si = self.stand_in.as_ref()?;
        match &self.active {
            Some(act) => Some((
                &si.uniform_buf,
                &act.derived_view,
                &act.column_sampled_view,
                &si.sampler,
            )),
            None => Some((&si.uniform_buf, &si.tv_view, &si.col_view, &si.sampler)),
        }
    }

    /// Returns whether the canopy medium is actively shading this frame.
    pub(crate) fn is_active(&self) -> bool {
        self.active.is_some() && self.settings.active_levels() > 0
    }

    /// Screen-reuse key contribution: `0` when disabled, mode bits when settled, and a
    /// frame-varying hash whenever the clipmap filled or derived new slabs this frame so
    /// static-screen reuse never freezes a partially rebuilt clipmap.
    pub(crate) fn screen_key(&self, frame_index: u64) -> u64 {
        let levels = self.settings.active_levels();
        if levels == 0 {
            return 0;
        }
        let mode_bits = u64::from(levels) << 49;
        let updating = self.is_active()
            && (self.encoded_work_this_frame
                || self.state.rebuild_remaining_frames > 0
                || self.state.slabs_filled_this_frame > 0
                || self.prepared.is_some());
        if updating {
            mode_bits ^ frame_index.wrapping_mul(0x517c_c1b7_2722_0a95)
        } else {
            mode_bits
        }
    }

    /// Plans this frame's slabs, allocates active resources if enabled, uploads uniforms and
    /// dispatch parameters, and stages splat batches. Call once per main-view frame before passes.
    pub(crate) fn prepare(
        &mut self,
        d: &TrackedDevice,
        q: &crate::device::TrackedQueue,
        params: CanopyPrepareParams,
    ) {
        let CanopyPrepareParams {
            eye,
            to_sun,
            frame_index,
            camera_cut,
            allow_on_device,
        } = params;
        self.ensure_stand_in(d, q);
        self.prepared = None;
        self.encoded_work_this_frame = false;
        self.state.slabs_filled_this_frame = 0;

        let active_levels = if allow_on_device {
            self.settings.active_levels()
        } else {
            0
        };
        if active_levels == 0 {
            if self.active.is_some() {
                self.active = None;
                self.tracks.clear();
                self.view_generation = self.view_generation.wrapping_add(1);
            }
            let off = CanopyMediumUniform::default();
            if self.last_uniform != off {
                self.last_uniform = off;
                if let Some(si) = &self.stand_in {
                    q.write_buffer(&si.uniform_buf, 0, bytemuck::bytes_of(&off));
                }
            }
            self.state.enabled = false;
            self.state.levels = 0;
            self.state.bytes = 0;
            self.state.rebuild_remaining_frames = 0;
            return;
        }

        if self.active.as_ref().is_none_or(|a| a.levels != active_levels) {
            self.active = Some(build_active_gpu(d, q, active_levels));
            self.tracks = make_tracks(active_levels);
            self.sun_key = None;
            self.view_generation = self.view_generation.wrapping_add(1);
        }

        let sk = canopy_sun_key(to_sun);
        let sun_changed = self.sun_key.is_some_and(|prev| prev != sk);
        self.sun_key = Some(sk);
        let force_fill = self.proxies_dirty || camera_cut;
        self.proxies_dirty = false;

        let mut dispatch_list: Vec<CanopyDispatchParams> = Vec::new();
        let mut all_splats: Vec<CanopySplatVoxel> = Vec::new();
        let mut fills: Vec<QueuedFill> = Vec::new();
        let mut derives: Vec<QueuedDerive> = Vec::new();
        let mut total_slabs = 0u32;

        for (slot_idx, track) in self.tracks.iter_mut().enumerate() {
            let slice_base = (slot_idx as u32 * CANOPY_CLIPMAP_Y) as i32;
            let layer_idx = slot_idx as i32;
            let cell = track.cell_m;
            let (fill_slabs, derive_slabs, reason) =
                track.plan_step(eye, force_fill, sun_changed, slot_idx, active_levels);
            if let Some(r) = reason {
                self.state.last_rebuild = if camera_cut && r == CanopyRebuildReason::ProxiesChanged {
                    CanopyRebuildReason::CameraCut
                } else {
                    r
                };
                self.state.last_rebuild_frame = frame_index;
            }
            total_slabs += fill_slabs.len() as u32;

            // Coarse 16 m level 1 widens horizontal splat support by +0.75*cell (leaf-area-
            // conserving horizontal prefilter in XZ), so AABB queries expand by `pad_xz`.
            let pad_xz = if cell >= 12.0 { 0.75 * cell } else { 0.0 };

            // Exact vertical local-Y slice bounds `[min_canopy_ly, max_canopy_ly)` of all
            // proxies overlapping this clipmap level: compacts `accum` vertically so fill
            // processes far more Z-slices per chunk inside the 256 KiB scratch buffer, and
            // lets `derive` and `column` skip empty low/high Y slices.
            let lvl_w_min = [
                track.origin_g[0] as f32 * cell - pad_xz,
                track.origin_g[1] as f32 * cell,
                track.origin_g[2] as f32 * cell - pad_xz,
            ];
            let lvl_w_max = [
                (track.origin_g[0] + CANOPY_CLIPMAP_XZ as i32) as f32 * cell + pad_xz,
                (track.origin_g[1] + CANOPY_CLIPMAP_Y as i32) as f32 * cell,
                (track.origin_g[2] + CANOPY_CLIPMAP_XZ as i32) as f32 * cell + pad_xz,
            ];
            let mut min_canopy_gy = track.origin_g[1] + CANOPY_CLIPMAP_Y as i32;
            let mut max_canopy_gy = track.origin_g[1] - 1;
            for proxy in &self.proxies {
                if proxy.overlaps_aabb(lvl_w_min, lvl_w_max) {
                    let bot_gy = (proxy.aabb_min[1] / cell).floor() as i32;
                    let top_gy = ((proxy.aabb_max[1] - 1e-5) / cell).floor() as i32;
                    min_canopy_gy = min_canopy_gy.min(bot_gy);
                    max_canopy_gy = max_canopy_gy.max(top_gy);
                }
            }
            let max_canopy_ly =
                (max_canopy_gy - track.origin_g[1] + 1).clamp(0, CANOPY_CLIPMAP_Y as i32) as u32;
            let min_canopy_ly = (min_canopy_gy - track.origin_g[1]).clamp(0, max_canopy_ly as i32) as u32;
            let active_h = max_canopy_ly.saturating_sub(min_canopy_ly);

            // Subdivide any fill slab exceeding the 256 KiB scratch accumulation buffer.
            for slab in fill_slabs {
                let max_z = if active_h == 0 || slab.dims[0] == 1 {
                    slab.dims[2]
                } else {
                    (ACCUM_MAX_VOXELS / (slab.dims[0] * active_h)).clamp(1, slab.dims[2])
                };
                let mut z_done = 0u32;
                while z_done < slab.dims[2] {
                    let bd = (slab.dims[2] - z_done).min(max_z);
                    let sub_min = [
                        slab.fill_min[0],
                        slab.fill_min[1],
                        slab.fill_min[2] + z_done as i32,
                    ];
                    let sub_dims = [slab.dims[0], slab.dims[1], bd];
                    let w_min = [
                        sub_min[0] as f32 * cell - pad_xz,
                        sub_min[1] as f32 * cell,
                        sub_min[2] as f32 * cell - pad_xz,
                    ];
                    let w_max = [
                        (sub_min[0] + sub_dims[0] as i32) as f32 * cell + pad_xz,
                        (sub_min[1] + sub_dims[1] as i32) as f32 * cell,
                        (sub_min[2] + sub_dims[2] as i32) as f32 * cell + pad_xz,
                    ];

                    let clear_slot = push_dispatch(
                        &mut dispatch_list,
                        CanopyDispatchParams {
                            origin_slice: [
                                track.origin_g[0],
                                track.origin_g[1],
                                track.origin_g[2],
                                slice_base,
                            ],
                            box_min_layer: [sub_min[0], sub_min[1], sub_min[2], layer_idx],
                            box_dims_count: [sub_dims[0], sub_dims[1], sub_dims[2], 0],
                            sun_cell: [to_sun[0], to_sun[1], to_sun[2], cell],
                            splat_range: [0, 0, max_canopy_ly, min_canopy_ly],
                        },
                    );

                    // Collect splats whose widened AABB overlaps this sub-box into one range.
                    let sub_splats_start = all_splats.len();
                    if active_h > 0 {
                        for proxy in &self.proxies {
                            if !proxy.overlaps_aabb(w_min, w_max) {
                                continue;
                            }
                            for sv in proxy.splats_for_cell(cell) {
                                let h = sv.pos_half[3];
                                let h_xz = h + pad_xz;
                                if sv.pos_half[0] + h_xz > w_min[0] + pad_xz
                                    && sv.pos_half[0] - h_xz < w_max[0] - pad_xz
                                    && sv.pos_half[1] + h > w_min[1]
                                    && sv.pos_half[1] - h < w_max[1]
                                    && sv.pos_half[2] + h_xz > w_min[2] + pad_xz
                                    && sv.pos_half[2] - h_xz < w_max[2] - pad_xz
                                {
                                    all_splats.push(*sv);
                                }
                            }
                        }
                    }
                    let count = (all_splats.len() - sub_splats_start) as u32;
                    let splat_dispatch = if count > 0 {
                        let splat_slot = push_dispatch(
                            &mut dispatch_list,
                            CanopyDispatchParams {
                                origin_slice: [
                                    track.origin_g[0],
                                    track.origin_g[1],
                                    track.origin_g[2],
                                    slice_base,
                                ],
                                box_min_layer: [sub_min[0], sub_min[1], sub_min[2], layer_idx],
                                box_dims_count: [sub_dims[0], sub_dims[1], sub_dims[2], 0],
                                sun_cell: [to_sun[0], to_sun[1], to_sun[2], cell],
                                splat_range: [sub_splats_start as u32, count, max_canopy_ly, min_canopy_ly],
                            },
                        );
                        Some((splat_slot, count))
                    } else {
                        None
                    };

                    let resolve_slot = push_dispatch(
                        &mut dispatch_list,
                        CanopyDispatchParams {
                            origin_slice: [
                                track.origin_g[0],
                                track.origin_g[1],
                                track.origin_g[2],
                                slice_base,
                            ],
                            box_min_layer: [sub_min[0], sub_min[1], sub_min[2], layer_idx],
                            box_dims_count: [sub_dims[0], sub_dims[1], sub_dims[2], 0],
                            sun_cell: [to_sun[0], to_sun[1], to_sun[2], cell],
                            splat_range: [0, count, max_canopy_ly, min_canopy_ly],
                        },
                    );
                    fills.push(QueuedFill {
                        clear_slot,
                        resolve_slot,
                        dims: sub_dims,
                        active_h,
                        splat_dispatch,
                    });
                    z_done += bd;
                }
            }

            // Subdivide derive slabs so each copy_buffer_to_texture fits in the 256 KiB scratch buffer.
            for slab in derive_slabs {
                let paired = slab.dims[0] > 1;
                let max_z = if paired { 16 } else { DERIVE_XSLAB_Z_CHUNK };
                let mut z_done = 0u32;
                while z_done < slab.dims[2] {
                    let bd = (slab.dims[2] - z_done).min(max_z);
                    let tz_start = slab.tex_min[2] as u32 + z_done;
                    let sub_dims = [slab.dims[0], slab.dims[1], bd];
                    let derive_slot = push_dispatch(
                        &mut dispatch_list,
                        CanopyDispatchParams {
                            origin_slice: [
                                track.origin_g[0],
                                track.origin_g[1],
                                track.origin_g[2],
                                slice_base,
                            ],
                            box_min_layer: [slab.tex_min[0], 0, tz_start as i32, layer_idx],
                            box_dims_count: [sub_dims[0], sub_dims[1], sub_dims[2], u32::from(paired)],
                            sun_cell: [to_sun[0], to_sun[1], to_sun[2], cell],
                            splat_range: [0, 0, max_canopy_ly, min_canopy_ly],
                        },
                    );
                    let column_slot = push_dispatch(
                        &mut dispatch_list,
                        CanopyDispatchParams {
                            origin_slice: [
                                track.origin_g[0],
                                track.origin_g[1],
                                track.origin_g[2],
                                slice_base,
                            ],
                            box_min_layer: [slab.tex_min[0], 0, tz_start as i32, layer_idx],
                            box_dims_count: [sub_dims[0], sub_dims[1], sub_dims[2], 0],
                            sun_cell: [to_sun[0], to_sun[1], to_sun[2], cell],
                            splat_range: [0, 0, max_canopy_ly, min_canopy_ly],
                        },
                    );
                    derives.push(QueuedDerive {
                        derive_slot,
                        column_slot,
                        tex_origin: [slab.tex_min[0] as u32, slice_base as u32, tz_start],
                        dims: sub_dims,
                    });
                    z_done += bd;
                }
            }
        }

        // Update the sample uniform.
        let total_slices = (active_levels as u32 * CANOPY_CLIPMAP_Y) as f32;
        let (s0_ci, s0_wh) = self.tracks[0].uniform_vectors();
        let (s1_ci, s1_wh) = if active_levels >= 2 {
            self.tracks[1].uniform_vectors()
        } else {
            ([0.0; 4], [0.0; 4])
        };
        let uniform = CanopyMediumUniform {
            ctrl: [
                f32::from(active_levels),
                total_slices,
                if active_levels >= 2 { 1.0 } else { 0.0 },
                1.0,
            ],
            slot0_center_inv: s0_ci,
            slot0_wrap_half: s0_wh,
            slot1_center_inv: s1_ci,
            slot1_wrap_half: s1_wh,
            origin: [eye[0], eye[1], eye[2], 1.0],
        };
        if self.last_uniform != uniform {
            self.last_uniform = uniform;
            if let Some(si) = &self.stand_in {
                q.write_buffer(&si.uniform_buf, 0, bytemuck::bytes_of(&uniform));
            }
        }

        // Pack 256-byte-aligned dispatch uniforms and optional transient splat upload buffer.
        if !fills.is_empty() || !derives.is_empty() {
            let mut dispatch_bytes = vec![0u8; dispatch_list.len() * DISPATCH_STRIDE as usize];
            for (i, item) in dispatch_list.iter().enumerate() {
                let off = i * DISPATCH_STRIDE as usize;
                let src = bytemuck::bytes_of(item);
                dispatch_bytes[off..off + src.len()].copy_from_slice(src);
            }
            if let Some(act) = self.active.as_mut() {
                if dispatch_list.len() > act.dispatch_cap {
                    let new_cap = dispatch_list.len().next_power_of_two().max(64);
                    act.dispatch_buf = d.create_buffer(&wgpu::BufferDescriptor {
                        label: Some("canopy medium dispatch params"),
                        size: new_cap as u64 * DISPATCH_STRIDE,
                        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                        mapped_at_creation: false,
                    });
                    act.dispatch_cap = new_cap;
                    act.params_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("canopy medium params bg"),
                        layout: &act.params_bgl,
                        entries: &[wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                                buffer: &act.dispatch_buf,
                                offset: 0,
                                size: std::num::NonZeroU64::new(size_of::<CanopyDispatchParams>() as u64),
                            }),
                        }],
                    });
                }
                q.write_buffer(&act.dispatch_buf, 0, &dispatch_bytes);
            }
            let transient_fill_bg = if all_splats.is_empty() {
                None
            } else if all_splats.len() <= SPLAT_BATCH_CAP {
                if let Some(act) = &self.active {
                    q.write_buffer(&act.splat_buf, 0, bytemuck::cast_slice(&all_splats));
                }
                None
            } else if let Some(act) = &self.active {
                let raw = bytemuck::cast_slice(&all_splats);
                let buf = d.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("canopy medium splat overflow"),
                    size: raw.len() as u64,
                    usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
                    mapped_at_creation: false,
                });
                q.write_buffer(&buf, 0, raw);
                let bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("canopy medium overflow fill bg"),
                    layout: &act.fill_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: act.scratch_buf.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::TextureView(&act.density_storage_view),
                        },
                    ],
                });
                Some(bg)
            } else {
                None
            };
            self.prepared = Some(PreparedFrame {
                fills,
                derives,
                dispatch_bytes,
                transient_fill_bg,
            });
        }

        self.state.enabled = true;
        self.state.levels = active_levels;
        self.state.bytes = canopy_medium_vram_bytes(active_levels);
        self.state.slabs_filled_this_frame = total_slabs;
        self.state.rebuild_remaining_frames = self
            .tracks
            .iter()
            .map(LevelTrack::rebuild_remaining)
            .max()
            .unwrap_or(0);
    }

    /// Encodes queued `canopy_medium.fill` and `canopy_medium.derive` compute passes into `encoder`.
    /// Always invokes `stamp(encoder, stamp_base + k)` for `k` in `0..3`.
    pub(crate) fn encode(
        &mut self,
        encoder: &mut wgpu::CommandEncoder,
        stamp_base: u32,
        mut stamp: impl FnMut(&mut wgpu::CommandEncoder, u32),
    ) {
        stamp(encoder, stamp_base);
        let Some(prep) = self.prepared.take() else {
            stamp(encoder, stamp_base + 1);
            stamp(encoder, stamp_base + 2);
            return;
        };
        let Some(act) = &self.active else {
            stamp(encoder, stamp_base + 1);
            stamp(encoder, stamp_base + 2);
            return;
        };
        self.encoded_work_this_frame = !prep.fills.is_empty() || !prep.derives.is_empty();
        let _keep = &prep.dispatch_bytes;

        // Stage 1: fill density clipmap slabs (separate compute passes ensure storage barriers
        // between clear, atomic splat, and resolve; empty chunks skip clear and splat).
        if !prep.fills.is_empty() {
            let _span = tracing::info_span!("canopy_medium.fill", chunks = prep.fills.len()).entered();
            let fill_bg = prep.transient_fill_bg.as_ref().unwrap_or(&act.fill_bg);
            for fill in &prep.fills {
                if let Some((splat_slot, count)) = fill.splat_dispatch {
                    let clear_off = fill.clear_slot * DISPATCH_STRIDE as u32;
                    let total_u32s = fill.dims[0] * fill.active_h * fill.dims[2] * 4;
                    {
                        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                            label: Some("canopy_medium.fill.clear"),
                            timestamp_writes: None,
                        });
                        pass.set_pipeline(&act.fill_clear_pipe);
                        pass.set_bind_group(0, &act.params_bg, &[clear_off]);
                        pass.set_bind_group(1, fill_bg, &[]);
                        pass.dispatch_workgroups(total_u32s.div_ceil(64), 1, 1);
                    }
                    let splat_off = splat_slot * DISPATCH_STRIDE as u32;
                    {
                        let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                            label: Some("canopy_medium.fill.splat"),
                            timestamp_writes: None,
                        });
                        pass.set_pipeline(&act.fill_splat_pipe);
                        pass.set_bind_group(0, &act.params_bg, &[splat_off]);
                        pass.set_bind_group(1, fill_bg, &[]);
                        pass.dispatch_workgroups(count.div_ceil(64), 1, 1);
                    }
                }
                let resolve_off = fill.resolve_slot * DISPATCH_STRIDE as u32;
                {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("canopy_medium.fill.resolve"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&act.fill_resolve_pipe);
                    pass.set_bind_group(0, &act.params_bg, &[resolve_off]);
                    pass.set_bind_group(1, fill_bg, &[]);
                    pass.dispatch_workgroups(
                        fill.dims[0].div_ceil(4),
                        fill.dims[1].div_ceil(4),
                        fill.dims[2].div_ceil(4),
                    );
                }
            }
        }
        stamp(encoder, stamp_base + 1);

        // Stage 2: derive T/V via 3D DDA, copy packed RG8 into derived_tex, and update column map.
        if !prep.derives.is_empty() {
            let _span = tracing::info_span!("canopy_medium.derive", chunks = prep.derives.len()).entered();
            for drv in &prep.derives {
                let drv_off = drv.derive_slot * DISPATCH_STRIDE as u32;
                {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("canopy_medium.derive"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&act.derive_pipe);
                    pass.set_bind_group(0, &act.params_bg, &[drv_off]);
                    pass.set_bind_group(1, &act.empty_bg, &[]);
                    pass.set_bind_group(2, &act.derive_bg, &[]);
                    pass.dispatch_workgroups(drv.dims[0].div_ceil(8), drv.dims[1], drv.dims[2].div_ceil(8));
                }
                encoder.copy_buffer_to_texture(
                    wgpu::TexelCopyBufferInfo {
                        buffer: &act.scratch_buf,
                        layout: wgpu::TexelCopyBufferLayout {
                            offset: 0,
                            bytes_per_row: Some(DERIVE_BYTES_PER_ROW),
                            rows_per_image: Some(drv.dims[1]),
                        },
                    },
                    wgpu::TexelCopyTextureInfo {
                        texture: &act.derived_tex,
                        mip_level: 0,
                        origin: wgpu::Origin3d {
                            x: drv.tex_origin[0],
                            y: drv.tex_origin[1],
                            z: drv.tex_origin[2],
                        },
                        aspect: wgpu::TextureAspect::All,
                    },
                    wgpu::Extent3d {
                        width: drv.dims[0],
                        height: drv.dims[1],
                        depth_or_array_layers: drv.dims[2],
                    },
                );
                let col_off = drv.column_slot * DISPATCH_STRIDE as u32;
                {
                    let mut pass = encoder.begin_compute_pass(&wgpu::ComputePassDescriptor {
                        label: Some("canopy_medium.column"),
                        timestamp_writes: None,
                    });
                    pass.set_pipeline(&act.column_pipe);
                    pass.set_bind_group(0, &act.params_bg, &[col_off]);
                    pass.set_bind_group(1, &act.empty_bg, &[]);
                    pass.set_bind_group(2, &act.empty_bg, &[]);
                    pass.set_bind_group(3, &act.column_bg, &[]);
                    pass.dispatch_workgroups(drv.dims[0].div_ceil(8), drv.dims[2].div_ceil(8), 1);
                }
            }
        }
        stamp(encoder, stamp_base + 2);
    }
}

fn push_dispatch(list: &mut Vec<CanopyDispatchParams>, params: CanopyDispatchParams) -> u32 {
    let idx = list.len() as u32;
    list.push(params);
    idx
}

fn make_tracks(active_levels: u8) -> Vec<LevelTrack> {
    match active_levels {
        0 => Vec::new(),
        1 => vec![LevelTrack::new(CANOPY_LEVEL1_CELL_M)],
        _ => vec![
            LevelTrack::new(CANOPY_LEVEL0_CELL_M),
            LevelTrack::new(CANOPY_LEVEL1_CELL_M),
        ],
    }
}

fn build_active_gpu(d: &TrackedDevice, q: &crate::device::TrackedQueue, levels: u8) -> ActiveGpu {
    let lv = u32::from(levels).clamp(1, 2);
    let total_y = CANOPY_CLIPMAP_Y * lv;
    let extent_3d = wgpu::Extent3d {
        width: CANOPY_CLIPMAP_XZ,
        height: total_y,
        depth_or_array_layers: CANOPY_CLIPMAP_XZ,
    };

    let density_tex = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("canopy medium density 3d"),
        size: extent_3d,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let density_storage_view = density_tex.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D3),
        ..Default::default()
    });
    let density_sampled_view = density_tex.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D3),
        ..Default::default()
    });

    let derived_tex = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("canopy medium derived tv 3d"),
        size: extent_3d,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D3,
        format: wgpu::TextureFormat::Rg8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST
            | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    // Initialize derived T/V to open sky (255, 255) so slices not yet derived during a spread
    // rebuild read neutral unoccluded light instead of black.
    let init_slice = vec![255u8; (DERIVE_BYTES_PER_ROW * total_y) as usize];
    for z in 0..CANOPY_CLIPMAP_XZ {
        q.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &derived_tex,
                mip_level: 0,
                origin: wgpu::Origin3d { x: 0, y: 0, z },
                aspect: wgpu::TextureAspect::All,
            },
            &init_slice,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(DERIVE_BYTES_PER_ROW),
                rows_per_image: Some(total_y),
            },
            wgpu::Extent3d {
                width: CANOPY_CLIPMAP_XZ,
                height: total_y,
                depth_or_array_layers: 1,
            },
        );
    }
    let derived_view = derived_tex.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D3),
        ..Default::default()
    });

    let column_tex = d.create_texture(&wgpu::TextureDescriptor {
        label: Some("canopy medium column array"),
        size: wgpu::Extent3d {
            width: CANOPY_CLIPMAP_XZ,
            height: CANOPY_CLIPMAP_XZ,
            depth_or_array_layers: lv,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::STORAGE_BINDING
            | wgpu::TextureUsages::TEXTURE_BINDING
            | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let column_storage_view = column_tex.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });
    let column_sampled_view = column_tex.create_view(&wgpu::TextureViewDescriptor {
        dimension: Some(wgpu::TextureViewDimension::D2Array),
        ..Default::default()
    });

    let splat_buf = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("canopy medium splats"),
        size: (SPLAT_BATCH_CAP * size_of::<CanopySplatVoxel>()) as u64,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let scratch_buf = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("canopy medium scratch"),
        size: SCRATCH_BYTES,
        usage: wgpu::BufferUsages::STORAGE | wgpu::BufferUsages::COPY_SRC,
        mapped_at_creation: false,
    });
    let dispatch_cap = 128usize;
    let dispatch_buf = d.create_buffer(&wgpu::BufferDescriptor {
        label: Some("canopy medium dispatch params"),
        size: dispatch_cap as u64 * DISPATCH_STRIDE,
        usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });

    let module = d.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: Some("canopy_medium.wgsl"),
        source: crate::wgsl_source(include_str!("../../shaders/canopy_medium.wgsl")),
    });

    let params_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("canopy medium params bgl"),
        entries: &[wgpu::BindGroupLayoutEntry {
            binding: 0,
            visibility: wgpu::ShaderStages::COMPUTE,
            ty: wgpu::BindingType::Buffer {
                ty: wgpu::BufferBindingType::Uniform,
                has_dynamic_offset: true,
                min_binding_size: std::num::NonZeroU64::new(size_of::<CanopyDispatchParams>() as u64),
            },
            count: None,
        }],
    });
    let empty_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("canopy medium empty bgl"),
        entries: &[],
    });
    let fill_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("canopy medium fill bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: true },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::WriteOnly,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    view_dimension: wgpu::TextureViewDimension::D3,
                },
                count: None,
            },
        ],
    });
    let derive_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("canopy medium derive bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D3,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Storage { read_only: false },
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            },
        ],
    });
    let column_bgl = d.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
        label: Some("canopy medium column bgl"),
        entries: &[
            wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D3,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 1,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::Texture {
                    sample_type: wgpu::TextureSampleType::Float { filterable: false },
                    view_dimension: wgpu::TextureViewDimension::D3,
                    multisampled: false,
                },
                count: None,
            },
            wgpu::BindGroupLayoutEntry {
                binding: 2,
                visibility: wgpu::ShaderStages::COMPUTE,
                ty: wgpu::BindingType::StorageTexture {
                    access: wgpu::StorageTextureAccess::WriteOnly,
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    view_dimension: wgpu::TextureViewDimension::D2Array,
                },
                count: None,
            },
        ],
    });

    let fill_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("canopy medium fill layout"),
        bind_group_layouts: &[Some(&params_bgl), Some(&fill_bgl)],
        immediate_size: 0,
    });
    let derive_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("canopy medium derive layout"),
        bind_group_layouts: &[Some(&params_bgl), Some(&empty_bgl), Some(&derive_bgl)],
        immediate_size: 0,
    });
    let column_layout = d.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
        label: Some("canopy medium column layout"),
        bind_group_layouts: &[
            Some(&params_bgl),
            Some(&empty_bgl),
            Some(&empty_bgl),
            Some(&column_bgl),
        ],
        immediate_size: 0,
    });

    let make_pipe = |label: &str, layout: &wgpu::PipelineLayout, entry: &str| {
        d.create_compute_pipeline(&wgpu::ComputePipelineDescriptor {
            label: Some(label),
            layout: Some(layout),
            module: &module,
            entry_point: Some(entry),
            compilation_options: Default::default(),
            cache: None,
        })
    };

    let fill_clear_pipe = make_pipe("canopy_medium.fill_clear", &fill_layout, "cs_fill_clear");
    let fill_splat_pipe = make_pipe("canopy_medium.fill_splat", &fill_layout, "cs_fill_splat");
    let fill_resolve_pipe = make_pipe("canopy_medium.fill_resolve", &fill_layout, "cs_fill_resolve");
    let derive_pipe = make_pipe("canopy_medium.derive", &derive_layout, "cs_derive");
    let column_pipe = make_pipe("canopy_medium.column", &column_layout, "cs_column");

    let params_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("canopy medium params bg"),
        layout: &params_bgl,
        entries: &[wgpu::BindGroupEntry {
            binding: 0,
            resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                buffer: &dispatch_buf,
                offset: 0,
                size: std::num::NonZeroU64::new(size_of::<CanopyDispatchParams>() as u64),
            }),
        }],
    });
    let empty_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("canopy medium empty bg"),
        layout: &empty_bgl,
        entries: &[],
    });
    let fill_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("canopy medium fill bg"),
        layout: &fill_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: splat_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: scratch_buf.as_entire_binding(),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&density_storage_view),
            },
        ],
    });
    let derive_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("canopy medium derive bg"),
        layout: &derive_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&density_sampled_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: scratch_buf.as_entire_binding(),
            },
        ],
    });
    let column_bg = d.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("canopy medium column bg"),
        layout: &column_bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&density_sampled_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&derived_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::TextureView(&column_storage_view),
            },
        ],
    });

    ActiveGpu {
        levels: lv as u8,
        _density_tex: density_tex,
        density_storage_view,
        _density_sampled_view: density_sampled_view,
        derived_tex,
        derived_view,
        _column_tex: column_tex,
        _column_storage_view: column_storage_view,
        column_sampled_view,
        splat_buf,
        scratch_buf,
        dispatch_buf,
        dispatch_cap,
        params_bgl,
        params_bg,
        empty_bg,
        fill_bgl,
        fill_bg,
        derive_bg,
        column_bg,
        fill_clear_pipe,
        fill_splat_pipe,
        fill_resolve_pipe,
        derive_pipe,
        column_pipe,
    }
}

/// Shader-contract rows matching [`CanopyDispatchParams`], [`CanopySplatVoxel`], and
/// [`CanopyMediumUniform`] against `canopy_medium.wgsl` and `lab_forward.wgsl`.
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![
        crate::contract_row!(
            "canopy_medium.wgsl",
            "CanopyDispatchParams",
            CanopyDispatchParams {
                origin_slice,
                box_min_layer,
                box_dims_count,
                sun_cell,
                splat_range
            }
        ),
        crate::contract_row!(
            "canopy_medium.wgsl",
            "CanopySplatVoxel",
            CanopySplatVoxel {
                pos_half,
                albedo_area
            }
        ),
        crate::contract_row!(
            "lab_forward.wgsl",
            "CanopyMediumUniform",
            CanopyMediumUniform {
                ctrl,
                slot0_center_inv,
                slot0_wrap_half,
                slot1_center_inv,
                slot1_wrap_half,
                origin
            }
        ),
    ]
}
