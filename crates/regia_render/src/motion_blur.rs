// SPDX-License-Identifier: MIT OR Apache-2.0
// Portions ported from Bevy (https://github.com/bevyengine/bevy, commit fd98063),
// crates/bevy_post_process/src/motion_blur/{mod,pipeline}.rs. Copyright (c) Bevy contributors,
// dual-licensed MIT OR Apache-2.0; used here under the MIT licence (see docs/ported-sources.toml).
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Per-object, per-pixel motion blur along the velocity target (`shaders/motion_blur.wgsl`) with
//! tile-based foreground silhouette reconstruction (ADR-15937).
//!
//! Set [`MotionBlur`] on a view's [`PostSettings`](crate::PostSettings) (a game sets it through a
//! camera's [`PhysicalCamera`](crate::PhysicalCamera), and may customize the velocity clamp with
//! [`MotionBlurSettings`]) to blur each pixel along its motion over the time the shutter is open.
//!
//! The pass runs a separable 16-pixel tile-maximum reduction (`fs_tile_max_x`, `fs_tile_max_y`)
//! followed by a distance-gated separable neighborhood maximum (`fs_neighbor_max_x`,
//! `fs_neighbor_max_y`) before the full-resolution reconstruction gather (`fs_main`), following
//! McGuire et al. ("A Reconstruction Filter for Plausible Motion Blur", I3D 2012) and Guertin
//! et al. ("A Fast and Stable Feature-Aware Motion Blur Filter", HPG 2014). Foreground objects
//! moving rapidly past a slower or stationary background scatter smoothly across their silhouette
//! edges without tile-boundary seams, while exposure vectors are clamped isotropically in output
//! pixels to [`MotionBlur::max_blur_fraction`] of the frame height.
//!
//! The pass reads the velocity target the temporal resolve writes, so it runs on frames with TAA
//! (every desktop and Deck preset) and is skipped otherwise.
//!
//! A single object limits its blur with [`crate::ObjectMotionBlur`].

use crate::RenderError;
use crate::device::TrackedDevice;
use crate::frame_work::counted::*;
use crate::object_motion_blur::{ObjectBlurRows, ObjectBlurUniform};
use regia_app::prelude::*;

/// Output pixels per velocity tile edge (`TILE` in `shaders/motion_blur.wgsl`).
const TILE: u32 = 16;
/// Largest tile dilation reach supported by `shaders/motion_blur.wgsl` (`MAX_TILE_REACH`).
const MAX_TILE_REACH: u32 = 16;
/// Format of the tile-maximum and neighborhood-maximum velocity targets (clamped exposure pixels).
const TILE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg16Float;

/// Motion blur of one view.
///
/// # Example
///
/// ```
/// use regia_render::MotionBlur;
///
/// // A 180° shutter: objects blur over half the distance they move in a frame.
/// let blur = MotionBlur::default();
/// assert_eq!(blur.shutter_angle, 0.5);
/// assert!(blur.is_active());
/// assert!(!MotionBlur { samples: 0, ..blur }.is_active());
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MotionBlur {
    /// The strength of motion blur, the fraction of a frame the shutter is open: `0.5` is a 180°
    /// shutter (24 fps film is commonly 0.125–0.5).
    ///
    /// The blur is tied to the frame rate on purpose: above `1.0` an object's blur stretches
    /// farther than it travelled in the frame, which is non-physical (allowed for artistic
    /// reasons). To emulate 24 fps film at 60 fps, use `60 / 24 × 0.5 = 1.25` and accept the
    /// stretching.
    pub shutter_angle: f32,
    /// Samples per direction: the pass takes `2 × samples` taps per pixel, spread over the blur
    /// with a per-pixel jitter; `0` disables the blur. This is the least it takes: a blur longer
    /// than `8 × samples` pixels takes more, up to [`Self::MAX_SAMPLES`]. While the count is still
    /// under that cap the taps stay at most 4 px apart. At the cap the gap is `height / 256`
    /// pixels for a blur at [`Self::MAX_BLUR_FRACTION`] of the frame height.
    pub samples: u32,
    /// Longest blur (the whole exposure vector) as a fraction of the frame height
    /// ([`Self::MAX_BLUR_FRACTION`] by default, clamped to [`Self::MAX_BLUR_FRACTION_RANGE`]).
    ///
    /// Velocity vectors are clamped isotropically in output pixels to `max_blur_fraction × height`
    /// before tile reduction and reconstruction so objects moving at extreme speed (for example
    /// 120–150 m/s past nearby geometry) keep a bounded, continuous trail instead of vanishing.
    pub max_blur_fraction: f32,
}

impl Default for MotionBlur {
    fn default() -> Self {
        Self {
            shutter_angle: 0.5,
            samples: 1,
            max_blur_fraction: Self::MAX_BLUR_FRACTION,
        }
    }
}

impl MotionBlur {
    /// Largest [`Self::samples`] the pass takes (the shader loop is `2 × samples` long).
    pub const MAX_SAMPLES: u32 = 16;

    /// Default longest blur, the whole exposure vector, as a fraction of the frame height (135 px
    /// at 1080p). A faster pixel blurs this far along its motion: a teleported object, a hitch
    /// frame or a spinning prop otherwise sampled pixels across the frame, and an object faster
    /// than the frame vanished.
    pub const MAX_BLUR_FRACTION: f32 = 0.125;

    /// Allowed range for [`Self::max_blur_fraction`]: at least 0.5 % of frame height, at most 25 %.
    pub const MAX_BLUR_FRACTION_RANGE: (f32, f32) = (0.005, 0.25);

    /// Widest gap, pixels, between the taps of a long blur: a blur longer than
    /// `2 × samples × SAMPLE_SPACING_PX` takes more samples, up to [`Self::MAX_SAMPLES`]
    /// (`SAMPLE_SPACING` in `shaders/motion_blur.wgsl`).
    pub const SAMPLE_SPACING_PX: f32 = 4.0;

    /// A shutter angle in degrees (180° is `0.5`).
    #[must_use]
    pub fn from_shutter_degrees(degrees: f32, samples: u32) -> Self {
        Self {
            shutter_angle: degrees / 360.0,
            samples,
            max_blur_fraction: Self::MAX_BLUR_FRACTION,
        }
    }

    /// Returns a copy with [`Self::max_blur_fraction`] set to `fraction` (clamped at draw time
    /// to [`Self::MAX_BLUR_FRACTION_RANGE`]).
    #[must_use]
    pub fn with_max_blur_fraction(mut self, fraction: f32) -> Self {
        self.max_blur_fraction = fraction;
        self
    }

    /// [`Self::max_blur_fraction`] sanitized into [`Self::MAX_BLUR_FRACTION_RANGE`], falling back
    /// to [`Self::MAX_BLUR_FRACTION`] when non-finite or non-positive.
    #[must_use]
    pub fn sanitized_max_blur_fraction(&self) -> f32 {
        sanitize_max_blur_fraction(self.max_blur_fraction)
    }

    /// `true` when the pass changes pixels: a positive, finite shutter and at least one sample.
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.samples > 0 && self.shutter_angle > 0.0 && self.shutter_angle.is_finite()
    }
}

/// Sanitizes a blur fraction into [`MotionBlur::MAX_BLUR_FRACTION_RANGE`].
fn sanitize_max_blur_fraction(fraction: f32) -> f32 {
    if fraction.is_finite() && fraction > 0.0 {
        fraction.clamp(
            MotionBlur::MAX_BLUR_FRACTION_RANGE.0,
            MotionBlur::MAX_BLUR_FRACTION_RANGE.1,
        )
    } else {
        MotionBlur::MAX_BLUR_FRACTION
    }
}

/// Optional camera component customizing high-speed motion blur clamping alongside
/// [`PhysicalCamera`](crate::PhysicalCamera) without altering the frozen `physical-camera` v1
/// schema (ADR-15937).
#[derive(Component, Reflect, Debug, Clone, Copy, PartialEq)]
#[reflect(Component, Default, Clone)]
#[type_path = "regia_render::motion_blur"]
pub struct MotionBlurSettings {
    /// Maximum blur length (whole exposure vector) as a fraction of the frame height
    /// ([`MotionBlur::MAX_BLUR_FRACTION_RANGE`]).
    pub max_blur_fraction: f32,
}

impl Default for MotionBlurSettings {
    fn default() -> Self {
        Self {
            max_blur_fraction: MotionBlur::MAX_BLUR_FRACTION,
        }
    }
}

impl MotionBlurSettings {
    /// Returns [`Self::max_blur_fraction`] clamped to [`MotionBlur::MAX_BLUR_FRACTION_RANGE`].
    #[must_use]
    pub fn sanitized_max_blur_fraction(&self) -> f32 {
        sanitize_max_blur_fraction(self.max_blur_fraction)
    }
}

/// The tile grid dimensions of an output `width × height`.
fn tile_grid(width: u32, height: u32) -> (u32, u32) {
    (width.div_ceil(TILE).max(1), height.div_ceil(TILE).max(1))
}

/// Tile dilation reach for a maximum blur length `max_blur_px` (whole exposure vector, pixels):
/// covers the full half-blur radius plus one tile margin for per-pixel tile-lookup jitter.
fn tile_reach(max_blur_px: f32) -> u32 {
    let half_tiles = (0.5 * max_blur_px / TILE as f32).ceil() as u32;
    (half_tiles + 1).clamp(1, MAX_TILE_REACH)
}

/// The uniform of `shaders/motion_blur.wgsl`.
#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct MotionBlurUniform {
    shutter_angle: f32,
    samples: u32,
    frame: u32,
    /// Capped blur length as a fraction of frame height.
    max_blur: f32,
    /// Near clip plane, metres.
    near: f32,
    /// `near / far`, or 0 for an infinite far plane.
    near_over_far: f32,
    /// Tile dilation reach in 16-px tiles.
    tile_reach: u32,
    /// Output colour width, pixels.
    output_width: f32,
    /// Output colour height, pixels.
    output_height: f32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
}

/// Pipelines, layouts, sampler and uniform of the pass.
struct Gpu {
    tile_bgl: wgpu::BindGroupLayout,
    bgl: wgpu::BindGroupLayout,
    tile_max_x: wgpu::RenderPipeline,
    tile_max_y: wgpu::RenderPipeline,
    neighbor_max_x: wgpu::RenderPipeline,
    neighbor_max_y: wgpu::RenderPipeline,
    pipeline: wgpu::RenderPipeline,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    /// Limits of single objects ([`crate::ObjectMotionBlur`]).
    objects: wgpu::Buffer,
}

/// Size-dependent intermediate velocity tile targets.
struct Tiles {
    size: (u32, u32),
    _textures: [wgpu::Texture; 4],
    tile_x: wgpu::TextureView,
    tile_max: wgpu::TextureView,
    neighbor_x: wgpu::TextureView,
    neighbor_max: wgpu::TextureView,
}

/// The motion blur pass. Created on the first frame that needs it.
#[derive(Default)]
pub(crate) struct MotionBlurPass {
    gpu: Option<Gpu>,
    tiles: Option<Tiles>,
    /// Tile pass bind groups keyed by the input and depth texture views.
    tile_bg_cache: crate::bind_cache::BindCache<(wgpu::TextureView, wgpu::TextureView)>,
    /// Main reconstruction bind groups keyed by colour, velocity, depth and neighbor-max views.
    bg_cache: crate::bind_cache::BindCache<(
        wgpu::TextureView,
        wgpu::TextureView,
        wgpu::TextureView,
        wgpu::TextureView,
    )>,
}

impl MotionBlurPass {
    fn ensure(&mut self, device: &TrackedDevice) -> Result<(), RenderError> {
        if self.gpu.is_none() {
            let module = crate::lens::shader_module(
                device,
                "motion blur",
                include_str!("../shaders/motion_blur.wgsl"),
                "motion_blur.wgsl",
                &[],
            )?;
            let tile_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("motion blur tile bgl"),
                entries: &[
                    crate::lens::color_entry(1),
                    crate::lens::depth_entry(2),
                    crate::lens::sampler_entry(3),
                    crate::lens::uniform_entry(4),
                    crate::lens::uniform_entry(6),
                ],
            });
            let tile_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("motion blur tile layout"),
                bind_group_layouts: &[Some(&tile_bgl)],
                immediate_size: 0,
            });
            let tile_max_x = crate::lens::fullscreen_pipeline_formats(
                device,
                "motion blur tile max x",
                &tile_layout,
                &module,
                "fs_tile_max_x",
                &[TILE_FORMAT],
            );
            let tile_max_y = crate::lens::fullscreen_pipeline_formats(
                device,
                "motion blur tile max y",
                &tile_layout,
                &module,
                "fs_tile_max_y",
                &[TILE_FORMAT],
            );
            let neighbor_max_x = crate::lens::fullscreen_pipeline_formats(
                device,
                "motion blur neighbor max x",
                &tile_layout,
                &module,
                "fs_neighbor_max_x",
                &[TILE_FORMAT],
            );
            let neighbor_max_y = crate::lens::fullscreen_pipeline_formats(
                device,
                "motion blur neighbor max y",
                &tile_layout,
                &module,
                "fs_neighbor_max_y",
                &[TILE_FORMAT],
            );

            let bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("motion blur bgl"),
                entries: &[
                    crate::lens::color_entry(0),
                    crate::lens::color_entry(1),
                    crate::lens::depth_entry(2),
                    crate::lens::sampler_entry(3),
                    crate::lens::uniform_entry(4),
                    crate::lens::color_entry(5),
                    crate::lens::uniform_entry(6),
                ],
            });
            let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
                label: Some("motion blur layout"),
                bind_group_layouts: &[Some(&bgl)],
                immediate_size: 0,
            });
            let pipeline =
                crate::lens::fullscreen_pipeline(device, "motion blur", &layout, &module, "fs_main", 1);
            let params = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("motion blur params"),
                size: std::mem::size_of::<MotionBlurUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            let objects = device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("motion blur objects"),
                size: std::mem::size_of::<ObjectBlurUniform>() as u64,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            });
            self.gpu = Some(Gpu {
                tile_bgl,
                bgl,
                tile_max_x,
                tile_max_y,
                neighbor_max_x,
                neighbor_max_y,
                pipeline,
                sampler: crate::lens::linear_sampler(device, "motion blur sampler"),
                params,
                objects,
            });
        }
        Ok(())
    }

    fn ensure_tiles(&mut self, device: &TrackedDevice, size: (u32, u32)) {
        let size = (size.0.max(1), size.1.max(1));
        if self.tiles.as_ref().is_some_and(|t| t.size == size) {
            return;
        }
        let (tile_w, tile_h) = tile_grid(size.0, size.1);
        let make = |label: &str, w: u32, h: u32| {
            let texture = device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d {
                    width: w,
                    height: h,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: TILE_FORMAT,
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            (texture, view)
        };
        let (tx_tex, tile_x) = make("motion blur tile x", tile_w, size.1);
        let (tm_tex, tile_max) = make("motion blur tile max", tile_w, tile_h);
        let (nx_tex, neighbor_x) = make("motion blur neighbor x", tile_w, tile_h);
        let (nm_tex, neighbor_max) = make("motion blur neighbor max", tile_w, tile_h);
        self.tiles = Some(Tiles {
            size,
            _textures: [tx_tex, tm_tex, nx_tex, nm_tex],
            tile_x,
            tile_max,
            neighbor_x,
            neighbor_max,
        });
    }

    /// Records the blur of `src` into `dest` (same `size`). `velocity` and `depth` are the scene's
    /// targets, at the render size (which may be below the colour's). `depth_planes` is
    /// `(near, far)` in metres for linearized depth comparison, and `objects` are the limits
    /// `velocity` is tagged with.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record(
        &mut self,
        device: &TrackedDevice,
        belt: &mut crate::staging::StagingBelt,
        encoder: &mut wgpu::CommandEncoder,
        src: &wgpu::TextureView,
        size: (u32, u32),
        velocity: &wgpu::TextureView,
        depth: &wgpu::TextureView,
        dest: &wgpu::TextureView,
        settings: &MotionBlur,
        depth_planes: (f32, f32),
        frame: u64,
        objects: ObjectBlurRows<'_>,
    ) -> Result<(), RenderError> {
        let _span = tracing::info_span!("motion_blur").entered();
        let _crumb = crate::breadcrumbs::frame_pass("motion_blur");
        self.ensure(device)?;
        self.ensure_tiles(device, size);
        let Self {
            gpu: Some(gpu),
            tiles: Some(tiles),
            tile_bg_cache,
            bg_cache,
        } = self
        else {
            return Ok(());
        };
        let (width, height) = tiles.size;
        let max_blur = settings.sanitized_max_blur_fraction();
        let max_blur_px = max_blur * height as f32;
        let near = if depth_planes.0.is_finite() && depth_planes.0 > 0.0 {
            depth_planes.0
        } else {
            crate::view_math::FALLBACK_NEAR
        };
        let near_over_far = if depth_planes.1.is_finite() && depth_planes.1 > near {
            near / depth_planes.1
        } else {
            0.0
        };
        let uniform = MotionBlurUniform {
            shutter_angle: settings.shutter_angle,
            samples: settings.samples.min(MotionBlur::MAX_SAMPLES),
            frame: (frame % 64) as u32,
            max_blur,
            near,
            near_over_far,
            tile_reach: tile_reach(max_blur_px),
            output_width: width as f32,
            output_height: height as f32,
            _pad0: 0,
            _pad1: 0,
            _pad2: 0,
        };
        belt.write(device, encoder, &gpu.params, 0, bytemuck::bytes_of(&uniform));
        let (head, rows) = objects;
        belt.write(device, encoder, &gpu.objects, 0, bytemuck::bytes_of(head));
        let rows = &rows[..rows.len().min(head.count[0] as usize)];
        if !rows.is_empty() {
            let offset = std::mem::offset_of!(ObjectBlurUniform, entries) as u64;
            belt.write(device, encoder, &gpu.objects, offset, bytemuck::cast_slice(rows));
        }

        let mut tile_bg = |input: &wgpu::TextureView| {
            tile_bg_cache.get_or_insert_with((input.clone(), depth.clone()), || {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("motion blur tile bind group"),
                    layout: &gpu.tile_bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(input),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::TextureView(depth),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::Sampler(&gpu.sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: gpu.params.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: gpu.objects.as_entire_binding(),
                        },
                    ],
                })
            })
        };

        // 1. Separable 16 x 16 tile maximum.
        {
            let bg = tile_bg(velocity);
            let mut pass = crate::lens::begin_fullscreen(encoder, "motion blur tile max x", &[&tiles.tile_x]);
            pass.counted_set_pipeline(&gpu.tile_max_x);
            pass.counted_set_bind_group(0, &bg, &[]);
            pass.counted_draw(0..3, 0..1);
        }
        {
            let bg = tile_bg(&tiles.tile_x);
            let mut pass =
                crate::lens::begin_fullscreen(encoder, "motion blur tile max y", &[&tiles.tile_max]);
            pass.counted_set_pipeline(&gpu.tile_max_y);
            pass.counted_set_bind_group(0, &bg, &[]);
            pass.counted_draw(0..3, 0..1);
        }
        // 2. Distance-gated separable neighborhood maximum.
        {
            let bg = tile_bg(&tiles.tile_max);
            let mut pass =
                crate::lens::begin_fullscreen(encoder, "motion blur neighbor max x", &[&tiles.neighbor_x]);
            pass.counted_set_pipeline(&gpu.neighbor_max_x);
            pass.counted_set_bind_group(0, &bg, &[]);
            pass.counted_draw(0..3, 0..1);
        }
        {
            let bg = tile_bg(&tiles.neighbor_x);
            let mut pass =
                crate::lens::begin_fullscreen(encoder, "motion blur neighbor max y", &[&tiles.neighbor_max]);
            pass.counted_set_pipeline(&gpu.neighbor_max_y);
            pass.counted_set_bind_group(0, &bg, &[]);
            pass.counted_draw(0..3, 0..1);
        }

        // 3. Full-resolution reconstruction gather.
        let bind_group = bg_cache.get_or_insert_with(
            (
                src.clone(),
                velocity.clone(),
                depth.clone(),
                tiles.neighbor_max.clone(),
            ),
            || {
                device.create_bind_group(&wgpu::BindGroupDescriptor {
                    label: Some("motion blur bind group"),
                    layout: &gpu.bgl,
                    entries: &[
                        wgpu::BindGroupEntry {
                            binding: 0,
                            resource: wgpu::BindingResource::TextureView(src),
                        },
                        wgpu::BindGroupEntry {
                            binding: 1,
                            resource: wgpu::BindingResource::TextureView(velocity),
                        },
                        wgpu::BindGroupEntry {
                            binding: 2,
                            resource: wgpu::BindingResource::TextureView(depth),
                        },
                        wgpu::BindGroupEntry {
                            binding: 3,
                            resource: wgpu::BindingResource::Sampler(&gpu.sampler),
                        },
                        wgpu::BindGroupEntry {
                            binding: 4,
                            resource: gpu.params.as_entire_binding(),
                        },
                        wgpu::BindGroupEntry {
                            binding: 5,
                            resource: wgpu::BindingResource::TextureView(&tiles.neighbor_max),
                        },
                        wgpu::BindGroupEntry {
                            binding: 6,
                            resource: gpu.objects.as_entire_binding(),
                        },
                    ],
                })
            },
        );
        let mut pass = crate::lens::begin_fullscreen(encoder, "motion blur", &[dest]);
        pass.counted_set_pipeline(&gpu.pipeline);
        pass.counted_set_bind_group(0, &bind_group, &[]);
        pass.counted_draw(0..3, 0..1);
        Ok(())
    }
}

/// Rust and WGSL struct rows of this module (`shader_contract`, ADR-3002).
pub(crate) fn contract_rows() -> Vec<crate::ContractRow> {
    vec![crate::contract_row!(
        "motion_blur.wgsl",
        "MotionBlurParams",
        MotionBlurUniform {
            shutter_angle,
            samples,
            frame,
            max_blur,
            near,
            near_over_far,
            tile_reach,
            output_width,
            output_height,
            _pad0,
            _pad1,
            _pad2
        }
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn degrees_map_to_the_shutter_fraction() {
        let blur = MotionBlur::from_shutter_degrees(180.0, 2);
        assert!((blur.shutter_angle - 0.5).abs() < 1e-6);
        assert_eq!(blur.samples, 2);
        assert_eq!(blur.max_blur_fraction, MotionBlur::MAX_BLUR_FRACTION);
        assert!((MotionBlur::from_shutter_degrees(45.0, 1).shutter_angle - 0.125).abs() < 1e-6);
    }

    #[test]
    fn zero_samples_or_shutter_is_inactive() {
        assert!(MotionBlur::default().is_active());
        assert!(
            !MotionBlur {
                shutter_angle: 0.0,
                samples: 4,
                ..MotionBlur::default()
            }
            .is_active()
        );
        assert!(
            !MotionBlur {
                shutter_angle: f32::NAN,
                samples: 4,
                ..MotionBlur::default()
            }
            .is_active()
        );
        assert!(
            !MotionBlur {
                shutter_angle: 0.5,
                samples: 0,
                ..MotionBlur::default()
            }
            .is_active()
        );
    }

    #[test]
    fn max_blur_fraction_sanitizes_to_range() {
        assert_eq!(
            MotionBlur::default()
                .with_max_blur_fraction(0.0)
                .sanitized_max_blur_fraction(),
            MotionBlur::MAX_BLUR_FRACTION
        );
        assert_eq!(
            MotionBlur::default()
                .with_max_blur_fraction(f32::NAN)
                .sanitized_max_blur_fraction(),
            MotionBlur::MAX_BLUR_FRACTION
        );
        assert_eq!(
            MotionBlur::default()
                .with_max_blur_fraction(0.001)
                .sanitized_max_blur_fraction(),
            MotionBlur::MAX_BLUR_FRACTION_RANGE.0
        );
        assert_eq!(
            MotionBlur::default()
                .with_max_blur_fraction(0.8)
                .sanitized_max_blur_fraction(),
            MotionBlur::MAX_BLUR_FRACTION_RANGE.1
        );
        assert_eq!(
            MotionBlur::default()
                .with_max_blur_fraction(0.2)
                .sanitized_max_blur_fraction(),
            0.2
        );
    }

    #[test]
    fn tile_reach_covers_half_blur_plus_jitter_margin() {
        // 135 px at 1080p: half is 67.5 px -> ceil(67.5/16) = 5 -> +1 margin = 6 tiles.
        assert_eq!(tile_reach(135.0), 6);
        // Very small blur still dilates by at least 2 tiles (1 + 1 margin).
        assert_eq!(tile_reach(4.0), 2);
        // Extreme blur clamps to MAX_TILE_REACH.
        assert_eq!(tile_reach(4000.0), MAX_TILE_REACH);
    }

    #[test]
    fn uniform_is_sixteen_byte_aligned() {
        assert_eq!(std::mem::size_of::<MotionBlurUniform>(), 48);
        assert!(std::mem::size_of::<MotionBlurUniform>().is_multiple_of(16));
    }

    #[test]
    fn the_shader_mirrors_the_sampling_constants() {
        let source = include_str!("../shaders/motion_blur.wgsl");
        assert!(source.contains(&format!("const TILE: i32 = {TILE};")), "TILE");
        assert!(
            source.contains(&format!("const MAX_SAMPLES: i32 = {};", MotionBlur::MAX_SAMPLES)),
            "MAX_SAMPLES"
        );
        assert!(
            source.contains(&format!(
                "const SAMPLE_SPACING: f32 = {:.1};",
                MotionBlur::SAMPLE_SPACING_PX
            )),
            "SAMPLE_SPACING"
        );
        assert!(
            source.contains(&format!("const MAX_TILE_REACH: i32 = {MAX_TILE_REACH};")),
            "MAX_TILE_REACH"
        );
        // The longest blur at the cap still fits the sample budget at 1080p within the spacing.
        const {
            assert!(
                MotionBlur::MAX_BLUR_FRACTION * 1080.0 / (2.0 * MotionBlur::MAX_SAMPLES as f32)
                    <= 1.1 * MotionBlur::SAMPLE_SPACING_PX
            )
        };
    }

    /// At the sample cap, consecutive taps are `height / 256` pixels apart. That stays at
    /// 4 px only while the frame is at most 1024 tall.
    #[test]
    fn capped_tap_gap_is_height_over_256() {
        let gap =
            |height: f32| MotionBlur::MAX_BLUR_FRACTION * height / (2.0 * MotionBlur::MAX_SAMPLES as f32);
        assert!((gap(1024.0) - MotionBlur::SAMPLE_SPACING_PX).abs() < 1.0e-4);
        assert!(gap(1080.0) > MotionBlur::SAMPLE_SPACING_PX);
        assert!((gap(2160.0) - 2160.0 / 256.0).abs() < 1.0e-3);
        assert!(gap(2160.0) > MotionBlur::SAMPLE_SPACING_PX * 2.0);
    }
}
