// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for tier-1 GPU physics: `gpu_physics.status`, `gpu_physics.set_mode`,
//! `gpu_physics.tag_body`, `gpu_physics.untag_body`, `gpu_physics.cast_rays`,
//! `gpu_physics.shape_cast_batch`, `gpu_physics.overlap_batch`, `gpu_physics.take_results`,
//! `gpu_physics.take_impulses`, and the `"GpuPhysics"` `play.expect` resource snapshot
//! (`docs/specs/146-gpu-physics.md` §§ 1, 5, 6, 7, 8; `book/agents/gpu-physics.md`;
//! ADR-15690, ADR-15780, ADR-16922).

#[cfg(not(feature = "experimental_gpu_physics"))]
use std::collections::VecDeque;

use regia_app::prelude::*;
use regia_phys_core::{BodyId, Mode, World as PhysWorld, WorldDef};
#[cfg(not(feature = "experimental_gpu_physics"))]
use regia_phys_core::{BodyType, Shape};
use serde_json::{Map, Value, json};

use crate::protocol::{INVALID_PARAMS, INVALID_REQUEST, NOT_FOUND, RpcError, UNSUPPORTED};

const SOLVER_NAME: &str = "xpbd_colored_gs";
const PAGE_HINT: &str = "see book/agents/gpu-physics.md";
/// Slots one overlap query returns when its entry names no `max_hits`.
const DEFAULT_MAX_OVERLAP_HITS: usize = 64;
/// Largest `max_hits` one overlap query may name.
const MAX_OVERLAP_HITS_CAP: usize = 1024;
/// Submitted query batches kept until their results are taken, as in the compute tier.
#[cfg(not(feature = "experimental_gpu_physics"))]
const MAX_PENDING_QUERY_BATCHES: usize = 256;

// The CPU fallback and the compute tier answer one protocol: their overlap limits must agree.
#[cfg(feature = "experimental_gpu_physics")]
const _: () = assert!(
    DEFAULT_MAX_OVERLAP_HITS == regia_phys_gpu::DEFAULT_MAX_OVERLAP_HITS as usize
        && MAX_OVERLAP_HITS_CAP == regia_phys_gpu::MAX_OVERLAP_HITS_CAP as usize
);

fn gpu_err(jsonrpc: i64, code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(jsonrpc, code, message.into(), PAGE_HINT)
}

#[cfg(feature = "experimental_gpu_physics")]
fn map_phys_gpu_error(err: regia_phys_gpu::GpuPhysicsError) -> RpcError {
    use regia_phys_gpu::GpuPhysicsError as E;
    let jsonrpc = match err {
        E::LockstepRefused => INVALID_REQUEST,
        E::ComputeUnavailable => UNSUPPORTED,
        E::UnknownBody | E::UnknownToken => NOT_FOUND,
        E::BadParams | E::BodyCap | E::ShapeUnsupported | E::ResultsNotReady => INVALID_PARAMS,
    };
    gpu_err(jsonrpc, err.code(), err.to_string())
}

#[cfg(not(feature = "experimental_gpu_physics"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AuthorityKind {
    Fast,
    Strict,
    DetSim,
    PartnerGameSim,
}

#[cfg(not(feature = "experimental_gpu_physics"))]
impl AuthorityKind {
    const fn is_lockstep(self) -> bool {
        !matches!(self, Self::Fast)
    }
}

/// ECS resource hosting a tier-1 GPU physics world and optional zero-readback instanced render
/// binding (`docs/specs/146-gpu-physics.md`, ADR-15690, ADR-15780, ADR-16922).
#[derive(Resource)]
pub struct GpuPhysicsResource {
    #[cfg(feature = "experimental_gpu_physics")]
    phys_world: PhysWorld,
    #[cfg(feature = "experimental_gpu_physics")]
    tier: regia_phys_gpu::GpuPhysicsTier,
    #[cfg(feature = "experimental_gpu_physics")]
    pose_handle: Option<regia_render::PoseInstancedHandle>,
    #[cfg(feature = "experimental_gpu_physics")]
    draw_config: regia_render::PoseDrawConfig,

    #[cfg(not(feature = "experimental_gpu_physics"))]
    authority: AuthorityKind,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    phys_world: PhysWorld,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    effective_mode: &'static str,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    reason: &'static str,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    body_cap: u32,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    tagged: Vec<(BodyId, u32)>,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    frame_counter: u64,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    next_token_id: u64,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    pending_queries: VecDeque<(String, u64, Value)>,
    #[cfg(not(feature = "experimental_gpu_physics"))]
    pending_impulses: VecDeque<(u64, Vec<Value>)>,
}

impl GpuPhysicsResource {
    /// Creates a `Mode::Strict` lockstep resource that refuses GPU physics and allocates zero
    /// GPU buffers.
    #[must_use]
    pub fn lockstep_strict() -> Self {
        let world = PhysWorld::new(WorldDef {
            mode: Mode::Strict,
            ..WorldDef::default()
        });
        Self::new_no_compute(world, false, false)
    }

    /// Creates a `regia_detsim` lockstep resource that refuses GPU physics and allocates zero
    /// GPU buffers.
    #[must_use]
    pub fn lockstep_detsim() -> Self {
        let world = PhysWorld::new(WorldDef {
            mode: Mode::Fast,
            ..WorldDef::default()
        });
        Self::new_no_compute(world, true, false)
    }

    /// Creates a partner-game authoritative simulation lockstep resource that refuses GPU physics
    /// and allocates zero GPU buffers.
    #[must_use]
    pub fn lockstep_partner_game_sim() -> Self {
        let world = PhysWorld::new(WorldDef {
            mode: Mode::Fast,
            ..WorldDef::default()
        });
        Self::new_no_compute(world, false, true)
    }

    /// Creates a non-authoritative `Mode::Fast` resource running on the CPU fallback path with
    /// no GPU compute device attached.
    #[must_use]
    pub fn fast_no_compute() -> Self {
        let world = PhysWorld::new(WorldDef {
            mode: Mode::Fast,
            ..WorldDef::default()
        });
        Self::new_no_compute(world, false, false)
    }

    /// Creates a resource from an existing core `World` without a compute device.
    #[must_use]
    pub fn new_no_compute(phys_world: PhysWorld, is_detsim: bool, is_partner_game_sim: bool) -> Self {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            let authority = regia_phys_gpu::WorldAuthority::from_core_world(
                &phys_world,
                regia_phys_gpu::WorldAuthorityFlags {
                    is_detsim,
                    is_partner_game_sim,
                },
            );
            let tier = regia_phys_gpu::GpuPhysicsTier::with_no_compute(
                authority,
                regia_phys_gpu::PickerConfig::default(),
            );
            Self {
                phys_world,
                tier,
                pose_handle: None,
                draw_config: regia_render::PoseDrawConfig::default(),
            }
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            let authority = if is_detsim {
                AuthorityKind::DetSim
            } else if is_partner_game_sim {
                AuthorityKind::PartnerGameSim
            } else if phys_world.def().mode == Mode::Strict {
                AuthorityKind::Strict
            } else {
                AuthorityKind::Fast
            };
            let (effective_mode, reason, body_cap) = if authority.is_lockstep() {
                ("off", "lockstep_refused", 0)
            } else {
                ("cpu", "compute_unavailable", 100_000)
            };
            Self {
                authority,
                phys_world,
                effective_mode,
                reason,
                body_cap,
                tagged: Vec::new(),
                frame_counter: 0,
                next_token_id: 0,
                pending_queries: VecDeque::new(),
                pending_impulses: VecDeque::new(),
            }
        }
    }

    /// Creates a resource bound to a live [`regia_phys_gpu::GpuPhysicsTier`] and optional
    /// zero-readback [`regia_render::PoseInstancedHandle`].
    #[cfg(feature = "experimental_gpu_physics")]
    #[must_use]
    pub fn with_live_gpu(
        phys_world: PhysWorld,
        tier: regia_phys_gpu::GpuPhysicsTier,
        pose_handle: Option<regia_render::PoseInstancedHandle>,
        draw_config: regia_render::PoseDrawConfig,
    ) -> Self {
        Self {
            phys_world,
            tier,
            pose_handle,
            draw_config,
        }
    }

    /// Mutable access to the underlying core physics world.
    pub fn phys_world_mut(&mut self) -> &mut PhysWorld {
        &mut self.phys_world
    }

    /// Keeps the results of one batch until `take_results` names their token, and answers
    /// `{ "token" }`. Past [`MAX_PENDING_QUERY_BATCHES`] the oldest batch is dropped.
    #[cfg(not(feature = "experimental_gpu_physics"))]
    fn queue_results(&mut self, results: Value) -> Value {
        self.next_token_id = self.next_token_id.saturating_add(1);
        let token = format!("q_{}", self.next_token_id);
        while self.pending_queries.len() >= MAX_PENDING_QUERY_BATCHES {
            self.pending_queries.pop_front();
        }
        let ready_frame = self.frame_counter.saturating_add(1);
        self.pending_queries
            .push_back((token.clone(), ready_frame, results));
        json!({ "token": token })
    }

    /// Advances the one-frame-late query and impulse clock by one simulation frame.
    pub fn advance_frame(&mut self) {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            let _ = self.tier.advance_frame(&self.phys_world);
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            if !(self.authority.is_lockstep() || self.phys_world.def().mode == Mode::Strict) {
                self.frame_counter = self.frame_counter.saturating_add(1);
            }
        }
    }

    /// Steps one tier-1 frame and binds the GPU pose buffers directly into the attached
    /// [`regia_render::PoseInstancedHandle`] with zero GPU→CPU pose readbacks.
    ///
    /// # Errors
    ///
    /// Propagates any [`regia_phys_gpu::GpuPhysicsError`] from stepping or binding.
    #[cfg(feature = "experimental_gpu_physics")]
    pub fn step_and_bind(
        &mut self,
        dt: f32,
    ) -> Result<regia_phys_gpu::FrameStepOutcome, regia_phys_gpu::GpuPhysicsError> {
        let outcome = self.tier.step_frame(&mut self.phys_world, dt)?;
        if let Some(handle) = self.pose_handle.as_ref() {
            let _ = self
                .tier
                .bind_pose_instanced(&self.phys_world, handle, self.draw_config)?;
        }
        Ok(outcome)
    }

    /// Returns the JSON status object for `gpu_physics.status` and `play.expect`.
    #[must_use]
    pub fn status_value(&self) -> Value {
        #[cfg(feature = "experimental_gpu_physics")]
        {
            let mut val = regia_phys_gpu::agent::status_json(&self.tier, &self.phys_world);
            let lockstep =
                self.tier.status(&self.phys_world).reason == regia_phys_gpu::REASON_LOCKSTEP_REFUSED;
            if let Some(obj) = val.as_object_mut() {
                obj.insert("lockstep_refused".into(), json!(lockstep));
                if let Some(handle) = self.pose_handle.as_ref() {
                    obj.insert("draw_staging_copies".into(), json!(handle.stats().staging_copies));
                    obj.insert(
                        "draw_last_instances".into(),
                        json!(handle.stats().last_instance_count),
                    );
                }
            }
            val
        }
        #[cfg(not(feature = "experimental_gpu_physics"))]
        {
            let lockstep = self.authority.is_lockstep() || self.phys_world.def().mode == Mode::Strict;
            let (mode, reason, body_cap) = if lockstep {
                ("off", "lockstep_refused", 0)
            } else {
                (self.effective_mode, self.reason, self.body_cap)
            };
            json!({
                "mode": mode,
                "reason": reason,
                "body_cap": body_cap,
                "solver": SOLVER_NAME,
                "platform": "unknown",
                "pipeline": "baseline",
                "occupied_slots": self.tagged.len(),
                "cpu_obstacles": 0u32,
                "staging_copies": 0u64,
                "buffer_creations": 0u64,
                "gpu_dispatches": 0u64,
                "gpu_queries": 0u64,
                "cpu_steps": 0u64,
                "double_stepped": 0u64,
                "lockstep_refused": lockstep,
            })
        }
    }
}

fn default_uninstalled_status() -> Value {
    json!({
        "mode": "cpu",
        "reason": "compute_unavailable",
        "body_cap": 0u32,
        "solver": SOLVER_NAME,
        "platform": "unknown",
        "pipeline": "baseline",
        "occupied_slots": 0u32,
        "cpu_obstacles": 0u32,
        "staging_copies": 0u64,
        "buffer_creations": 0u64,
        "gpu_dispatches": 0u64,
        "gpu_queries": 0u64,
        "cpu_steps": 0u64,
        "double_stepped": 0u64,
        "lockstep_refused": false,
    })
}

fn parse_body_and_gen(params: &Value) -> Result<(BodyId, u32), RpcError> {
    let Some(obj) = params.as_object() else {
        return Err(gpu_err(INVALID_PARAMS, "bad_params", "params must be an object"));
    };
    let body_u64 = obj.get("body").and_then(Value::as_u64).ok_or_else(|| {
        gpu_err(
            INVALID_PARAMS,
            "bad_params",
            "`body` (non-negative integer) is required",
        )
    })?;
    let gen_u64 = obj.get("generation").and_then(Value::as_u64).ok_or_else(|| {
        gpu_err(
            INVALID_PARAMS,
            "bad_params",
            "`generation` (non-negative integer) is required",
        )
    })?;
    let body_u32 = u32::try_from(body_u64)
        .map_err(|_| gpu_err(INVALID_PARAMS, "bad_params", "`body` exceeds u32 range"))?;
    let generation = u32::try_from(gen_u64)
        .map_err(|_| gpu_err(INVALID_PARAMS, "bad_params", "`generation` exceeds u32 range"))?;
    if i32::try_from(body_u32).is_err() {
        return Err(gpu_err(
            INVALID_PARAMS,
            "bad_params",
            "`body` exceeds BodyId range",
        ));
    }
    Ok((BodyId::from_index(body_u32), generation))
}

#[cfg(not(feature = "experimental_gpu_physics"))]
fn parse_vec3_rpc(val: &Value, field: &str) -> Result<[f32; 3], RpcError> {
    let Some(arr) = val.as_array() else {
        return Err(gpu_err(
            INVALID_PARAMS,
            "bad_params",
            format!("`{field}` must be a 3-element array"),
        ));
    };
    if arr.len() != 3 {
        return Err(gpu_err(
            INVALID_PARAMS,
            "bad_params",
            format!("`{field}` must have 3 elements"),
        ));
    }
    let mut out = [0.0_f32; 3];
    for (dst, v) in out.iter_mut().zip(arr.iter()) {
        let Some(f) = v.as_f64().map(|x| x as f32).filter(|x| x.is_finite()) else {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                format!("`{field}` elements must be finite numbers"),
            ));
        };
        *dst = f;
    }
    Ok(out)
}

#[cfg(not(feature = "experimental_gpu_physics"))]
fn parse_f32_rpc(val: &Value, field: &str) -> Result<f32, RpcError> {
    val.as_f64()
        .map(|x| x as f32)
        .filter(|x| x.is_finite())
        .ok_or_else(|| {
            gpu_err(
                INVALID_PARAMS,
                "bad_params",
                format!("`{field}` must be a finite number"),
            )
        })
}

/// Reads the optional integer `key` of one query entry. An absent or null `key` is `default`; a
/// present value that is not an integer in `0..=u32::MAX` is refused, so a wrong-typed value never
/// reads as the default.
fn optional_u32_field(item: &Value, key: &str, default: u32) -> Result<u32, RpcError> {
    match item.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| {
            gpu_err(
                INVALID_PARAMS,
                "bad_params",
                format!("`{key}` must be an integer in 0..=4294967295"),
            )
        }),
    }
}

/// `true` when `value` is an array of exactly three finite numbers.
fn is_finite_vec3(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|v| v.len() == 3 && v.iter().all(|c| c.as_f64().is_some_and(f64::is_finite)))
}

/// Checks the required number `key` of a cast shape. An absent key, a value that is not a number, a
/// non-finite number and a number `in_range` rejects are all refused with `message`.
fn require_shape_number(
    shape: &Map<String, Value>,
    key: &str,
    in_range: impl Fn(f64) -> bool,
    message: &str,
) -> Result<(), RpcError> {
    let v = shape
        .get(key)
        .and_then(Value::as_f64)
        .ok_or_else(|| gpu_err(INVALID_PARAMS, "bad_params", message))?;
    if v.is_finite() && in_range(v) {
        Ok(())
    } else {
        Err(gpu_err(INVALID_PARAMS, "bad_params", message))
    }
}

/// Reads the optional `max_hits` of one overlap query entry: `DEFAULT_MAX_OVERLAP_HITS` when the key
/// is absent or null, otherwise an integer in `1..=MAX_OVERLAP_HITS_CAP`. Any other value is refused,
/// so a wrong-typed value never reads as the default.
fn overlap_max_hits(item: &Value) -> Result<usize, RpcError> {
    match item.get("max_hits") {
        None | Some(Value::Null) => Ok(DEFAULT_MAX_OVERLAP_HITS),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=MAX_OVERLAP_HITS_CAP).contains(n))
            .ok_or_else(|| {
                gpu_err(
                    INVALID_PARAMS,
                    "bad_params",
                    "`max_hits` must be an integer in 1..=1024",
                )
            }),
    }
}

/// The volume form of one overlap query entry.
enum OverlapKind {
    /// An axis-aligned box given by its `min` and `max` corners.
    Aabb,
    /// A sphere given by its `center` and `radius`.
    Sphere,
}

/// Picks the volume form of one overlap query entry and the object that holds its fields: the nested
/// `aabb` object, else the nested `sphere` object, else the entry itself in the flat form named by
/// `kind`. A present `aabb` or `sphere` that is not an object is refused instead of skipped, so a
/// wrong-typed volume never falls through to another form.
fn overlap_form(obj: &Map<String, Value>) -> Result<(OverlapKind, &Map<String, Value>), RpcError> {
    match obj.get("aabb") {
        None | Some(Value::Null) => {}
        Some(Value::Object(aabb)) => return Ok((OverlapKind::Aabb, aabb)),
        Some(_) => {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "overlap `aabb` must be an object",
            ));
        }
    }
    match obj.get("sphere") {
        None | Some(Value::Null) => {}
        Some(Value::Object(sphere)) => return Ok((OverlapKind::Sphere, sphere)),
        Some(_) => {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "overlap `sphere` must be an object",
            ));
        }
    }
    match obj.get("kind") {
        Some(Value::String(kind)) if kind == "aabb" => Ok((OverlapKind::Aabb, obj)),
        Some(Value::String(kind)) if kind == "sphere" => Ok((OverlapKind::Sphere, obj)),
        _ => Err(gpu_err(
            INVALID_PARAMS,
            "bad_params",
            "overlap query requires `aabb` or `sphere`",
        )),
    }
}

fn validate_rays_shape(params: &Value) -> Result<usize, RpcError> {
    let Some(arr) = params
        .as_object()
        .and_then(|o| o.get("rays"))
        .and_then(Value::as_array)
    else {
        return Err(gpu_err(INVALID_PARAMS, "bad_params", "`rays` array is required"));
    };
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "each ray entry must be an object",
            ));
        };
        for key in ["origin", "direction"] {
            let v = obj.get(key).and_then(Value::as_array).ok_or_else(|| {
                gpu_err(
                    INVALID_PARAMS,
                    "bad_params",
                    format!("ray `{key}` [x, y, z] is required"),
                )
            })?;
            if v.len() != 3 || !v.iter().all(|c| c.as_f64().is_some_and(f64::is_finite)) {
                return Err(gpu_err(
                    INVALID_PARAMS,
                    "bad_params",
                    format!("ray `{key}` must contain 3 finite numbers"),
                ));
            }
        }
        let dir = obj.get("direction").and_then(Value::as_array).ok_or_else(|| {
            gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "ray `direction` [x, y, z] is required",
            )
        })?;
        let len_sq: f64 = dir
            .iter()
            .map(|c| {
                let x = c.as_f64().unwrap_or(0.0);
                x * x
            })
            .sum();
        if len_sq <= 1.0e-12 {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "ray `direction` must be non-zero",
            ));
        }
        let md = obj
            .get("max_distance")
            .and_then(Value::as_f64)
            .ok_or_else(|| gpu_err(INVALID_PARAMS, "bad_params", "ray `max_distance` is required"))?;
        if !md.is_finite() || md < 0.0 {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "ray `max_distance` must be finite and >= 0",
            ));
        }
        optional_u32_field(item, "mask", u32::MAX)?;
    }
    Ok(arr.len())
}

fn validate_casts_shape(params: &Value) -> Result<usize, RpcError> {
    const BAD_KIND: &str = "shape `kind` must be \"sphere\", \"capsule\", or \"box\"";
    const BAD_CAPSULE: &str = "capsule requires positive `radius` and non-negative `half_height`";
    const BAD_BOX: &str = "box `half_extents` must be 3 positive numbers";
    let Some(arr) = params
        .as_object()
        .and_then(|o| o.get("casts"))
        .and_then(Value::as_array)
    else {
        return Err(gpu_err(INVALID_PARAMS, "bad_params", "`casts` array is required"));
    };
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "each cast entry must be an object",
            ));
        };
        let shape = obj
            .get("shape")
            .and_then(Value::as_object)
            .ok_or_else(|| gpu_err(INVALID_PARAMS, "bad_params", "cast `shape` object is required"))?;
        let kind = shape
            .get("kind")
            .and_then(Value::as_str)
            .ok_or_else(|| gpu_err(INVALID_PARAMS, "bad_params", BAD_KIND))?;
        match kind {
            "sphere" => {
                require_shape_number(shape, "radius", |r| r > 0.0, "sphere `radius` must be > 0")?;
            }
            "capsule" => {
                require_shape_number(shape, "radius", |r| r > 0.0, BAD_CAPSULE)?;
                require_shape_number(shape, "half_height", |h| h >= 0.0, BAD_CAPSULE)?;
            }
            "box" => {
                let extents = shape
                    .get("half_extents")
                    .and_then(Value::as_array)
                    .ok_or_else(|| gpu_err(INVALID_PARAMS, "bad_params", BAD_BOX))?;
                let positive = |c: &Value| c.as_f64().is_some_and(|v| v.is_finite() && v > 0.0);
                if extents.len() != 3 || !extents.iter().all(positive) {
                    return Err(gpu_err(INVALID_PARAMS, "bad_params", BAD_BOX));
                }
            }
            _ => return Err(gpu_err(INVALID_PARAMS, "bad_params", BAD_KIND)),
        }
        let pos_ok = obj
            .get("transform")
            .and_then(|t| t.get("position"))
            .is_some_and(is_finite_vec3);
        let disp_ok = obj.get("displacement").is_some_and(is_finite_vec3);
        if !(pos_ok && disp_ok) {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "cast requires `transform.position` [3] and `displacement` [3]",
            ));
        }
        optional_u32_field(item, "mask", u32::MAX)?;
    }
    Ok(arr.len())
}

fn validate_overlaps_shape(params: &Value) -> Result<usize, RpcError> {
    let Some(arr) = params
        .as_object()
        .and_then(|o| o.get("queries"))
        .and_then(Value::as_array)
    else {
        return Err(gpu_err(
            INVALID_PARAMS,
            "bad_params",
            "`queries` array is required",
        ));
    };
    for item in arr {
        let Some(obj) = item.as_object() else {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "each overlap query must be an object",
            ));
        };
        overlap_form(obj)?;
        overlap_max_hits(item)?;
        optional_u32_field(item, "mask", u32::MAX)?;
    }
    Ok(arr.len())
}

/// `gpu_physics.status`: returns active tier-1 mode, reason, body cap, solver, platform, pipeline,
/// and readback/dispatch counters. Never errors on a lockstep world.
#[doc(hidden)]
pub fn status(world: &World, params: &Value) -> Result<Value, RpcError> {
    if !matches!(params, Value::Null | Value::Object(_)) {
        return Err(gpu_err(
            INVALID_PARAMS,
            "bad_params",
            "gpu_physics.status params must be an object or null",
        ));
    }
    Ok(world
        .get_resource::<GpuPhysicsResource>()
        .map_or_else(default_uninstalled_status, GpuPhysicsResource::status_value))
}

/// `gpu_physics.set_mode`: switches tier-1 execution mode between `"auto"`, `"gpu"`, and `"cpu"`.
#[doc(hidden)]
pub fn set_mode(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(res) = world.get_resource_mut::<GpuPhysicsResource>() else {
        let mode_str = params
            .as_object()
            .and_then(|o| o.get("mode"))
            .and_then(Value::as_str)
            .ok_or_else(|| {
                gpu_err(
                    INVALID_PARAMS,
                    "bad_params",
                    "`mode` (\"auto\", \"gpu\", or \"cpu\") is required",
                )
            })?;
        return match mode_str {
            "gpu" => Err(gpu_err(
                UNSUPPORTED,
                "compute_unavailable",
                "GPU compute device unavailable",
            )),
            "cpu" => {
                let mut val = default_uninstalled_status();
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("reason".into(), json!("forced"));
                }
                Ok(val)
            }
            "auto" => Ok(default_uninstalled_status()),
            _ => Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "`mode` must be \"auto\", \"gpu\", or \"cpu\"",
            )),
        };
    };

    #[cfg(feature = "experimental_gpu_physics")]
    {
        let res = res.into_inner();
        let _ = regia_phys_gpu::agent::set_mode(&mut res.tier, &res.phys_world, params)
            .map_err(map_phys_gpu_error)?;
        Ok(res.status_value())
    }
    #[cfg(not(feature = "experimental_gpu_physics"))]
    {
        let res = res.into_inner();
        if res.authority.is_lockstep() || res.phys_world.def().mode == Mode::Strict {
            return Err(gpu_err(
                INVALID_REQUEST,
                "lockstep_refused",
                "lockstep world refused GPU physics",
            ));
        }
        let Some(mode_str) = params
            .as_object()
            .and_then(|o| o.get("mode"))
            .and_then(Value::as_str)
        else {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "`mode` (\"auto\", \"gpu\", or \"cpu\") is required",
            ));
        };
        match mode_str {
            "gpu" => Err(gpu_err(
                UNSUPPORTED,
                "compute_unavailable",
                "GPU compute device unavailable",
            )),
            "cpu" => {
                res.effective_mode = "cpu";
                res.reason = "forced";
                Ok(res.status_value())
            }
            "auto" => {
                res.effective_mode = "cpu";
                res.reason = "compute_unavailable";
                Ok(res.status_value())
            }
            _ => Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "`mode` must be \"auto\", \"gpu\", or \"cpu\"",
            )),
        }
    }
}

/// `gpu_physics.tag_body`: tags `{ body, generation }` into the tier-1 dense SoA layout.
#[doc(hidden)]
pub fn tag_body(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(res) = world.get_resource_mut::<GpuPhysicsResource>() else {
        let _ = parse_body_and_gen(params)?;
        return Err(gpu_err(NOT_FOUND, "unknown_body", "unknown or stale body id"));
    };

    #[cfg(feature = "experimental_gpu_physics")]
    {
        let res = res.into_inner();
        regia_phys_gpu::agent::tag_body(&mut res.tier, &res.phys_world, params).map_err(map_phys_gpu_error)
    }
    #[cfg(not(feature = "experimental_gpu_physics"))]
    {
        let res = res.into_inner();
        if res.authority.is_lockstep() || res.phys_world.def().mode == Mode::Strict {
            return Err(gpu_err(
                INVALID_REQUEST,
                "lockstep_refused",
                "lockstep world refused GPU physics",
            ));
        }
        let (id, generation) = parse_body_and_gen(params)?;
        if res.phys_world.body_generation(id) != Some(generation) {
            return Err(gpu_err(NOT_FOUND, "unknown_body", "unknown or stale body id"));
        }
        if let Some(pos) = res.tagged.iter().position(|&pair| pair == (id, generation)) {
            return Ok(json!({ "slot": pos }));
        }
        if res.phys_world.body_type(id) == BodyType::Static {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "static bodies cannot be tagged as GPU bodies",
            ));
        }
        match res.phys_world.body_shape(id) {
            Shape::Sphere(_) | Shape::Capsule(_) => {}
            Shape::Hull(hull) if hull.points.len() <= 64 => {}
            _ => {
                return Err(gpu_err(
                    INVALID_PARAMS,
                    "shape_unsupported",
                    "shape is unsupported on tier-1 GPU physics",
                ));
            }
        }
        if res.tagged.len() >= res.body_cap as usize {
            return Err(gpu_err(
                INVALID_PARAMS,
                "body_cap",
                "GPU physics body cap exceeded",
            ));
        }
        let slot = res.tagged.len();
        res.tagged.push((id, generation));
        Ok(json!({ "slot": slot }))
    }
}

/// `gpu_physics.untag_body`: removes `{ body, generation }` from the tier-1 dense SoA layout.
#[doc(hidden)]
pub fn untag_body(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(res) = world.get_resource_mut::<GpuPhysicsResource>() else {
        let _ = parse_body_and_gen(params)?;
        return Err(gpu_err(NOT_FOUND, "unknown_body", "unknown or stale body id"));
    };

    #[cfg(feature = "experimental_gpu_physics")]
    {
        let res = res.into_inner();
        regia_phys_gpu::agent::untag_body(&mut res.tier, &res.phys_world, params).map_err(map_phys_gpu_error)
    }
    #[cfg(not(feature = "experimental_gpu_physics"))]
    {
        let res = res.into_inner();
        if res.authority.is_lockstep() || res.phys_world.def().mode == Mode::Strict {
            return Err(gpu_err(
                INVALID_REQUEST,
                "lockstep_refused",
                "lockstep world refused GPU physics",
            ));
        }
        let (id, generation) = parse_body_and_gen(params)?;
        let Some(pos) = res.tagged.iter().position(|&pair| pair == (id, generation)) else {
            return Err(gpu_err(NOT_FOUND, "unknown_body", "unknown or stale body id"));
        };
        res.tagged.swap_remove(pos);
        Ok(json!({ "ok": true }))
    }
}

/// `gpu_physics.cast_rays`: submits a non-authoritative batched ray query returning a next-frame token.
#[doc(hidden)]
pub fn cast_rays(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(res) = world.get_resource_mut::<GpuPhysicsResource>() else {
        let _ = validate_rays_shape(params)?;
        return Err(gpu_err(
            INVALID_PARAMS,
            "body_cap",
            "no GpuPhysicsResource installed in this world",
        ));
    };

    #[cfg(feature = "experimental_gpu_physics")]
    {
        let res = res.into_inner();
        regia_phys_gpu::agent::cast_rays(&mut res.tier, &res.phys_world, params).map_err(map_phys_gpu_error)
    }
    #[cfg(not(feature = "experimental_gpu_physics"))]
    {
        let res = res.into_inner();
        if res.authority.is_lockstep() || res.phys_world.def().mode == Mode::Strict {
            return Err(gpu_err(
                INVALID_REQUEST,
                "lockstep_refused",
                "lockstep world refused GPU physics",
            ));
        }
        let count = validate_rays_shape(params)?;
        let Some(arr) = params["rays"].as_array() else {
            return Err(gpu_err(INVALID_PARAMS, "bad_params", "`rays` must be an array"));
        };
        let mut hits = Vec::with_capacity(count);
        let body_layers = body_layers(&res.phys_world);
        let backend = regia_phys_core::query::unified::BruteForceBodyBackend::new(&res.phys_world)
            .with_layers(&body_layers);
        let uq = regia_phys_core::query::unified::UnifiedQueryWorld::new(
            &regia_phys_core::query::unified::EmptyStaticBackend,
            &backend,
        );
        for item in arr {
            let origin = parse_vec3_rpc(&item["origin"], "origin")?;
            let dir_raw = parse_vec3_rpc(&item["direction"], "direction")?;
            let len = (dir_raw[0] * dir_raw[0] + dir_raw[1] * dir_raw[1] + dir_raw[2] * dir_raw[2]).sqrt();
            let max_d = parse_f32_rpc(&item["max_distance"], "max_distance")?;
            let mask = optional_u32_field(item, "mask", u32::MAX)?;
            let input = regia_phys_core::query::unified::RayInput {
                origin: regia_phys_core::linalg::Vec3::new(origin[0], origin[1], origin[2]),
                translation: regia_phys_core::linalg::Vec3::new(
                    dir_raw[0] / len * max_d,
                    dir_raw[1] / len * max_d,
                    dir_raw[2] / len * max_d,
                ),
                max_fraction: 1.0,
            };
            let filter = regia_phys_core::query::unified::QueryFilter {
                layer_mask: mask,
                ..regia_phys_core::query::unified::QueryFilter::default()
            };
            if let Some(h) = uq.ray_cast_first(input, &filter, Mode::Fast) {
                let body_idx = h.stable_id as u32;
                let slot = res
                    .tagged
                    .iter()
                    .position(|(id, _)| id.index() as u32 == body_idx);
                let generation = res.phys_world.body_generation(BodyId::from_index(body_idx));
                hits.push(json!({
                    "hit": true,
                    "source": "gpu_body",
                    "slot": slot,
                    "body": body_idx,
                    "generation": generation,
                    "static_id": null,
                    "fraction": h.fraction,
                    "normal": [h.normal.x, h.normal.y, h.normal.z],
                }));
            } else {
                hits.push(json!({ "hit": false }));
            }
        }
        Ok(res.queue_results(json!({ "ready": true, "kind": "ray", "hits": hits })))
    }
}

/// The category bits of every body by index, which a query's `mask` selects from.
#[cfg(not(feature = "experimental_gpu_physics"))]
fn body_layers(world: &PhysWorld) -> Vec<u32> {
    (0..world.body_count())
        .map(|i| {
            world
                .body_at(i as u64)
                .filter(|&id| world.is_body_alive(id))
                .map_or(0, |id| world.body_filter(id).category_bits as u32)
        })
        .collect()
}

/// `gpu_physics.shape_cast_batch`: submits a non-authoritative batched shape cast returning a token.
#[doc(hidden)]
pub fn shape_cast_batch(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(res) = world.get_resource_mut::<GpuPhysicsResource>() else {
        let _ = validate_casts_shape(params)?;
        return Err(gpu_err(
            INVALID_PARAMS,
            "body_cap",
            "no GpuPhysicsResource installed in this world",
        ));
    };

    #[cfg(feature = "experimental_gpu_physics")]
    {
        let res = res.into_inner();
        regia_phys_gpu::agent::shape_cast_batch(&mut res.tier, &res.phys_world, params)
            .map_err(map_phys_gpu_error)
    }
    #[cfg(not(feature = "experimental_gpu_physics"))]
    {
        let res = res.into_inner();
        if res.authority.is_lockstep() || res.phys_world.def().mode == Mode::Strict {
            return Err(gpu_err(
                INVALID_REQUEST,
                "lockstep_refused",
                "lockstep world refused GPU physics",
            ));
        }
        let count = validate_casts_shape(params)?;
        let Some(arr) = params["casts"].as_array() else {
            return Err(gpu_err(INVALID_PARAMS, "bad_params", "`casts` must be an array"));
        };
        let mut hits = Vec::with_capacity(count);
        let body_layers = body_layers(&res.phys_world);
        let backend = regia_phys_core::query::unified::BruteForceBodyBackend::new(&res.phys_world)
            .with_layers(&body_layers);
        let uq = regia_phys_core::query::unified::UnifiedQueryWorld::new(
            &regia_phys_core::query::unified::EmptyStaticBackend,
            &backend,
        );
        for item in arr {
            let Some(s_obj) = item["shape"].as_object() else {
                return Err(gpu_err(INVALID_PARAMS, "bad_params", "`shape` must be an object"));
            };
            let shape = match s_obj["kind"].as_str().unwrap_or("") {
                "sphere" => Shape::sphere(
                    regia_phys_core::linalg::Vec3::ZERO,
                    parse_f32_rpc(&s_obj["radius"], "radius")?,
                ),
                "capsule" => {
                    let r = parse_f32_rpc(&s_obj["radius"], "radius")?;
                    let hh = parse_f32_rpc(&s_obj["half_height"], "half_height")?;
                    Shape::capsule(
                        regia_phys_core::linalg::Vec3::new(0.0, -hh, 0.0),
                        regia_phys_core::linalg::Vec3::new(0.0, hh, 0.0),
                        r,
                    )
                }
                _ => {
                    let h = parse_vec3_rpc(&s_obj["half_extents"], "half_extents")?;
                    Shape::cuboid(h[0], h[1], h[2])
                }
            };
            let pos = parse_vec3_rpc(&item["transform"]["position"], "position")?;
            let disp = parse_vec3_rpc(&item["displacement"], "displacement")?;
            let xf = regia_phys_core::linalg::Transform {
                p: regia_phys_core::linalg::Vec3::new(pos[0], pos[1], pos[2]),
                q: regia_phys_core::linalg::Quaternion::IDENTITY,
            };
            let filter = regia_phys_core::query::unified::QueryFilter {
                layer_mask: optional_u32_field(item, "mask", u32::MAX)?,
                ..regia_phys_core::query::unified::QueryFilter::default()
            };
            let cast_input = regia_phys_core::query::unified::ShapeCastInput {
                shape: &shape,
                transform: xf,
                translation: regia_phys_core::linalg::Vec3::new(disp[0], disp[1], disp[2]),
                max_fraction: 1.0,
            };
            if let Some(h) = uq.shape_cast_first(&cast_input, &filter, Mode::Fast) {
                let body_idx = h.stable_id as u32;
                let slot = res
                    .tagged
                    .iter()
                    .position(|(id, _)| id.index() as u32 == body_idx);
                let generation = res.phys_world.body_generation(BodyId::from_index(body_idx));
                hits.push(json!({
                    "hit": true,
                    "source": "gpu_body",
                    "slot": slot,
                    "body": body_idx,
                    "generation": generation,
                    "static_id": null,
                    "fraction": h.fraction,
                    "normal": [h.normal.x, h.normal.y, h.normal.z],
                }));
            } else {
                hits.push(json!({ "hit": false }));
            }
        }
        Ok(res.queue_results(json!({ "ready": true, "kind": "shape_cast", "hits": hits })))
    }
}

/// `gpu_physics.overlap_batch`: submits a non-authoritative batched overlap query returning a token.
#[doc(hidden)]
pub fn overlap_batch(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(res) = world.get_resource_mut::<GpuPhysicsResource>() else {
        let _ = validate_overlaps_shape(params)?;
        return Err(gpu_err(
            INVALID_PARAMS,
            "body_cap",
            "no GpuPhysicsResource installed in this world",
        ));
    };

    #[cfg(feature = "experimental_gpu_physics")]
    {
        let res = res.into_inner();
        regia_phys_gpu::agent::overlap_batch(&mut res.tier, &res.phys_world, params)
            .map_err(map_phys_gpu_error)
    }
    #[cfg(not(feature = "experimental_gpu_physics"))]
    {
        let res = res.into_inner();
        if res.authority.is_lockstep() || res.phys_world.def().mode == Mode::Strict {
            return Err(gpu_err(
                INVALID_REQUEST,
                "lockstep_refused",
                "lockstep world refused GPU physics",
            ));
        }
        let count = validate_overlaps_shape(params)?;
        let Some(arr) = params["queries"].as_array() else {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "`queries` must be an array",
            ));
        };
        let mut hits = Vec::with_capacity(count);
        for item in arr {
            let Some(obj) = item.as_object() else {
                return Err(gpu_err(
                    INVALID_PARAMS,
                    "bad_params",
                    "each overlap query must be an object",
                ));
            };
            let max_hits = overlap_max_hits(item)?;
            let mask = optional_u32_field(item, "mask", u32::MAX)?;
            let (q_min, q_max) = match overlap_form(obj)? {
                (OverlapKind::Aabb, volume) => (
                    parse_vec3_rpc(volume.get("min").unwrap_or(&Value::Null), "min")?,
                    parse_vec3_rpc(volume.get("max").unwrap_or(&Value::Null), "max")?,
                ),
                (OverlapKind::Sphere, volume) => {
                    let c = parse_vec3_rpc(volume.get("center").unwrap_or(&Value::Null), "center")?;
                    let r = parse_f32_rpc(volume.get("radius").unwrap_or(&Value::Null), "radius")?;
                    if r < 0.0 {
                        return Err(gpu_err(
                            INVALID_PARAMS,
                            "bad_params",
                            "sphere `radius` must be >= 0",
                        ));
                    }
                    ([c[0] - r, c[1] - r, c[2] - r], [c[0] + r, c[1] + r, c[2] + r])
                }
            };
            let mut slots = Vec::new();
            let mut truncated = false;
            for (slot, &(id, generation)) in res.tagged.iter().enumerate() {
                if res.phys_world.body_generation(id) != Some(generation) {
                    continue;
                }
                if res.phys_world.body_filter(id).category_bits as u32 & mask == 0 {
                    continue;
                }
                let a = res.phys_world.aabb(id);
                let ov = q_min[0] <= a.upper.x
                    && a.lower.x <= q_max[0]
                    && q_min[1] <= a.upper.y
                    && a.lower.y <= q_max[1]
                    && q_min[2] <= a.upper.z
                    && a.lower.z <= q_max[2];
                if ov {
                    if slots.len() < max_hits {
                        slots.push(slot as u32);
                    } else {
                        truncated = true;
                    }
                }
            }
            hits.push(json!({ "slots": slots, "truncated": truncated }));
        }
        Ok(res.queue_results(json!({ "ready": true, "kind": "overlap", "hits": hits })))
    }
}

/// `gpu_physics.take_results`: reads completed batched query results on frame N+1.
#[doc(hidden)]
pub fn take_results(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(res) = world.get_resource_mut::<GpuPhysicsResource>() else {
        let token = params
            .as_object()
            .and_then(|o| o.get("token"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                gpu_err(
                    INVALID_PARAMS,
                    "bad_params",
                    "`token` (non-empty string) is required",
                )
            })?;
        return Err(gpu_err(
            NOT_FOUND,
            "unknown_token",
            format!("unknown GPU query token `{token}`"),
        ));
    };

    #[cfg(feature = "experimental_gpu_physics")]
    {
        let res = res.into_inner();
        regia_phys_gpu::agent::take_results(&mut res.tier, &res.phys_world, params)
            .map_err(map_phys_gpu_error)
    }
    #[cfg(not(feature = "experimental_gpu_physics"))]
    {
        let res = res.into_inner();
        if res.authority.is_lockstep() || res.phys_world.def().mode == Mode::Strict {
            return Err(gpu_err(
                INVALID_REQUEST,
                "lockstep_refused",
                "lockstep world refused GPU physics",
            ));
        }
        let Some(token) = params
            .as_object()
            .and_then(|o| o.get("token"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return Err(gpu_err(
                INVALID_PARAMS,
                "bad_params",
                "`token` (non-empty string) is required",
            ));
        };
        let Some(at) = res.pending_queries.iter().position(|(id, ..)| id == token) else {
            return Err(gpu_err(
                NOT_FOUND,
                "unknown_token",
                format!("unknown GPU query token `{token}`"),
            ));
        };
        if res.frame_counter < res.pending_queries[at].1 {
            return Err(gpu_err(
                INVALID_PARAMS,
                "results_not_ready",
                "GPU query results are not ready yet (available on frame N+1)",
            ));
        }
        let (_, _, payload) = res
            .pending_queries
            .remove(at)
            .ok_or_else(|| gpu_err(NOT_FOUND, "unknown_token", "unknown GPU query token"))?;
        Ok(payload)
    }
}

/// `gpu_physics.take_impulses`: drains one-frame-late kinematic impulse records from the coupling ring.
#[doc(hidden)]
pub fn take_impulses(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    if !matches!(params, Value::Null | Value::Object(_)) {
        return Err(gpu_err(
            INVALID_PARAMS,
            "bad_params",
            "gpu_physics.take_impulses params must be an object or null",
        ));
    }
    let Some(res) = world.get_resource_mut::<GpuPhysicsResource>() else {
        return Ok(json!({ "frame": 0u64, "impulses": [] }));
    };

    #[cfg(feature = "experimental_gpu_physics")]
    {
        let res = res.into_inner();
        regia_phys_gpu::agent::take_impulses(&mut res.tier, &res.phys_world, params)
            .map_err(map_phys_gpu_error)
    }
    #[cfg(not(feature = "experimental_gpu_physics"))]
    {
        let res = res.into_inner();
        if res.authority.is_lockstep() || res.phys_world.def().mode == Mode::Strict {
            return Err(gpu_err(
                INVALID_REQUEST,
                "lockstep_refused",
                "lockstep world refused GPU physics",
            ));
        }
        if let Some((producing_frame, _)) = res.pending_impulses.front()
            && res.frame_counter >= producing_frame.saturating_add(2)
            && let Some((frame, impulses)) = res.pending_impulses.pop_front()
        {
            return Ok(json!({ "frame": frame, "impulses": impulses }));
        }
        Ok(json!({
            "frame": res.frame_counter.saturating_sub(1),
            "impulses": [],
        }))
    }
}

/// Resource snapshot exposed to `play.expect` under `"resource": "GpuPhysics"`.
#[doc(hidden)]
pub fn expect_snapshot(world: &World) -> Result<Value, String> {
    let Some(res) = world.get_resource::<GpuPhysicsResource>() else {
        return Err("no GpuPhysicsResource in this app".to_owned());
    };
    Ok(res.status_value())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contract::{assert_listed, assert_result_named};

    #[test]
    fn status_and_set_mode_match_contracts() {
        let mut world = World::new();
        world.insert_resource(GpuPhysicsResource::lockstep_strict());
        let st = status(&world, &json!({})).expect("lockstep status");
        assert_result_named("gpu_physics.status", &st);
        assert_eq!(st["mode"], json!("off"));
        assert_eq!(st["reason"], json!("lockstep_refused"));

        let err = set_mode(&mut world, &json!({ "mode": "gpu" })).expect_err("lockstep refused");
        let code = err
            .data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("");
        assert_eq!(code, "lockstep_refused");
        for method in [
            "gpu_physics.set_mode",
            "gpu_physics.tag_body",
            "gpu_physics.untag_body",
            "gpu_physics.cast_rays",
            "gpu_physics.shape_cast_batch",
            "gpu_physics.overlap_batch",
            "gpu_physics.take_results",
            "gpu_physics.take_impulses",
        ] {
            assert_listed(method, "lockstep_refused");
        }
        assert_listed("gpu_physics.take_results", "results_not_ready");
        assert_listed("gpu_physics.take_results", "unknown_token");
    }

    /// A fast world with one tagged sphere of category 2 at the origin.
    fn tagged_sphere() -> World {
        use regia_phys_core::linalg::Vec3;
        use regia_phys_core::{BodyDef, Filter, ShapeDef};
        let mut phys_world = PhysWorld::new(WorldDef {
            mode: Mode::Fast,
            ..WorldDef::default()
        });
        let mut shape = ShapeDef::new(regia_phys_core::Shape::sphere(Vec3::ZERO, 1.0));
        shape.filter = Filter {
            category_bits: 2,
            ..Filter::DEFAULT
        };
        let body = phys_world
            .create_body(&BodyDef::new(
                regia_phys_core::BodyType::Dynamic,
                Vec3::ZERO,
                shape,
            ))
            .expect("body");
        let generation = phys_world.body_generation(body).expect("generation");
        let mut world = World::new();
        world.insert_resource(GpuPhysicsResource::new_no_compute(phys_world, false, false));
        tag_body(
            &mut world,
            &json!({ "body": body.index(), "generation": generation }),
        )
        .expect("tags");
        world
    }

    fn results(world: &mut World, submitted: &Value) -> Value {
        world.resource_mut::<GpuPhysicsResource>().advance_frame();
        take_results(world, submitted).expect("results")["hits"].clone()
    }

    /// `mask` selects bodies by category in casts and overlaps, as it does for rays.
    #[test]
    fn casts_and_overlaps_apply_the_mask() {
        let mut world = tagged_sphere();
        for (mask, hit) in [(2, true), (1, false)] {
            let cast = shape_cast_batch(
                &mut world,
                &json!({ "casts": [{
                    "shape": { "kind": "sphere", "radius": 0.5 },
                    "transform": { "position": [0.0, 0.0, -5.0] },
                    "displacement": [0.0, 0.0, 10.0],
                    "mask": mask
                }] }),
            )
            .expect("cast");
            assert_eq!(results(&mut world, &cast)[0]["hit"], hit, "cast mask {mask}");
            let overlap = overlap_batch(
                &mut world,
                &json!({ "queries": [{
                    "sphere": { "center": [0.0, 0.0, 0.0], "radius": 1.0 }, "mask": mask
                }] }),
            )
            .expect("overlap");
            let slots = if hit { json!([0]) } else { json!([]) };
            assert_eq!(
                results(&mut world, &overlap)[0]["slots"],
                slots,
                "overlap mask {mask}"
            );
        }
    }

    /// Results nobody takes do not pile up: past the limit the oldest batch is forgotten.
    #[test]
    fn untaken_results_are_bounded() {
        let mut world = tagged_sphere();
        let submit = |world: &mut World| {
            overlap_batch(
                world,
                &json!({ "queries": [{ "sphere": { "center": [0.0, 0.0, 0.0], "radius": 1.0 } }] }),
            )
            .expect("submits")
        };
        let first = submit(&mut world);
        let second = submit(&mut world);
        for _ in 0..255 {
            submit(&mut world);
        }
        world.resource_mut::<GpuPhysicsResource>().advance_frame();
        let gone = take_results(&mut world, &first).expect_err("the oldest is forgotten");
        assert_eq!(
            gone.data.as_ref().map(|d| &d["code"]),
            Some(&json!("unknown_token"))
        );
        take_results(&mut world, &second).expect("the newest 256 are kept");
    }
}
