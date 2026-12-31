// SPDX-License-Identifier: MPL-2.0
//! `render.get_webvg` / `render.set_webvg` (`docs/specs/147-web-virtual-geometry.md` § 5.3, ADR-16978):
//! the switch of the web visibility path and its status. Off by default.
//!
//! Both read the [`WebvgPath`] resource. A world without one answers the off status with backend
//! `absent`, and `render.set_webvg` adds the resource. The codes of spec 147 § 5.3 (`webvg_limits`,
//! `webvg_arena_exhausted`, ...) are reported in the result's `codes`, not as call errors: a host
//! whose device is below the limits keeps drawing its existing path.

use regia_app::prelude::*;
use regia_render::visbuffer::webvg_web::{WebvgPath, WebvgStatus};
use serde_json::{Value, json};

use crate::protocol::RpcError;

fn status_json(status: &WebvgStatus) -> Value {
    json!({
        "enabled": status.enabled,
        "backend": status.backend.name(),
        "isolated": status.isolated,
        "arena_bytes": status.arena_bytes,
        "resident_pages": status.resident_pages,
        "limits_ok": status.limits_ok,
        "codes": status.codes,
    })
}

fn state(world: &World) -> Value {
    let status = world
        .get_resource::<WebvgPath>()
        .map_or_else(WebvgStatus::default, WebvgPath::status);
    status_json(&status)
}

/// `render.get_webvg`.
#[doc(hidden)]
pub fn get(world: &World) -> Result<Value, RpcError> {
    Ok(state(world))
}

/// `render.set_webvg { enabled }`.
#[doc(hidden)]
pub fn set(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let enabled = params
        .get("enabled")
        .and_then(Value::as_bool)
        .ok_or_else(|| RpcError::invalid_params("`enabled` (a boolean) is required"))?;
    let before = state(world);
    world
        .get_resource_or_insert_with(WebvgPath::default)
        .set_enabled(enabled);
    let after = state(world);
    Ok(json!({ "before": before, "after": after }))
}

#[cfg(test)]
mod tests {
    use regia_render::visbuffer::webvg_stream::{InMemoryRangeSource, WEBVG_CODE_LIMITS};
    use regia_render::visbuffer::webvg_web::{WebvgBackend, WebvgSession, check_webvg_limits};

    use super::*;

    fn core_limits_path() -> WebvgPath {
        let mut path = WebvgPath::new(WebvgBackend::Webgpu);
        path.set_limits(check_webvg_limits(&wgpu::Limits::defaults(), true));
        path
    }

    #[test]
    fn a_world_without_the_path_reports_off_and_absent() {
        let world = World::new();
        let status = get(&world).expect("status");
        assert_eq!(
            status,
            json!({
                "enabled": false,
                "backend": "absent",
                "isolated": false,
                "arena_bytes": 0,
                "resident_pages": 0,
                "limits_ok": false,
                "codes": [],
            })
        );
    }

    #[test]
    fn set_off_then_get_reports_off_and_no_resident_page() {
        let mut world = World::new();
        let mut path = core_limits_path();
        path.set_enabled(true);
        let pack = regia_render::visbuffer::canonical_webvg_pack_fixture();
        let mut session =
            WebvgSession::open(InMemoryRangeSource::partial_206(pack), false, 64).expect("open");
        session.request_first_view().expect("first view");
        for _ in 0..16 {
            if session.pending_pages() == 0 {
                break;
            }
            session.step().expect("decode turn");
        }
        assert_eq!(session.pending_pages(), 0);
        assert!(path.attach_pack(Box::new(session)));
        world.insert_resource(path);

        let on = get(&world).expect("status");
        assert_eq!(on["enabled"], json!(true));
        assert_eq!(on["backend"], json!("webgpu"));
        assert_eq!(on["limits_ok"], json!(true));
        assert_eq!(on["resident_pages"], json!(1));
        assert_eq!(on["arena_bytes"], json!(64 * 4096));

        let answer = set(&mut world, &json!({ "enabled": false })).expect("set");
        assert_eq!(answer["before"]["enabled"], json!(true));
        assert_eq!(answer["after"]["enabled"], json!(false));
        let off = get(&world).expect("status");
        assert_eq!(off["enabled"], json!(false));
        assert_eq!(off["resident_pages"], json!(0));
        assert_eq!(off["arena_bytes"], json!(0));
        assert_eq!(off["codes"], json!([]));
        assert_eq!(answer["after"], off);
    }

    #[test]
    fn on_without_a_web_device_reports_webvg_limits() {
        let mut world = World::new();
        let answer = set(&mut world, &json!({ "enabled": true })).expect("set");
        assert_eq!(answer["before"]["enabled"], json!(false));
        assert_eq!(answer["after"]["enabled"], json!(true));
        assert_eq!(answer["after"]["backend"], json!("absent"));
        assert_eq!(answer["after"]["limits_ok"], json!(false));
        assert_eq!(answer["after"]["codes"], json!([WEBVG_CODE_LIMITS]));
        assert_eq!(answer["after"]["resident_pages"], json!(0));
    }

    #[test]
    fn enabled_must_be_a_boolean() {
        let mut world = World::new();
        let error = set(&mut world, &json!({ "enabled": "yes" })).expect_err("type");
        assert_eq!(error.code, crate::protocol::INVALID_PARAMS);
        let error = set(&mut world, &json!({})).expect_err("missing");
        assert_eq!(error.code, crate::protocol::INVALID_PARAMS);
        assert!(world.get_resource::<WebvgPath>().is_none());
    }
}
