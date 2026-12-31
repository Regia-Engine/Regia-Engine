// SPDX-License-Identifier: MPL-2.0
//! Crowd promotion on the agent protocol (`book/agents/crowd-promotion.md`, ADR-10992):
//! `crowd.promote { agent }`, `crowd.demote { entity }`, `crowd.promotion_status`. The debug view
//! is `render.set_debug_view { mode: "crowd_lod" }` (`studio_lighting`).
//!
//! Errors carry the reason in `data.code` (`crowd_cap_reached`, `crowd_not_agent`,
//! `crowd_already_promoted`, `crowd_not_promoted`, `crowd_not_running`, `crowd_client_side`,
//! `bad_agent`, `bad_entity`) and repeat it as a `[code]` prefix.

use regia_app::prelude::*;
use regia_framework::crowd_promotion::{
    CrowdPromotionError, PromotionReason, demote_entity, promote_agent, promotion_status,
};
use serde_json::{Value, json};

use crate::protocol::{self, RpcError};

const GUIDE: &str = "see book/agents/crowd-promotion.md";

fn coded(jsonrpc: i64, code: &str, message: impl std::fmt::Display) -> RpcError {
    RpcError::new(jsonrpc, code, format!("[{code}] {message}"), GUIDE)
}

fn promotion_error(e: &CrowdPromotionError) -> RpcError {
    let jsonrpc = match e {
        CrowdPromotionError::NotAgent(_)
        | CrowdPromotionError::NotPromoted(_)
        | CrowdPromotionError::NotRunning => protocol::NOT_FOUND,
        CrowdPromotionError::ClientSide => protocol::UNSUPPORTED,
        CrowdPromotionError::AlreadyPromoted(_) | CrowdPromotionError::CapReached(_) => {
            protocol::INVALID_PARAMS
        }
    };
    // The error's Display already starts with the `[code]` prefix.
    RpcError::new(jsonrpc, e.code(), e.to_string(), GUIDE)
}

fn vec3(v: regia_core::math::Vec3) -> Value {
    json!([v.x, v.y, v.z])
}

/// `crowd.promote { agent }`: promote a crowd agent now (reason `agent`).
#[doc(hidden)]
pub fn promote(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bad_agent = || {
        coded(
            protocol::INVALID_PARAMS,
            "bad_agent",
            "`agent` must be a crowd agent index",
        )
    };
    let agent = params
        .get("agent")
        .and_then(Value::as_u64)
        .ok_or_else(bad_agent)?;
    let agent = u32::try_from(agent).map_err(|_| bad_agent())?;
    let entity = promote_agent(world, agent, PromotionReason::Agent).map_err(|e| promotion_error(&e))?;
    let status = promotion_status(world);
    Ok(json!({
        "agent": agent,
        "entity": entity.to_bits(),
        "promoted": status.as_ref().map_or(0, |s| s.promoted.len()),
        "max_promoted": status.as_ref().map_or(0, |s| s.settings.max_promoted),
    }))
}

/// `crowd.demote { entity }`: demote a promoted character now.
#[doc(hidden)]
pub fn demote(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let bad_entity = || {
        coded(
            protocol::INVALID_PARAMS,
            "bad_entity",
            "`entity` must be an entity id",
        )
    };
    let entity = params
        .get("entity")
        .and_then(Value::as_u64)
        .ok_or_else(bad_entity)?;
    let entity = Entity::try_from_bits(entity).ok_or_else(bad_entity)?;
    let agent = demote_entity(world, entity).map_err(|e| promotion_error(&e))?;
    let position = world
        .get_resource::<regia_animation::CrowdAnimation>()
        .and_then(|c| c.0.agent_state(regia_animation::CrowdAgentId(agent)))
        .map(|s| vec3(s.position));
    Ok(json!({ "agent": agent, "entity": entity.to_bits(), "position": position }))
}

/// `crowd.promotion_status`: settings, the promoted list with reasons, counters.
#[doc(hidden)]
pub fn status(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let status = promotion_status(world).ok_or_else(|| promotion_error(&CrowdPromotionError::NotRunning))?;
    let promoted: Vec<Value> = status
        .promoted
        .iter()
        .map(|p| {
            json!({
                "agent": p.agent,
                "entity": p.entity.to_bits(),
                "body": p.body.map(Entity::to_bits),
                "reason": p.reason.as_str(),
                "at_step": p.at_step,
                "outside_s": p.outside_s,
                "position": vec3(p.position),
            })
        })
        .collect();
    let s = &status.settings;
    Ok(json!({
        "agents": status.agents,
        "step": status.step,
        "radius_m": s.radius_m,
        "demote_radius_m": s.demote_radius_m,
        "demote_after_s": s.demote_after_s,
        "max_promoted": s.max_promoted,
        "blend_s": s.blend_s,
        "archetype_prefab": s.archetype_prefab,
        "promoted": promoted,
        "promotions": status.counters.promotions,
        "demotions": status.counters.demotions,
        "cap_refusals": status.counters.cap_refusals,
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use regia_animation::demo_rig::{DemoGait, DemoRig, demo_humanoid, demo_locomotion};
    use regia_animation::{CrowdAgentDesc, CrowdAnimation, CrowdAnimator, CrowdArchetype, CrowdSettings};
    use regia_core::math::Vec3;
    use regia_framework::crowd_promotion::{
        CrowdHandoff, CrowdPromotion, CrowdPromotionHooks, CrowdPromotionState,
    };

    use super::*;

    fn world(agents: usize, cap: usize) -> World {
        let sk = demo_humanoid(&DemoRig::default()).expect("rig");
        let clips = demo_locomotion(&sk, &DemoGait::standard());
        let mut crowd = CrowdAnimator::new(CrowdSettings {
            chunk: 0,
            ..CrowdSettings::default()
        });
        crowd.add_archetype(CrowdArchetype::new("plain", Arc::new(sk), clips).expect("archetype"));
        for i in 0..agents {
            crowd
                .add_agent(CrowdAgentDesc {
                    position: Vec3::new(i as f32, 0.0, 0.0),
                    ..CrowdAgentDesc::default()
                })
                .expect("agent");
        }
        crowd.step();
        let mut world = World::new();
        world.insert_resource(CrowdAnimation(crowd));
        world.insert_resource(CrowdPromotion {
            max_promoted: cap,
            ..CrowdPromotion::default()
        });
        world.init_resource::<CrowdPromotionState>();
        world
    }

    fn code(e: &RpcError) -> String {
        e.data
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }

    #[test]
    fn promote_demote_and_status_round_trip_with_codes() {
        let mut w = world(3, 1);
        let out = promote(&mut w, &json!({ "agent": 2 })).expect("promote");
        assert_eq!(out["agent"], 2);
        assert_eq!(out["promoted"], 1);
        let entity = out["entity"].as_u64().expect("entity");
        let s = status(&mut w, &json!({})).expect("status");
        assert_eq!(s["promoted"][0]["agent"], 2);
        assert_eq!(s["promoted"][0]["reason"], "agent");
        assert!(
            s["promoted"][0]["body"].is_null(),
            "no CharacterMovement, no body"
        );
        assert_eq!(s["max_promoted"], 1);
        let cap = promote(&mut w, &json!({ "agent": 0 })).expect_err("cap");
        assert_eq!(code(&cap), "crowd_cap_reached");
        assert!(cap.message.starts_with("[crowd_cap_reached]"));
        let again = promote(&mut w, &json!({ "agent": 2 })).expect_err("promoted");
        assert_eq!(code(&again), "crowd_already_promoted");
        let missing = promote(&mut w, &json!({ "agent": 9 })).expect_err("unknown");
        assert_eq!(code(&missing), "crowd_not_agent");
        let bad = promote(&mut w, &json!({ "agent": "x" })).expect_err("bad");
        assert_eq!(code(&bad), "bad_agent");
        let out = demote(&mut w, &json!({ "entity": entity })).expect("demote");
        assert_eq!(out["agent"], 2);
        let not = demote(&mut w, &json!({ "entity": entity })).expect_err("not promoted");
        assert_eq!(code(&not), "crowd_not_promoted");
        let bad = demote(&mut w, &json!({})).expect_err("bad");
        assert_eq!(code(&bad), "bad_entity");
        let s = status(&mut w, &json!({})).expect("status");
        assert_eq!(s["promotions"], 1);
        assert_eq!(s["demotions"], 1);
        assert_eq!(s["cap_refusals"], 1);
        let mut empty = World::new();
        let none = status(&mut empty, &json!({})).expect_err("not running");
        assert_eq!(code(&none), "crowd_not_running");
    }

    fn add_character(world: &mut World, entity: Entity, _handoff: &CrowdHandoff) {
        world
            .entity_mut(entity)
            .insert(regia_framework::character::CharacterMovement::default());
    }

    #[test]
    fn status_reports_the_character_body_and_demote_takes_it() {
        let mut w = world(1, 1);
        w.insert_resource(CrowdPromotionHooks {
            on_promote: Some(add_character),
            ..CrowdPromotionHooks::default()
        });
        let out = promote(&mut w, &json!({ "agent": 0 })).expect("promote");
        let entity = out["entity"].as_u64().expect("entity");
        let s = status(&mut w, &json!({})).expect("status");
        let body = s["promoted"][0]["body"].as_u64().expect("body id");
        assert_ne!(body, entity, "the body is its own entity");
        let out = demote(&mut w, &json!({ "entity": body })).expect("demote by body");
        assert_eq!(out["agent"], 0);
        let s = status(&mut w, &json!({})).expect("status");
        assert_eq!(s["demotions"], 1);
    }
}
