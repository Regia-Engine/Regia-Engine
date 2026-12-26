// SPDX-License-Identifier: MPL-2.0
//! Agent-protocol surface for tier-1 GPU physics: `gpu_physics.status`, `gpu_physics.set_mode`,
//! `gpu_physics.tag_body`, `gpu_physics.untag_body`, and the `"GpuPhysics"` `play.expect`
//! resource snapshot (`docs/specs/146-gpu-physics.md` §§ 1, 7, 8; `book/agents/gpu-physics.md`;
//! ADR-15690, ADR-15780).

use regia_app::prelude::*;
use regia_phys_core::{BodyId, Mode, World as PhysWorld, WorldDef};
#[cfg(not(feature = "experimental_gpu_physics"))]
use regia_phys_core::{BodyType, Shape};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, INVALID_REQUEST, NOT_FOUND, RpcError, UNSUPPORTED};

const SOLVER_NAME: &str = "xpbd_colored_gs";
const PAGE_HINT: &str = "see book/agents/gpu-physics.md";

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
/// binding (`docs/specs/146-gpu-physics.md`, ADR-15690, ADR-15780).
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
                "staging_copies": 0u64,
                "buffer_creations": 0u64,
                "gpu_dispatches": 0u64,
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
        "staging_copies": 0u64,
        "buffer_creations": 0u64,
        "gpu_dispatches": 0u64,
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

/// `gpu_physics.status`: returns active tier-1 mode, reason, body cap, solver, platform, pipeline,
/// and readback/dispatch counters. Never errors on a lockstep world.
pub(crate) fn status(world: &World, params: &Value) -> Result<Value, RpcError> {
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
pub(crate) fn set_mode(world: &mut World, params: &Value) -> Result<Value, RpcError> {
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
pub(crate) fn tag_body(world: &mut World, params: &Value) -> Result<Value, RpcError> {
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
pub(crate) fn untag_body(world: &mut World, params: &Value) -> Result<Value, RpcError> {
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

/// Resource snapshot exposed to `play.expect` under `"resource": "GpuPhysics"`.
pub(crate) fn expect_snapshot(world: &World) -> Result<Value, String> {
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
        assert_listed("gpu_physics.set_mode", "lockstep_refused");
        assert_listed("gpu_physics.tag_body", "lockstep_refused");
        assert_listed("gpu_physics.untag_body", "lockstep_refused");
    }
}
