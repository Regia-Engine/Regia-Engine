// SPDX-License-Identifier: MPL-2.0
//! Picking a loaded model on the off-screen orbit stage (`book/agents/model-pick.md`).
//!
//! [`ModelStage`] is the stage's camera and image as
//! [`crate::asset_viewer::render_placed_part_overrides`] draws them: the
//! [`OrbitCamera::framing`] of the bounds, the image size clamped the same way, the plain vertical
//! field of view of the editor profile, the near and far planes, and the turntable × placement
//! matrix of each part. A pixel maps to the ray through its center, starting on the near plane,
//! and each placed part is cast with [`regia_pick::raycast_mesh`]; the nearest hit within the far
//! plane wins. The geometry stays in the caller's [`ModelPart`](crate::mesh_source::ModelPart)s:
//! no entity world is built.
//!
//! The stage draws parts rigid (an empty joint palette), so the cast is rigid too. A skinned
//! mesh is picked at the pose it is drawn in, its bind pose; the agent method refuses a joint
//! palette rather than pick a pose the stage does not draw.
//!
//! `editor.model_pick` is the agent surface: the same parameters as `editor.model_preview` plus a
//! pixel, answering with the drawn part's node, part ordinal, object key and the full hit.

use std::sync::Arc;

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Mat4, Vec2, Vec3};
use regia_ecs::prelude::*;
use regia_pick::{FaceCull, raycast_mesh};
use regia_render::CpuMaterial;
use serde_json::{Value, json};

use crate::asset_viewer::{OrbitCamera, PlacedPart, placed_part_object_key};
use crate::mesh_source::{GltfLoadOptions, load_gltf_model_nodes};
use crate::model_preview::{REASON_MODEL_LOAD_FAILED, parse_placements, placed_parts, plan, with_reason};
use crate::preview_scene::PreviewContext;
use crate::viewport_agent::Handler;
use crate::views::ViewCamera;

/// `data.reason` when the pane has no pixels (a zero width or height).
pub const REASON_EMPTY_PANE: &str = "empty_pane";
/// `data.reason` when the pixel is not inside the stage image.
pub const REASON_OUTSIDE_IMAGE: &str = "outside_image";
/// `data.reason` when the bounds or the orbit cannot frame a camera (non-finite numbers).
pub const REASON_VIEW_INVALID: &str = "view_invalid";
/// `data.reason` when `x`/`y` are missing or not whole numbers from zero.
pub const REASON_PIXEL_INVALID: &str = "pixel_invalid";
/// `data.reason` when `faces` is not `drawn`, `front` or `both`.
pub const REASON_FACES_INVALID: &str = "faces_invalid";
/// `data.reason` when a joint palette is passed: the stage draws parts rigid, so a skinned pose
/// cannot be picked against what is drawn.
pub const REASON_SKINNED_POSE_UNSUPPORTED: &str = "skinned_pose_unsupported";

/// Which triangle faces a pick may hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FacePolicy {
    /// What the stage draws: front faces, and both faces of a double-sided material.
    #[default]
    Drawn,
    /// Front faces only (counter-clockwise on screen), whatever the material.
    Front,
    /// Both faces.
    Both,
}

impl FacePolicy {
    /// `drawn`, `front` or `both`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "drawn" => Some(Self::Drawn),
            "front" => Some(Self::Front),
            "both" => Some(Self::Both),
            _ => None,
        }
    }

    /// The policy's name, as [`Self::from_name`] reads it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Drawn => "drawn",
            Self::Front => "front",
            Self::Both => "both",
        }
    }

    fn cull(self, double_sided: bool) -> FaceCull {
        match self {
            Self::Drawn if double_sided => FaceCull::None,
            Self::Drawn | Self::Front => FaceCull::Back,
            Self::Both => FaceCull::None,
        }
    }
}

/// Why a stage or a pick was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelPickError {
    /// The pane has a zero width or height.
    EmptyPane,
    /// The pixel lies outside the stage image.
    OutsideImage {
        /// The pixel asked for.
        pixel: [u32; 2],
        /// The stage image size.
        size: [u32; 2],
    },
    /// The bounds or the orbit angles are not finite.
    ViewInvalid,
}

impl ModelPickError {
    /// The lowercase reason the agent method reports (`empty_pane`, `outside_image`,
    /// `view_invalid`).
    #[must_use]
    pub fn reason(self) -> &'static str {
        match self {
            Self::EmptyPane => REASON_EMPTY_PANE,
            Self::OutsideImage { .. } => REASON_OUTSIDE_IMAGE,
            Self::ViewInvalid => REASON_VIEW_INVALID,
        }
    }
}

impl std::fmt::Display for ModelPickError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyPane => f.write_str("the pane has no pixels (zero width or height)"),
            Self::OutsideImage { pixel, size } => write!(
                f,
                "pixel ({}, {}) is outside the {}x{} image",
                pixel[0], pixel[1], size[0], size[1]
            ),
            Self::ViewInvalid => f.write_str("the bounds and orbit must be finite"),
        }
    }
}

impl std::error::Error for ModelPickError {}

/// The nearest placed part under a pick ray.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPickHit {
    /// Index of the part in the slice picked against (the same index the stage draws it under).
    pub part: usize,
    /// The part's object key on the stage ([`placed_part_object_key`]`(part)`).
    pub object_key: u64,
    /// Triangle index in the part's index list.
    pub triangle: u32,
    /// The triangle's three vertex indices.
    pub indices: [u32; 3],
    /// Weights of the three vertices at the hit (sum 1).
    pub barycentric: Vec3,
    /// World-space hit point (the stage frame: turntable × placement × mesh).
    pub position: Vec3,
    /// World-space unit normal of the triangle's drawn front side (its counter-clockwise winding
    /// after the part's matrix); a back-face hit keeps the front side's normal.
    pub normal: Vec3,
    /// World-space unit vertex normal interpolated at the hit, on the side of [`Self::normal`].
    pub smooth_normal: Vec3,
    /// Distance from the camera eye to the hit, metres.
    pub distance: f32,
    /// Distance from the eye along the view axis (the depth the renderer clips against).
    pub depth: f32,
    /// The ray hit the triangle's drawn front side.
    pub front_face: bool,
}

/// The off-screen orbit stage's camera and image, as the stage renderer draws them.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelStage {
    camera: OrbitCamera,
    size: [u32; 2],
    turn: Mat4,
}

impl ModelStage {
    /// The stage framing `bounds` from `yaw`/`pitch` (radians) in a `size` pane with the
    /// turntable of `scene`: the same inputs [`crate::asset_viewer::render_placed_part_overrides`]
    /// takes.
    ///
    /// # Errors
    /// [`ModelPickError::EmptyPane`] for a zero width or height, [`ModelPickError::ViewInvalid`]
    /// for non-finite bounds or angles.
    pub fn new(
        bounds: (Vec3, Vec3),
        yaw: f32,
        pitch: f32,
        size: [u32; 2],
        scene: &PreviewContext,
    ) -> Result<Self, ModelPickError> {
        if size[0] == 0 || size[1] == 0 {
            return Err(ModelPickError::EmptyPane);
        }
        if !(bounds.0.is_finite() && bounds.1.is_finite() && yaw.is_finite() && pitch.is_finite()) {
            return Err(ModelPickError::ViewInvalid);
        }
        let camera = OrbitCamera::framing(bounds, yaw, pitch);
        let turn = scene.spin.model(&scene.settings, camera.target);
        if !(camera.eye.is_finite() && camera.near.is_finite() && camera.far.is_finite() && turn.is_finite())
        {
            return Err(ModelPickError::ViewInvalid);
        }
        Ok(Self {
            camera,
            size: [size[0].max(16), size[1].max(16)],
            turn,
        })
    }

    /// The orbit camera ([`OrbitCamera::framing`] of the bounds).
    #[must_use]
    pub fn camera(&self) -> OrbitCamera {
        self.camera
    }

    /// The same camera as a perspective [`ViewCamera`] (for projection and overlays).
    #[must_use]
    pub fn view_camera(&self) -> ViewCamera {
        ViewCamera {
            eye: self.camera.eye,
            target: self.camera.target,
            fov_y: self.camera.fov_y,
            near: self.camera.near,
            far: self.camera.far,
            ortho: false,
        }
    }

    /// The image size the stage renders: the pane size, at least 16 pixels a side.
    #[must_use]
    pub fn image_size(&self) -> [u32; 2] {
        self.size
    }

    /// The turntable matrix every part is drawn under (identity when the turntable is off).
    #[must_use]
    pub fn turntable(&self) -> Mat4 {
        self.turn
    }

    /// The matrix `placed` is drawn with: turntable × placement.
    #[must_use]
    pub fn part_model(&self, placed: &PlacedPart<'_>) -> Mat4 {
        self.turn * placed.model
    }

    fn size_f32(&self) -> Vec2 {
        Vec2::new(self.size[0] as f32, self.size[1] as f32)
    }

    /// The ray through image position `at` (pixels from the top left; a pixel's center is
    /// `x + 0.5, y + 0.5`): its origin on the near plane and its unit direction.
    #[must_use]
    pub fn pixel_ray(&self, at: Vec2) -> (Vec3, Vec3) {
        self.view_camera().ray(at, self.size_f32())
    }

    /// Where a world point lands in the image (pixels from the top left), `None` behind the eye.
    #[must_use]
    pub fn project(&self, point: Vec3) -> Option<Vec2> {
        self.view_camera().project(point, self.size_f32())
    }

    /// The nearest part of `parts` under the center of `pixel`, by `faces`.
    ///
    /// # Errors
    /// [`ModelPickError::OutsideImage`] when `pixel` is not inside [`Self::image_size`].
    pub fn pick(
        &self,
        parts: &[PlacedPart<'_>],
        pixel: [u32; 2],
        faces: FacePolicy,
    ) -> Result<Option<ModelPickHit>, ModelPickError> {
        if pixel[0] >= self.size[0] || pixel[1] >= self.size[1] {
            return Err(ModelPickError::OutsideImage {
                pixel,
                size: self.size,
            });
        }
        let (origin, direction) = self.pixel_ray(Vec2::new(pixel[0] as f32 + 0.5, pixel[1] as f32 + 0.5));
        Ok(self.pick_ray(parts, origin, direction, faces))
    }

    /// The nearest part of `parts` along a stage-frame ray, by `faces`. Hits behind the far plane
    /// are dropped; start the ray on the near plane ([`Self::pixel_ray`]) to clip as the stage does.
    #[must_use]
    pub fn pick_ray(
        &self,
        parts: &[PlacedPart<'_>],
        origin: Vec3,
        direction: Vec3,
        faces: FacePolicy,
    ) -> Option<ModelPickHit> {
        let _span = tracing::trace_span!("model_pick", parts = parts.len()).entered();
        let mut best: Option<(usize, regia_pick::MeshHit)> = None;
        for (index, placed) in parts.iter().enumerate() {
            let mesh = &placed.part.mesh;
            let cull = faces.cull(placed.part.material.double_sided);
            let Some(hit) = raycast_mesh(
                mesh,
                &mesh.indices,
                self.part_model(placed),
                &[],
                origin,
                direction,
                cull,
            ) else {
                continue;
            };
            if best.is_none_or(|(_, b)| hit.distance < b.distance) {
                best = Some((index, hit));
            }
        }
        let (part, hit) = best?;
        let forward = self.view_camera().forward();
        let depth = (hit.position - self.camera.eye).dot(forward);
        if !depth.is_finite() || depth > self.camera.far {
            return None;
        }
        Some(ModelPickHit {
            part,
            object_key: placed_part_object_key(part),
            triangle: hit.triangle,
            indices: hit.indices,
            barycentric: hit.barycentric,
            position: hit.position,
            normal: hit.normal,
            smooth_normal: hit.smooth_normal,
            distance: (hit.position - self.camera.eye).length(),
            depth,
            front_face: hit.front_face,
        })
    }
}

// --- Agent surface ------------------------------------------------------------------------------

fn refused(message: impl Into<String>, reason: &str) -> RpcError {
    with_reason(RpcError::invalid_params(message), reason)
}

fn pixel_coordinate(params: &Value, key: &str) -> Result<u32, RpcError> {
    params
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| {
            refused(
                format!("`{key}` must be a whole number of pixels from the image's top left"),
                REASON_PIXEL_INVALID,
            )
        })
}

fn finite_param(params: &Value, key: &str, default: f32) -> Result<f32, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => value
            .as_f64()
            .map(|n| n as f32)
            .filter(|n| n.is_finite())
            .ok_or_else(|| RpcError::wrong_type(key, "a finite number")),
    }
}

/// `width`/`height`: zero is an empty pane; otherwise clamped to 16..=2048 like `editor.model_preview`.
fn dimension(params: &Value, key: &str, default: u32) -> Result<u32, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(value) => match value.as_u64() {
            Some(0) => Err(refused(
                format!("`{key}` is zero: the pane has no pixels"),
                REASON_EMPTY_PANE,
            )),
            Some(n) => Ok(n.clamp(16, 2048) as u32),
            None => Err(RpcError::wrong_type(key, "a whole number of pixels")),
        },
    }
}

fn vec3_json(v: Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

/// `editor.model_pick`.
fn model_pick(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::invalid_params("`path` is required"))?;
    if params.get("joints").is_some_and(|v| !v.is_null()) {
        return Err(refused(
            "the stage draws parts rigid (bind pose); a joint palette cannot be picked",
            REASON_SKINNED_POSE_UNSUPPORTED,
        ));
    }
    let faces = match params.get("faces") {
        None | Some(Value::Null) => FacePolicy::Drawn,
        Some(value) => value.as_str().and_then(FacePolicy::from_name).ok_or_else(|| {
            refused(
                format!("unknown `faces` {value} (drawn, front, both)"),
                REASON_FACES_INVALID,
            )
        })?,
    };
    let lod = match params.get("lod") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|level| u32::try_from(level).ok())
                .ok_or_else(|| RpcError::wrong_type("lod", "a whole number (the LOD level to keep)"))?,
        ),
    };
    let (yaw, pitch) = (
        finite_param(params, "yaw", 0.6)?,
        finite_param(params, "pitch", 0.35)?,
    );
    let pad = finite_param(params, "pad", 0.0)?.max(0.0);
    let size = [
        dimension(params, "width", 320)?,
        dimension(params, "height", 240)?,
    ];
    let pixel = [pixel_coordinate(params, "x")?, pixel_coordinate(params, "y")?];
    let requests = parse_placements(params)?;

    let full = crate::mesh_source::agent_asset_path(world, "path", path)?;
    let keep = move |name: &str| {
        lod.is_none_or(|level| regia_asset_pipeline::parse_lod_name(name).is_none_or(|(_, l)| l == level))
    };
    let view = load_gltf_model_nodes(
        &full,
        &Arc::new(CpuMaterial::default()),
        &keep,
        GltfLoadOptions {
            keep_collision_nodes: true,
        },
    )
    .map_err(|err| {
        with_reason(
            RpcError::not_found(
                err,
                "check the path; glTF/GLB with triangles in its default scene",
            ),
            REASON_MODEL_LOAD_FAILED,
        )
    })?;
    let drawn = plan(&view, &requests)?;
    let placed = placed_parts(&view, &drawn);
    let bounds = (view.aabb_min - Vec3::splat(pad), view.aabb_max + Vec3::splat(pad));
    let stage = ModelStage::new(bounds, yaw, pitch, size, &PreviewContext::default())
        .map_err(|err| refused(err.to_string(), err.reason()))?;
    let hit = stage
        .pick(&placed, pixel, faces)
        .map_err(|err| refused(err.to_string(), err.reason()))?;
    let image = stage.image_size();
    let mut out = json!({
        "path": path,
        "width": image[0],
        "height": image[1],
        "pixel": pixel,
        "faces": faces.as_str(),
        "hit": hit.is_some(),
    });
    if let (Some(hit), Some(object)) = (hit, out.as_object_mut()) {
        let entry = &drawn[hit.part];
        let node = view.node(entry.node);
        let fields = json!({
            "object_key": hit.object_key,
            "slot": hit.part,
            "node": entry.node,
            "node_name": node.map(|n| n.display_name.clone()),
            "name_path": node.map(|n| n.name_path.clone()),
            "part": entry.part,
            "material": placed[hit.part].part.material_name,
            "placed": entry.placed,
            "triangle": hit.triangle,
            "indices": hit.indices,
            "barycentric": vec3_json(hit.barycentric),
            "position": vec3_json(hit.position),
            "normal": vec3_json(hit.normal),
            "smooth_normal": vec3_json(hit.smooth_normal),
            "distance": hit.distance,
            "depth": hit.depth,
            "front_face": hit.front_face,
        });
        if let Value::Object(fields) = fields {
            object.extend(fields);
        }
    }
    Ok(out)
}

/// The model-pick agent surface.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.model_pick",
            tool: "model_pick",
            description: "Which node part of a glTF/GLB is under a pixel of the `editor.model_preview` \
            image, with the full hit: the same stage camera (bounds plus `pad`, yaw, pitch, image \
            size), the same placements, and the ray through the pixel's center from the near plane. \
            The nearest part wins; parts are told apart by node index and part ordinal, so repeated \
            node names never collide. CPU only: no render, no entity. A miss answers `hit: false`. \
            Reasons: model_load_failed, node_not_in_scene, node_has_no_geometry, part_not_in_node, \
            placement_invalid, empty_pane, outside_image, pixel_invalid, view_invalid, faces_invalid, \
            skinned_pose_unsupported.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative path of the .glb/.gltf.",
                },
                ParamSchema {
                    name: "x",
                    kind: "integer",
                    required: true,
                    description: "Pixel column from the image's left edge (0 to width - 1).",
                },
                ParamSchema {
                    name: "y",
                    kind: "integer",
                    required: true,
                    description: "Pixel row from the image's top edge (0 to height - 1).",
                },
                ParamSchema {
                    name: "faces",
                    kind: "string",
                    required: false,
                    description: "`drawn` (default: front faces, both faces of a double-sided \
                    material, as the stage draws), `front` or `both`.",
                },
                ParamSchema {
                    name: "placements",
                    kind: "array",
                    required: false,
                    description: "As `editor.model_preview` `placements`: the pick sees parts where \
                    the preview draws them.",
                },
                ParamSchema {
                    name: "lod",
                    kind: "integer",
                    required: false,
                    description: "Keep only this level of `<name>_LOD<n>` nodes. Default: every level.",
                },
                ParamSchema {
                    name: "yaw",
                    kind: "number",
                    required: false,
                    description: "Orbit yaw, radians. Default 0.6.",
                },
                ParamSchema {
                    name: "pitch",
                    kind: "number",
                    required: false,
                    description: "Orbit pitch, radians. Default 0.35.",
                },
                ParamSchema {
                    name: "pad",
                    kind: "number",
                    required: false,
                    description: "Metres added around the authored bounds when framing. Default 0.",
                },
                ParamSchema {
                    name: "width",
                    kind: "integer",
                    required: false,
                    description: "Image width, 16 to 2048 (0 is an empty pane). Default 320.",
                },
                ParamSchema {
                    name: "height",
                    kind: "integer",
                    required: false,
                    description: "Image height, 16 to 2048 (0 is an empty pane). Default 240.",
                },
                ParamSchema {
                    name: "joints",
                    kind: "array",
                    required: false,
                    description: "Refused (skinned_pose_unsupported): the stage draws parts rigid.",
                },
            ],
            result: "{ path, width, height, pixel, faces, hit, object_key?, slot?, node?, node_name?, \
            name_path?, part?, material?, placed?, triangle?, indices?, barycentric?, position?, \
            normal?, smooth_normal?, distance?, depth?, front_face? }",
            mutating: false,
            permission: Permission::Read,
        },
        model_pick as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reason(error: &RpcError) -> Option<&str> {
        error
            .data
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(Value::as_str)
    }

    #[test]
    fn the_drawn_policy_culls_like_the_renderer() {
        assert_eq!(FacePolicy::Drawn.cull(false), FaceCull::Back);
        assert_eq!(FacePolicy::Drawn.cull(true), FaceCull::None);
        assert_eq!(FacePolicy::Front.cull(true), FaceCull::Back);
        assert_eq!(FacePolicy::Both.cull(false), FaceCull::None);
    }

    #[test]
    fn pixel_and_size_parameters_name_their_reasons() {
        let p = json!({ "x": 3, "y": -1, "width": 0, "height": "tall" });
        assert_eq!(pixel_coordinate(&p, "x").ok(), Some(3));
        assert_eq!(
            reason(&pixel_coordinate(&p, "y").expect_err("negative")),
            Some(REASON_PIXEL_INVALID)
        );
        assert_eq!(
            reason(&pixel_coordinate(&p, "z").expect_err("missing")),
            Some(REASON_PIXEL_INVALID)
        );
        assert_eq!(
            reason(&dimension(&p, "width", 320).expect_err("zero")),
            Some(REASON_EMPTY_PANE)
        );
        assert!(dimension(&p, "height", 240).is_err());
        assert_eq!(dimension(&json!({ "width": 4 }), "width", 320).ok(), Some(16));
        assert_eq!(
            dimension(&json!({ "width": 9000 }), "width", 320).ok(),
            Some(2048)
        );
    }

    #[test]
    fn every_error_has_a_lowercase_reason() {
        for error in [
            ModelPickError::EmptyPane,
            ModelPickError::OutsideImage {
                pixel: [9, 9],
                size: [4, 4],
            },
            ModelPickError::ViewInvalid,
        ] {
            let reason = error.reason();
            assert!(
                reason.chars().all(|c| c.is_ascii_lowercase() || c == '_'),
                "{reason}"
            );
            assert!(!error.to_string().is_empty());
        }
    }
}
