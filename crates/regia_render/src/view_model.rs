// SPDX-License-Identifier: MPL-2.0
//! First-person view-model layer (ADR-16445).
//!
//! Entities tagged with [`ViewModel`] are drawn after the opaque and transparent world, with
//! their own vertical field of view and near plane, into a depth buffer that was cleared for
//! this pass. They cannot intersect world geometry. The world sun, exposure and post stay the
//! ones the world pass used. Motion vectors use the matrices that projected this pass, so a
//! camera turn does not drag the view model along the wall behind it.

use std::collections::HashMap;
use std::sync::Arc;

use regia_app::prelude::*;
use regia_core::glam::camera::rh::proj::directx::perspective;
use regia_core::glam::{Mat4, Vec3, Vec4};

use crate::runtime::{CpuMaterial, CpuMesh, ExtractedFrame, ExtractedMesh};
use crate::taau::jitter_projection;
use crate::view_math::usable_projection;

/// Top byte of an object-uniform key reserved for the view-model overlay.
///
/// Clear of the shadow tag (`0xFF`), the ephemeral tag (`0xFE`) and the mesh-id tag (`0x4D`).
pub(crate) const VIEW_MODEL_OBJECT_TAG: u64 = 0x5600_0000_0000_0000;

/// Marks an entity as a view-model draw (a weapon, hands or a cockpit piece).
///
/// Membership is this component. [`ViewModelSettings`] on the world chooses the camera and
/// which layers are drawn. `scene.get_entity` lists the component once the render types are
/// registered.
#[derive(Component, Reflect, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[reflect(Component, Default, Clone)]
pub struct ViewModel {
    /// Layer index. A layer at or above [`ViewModelSettings::enabled_layers`] is not drawn.
    pub layer: u32,
    /// When true, a shadow-only copy is also submitted to the world shadow pass.
    ///
    /// Off by default: the view model receives the world's sun shadows and does not cast
    /// into the world.
    pub cast_shadows: bool,
}

/// Camera and layer mask for the view-model pass.
///
/// Absent on a world, the pass uses [`Self::default`]: vertical field of view π/4, near
/// 0.05 m, and one enabled layer (layer 0).
#[derive(Resource, Clone, Copy, Debug, PartialEq)]
pub struct ViewModelSettings {
    /// Vertical field of view in radians, independent of the world camera.
    pub fov_y: f32,
    /// Near plane in meters. The world far plane is kept.
    pub near: f32,
    /// How many layers are drawn. Layer `n` draws when `n < enabled_layers`. Zero draws none.
    pub enabled_layers: u32,
}

impl Default for ViewModelSettings {
    fn default() -> Self {
        Self {
            fov_y: std::f32::consts::FRAC_PI_4,
            near: 0.05,
            enabled_layers: 1,
        }
    }
}

/// One view-model draw owned by the renderer for the frame.
///
/// The mesh and material are shared with extraction. `prev_model` is the previous frame's
/// model, or `model` when this entity is new.
#[derive(Clone, Debug)]
pub struct ViewModelDraw {
    /// [`Entity::to_bits`] of the source entity. Zero is allowed for a draw with no entity.
    pub entity_bits: u64,
    /// Shared mesh.
    pub mesh: Arc<CpuMesh>,
    /// Shared material.
    pub material: Arc<CpuMaterial>,
    /// Column-major object-to-world matrix.
    pub model: [[f32; 4]; 4],
    /// Previous frame's object-to-world matrix.
    pub prev_model: [[f32; 4]; 4],
}

/// Matrices the overlay pass writes into its copy of the frame uniform.
#[derive(Clone, Copy, Debug)]
pub struct ViewModelMatrices {
    /// Jittered view-projection.
    pub view_proj: [[f32; 4]; 4],
    /// View-projection without the temporal jitter.
    pub unjittered_view_proj: [[f32; 4]; 4],
    /// Previous frame's unjittered view-projection, or this frame's when there is no history.
    pub prev_view_proj: [[f32; 4]; 4],
    /// Near plane after [`usable_projection`].
    pub near: f32,
    /// Vertical field of view after [`usable_projection`].
    pub fov_y: f32,
}

/// Builds the overlay's projection from the world view and the view-model camera.
///
/// `view` is the world camera's view matrix. `fov_y` and `near` replace the world's.
/// `far` and `aspect` stay the world's. `jitter` is the same sub-pixel offset the world
/// projection used this frame (zero when temporal AA is off). `prev_unjittered` is the
/// previous frame's unjittered view-projection; `None` uses this frame's.
#[must_use]
pub fn overlay_matrices(
    view: Mat4,
    fov_y: f32,
    near: f32,
    far: f32,
    aspect: f32,
    jitter: [f32; 2],
    prev_unjittered: Option<[[f32; 4]; 4]>,
) -> ViewModelMatrices {
    let aspect = if aspect.is_finite() && aspect > 0.0 {
        aspect
    } else {
        1.0
    };
    let (fov_y, near, far) = usable_projection(fov_y, near, far);
    let unjittered = perspective(fov_y, aspect, near, far);
    let proj = jitter_projection(unjittered, jitter);
    let unjittered_vp = unjittered * view;
    let view_proj = proj * view;
    let prev = prev_unjittered.unwrap_or_else(|| unjittered_vp.to_cols_array_2d());
    ViewModelMatrices {
        view_proj: view_proj.to_cols_array_2d(),
        unjittered_view_proj: unjittered_vp.to_cols_array_2d(),
        prev_view_proj: prev,
        near,
        fov_y,
    }
}

/// Clip-space position of `point` (object space) through `model` then `vp`.
#[must_use]
pub fn project_model_point(vp: Mat4, model: Mat4, point: Vec3) -> Vec4 {
    vp * model * point.extend(1.0)
}

/// Pixel of a clip-space position. Matches the velocity shader's `uv_of`: NDC `xy / w`,
/// then `u = ndc.x * 0.5 + 0.5` and `v = 0.5 - ndc.y * 0.5` (NDC +Y is the top).
///
/// `None` when `w` is not a usable depth.
#[must_use]
pub fn clip_to_pixel(clip: Vec4, width: f32, height: f32) -> Option<[f32; 2]> {
    if !clip.w.is_finite() || clip.w.abs() < 1.0e-8 {
        return None;
    }
    let ndc_x = clip.x / clip.w;
    let ndc_y = clip.y / clip.w;
    if !ndc_x.is_finite() || !ndc_y.is_finite() {
        return None;
    }
    let u = ndc_x * 0.5 + 0.5;
    let v = 0.5 - ndc_y * 0.5;
    Some([u * width, v * height])
}

/// Halton sub-pixel jitter the world frame applies when temporal AA is on.
///
/// Integration tests cannot call the private temporal module. This is that function.
#[must_use]
pub fn view_model_jitter(frame: u64, width: u32, height: u32) -> [f32; 2] {
    crate::taau::halton_jitter(frame, width, height)
}

/// One extracted member: its layer and whether it casts into the world.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ViewModelMember {
    /// [`ViewModel::layer`].
    pub layer: u32,
    /// [`ViewModel::cast_shadows`].
    pub cast_shadows: bool,
}

/// Splits `meshes` into the world list and the overlay batch.
///
/// A mesh whose entity is not in `members` stays in the world list. A member whose layer
/// is outside `enabled_layers` (or whose `enabled_layers` is 0) is dropped from both. A
/// drawn member leaves the world color list. When `cast_shadows` is set, a shadow-only
/// copy (top byte `0xFF`, not a GI proxy) is pushed back so the world shadow pass still
/// sees it. `previous` supplies `prev_model`; a missing entry uses the current model.
pub(crate) fn partition_meshes(
    meshes: Vec<ExtractedMesh>,
    members: &HashMap<u64, ViewModelMember>,
    enabled_layers: u32,
    previous: &HashMap<u64, [[f32; 4]; 4]>,
) -> (Vec<ExtractedMesh>, Vec<ViewModelDraw>) {
    let mut kept = Vec::with_capacity(meshes.len());
    let mut draws = Vec::new();
    for mesh in meshes {
        let bits = mesh.entity.to_bits();
        let Some(member) = members.get(&bits) else {
            kept.push(mesh);
            continue;
        };
        if enabled_layers == 0 || member.layer >= enabled_layers {
            continue;
        }
        let prev = previous.get(&bits).copied().unwrap_or(mesh.model);
        if member.cast_shadows {
            let mut shadow = mesh.clone();
            shadow.lod_key |= crate::SHADOW_LOD_MESH_TAG;
            shadow.gi_proxy = false;
            shadow.shadow = crate::ShadowCast::All;
            kept.push(shadow);
        }
        draws.push(ViewModelDraw {
            entity_bits: bits,
            mesh: Arc::clone(&mesh.mesh),
            material: Arc::clone(&mesh.material),
            model: mesh.model,
            prev_model: prev,
        });
    }
    (kept, draws)
}

/// `Render`: moves [`ViewModel`] meshes out of the extracted world list and onto the renderer.
///
/// Runs after skinning (and therefore after mesh LOD) and before visibility, on both the
/// windowed and headless schedules. Replaces the renderer's batch every frame, including
/// with an empty batch, so a removed component does not keep drawing. An empty query does
/// not rebuild the mesh list.
pub fn extract_view_models(
    mut extracted: ResMut<ExtractedFrame>,
    query: Query<(Entity, &ViewModel)>,
    settings: Option<Res<ViewModelSettings>>,
    runtime: Option<ResMut<crate::runtime::RuntimeRenderer>>,
) {
    let Some(mut runtime) = runtime else {
        return;
    };
    let settings = settings.as_deref().copied().unwrap_or_default();
    let mut members = HashMap::new();
    for (entity, view_model) in &query {
        members.insert(
            entity.to_bits(),
            ViewModelMember {
                layer: view_model.layer,
                cast_shadows: view_model.cast_shadows,
            },
        );
    }
    if members.is_empty() {
        runtime.0.set_view_model_frame(settings, Vec::new());
        return;
    }
    let previous = runtime.0.view_model_prev_models_snapshot();
    let meshes = std::mem::take(&mut extracted.meshes);
    let (kept, draws) = partition_meshes(meshes, &members, settings.enabled_layers, &previous);
    extracted.meshes = kept;
    runtime.0.set_view_model_frame(settings, draws);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mesh(bits: u64) -> ExtractedMesh {
        ExtractedMesh {
            entity: Entity::from_bits(bits),
            mesh: Arc::new(CpuMesh {
                vertices: Vec::new(),
                indices: Vec::new(),
            }),
            material: Arc::new(CpuMaterial::default()),
            layer: 0,
            model: Mat4::IDENTITY.to_cols_array_2d(),
            joints: Vec::new(),
            decal_layer: 0,
            uv1: None,
            shadow: crate::ShadowCast::Off,
            draw_indices: None,
            lod_key: 0,
            object_key_xor: 0,
            gi_proxy: true,
            lod_dither: 0.0,
            is_static: false,
        }
    }

    #[test]
    fn layer_filter_keeps_world_meshes_and_drops_disabled_layers() {
        let mut members = HashMap::new();
        members.insert(
            1,
            ViewModelMember {
                layer: 0,
                cast_shadows: false,
            },
        );
        members.insert(
            2,
            ViewModelMember {
                layer: 1,
                cast_shadows: false,
            },
        );
        let meshes = vec![mesh(1), mesh(2), mesh(9)];
        let (kept, draws) = partition_meshes(meshes, &members, 1, &HashMap::new());
        assert_eq!(kept.len(), 1, "the non-member stays in the world list");
        assert_eq!(kept[0].entity.to_bits(), 9);
        assert_eq!(draws.len(), 1);
        assert_eq!(draws[0].entity_bits, 1);
        let (kept, draws) = partition_meshes(vec![mesh(1), mesh(9)], &members, 0, &HashMap::new());
        assert_eq!(kept.len(), 1);
        assert!(draws.is_empty(), "enabled_layers 0 draws no overlay");
    }

    #[test]
    fn cast_shadows_adds_a_shadow_only_copy_and_default_does_not() {
        let mut off = HashMap::new();
        off.insert(
            1,
            ViewModelMember {
                layer: 0,
                cast_shadows: false,
            },
        );
        let (kept, _) = partition_meshes(vec![mesh(1)], &off, 1, &HashMap::new());
        assert!(kept.is_empty());
        let mut on = HashMap::new();
        on.insert(
            1,
            ViewModelMember {
                layer: 0,
                cast_shadows: true,
            },
        );
        let (kept, draws) = partition_meshes(vec![mesh(1)], &on, 1, &HashMap::new());
        assert_eq!(draws.len(), 1);
        assert_eq!(kept.len(), 1);
        assert!(crate::frame::is_shadow_lod_key(kept[0].lod_key));
        assert!(!kept[0].gi_proxy);
        assert_eq!(kept[0].shadow, crate::ShadowCast::All);
    }

    #[test]
    fn parented_point_stays_put_when_the_camera_yaws() {
        let local = Mat4::from_translation(Vec3::new(0.15, -0.05, -1.0));
        let point = Vec3::new(0.1, 0.05, 0.0);
        let view0 = crate::view_math::look_at_view(Vec3::ZERO, Vec3::NEG_Z, Vec3::Y);
        let view1 = crate::view_math::look_at_view(
            Vec3::ZERO,
            Vec3::new(0.4_f32.sin(), 0.0, -0.4_f32.cos()),
            Vec3::Y,
        );
        let pix = |view: Mat4| {
            let model = view.inverse() * local;
            let mats = overlay_matrices(view, 1.0, 0.05, 50.0, 1.6, [0.0, 0.0], None);
            let clip =
                project_model_point(Mat4::from_cols_array_2d(&mats.unjittered_view_proj), model, point);
            clip_to_pixel(clip, 160.0, 96.0).expect("in front")
        };
        let a = pix(view0);
        let b = pix(view1);
        assert!((a[0] - b[0]).abs() < 1.0e-3 && (a[1] - b[1]).abs() < 1.0e-3);
    }

    #[test]
    fn a_view_space_slide_covers_more_pixels_at_a_narrower_fov() {
        let view = crate::view_math::look_at_view(Vec3::ZERO, Vec3::NEG_Z, Vec3::Y);
        let point = Vec3::ZERO;
        let pixel_at = |fov: f32, x: f32| {
            let model = Mat4::from_translation(Vec3::new(x, 0.0, -1.0));
            let mats = overlay_matrices(view, fov, 0.05, 50.0, 1.0, [0.0, 0.0], None);
            let clip =
                project_model_point(Mat4::from_cols_array_2d(&mats.unjittered_view_proj), model, point);
            clip_to_pixel(clip, 160.0, 96.0).expect("in front")
        };
        let delta = |fov: f32| (pixel_at(fov, 0.1)[0] - pixel_at(fov, 0.0)[0]).abs();
        let narrow = delta(30.0_f32.to_radians());
        let wide = delta(90.0_f32.to_radians());
        assert!(narrow > wide + 1.0, "30° delta {narrow} px, 90° delta {wide} px");
    }

    #[test]
    fn overlay_fov_does_not_follow_the_world_fov() {
        let view = crate::view_math::look_at_view(Vec3::ZERO, Vec3::NEG_Z, Vec3::Y);
        let model = Mat4::from_translation(Vec3::new(0.0, 0.2, -1.0));
        let pix = |fov: f32| {
            let mats = overlay_matrices(view, fov, 0.05, 40.0, 1.5, [0.0, 0.0], None);
            let clip = project_model_point(
                Mat4::from_cols_array_2d(&mats.unjittered_view_proj),
                model,
                Vec3::ZERO,
            );
            clip_to_pixel(clip, 160.0, 96.0).expect("in front")
        };
        let a = pix(30.0_f32.to_radians());
        let b = pix(90.0_f32.to_radians());
        assert!((a[1] - b[1]).abs() > 1.0);
    }
}
