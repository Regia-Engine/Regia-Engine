// SPDX-License-Identifier: MPL-2.0
//! `input.devices`: which OS device backends the app's `regia_input::InputPlugin` opened
//! (ADR-16463, book `agents/input.md`). A plugin built with `InputPlugin::without_devices` reports
//! `devices: false` and backend `none`.

use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::protocol::{RpcError, UNSUPPORTED};

/// `input.devices`: `{ devices, gamepad_backend, spacemouse }` from
/// `regia_input::InputDeviceStatus`.
#[doc(hidden)]
pub fn status(world: &mut World) -> Result<Value, RpcError> {
    let status = world
        .get_resource::<regia_input::InputDeviceStatus>()
        .copied()
        .ok_or_else(|| {
            RpcError::new(
                UNSUPPORTED,
                "F0013",
                "no InputPlugin in this app",
                "add regia_input::InputPlugin to the app",
            )
        })?;
    Ok(json!({
        "devices": status.devices,
        "gamepad_backend": status.gamepad_backend.as_str(),
        "spacemouse": status.spacemouse,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_input::{GamepadBackendState, InputDeviceStatus};

    #[test]
    fn reports_the_status_resource() {
        let mut world = World::new();
        assert!(status(&mut world).is_err());
        world.insert_resource(InputDeviceStatus {
            devices: false,
            gamepad_backend: GamepadBackendState::None,
            spacemouse: false,
        });
        assert_eq!(
            status(&mut world).ok(),
            Some(json!({ "devices": false, "gamepad_backend": "none", "spacemouse": false }))
        );
    }
}
