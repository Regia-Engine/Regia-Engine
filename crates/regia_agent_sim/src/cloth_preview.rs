// SPDX-License-Identifier: MPL-2.0
//! `physics.cloth_preview`: simulates one `.garment.ron` on meshes, a skeleton and poses given in
//! the call, and answers with vertex positions (`book/agents/cloth.md`).
//!
//! It runs [`ClothPreview`] and keeps nothing between calls, so it needs no scene, no
//! `ClothPlugin` and no renderer, and equal calls give equal digests.

use serde::Deserialize;
use serde_json::{Map, Value, json};

use regia_app::prelude::*;
use regia_core::math::{Affine3A, Isometry, Mat4, Quat, Vec3};
use regia_physics::cloth::asset::SimMeshInput;
use regia_physics::cloth::garment::build::{BodyPose, CookedGarment, GarmentSkeleton};
use regia_physics::cloth::garment::{GarmentError, GarmentSource, StandInProxy, StandInShape};
use regia_physics::cloth::preview::{ClothPreview, PreviewBody};
use regia_physics::cloth::{ClothConfig, RemeshTearParams, SewPhase};

use crate::cloth::{MAX_STEP_COUNT, bad, refused};
use crate::cloth_fabric;
use crate::protocol::RpcError;
use crate::schema::{MethodSchema, ParamSchema, Permission};

/// Most constraint passes over a particle one call runs: particles × steps × substeps × iterations.
const MAX_PREVIEW_WORK: u64 = 32_000_000;
/// Most positions one call returns, over all its frames.
const MAX_PREVIEW_POSITIONS: u64 = 65_536;

const TOO_LARGE: &str = "cloth_preview_too_large";

/// The `physics.cloth_preview` schema row.
#[doc(hidden)]
pub fn schema() -> MethodSchema {
    MethodSchema {
        name: "physics.cloth_preview",
        tool: "physics_cloth_preview",
        description: "Simulate one .garment.ron on meshes, a skeleton and poses given in the call, without a scene, and return vertex positions per frame. Nothing is kept between calls; equal calls give equal digests.",
        params: &[
            ParamSchema {
                name: "garment",
                kind: "string",
                required: true,
                description: "the text of a .garment.ron",
            },
            ParamSchema {
                name: "meshes",
                kind: "array",
                required: true,
                description: "one { positions, triangles, uvs?, joints?, weights? } per layer, in file order; uvs is the UV set the layer names",
            },
            ParamSchema {
                name: "steps",
                kind: "number",
                required: true,
                description: "fixed steps, 1..=600; the first 30 blend in from the pose, as in a game",
            },
            ParamSchema {
                name: "skeleton",
                kind: "array",
                required: false,
                description: "[{ name, inverse_bind: 16 numbers, column by column }], in the order the mesh joints index",
            },
            ParamSchema {
                name: "proxies",
                kind: "array",
                required: false,
                description: "body colliders [{ name, joint, shape: { Sphere: { radius } } | { Capsule: { half_height, radius, axis } }, offset, friction }]",
            },
            ParamSchema {
                name: "poses",
                kind: "array",
                required: false,
                description: "[{ root?: { translation?, rotation? }, joints?: [16 numbers] }], one per step, the last one holds; joint matrices are in world space; default the bind pose",
            },
            ParamSchema {
                name: "dt",
                kind: "number",
                required: false,
                description: "length of a fixed step in seconds, default 1/60",
            },
            ParamSchema {
                name: "every",
                kind: "number",
                required: false,
                description: "return positions every n steps and at the last; default only the last",
            },
            ParamSchema {
                name: "wind",
                kind: "array",
                required: false,
                description: "wind velocity [x, y, z] in m/s",
            },
            ParamSchema {
                name: "fabric",
                kind: "any",
                required: false,
                description: "what the garment is made of: a name from physics.cloth_fabrics, an object with its values, or { layers: { <layer>: either } }; default the values of the garment file",
            },
            ParamSchema {
                name: "sew",
                kind: "boolean",
                required: false,
                description: "start with the pieces apart: the stitches close without gravity, then gravity comes on and the cloth settles; default false",
            },
            ParamSchema {
                name: "freeze",
                kind: "array",
                required: false,
                description: "names of the layers to hold where they are; the others still collide with them and are sewn to them",
            },
            ParamSchema {
                name: "remesh_tear",
                kind: "object",
                required: false,
                description: "optional stress-guided re-meshed tearing config { enabled?, toughness?, max_splits_per_step?, max_added_particles?, min_edge_length?, snap_fraction?, fallback_per_edge?, max_fallback_per_step? }",
            },
        ],
        result: "{ particles, triangles, visible_triangles, uvs, steps_run, digest, torn, remesh_splits, fallback_cuts, topology_version, faults, layers: [{ name, particles }], layer_mass_kg: { <layer>: kg }, frames: [{ step, positions }], frozen: [layer], sew: { phase: closing | settling | settled, gap_m, stitches, closed_at_step } | null }",
        mutating: false,
        permission: Permission::Read,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Params {
    garment: String,
    meshes: Vec<Mesh>,
    steps: u64,
    #[serde(default)]
    skeleton: Option<Vec<Joint>>,
    #[serde(default)]
    proxies: Vec<Proxy>,
    #[serde(default)]
    poses: Vec<Pose>,
    dt: Option<f32>,
    every: Option<u64>,
    wind: Option<[f32; 3]>,
    #[serde(default)]
    fabric: Value,
    #[serde(default)]
    sew: bool,
    #[serde(default)]
    freeze: Vec<String>,
    #[serde(default)]
    remesh_tear: Option<RemeshTearInput>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RemeshTearInput {
    enabled: Option<bool>,
    toughness: Option<f32>,
    max_splits_per_step: Option<u32>,
    max_added_particles: Option<u32>,
    min_edge_length: Option<f32>,
    snap_fraction: Option<f32>,
    fallback_per_edge: Option<bool>,
    max_fallback_per_step: Option<u32>,
}

impl RemeshTearInput {
    fn into_params(self) -> RemeshTearParams {
        let defaults = RemeshTearParams::default();
        RemeshTearParams {
            enabled: self.enabled.unwrap_or(defaults.enabled),
            toughness: self.toughness.unwrap_or(defaults.toughness),
            max_splits_per_step: self.max_splits_per_step.unwrap_or(defaults.max_splits_per_step),
            max_added_particles: self.max_added_particles.unwrap_or(defaults.max_added_particles),
            min_edge_length: self.min_edge_length.unwrap_or(defaults.min_edge_length),
            snap_fraction: self.snap_fraction.unwrap_or(defaults.snap_fraction),
            fallback_per_edge: self.fallback_per_edge.unwrap_or(defaults.fallback_per_edge),
            max_fallback_per_step: self
                .max_fallback_per_step
                .unwrap_or(defaults.max_fallback_per_step),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Mesh {
    positions: Vec<[f32; 3]>,
    triangles: Vec<[u32; 3]>,
    #[serde(default)]
    uvs: Vec<[f32; 2]>,
    #[serde(default)]
    joints: Vec<[u16; 4]>,
    #[serde(default)]
    weights: Vec<[f32; 4]>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Joint {
    name: String,
    inverse_bind: [f32; 16],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proxy {
    name: String,
    joint: String,
    shape: StandInShape,
    offset: (f32, f32, f32),
    friction: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Pose {
    #[serde(default)]
    root: Root,
    joints: Option<Vec<[f32; 16]>>,
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct Root {
    #[serde(default)]
    translation: [f32; 3],
    rotation: Option<[f32; 4]>,
}

fn garment_error(err: &GarmentError) -> RpcError {
    bad(err.code(), err.to_string())
}

/// A column-major 4 × 4 matrix whose last row is 0, 0, 0, 1.
fn affine(m: &[f32; 16], what: &str) -> Result<Affine3A, RpcError> {
    if m.iter().any(|v| !v.is_finite()) {
        return Err(bad("cloth_non_finite", format!("{what} must be finite")));
    }
    if [m[3], m[7], m[11], m[15]] != [0.0, 0.0, 0.0, 1.0] {
        return Err(bad(
            "cloth_bad_param",
            format!("{what} must be an affine matrix written column by column"),
        ));
    }
    Ok(Affine3A::from_mat4(Mat4::from_cols_array(m)))
}

impl Pose {
    /// The pose, with `bind` for joints the call leaves out.
    fn read(&self, bind: &[Affine3A]) -> Result<BodyPose, RpcError> {
        let rotation = match self.root.rotation {
            None => Quat::IDENTITY,
            Some(q) => Some(Quat::from_array(q))
                .filter(|q| q.length_squared() > 1e-12 && q.length_squared().is_finite())
                .map(Quat::normalize)
                .ok_or_else(|| {
                    bad(
                        "cloth_bad_param",
                        "a root rotation must be a finite quaternion [x, y, z, w] that is not zero",
                    )
                })?,
        };
        let joints = match &self.joints {
            None => bind.to_vec(),
            Some(joints) => joints
                .iter()
                .map(|m| affine(m, "a joint matrix"))
                .collect::<Result<_, _>>()?,
        };
        Ok(BodyPose {
            root: Isometry::new(rotation, Vec3::from_array(self.root.translation)),
            joints,
        })
    }
}

/// `physics.cloth_preview`.
#[doc(hidden)]
pub fn cloth_preview(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let params = Params::deserialize(params).map_err(|e| bad("cloth_bad_param", e.to_string()))?;
    if params.steps == 0 {
        return Err(bad("cloth_bad_param", "`steps` must be at least 1"));
    }
    if params.steps > MAX_STEP_COUNT {
        return Err(bad(
            TOO_LARGE,
            format!("`steps` is {}, at most {MAX_STEP_COUNT}", params.steps),
        ));
    }
    if params.every == Some(0) {
        return Err(bad("cloth_bad_param", "`every` must be at least 1"));
    }

    let source = GarmentSource::from_ron_str(&params.garment).map_err(|e| garment_error(&e))?;
    let layer_names: Vec<String> = source.layers.iter().map(|l| l.name.clone()).collect();
    let meshes: Vec<SimMeshInput> = params
        .meshes
        .into_iter()
        .map(|m| SimMeshInput {
            positions: m.positions.into_iter().map(Vec3::from_array).collect(),
            triangles: m.triangles,
            joints: m.joints,
            weights: m.weights,
            uvs: m.uvs,
        })
        .collect();
    let skeleton = params
        .skeleton
        .map(|joints| {
            let joints = joints
                .into_iter()
                .map(|j| {
                    let what = format!("the inverse bind matrix of joint {:?}", j.name);
                    Ok((j.name, affine(&j.inverse_bind, &what)?))
                })
                .collect::<Result<Vec<_>, RpcError>>()?;
            GarmentSkeleton::new(joints).map_err(|e| garment_error(&e))
        })
        .transpose()?;
    let bind_pose = skeleton
        .as_ref()
        .map(GarmentSkeleton::bind_pose)
        .unwrap_or_default();
    let poses = params
        .poses
        .iter()
        .map(|pose| pose.read(&bind_pose))
        .collect::<Result<Vec<_>, _>>()?;
    let proxies = params
        .proxies
        .into_iter()
        .map(|p| {
            let proxy = StandInProxy {
                joint: p.joint,
                shape: p.shape,
                offset: p.offset,
                friction: p.friction,
            };
            (p.name, proxy.into())
        })
        .collect();

    let mut cooked =
        CookedGarment::cook(&source, &meshes, skeleton.as_ref()).map_err(|e| garment_error(&e))?;
    for (layer, fabric) in cloth_fabric::read(&params.fabric, &layer_names)? {
        cooked
            .set_fabric(&layer, &fabric)
            .map_err(|e| garment_error(&e))?;
    }
    let masses: Map<String, Value> = cooked
        .layer_masses()
        .map(|(layer, mass)| (layer.to_owned(), json!(mass)))
        .collect();
    let dt = params.dt.unwrap_or(ClothConfig::default().time_step);
    let mut preview = ClothPreview::with_time_step(
        cooked,
        PreviewBody {
            skeleton,
            proxies,
            body_mesh: None,
        },
        dt,
    )
    .map_err(|e| garment_error(&e))?;

    let config = preview.solver().config();
    let passes = u64::from(config.substeps) * u64::from(config.iterations);
    let particles = preview.particle_count() as u64;
    let work = particles.saturating_mul(params.steps).saturating_mul(passes);
    if work > MAX_PREVIEW_WORK {
        return Err(bad(
            TOO_LARGE,
            format!(
                "{particles} particles for {} steps of {passes} passes is {work}, at most {MAX_PREVIEW_WORK}",
                params.steps
            ),
        ));
    }
    let every = params.every.unwrap_or(params.steps);
    let returned = particles.saturating_mul(params.steps.div_ceil(every));
    if returned > MAX_PREVIEW_POSITIONS {
        return Err(bad(
            TOO_LARGE,
            format!("{returned} positions to return, at most {MAX_PREVIEW_POSITIONS}; raise `every`"),
        ));
    }

    if let Some(wind) = params.wind {
        preview
            .set_wind(Vec3::from_array(wind))
            .map_err(|e| refused(&e))?;
    }
    if let Some(remesh) = params.remesh_tear {
        preview
            .set_remesh_tear(Some(remesh.into_params()))
            .map_err(|e| refused(&e))?;
    }
    if let Some(first) = poses.first() {
        preview.reset(first).map_err(|e| refused(&e))?;
    }
    for layer in &params.freeze {
        if !layer_names.contains(layer) {
            return Err(bad(
                "cloth_bad_param",
                format!(
                    "`freeze` names no layer {layer:?} (the garment's layers: {})",
                    layer_names.join(", ")
                ),
            ));
        }
        preview.freeze(layer).map_err(|e| refused(&e))?;
    }
    if params.sew {
        preview.sew().map_err(|e| refused(&e))?;
    }
    let mut closed_at_step = None;
    let mut positions = vec![Vec3::ZERO; preview.particle_count()];
    let mut frames = Vec::new();
    let mut torn = Vec::new();
    let mut steps_run = 0;
    for step in 1..=params.steps {
        if let Some(pose) = poses.get(step as usize - 1) {
            preview.set_pose(pose).map_err(|e| refused(&e))?;
        }
        steps_run += preview.step(dt).map_err(|e| refused(&e))?;
        preview.drain_torn(&mut torn);
        if closed_at_step.is_none()
            && preview
                .sew_report()
                .is_some_and(|sew| sew.phase != SewPhase::Closing)
        {
            closed_at_step = Some(step);
        }
        if step % every == 0 || step == params.steps {
            positions.resize(preview.particle_count(), Vec3::ZERO);
            preview.positions(&mut positions).map_err(|e| refused(&e))?;
            let positions: Vec<[f32; 3]> = positions.iter().map(Vec3::to_array).collect();
            frames.push(json!({ "step": step, "positions": positions }));
        }
    }
    let layers: Vec<Value> = layer_names
        .iter()
        .map(|name| json!({ "name": name, "particles": preview.layer_particles(name).unwrap_or_default() }))
        .collect();
    let sew = preview.sew_report().map(|sew| {
        json!({
            "phase": sew.phase.name(),
            "gap_m": sew.gap_m,
            "stitches": sew.stitches,
            "closed_at_step": closed_at_step,
        })
    });
    let remesh_stats = preview.remesh_tear_stats();
    Ok(json!({
        "particles": preview.particle_count(),
        "triangles": preview.triangles(),
        "visible_triangles": preview.visible_triangles(),
        "uvs": preview.uvs(),
        "steps_run": steps_run,
        "digest": format!("{:016x}", preview.state_digest()),
        "torn": torn.len(),
        "remesh_splits": remesh_stats.remesh_splits,
        "fallback_cuts": remesh_stats.fallback_cuts,
        "topology_version": remesh_stats.topology_version,
        "faults": preview.solver().health().faults,
        "layers": layers,
        "layer_mass_kg": masses,
        "frames": frames,
        "frozen": preview.frozen().collect::<Vec<_>>(),
        "sew": sew,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GARMENT: &str = r#"(format_version: 1, name: "patch", solver: Xpbd, layers: [(
        name: "cloth", sim_mesh: (source: "patch.glb", node: "Patch"),
        pattern_rest: RestMesh3d, rest_dihedrals: Flat, layer_index: 0,
        maps: { "pin": Sparse(default: 0.0, entries: [(0, 1.0), (1, 1.0)]) },
    )])"#;

    const IDENTITY: [f32; 16] = [
        1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0,
    ];

    /// A square of two triangles hanging from its two pinned upper corners.
    fn request() -> Value {
        json!({
            "garment": GARMENT,
            "meshes": [{
                "positions": [[0.0, 0.0, 0.0], [0.2, 0.0, 0.0], [0.0, 0.0, 0.2], [0.2, 0.0, 0.2]],
                "triangles": [[0, 2, 1], [1, 2, 3]],
            }],
            "steps": 30,
        })
    }

    fn call(params: &Value) -> Result<Value, RpcError> {
        cloth_preview(&mut World::new(), params)
    }

    fn reason(params: &Value) -> String {
        let err = call(params).expect_err("refused");
        let data = err.data.expect("data");
        assert_eq!(data["code"], "F0002");
        data["reason"].as_str().unwrap_or_default().to_owned()
    }

    #[test]
    fn a_patch_swings_from_its_pins_and_repeats_bit_for_bit() {
        let first = call(&request()).expect("preview");
        assert_eq!(first["particles"], 4);
        assert_eq!(first["steps_run"], 30);
        assert_eq!(first["torn"], 0);
        assert_eq!(first["faults"], 0);
        assert_eq!(
            first["layers"],
            json!([{ "name": "cloth", "particles": [0, 1, 2, 3] }])
        );
        let frames = first["frames"].as_array().expect("frames");
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0]["step"], 30);
        let at = &frames[0]["positions"];
        assert_eq!(at[0], json!([0.0f32, 0.0f32, 0.0f32]));
        assert_eq!(at[1], json!([0.2f32, 0.0f32, 0.0f32]));
        // A pendulum of 0.2 m let go level is almost level again on the far side after 0.53 s, when the patch is just
        // done blending in from its pose.
        assert!(at[2][1].as_f64().expect("y") < 0.0, "{at}");
        assert!(at[2][2].as_f64().expect("z") < -0.15, "{at}");
        assert_eq!(first, call(&request()).expect("again"));

        // It passes its lowest point for the second time after 0.79 s.
        let mut params = request();
        params["steps"] = json!(48);
        let result = call(&params).expect("preview");
        let low = &result["frames"][0]["positions"];
        assert!(low[2][1].as_f64().expect("y") < -0.18, "{low}");
    }

    #[test]
    fn a_fabric_replaces_the_values_of_the_file() {
        let plain = call(&request()).expect("preview");
        assert!(plain["sew"].is_null());
        assert_eq!(plain["frozen"], json!([]));
        let with = |fabric: Value| {
            let mut params = request();
            params["fabric"] = fabric;
            params
        };
        // 0.04 m2 of 400 g/m2.
        let denim = call(&with(json!("denim"))).expect("preview");
        let mass = denim["layer_mass_kg"]["cloth"].as_f64().expect("mass");
        assert!((mass - 0.016).abs() < 1e-6, "{mass}");
        assert_ne!(denim["digest"], plain["digest"]);
        let lined = json!({ "layers": { "cloth": {
            "name": "denim", "interlining": { "weight": 100.0, "bending": 20.0 },
        } } });
        let lined = call(&with(lined)).expect("preview");
        let mass = lined["layer_mass_kg"]["cloth"].as_f64().expect("mass");
        assert!((mass - 0.02).abs() < 1e-6, "{mass}");
        assert_eq!(call(&with(Value::Null)).expect("preview"), plain);
        assert_eq!(reason(&with(json!("tweed"))), "cloth_fabric_unknown");
        assert_eq!(
            reason(&with(json!({ "layers": { "hem": "denim" } }))),
            "cloth_bad_param"
        );
    }

    /// Two squares side by side, 2 cm apart, with their near edges stitched together. The left one is pinned.
    fn two_pieces() -> Value {
        let layer = |name: &str, pins: &str| {
            format!(
                r#"(name: "{name}", sim_mesh: (source: "{name}.glb", node: "{name}"), pattern_rest: RestMesh3d,
                rest_dihedrals: Flat, layer_index: 0, maps: {{ "pin": Sparse(default: 0.0, entries: [{pins}]) }})"#
            )
        };
        let garment = format!(
            r#"(format_version: 1, name: "pieces", solver: Xpbd, layers: [{}, {}], stitches: [
                (a_layer: 0, a_vertex: 1, b_layer: 1, b_vertex: 0, rest_length: 0.0),
                (a_layer: 0, a_vertex: 3, b_layer: 1, b_vertex: 2, rest_length: 0.0)])"#,
            layer("left", "(0, 1.0), (2, 1.0)"),
            layer("right", ""),
        );
        let square = |x: f32| {
            json!({
                "positions": [[x, 0.0, 0.0], [x + 0.1, 0.0, 0.0], [x, 0.0, 0.1], [x + 0.1, 0.0, 0.1]],
                "triangles": [[0, 2, 1], [1, 2, 3]],
            })
        };
        json!({ "garment": garment, "meshes": [square(0.0), square(0.12)], "steps": 300, "fabric": "light_cotton" })
    }

    #[test]
    fn sewing_closes_the_stitches_and_a_frozen_layer_stays() {
        let mut params = two_pieces();
        params["sew"] = json!(true);
        params["freeze"] = json!(["left"]);
        params["every"] = json!(1);
        let result = call(&params).expect("preview");
        let sew = &result["sew"];
        assert_eq!(sew["stitches"], 2, "{sew}");
        assert_ne!(sew["phase"], "closing", "{sew}");
        assert!(sew["gap_m"].as_f64().expect("gap") < 1e-3, "{sew}");
        assert!(sew["closed_at_step"].is_u64(), "{sew}");
        assert_eq!(result["frozen"], json!(["left"]));
        let frames = result["frames"].as_array().expect("frames");
        for frame in frames {
            for vertex in 0..4 {
                assert_eq!(frame["positions"][vertex], frames[0]["positions"][vertex]);
            }
        }
        assert_eq!(result, call(&params).expect("again"));

        params["freeze"] = json!(["collar"]);
        assert_eq!(reason(&params), "cloth_bad_param");
        let mut whole = request();
        whole["sew"] = json!(true);
        assert_eq!(reason(&whole), "cloth_sew_no_seams");
    }

    #[test]
    fn frames_come_every_n_steps_and_at_the_end() {
        let mut params = request();
        params["every"] = json!(12);
        let result = call(&params).expect("preview");
        let steps: Vec<_> = result["frames"]
            .as_array()
            .expect("frames")
            .iter()
            .map(|f| f["step"].as_u64())
            .collect();
        assert_eq!(steps, [Some(12), Some(24), Some(30)]);
        let whole = call(&request()).expect("preview");
        assert_eq!(result["digest"], whole["digest"]);
        assert_eq!(result["frames"][2], whole["frames"][0]);
    }

    #[test]
    fn pins_follow_the_root_pose_and_the_last_pose_holds() {
        let mut params = request();
        params["poses"] = json!([{}, { "root": { "translation": [0.0, 0.01, 0.0] } }]);
        let result = call(&params).expect("preview");
        let y = result["frames"][0]["positions"][0][1].as_f64().expect("y");
        assert!((y - 0.01).abs() < 1e-6, "{y}");
    }

    #[test]
    fn a_skeleton_and_a_body_collider_are_read() {
        let mut params = request();
        params["skeleton"] = json!([{ "name": "hips", "inverse_bind": IDENTITY }]);
        params["meshes"][0]["joints"] = json!([[0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0], [0, 0, 0, 0]]);
        params["meshes"][0]["weights"] = json!(vec![[1.0, 0.0, 0.0, 0.0]; 4]);
        params["proxies"] = json!([{
            "name": "body", "joint": "hips", "shape": { "Sphere": { "radius": 0.05 } },
            "offset": [0.1, -0.1, 0.1], "friction": 0.5,
        }]);
        call(&params).expect("preview");
        params["proxies"][0]["joint"] = json!("tail");
        assert_eq!(reason(&params), "garment_asset_invalid");
        params["proxies"] = json!([]);
        params["poses"] = json!([{ "joints": [] }]);
        assert_eq!(reason(&params), "cloth_pose_size_mismatch");
    }

    #[test]
    fn bad_calls_answer_their_reason() {
        let with = |key: &str, value: Value| {
            let mut params = request();
            params[key] = value;
            reason(&params)
        };
        assert_eq!(with("steps", json!(0)), "cloth_bad_param");
        assert_eq!(with("steps", json!(601)), TOO_LARGE);
        assert_eq!(with("every", json!(0)), "cloth_bad_param");
        assert_eq!(with("stepz", json!(1)), "cloth_bad_param");
        assert_eq!(with("garment", json!("(")), "garment_asset_invalid");
        assert_eq!(with("meshes", json!([])), "garment_asset_invalid");
        assert_eq!(with("dt", json!(0.0)), "garment_asset_invalid");
        assert_eq!(with("wind", json!([1.0e300, 0.0, 0.0])), "cloth_non_finite");
        assert_eq!(
            with("poses", json!([{ "root": { "rotation": [0.0, 0.0, 0.0, 0.0] } }])),
            "cloth_bad_param"
        );
        let mut perspective = IDENTITY;
        perspective[3] = 1.0;
        assert_eq!(
            with(
                "skeleton",
                json!([{ "name": "hips", "inverse_bind": perspective }])
            ),
            "cloth_bad_param"
        );
    }

    #[test]
    fn a_call_with_too_much_work_is_refused() {
        // 101 x 101 vertices for 600 steps of 8 substeps is 48.9 M passes.
        let sheet = |n: u32| {
            let mut positions = Vec::new();
            let mut triangles = Vec::new();
            for z in 0..n {
                for x in 0..n {
                    positions.push([x as f32 * 0.01, 0.0, z as f32 * 0.01]);
                    if x + 1 < n && z + 1 < n {
                        let i = z * n + x;
                        triangles.push([i, i + n, i + 1]);
                        triangles.push([i + 1, i + n, i + n + 1]);
                    }
                }
            }
            json!([{ "positions": positions, "triangles": triangles }])
        };
        let mut params = request();
        params["meshes"] = sheet(101);
        params["steps"] = json!(600);
        assert_eq!(reason(&params), TOO_LARGE);
        params["meshes"] = sheet(40);
        params["steps"] = json!(60);
        params["every"] = json!(1);
        assert_eq!(reason(&params), TOO_LARGE);
    }
}
