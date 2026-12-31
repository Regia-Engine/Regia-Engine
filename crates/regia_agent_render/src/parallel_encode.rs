// SPDX-License-Identifier: MPL-2.0
//! `render.parallel_encode`, `render.set_parallel_encode`: the switch that records the shadow kinds
//! on their own command encoders on the compute pool, what the last frame did with it and what the
//! frame's recording cost (`book/agents/parallel-encode.md`, ADR-16074).

use regia_ecs::prelude::World;
use regia_render::{RenderSettings, RuntimeRenderer};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// `render.parallel_encode`: the profile's switch, the kinds the last frame recorded on the compute
/// pool, and the last frame's recording and submit times.
#[doc(hidden)]
pub fn parallel_encode(world: &mut World) -> Result<Value, RpcError> {
    let profile = world
        .get_resource::<RenderSettings>()
        .map(|settings| settings.profile.parallel_encode);
    let Some(renderer) = world.get_resource::<RuntimeRenderer>() else {
        return Err(RpcError::not_found(
            "no RuntimeRenderer resource in this app",
            "add regia_render::RenderPlugin",
        ));
    };
    let cpu = renderer.0.cpu_timings();
    let shadow = renderer.0.shadow_cpu_timings();
    Ok(json!({
        "profile": profile,
        "parallel_kinds": renderer.0.parallel_encode_kinds(),
        "min_casters": regia_render::PARALLEL_ENCODE_MIN_CASTERS,
        "encode_threads": renderer.0.encode_threads(),
        "last_frame_ms": {
            "encode": cpu.encode_ms,
            "submit": cpu.submit_ms,
            "shadow_kinds": shadow.encode_ms,
        },
    }))
}

/// `render.set_parallel_encode`: switches the active profile's `parallel_encode`. Returns the switch
/// before and after.
#[doc(hidden)]
pub fn set_parallel_encode(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let Some(on) = crate::params::opt_bool(params, "on")? else {
        return Err(RpcError::invalid_params("`on` must be a boolean"));
    };
    let Some(mut settings) = world.get_resource_mut::<RenderSettings>() else {
        return Err(RpcError::not_found(
            "no RenderSettings resource in this app",
            "add regia_render::RenderPlugin (a host driving FrameRenderer itself sets \
             FrameQuality::parallel_encode)",
        ));
    };
    let before = settings.profile.parallel_encode;
    if before != on {
        settings.profile.parallel_encode = on;
    }
    Ok(json!({
        "before": before,
        "after": on,
        "note": "applies from the next frame; the frames are the same either way. A preset change \
                 (render.set_profile) puts back the preset's value",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_switches_the_profile_and_refuses_a_bad_value() {
        let mut world = World::new();
        assert!(
            set_parallel_encode(&mut world, &json!({ "on": true })).is_err(),
            "no RenderSettings"
        );
        world.insert_resource(RenderSettings::default());
        let start = world.resource::<RenderSettings>().profile.parallel_encode;
        let reply = set_parallel_encode(&mut world, &json!({ "on": !start })).expect("switch");
        assert_eq!(reply["before"], start);
        assert_eq!(reply["after"], !start);
        assert_eq!(world.resource::<RenderSettings>().profile.parallel_encode, !start);
        for bad in [json!({}), json!({ "on": "yes" })] {
            assert!(set_parallel_encode(&mut world, &bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_report_needs_a_renderer() {
        let mut world = World::new();
        assert!(parallel_encode(&mut world).is_err());
    }
}
