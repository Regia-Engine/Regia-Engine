// SPDX-License-Identifier: MPL-2.0
//! Planar reflection views (ADR-14607): a texture view ([`FrameRenderer::render_texture_view`],
//! ADR-184) whose camera is the main camera mirrored about a reflector, with the reflector as its
//! oblique near plane ([`crate::planar_reflection`]).
//!
//! The view takes the texture-view path whole: its own view state (targets, shadows, post
//! chain), the reduced feature set (no temporal AA, SSR, SSGI, SSAO, probe update, volumetrics),
//! and a persistent texture. The mirrored camera reaches the frame through the eye override the
//! stereo eyes use ([`crate::EyeCamera`]), which replaces the look-at camera, the projection and
//! the culling frustum. The translucent layers (water, particles, decals) sit the view out, so a
//! water surface never draws into its own reflection and the view never recurses; the sky, the
//! fog and the opaque world draw as in any texture view.

use super::*;
use crate::planar_reflection::{
    PlanarReflectionDetail, PlanarReflectionSettings, ReflectionPlane, WaterReflectionPolicy,
    planar_reflection_camera,
};

/// What [`FrameRenderer::render_planar_reflection`] drew.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlanarReflectionFrame {
    /// The texture view the image is in ([`crate::planar_reflection_view_id`] of the slot): read
    /// it with [`FrameRenderer::read_texture_target`] or bind
    /// [`FrameRenderer::texture_target_view`].
    pub view_id: u64,
    /// The image's size in pixels.
    pub size: [u32; 2],
    /// World to clip of the mirrored camera: a world point's texel in the image (the image is
    /// stored left-right mirrored; this matrix includes the flip).
    pub clip_from_world: regia_core::glam::Mat4,
    /// The mirrored eye's position in the world.
    pub eye: [f32; 3],
    /// CPU and GPU time and shadow passes of the view.
    pub timing: TextureViewFrame,
}

impl FrameRenderer {
    /// Draws the planar reflection of `plane` seen from `scene`'s camera into reflection slot
    /// `slot` ([`crate::planar_reflection_view_id`]).
    ///
    /// `scene` is the main view's scene (its camera, size, lights, quality and meshes). The view
    /// renders at `settings.resolution_scale` of that size through the mirrored camera, clipped
    /// at the plane moved `settings.clip_plane_bias` to its front side, with the texture-view
    /// feature set ([`crate::TextureViewSettings::apply`]) and no bloom. Translucent layers are
    /// not drawn. `settings.max_distance` is not checked here:
    /// [`crate::plan_planar_reflections`] decides which reflectors are drawn.
    ///
    /// # Errors
    ///
    /// [`RenderError::Readback`] when the camera is not in front of the clip plane (it sees no
    /// reflection) or its matrices are degenerate; otherwise as [`Self::render_texture_view`].
    /// The main view's state is restored either way.
    #[tracing::instrument(skip_all, fields(slot))]
    pub fn render_planar_reflection(
        &mut self,
        device: &RenderDevice,
        slot: u32,
        scene: FrameScene<'_>,
        plane: ReflectionPlane,
        settings: &PlanarReflectionSettings,
    ) -> Result<PlanarReflectionFrame, RenderError> {
        let settings = settings.sanitized();
        // The main view's roll. The mirrored camera carries it.
        let source_up = camera_up_vector(self.take_view_up()).to_array();
        let camera = main_camera(&scene, source_up)
            .and_then(|(view, projection)| {
                planar_reflection_camera(view, projection, plane, settings.clip_plane_bias)
            })
            .ok_or_else(|| {
                RenderError::Readback("planar reflection: the camera is not in front of the plane".into())
            })?;
        let size = settings.extent([scene.width, scene.height]);
        let view_id = crate::planar_reflection::planar_reflection_view_id(slot);
        let (source_eye, source_target) = (scene.eye, scene.target);
        let mut scene = scene;
        if settings.reduced_quality {
            reduce_quality(&mut scene);
        }
        let eye_camera = camera.eye_camera();
        let scene = eye_camera.aim(FrameScene {
            width: size[0],
            height: size[1],
            ..scene
        });
        let view_settings = crate::TextureViewSettings {
            size,
            bloom: false,
            ..crate::TextureViewSettings::default()
        };
        let previous_camera = self.stereo.camera.replace(eye_camera);
        let layers = std::mem::take(&mut self.translucent);
        // The reflection's own frame is not rolled again.
        self.next_view_up = Some([0.0; 3]);
        let result = self.render_texture_view(device, view_id, scene, &view_settings);
        self.next_view_up = None;
        self.translucent = layers;
        self.stereo.camera = previous_camera;
        let frame = result.map(|timing| PlanarReflectionFrame {
            view_id,
            size,
            clip_from_world: camera.clip_from_world(),
            eye: camera.eye().to_array(),
            timing,
        });
        self.planar_drawn.retain(|drawn| drawn.view_id != view_id);
        if let Ok(frame) = &frame {
            self.planar_drawn.push(DrawnPlanarReflection {
                view_id,
                source_eye,
                source_target,
                source_up,
                clip_from_world: frame.clip_from_world.to_cols_array_2d(),
                plane: [plane.normal.x, plane.normal.y, plane.normal.z, plane.offset],
                size,
                roughness_blur: settings.roughness_blur,
            });
        }
        frame
    }

    /// Draws a culled, lower-detail planar reflection of `plane` into reflection slot `slot`
    /// under `detail` (ADR-15932).
    ///
    /// Compared with [`Self::render_planar_reflection`], this clamps the mirrored camera's far
    /// plane to `detail.max_draw_distance` (frustum-culling distant geometry), bounds the texture
    /// size with `detail.max_edge`, strips expensive main-view passes (`detail.apply_quality`),
    /// skips the depth prepass and FXAA when configured, and caps or omits shadow passes so
    /// handheld and mobile tiers stay within budget. Translucent layers sit the view out (no
    /// recursion).
    ///
    /// # Errors
    ///
    /// [`RenderError::Readback`] when the camera is not in front of the clip plane or its
    /// matrices are degenerate; otherwise as [`Self::render_texture_view`].
    #[tracing::instrument(skip_all, fields(slot))]
    pub fn render_planar_reflection_with_detail(
        &mut self,
        device: &RenderDevice,
        slot: u32,
        scene: FrameScene<'_>,
        plane: ReflectionPlane,
        settings: &PlanarReflectionSettings,
        detail: &PlanarReflectionDetail,
    ) -> Result<PlanarReflectionFrame, RenderError> {
        let settings = settings.sanitized();
        let detail = detail.sanitized();
        let size = detail.extent(&settings, [scene.width, scene.height]);
        self.render_planar_reflection_sized(
            device,
            slot,
            scene,
            SizedPlanarSpec {
                plane,
                settings,
                detail,
                size,
            },
        )
    }

    /// Draws the off-screen water planar reflection for `preset` using
    /// [`WaterReflectionPolicy::for_preset`] (ADR-15932), fitting the reflection texture into
    /// both `detail.max_edge` and `budget.max_texels`.
    ///
    /// # Errors
    ///
    /// As [`Self::render_planar_reflection_with_detail`].
    #[tracing::instrument(skip_all, fields(slot))]
    pub fn render_water_reflection_for_preset(
        &mut self,
        device: &RenderDevice,
        slot: u32,
        scene: FrameScene<'_>,
        plane: ReflectionPlane,
        preset: crate::RenderProfilePreset,
    ) -> Result<PlanarReflectionFrame, RenderError> {
        let policy = WaterReflectionPolicy::for_preset(preset).sanitized();
        let size = policy.fit_extent(&policy.settings, [scene.width, scene.height]);
        self.render_planar_reflection_sized(
            device,
            slot,
            scene,
            SizedPlanarSpec {
                plane,
                settings: policy.settings,
                detail: policy.detail,
                size,
            },
        )
    }

    pub(crate) fn render_planar_reflection_sized(
        &mut self,
        device: &RenderDevice,
        slot: u32,
        scene: FrameScene<'_>,
        spec: SizedPlanarSpec,
    ) -> Result<PlanarReflectionFrame, RenderError> {
        let SizedPlanarSpec {
            plane,
            settings,
            detail,
            size,
        } = spec;
        let _span = tracing::info_span!("planar_reflection_detail", slot, w = size[0], h = size[1]).entered();
        let settings = settings.sanitized();
        let detail = detail.sanitized();
        let size = [
            size[0].clamp(1, detail.max_edge),
            size[1].clamp(1, detail.max_edge),
        ];
        let mut scene = scene;
        let far = scene.far.min(detail.max_draw_distance).max(scene.near + 0.1);
        scene.far = far;
        if settings.reduced_quality {
            reduce_quality(&mut scene);
        }
        let source_up = camera_up_vector(self.take_view_up()).to_array();
        let camera = main_camera(&scene, source_up)
            .and_then(|(view, projection)| {
                planar_reflection_camera(view, projection, plane, settings.clip_plane_bias)
            })
            .ok_or_else(|| {
                RenderError::Readback("planar reflection: the camera is not in front of the plane".into())
            })?;
        let view_id = crate::planar_reflection::planar_reflection_view_id(slot);
        let (source_eye, source_target) = (scene.eye, scene.target);
        let mut quality = scene.quality;
        detail.apply_quality(&mut quality);
        let eye_camera = camera.eye_camera();
        let mirrored_scene = eye_camera.aim(FrameScene {
            width: size[0],
            height: size[1],
            far,
            depth_prepass: detail.depth_prepass,
            quality,
            ..scene
        });
        let view_settings = crate::TextureViewSettings {
            size,
            fxaa: detail.fxaa,
            bloom: false,
            sun_cascades: detail.sun_cascades,
            shadow_resolution: detail.shadow_resolution,
            local_shadows: detail.local_shadows,
            ..crate::TextureViewSettings::default()
        };
        let previous_camera = self.stereo.camera.replace(eye_camera);
        let layers = std::mem::take(&mut self.translucent);
        // The reflection's own frame is not rolled again.
        self.next_view_up = Some([0.0; 3]);
        let result = self.render_texture_view(device, view_id, mirrored_scene, &view_settings);
        self.next_view_up = None;
        self.translucent = layers;
        self.stereo.camera = previous_camera;
        let frame = result.map(|timing| PlanarReflectionFrame {
            view_id,
            size,
            clip_from_world: camera.clip_from_world(),
            eye: camera.eye().to_array(),
            timing,
        });
        self.planar_drawn.retain(|drawn| drawn.view_id != view_id);
        if let Ok(frame) = &frame {
            self.planar_drawn.push(DrawnPlanarReflection {
                view_id,
                source_eye,
                source_target,
                source_up,
                clip_from_world: frame.clip_from_world.to_cols_array_2d(),
                plane: [plane.normal.x, plane.normal.y, plane.normal.z, plane.offset],
                size,
                roughness_blur: settings.roughness_blur,
            });
        }
        frame
    }

    /// Releases planar reflection slot `slot`: its view state and texture
    /// ([`Self::drop_texture_view`]).
    pub fn drop_planar_reflection(&mut self, slot: u32) {
        let view_id = crate::planar_reflection::planar_reflection_view_id(slot);
        self.planar_drawn.retain(|drawn| drawn.view_id != view_id);
        self.drop_texture_view(view_id);
    }

    /// Forgets the planar reflections drawn so far, so the translucent layers of the next main
    /// views sample none of them (ADR-14835). Their textures are kept for the next draw.
    ///
    /// A reflection drawn with [`Self::render_planar_reflection`] is handed to the layers
    /// ([`crate::TranslucentLayer::bind_planar_reflection`]) of every later main view whose camera
    /// (eye and target) is the one it was mirrored from, until this call, a redraw of the slot or
    /// [`Self::drop_planar_reflection`]. A host that draws reflections every frame clears them first,
    /// so one it stops drawing is not sampled stale.
    pub fn clear_planar_reflections(&mut self) {
        self.planar_drawn.clear();
    }

    /// The reflection drawn for the main view looking from `eye` at `target`, with its texture,
    /// for the translucent layers. When several match, the one closest to horizontal wins, so a
    /// wall mirror does not take the single water binding from a pond in the same view. Equal
    /// slopes keep the first drawn (the nearer one, when the planner drew nearest first).
    pub(super) fn planar_reflection_for(
        &self,
        eye: [f32; 3],
        target: [f32; 3],
        up: [f32; 3],
    ) -> Option<(wgpu::TextureView, &DrawnPlanarReflection)> {
        let candidates: Vec<usize> = self
            .planar_drawn
            .iter()
            .enumerate()
            .filter(|(_, drawn)| same_camera(drawn, eye, target, up))
            .map(|(index, _)| index)
            .collect();
        let index = candidates.into_iter().fold(None, |best, index| match best {
            None => Some(index),
            Some(current)
                if self.planar_drawn[index].plane[1].abs()
                    > self.planar_drawn[current].plane[1].abs() + 1.0e-4 =>
            {
                Some(index)
            }
            Some(current) => Some(current),
        })?;
        let view = self.texture_target_view(self.planar_drawn[index].view_id)?;
        Some((view, &self.planar_drawn[index]))
    }

    /// Every reflection drawn for the camera at `eye` looking at `target`, in draw order, at
    /// most `limit`. The mirror composite reads the first two.
    pub(super) fn planar_reflections_for(
        &self,
        eye: [f32; 3],
        target: [f32; 3],
        up: [f32; 3],
        limit: usize,
    ) -> Vec<(wgpu::TextureView, DrawnPlanarReflection)> {
        let matched: Vec<DrawnPlanarReflection> = self
            .planar_drawn
            .iter()
            .copied()
            .filter(|drawn| same_camera(drawn, eye, target, up))
            .take(limit)
            .collect();
        matched
            .into_iter()
            .filter_map(|drawn| self.texture_target_view(drawn.view_id).map(|view| (view, drawn)))
            .collect()
    }

    /// True when a planar reflection drawn for the camera `(eye, target, up)` this frame already
    /// matches `plane` closely enough to reuse instead of rendering a second view for the same
    /// surface.
    pub(crate) fn has_planar_reflection_near(
        &self,
        eye: [f32; 3],
        target: [f32; 3],
        up: [f32; 3],
        plane: ReflectionPlane,
    ) -> bool {
        let up = camera_up_vector(up).to_array();
        self.planar_drawn.iter().any(|drawn| {
            same_camera(drawn, eye, target, up)
                && drawn.plane[0] * plane.normal.x
                    + drawn.plane[1] * plane.normal.y
                    + drawn.plane[2] * plane.normal.z
                    >= 0.999
                && (drawn.plane[3] - plane.offset).abs() <= 0.25
        })
    }
}

/// Applies [`PlanarReflectionSettings::reduced_quality`] to a mirrored scene: one cascade and a
/// small map, because the reflection is a second view whose shadows are read only through a
/// half-resolution (or smaller) image.
fn reduce_quality(scene: &mut FrameScene<'_>) {
    scene.directional_shadows = false;
    scene.quality.csm_cascade_count = 1;
    scene.quality.csm_resolution = scene.quality.csm_resolution.clamp(1, 512);
    scene.quality.local_shadow_atlas_size /= 2;
    scene.quality.contact_shadows = false;
    scene.quality.extra_directional_shadows = 0;
}

/// Parameters for [`FrameRenderer::render_planar_reflection_sized`].
#[derive(Clone, Copy, Debug)]
pub(crate) struct SizedPlanarSpec {
    pub(crate) plane: ReflectionPlane,
    pub(crate) settings: PlanarReflectionSettings,
    pub(crate) detail: PlanarReflectionDetail,
    pub(crate) size: [u32; 2],
}

/// A planar reflection drawn this frame, kept for the translucent layers of the main view it was
/// mirrored from.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct DrawnPlanarReflection {
    /// The texture view the image is in.
    view_id: u64,
    /// The main camera's eye the reflection was mirrored from.
    source_eye: [f32; 3],
    /// The main camera's target.
    source_target: [f32; 3],
    /// The main camera's up.
    source_up: [f32; 3],
    /// World to clip of the mirrored camera, the flip included (column-major).
    pub(super) clip_from_world: [[f32; 4]; 4],
    /// The reflector: normal in `xyz`, `normal · p` in `w`.
    pub(super) plane: [f32; 4],
    /// The image's size in pixels.
    pub(super) size: [u32; 2],
    /// Extra blur of this reflection per unit of perceptual roughness.
    pub(super) roughness_blur: f32,
}

/// `true` when two camera points agree to within a tenth of a millimeter.
fn same_point(a: [f32; 3], b: [f32; 3]) -> bool {
    a.iter().zip(b).all(|(a, b)| (a - b).abs() <= 1.0e-4)
}

fn same_camera(drawn: &DrawnPlanarReflection, eye: [f32; 3], target: [f32; 3], up: [f32; 3]) -> bool {
    same_point(drawn.source_eye, eye)
        && same_point(drawn.source_target, target)
        && same_point(drawn.source_up, up)
}

/// The main view's world-to-view and view-to-clip matrices, as the frame builds them from a
/// scene's look-at camera and its `up`. `None` for a degenerate camera.
fn main_camera(
    scene: &FrameScene<'_>,
    up: [f32; 3],
) -> Option<(regia_core::glam::Mat4, regia_core::glam::Mat4)> {
    use regia_core::glam::Vec3;
    crate::planar_reflection::main_view_projection(
        Vec3::from_array(scene.eye),
        Vec3::from_array(scene.target),
        Vec3::from_array(up),
        scene.fov_y,
        scene.near,
        scene.far,
        scene.quality.horizontal_plus,
        [scene.width, scene.height],
    )
}
