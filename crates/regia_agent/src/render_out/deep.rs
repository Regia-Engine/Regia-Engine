// SPDX-License-Identifier: MPL-2.0
//! The render-out's 16-bit offscreen render (`bit_depth: 16`, ADR-1404): the extracted frame
//! drawn into the job's own `Rgba16Float` target ([`regia_render::DeepTarget`]) and read back as
//! 16-bit sRGB codes. The same checks and scene setup as the 8-bit offscreen capture
//! (`crate::seeing::offscreen_pixels`), without window overlays or UI layers.

use regia_app::prelude::*;
use regia_render::DeepTarget;
use regia_render::runtime::{ExtractedFrame, RuntimeRenderer};

use crate::protocol::{self, RpcError};

fn nothing_to_render() -> RpcError {
    RpcError::new(
        protocol::UNSUPPORTED,
        "F0011",
        "nothing to capture offscreen",
        "spawn a Camera, and a MeshRenderer or a Terrain; offscreen capture renders the extracted frame",
    )
}

/// Renders the extracted frame at `width`×`height` into `target` (created, or re-created at a new
/// size) and returns its RGBA16 codes.
pub(crate) fn offscreen_pixels_deep(
    world: &mut World,
    width: u32,
    height: u32,
    target: &mut Option<DeepTarget>,
) -> Result<Vec<u16>, RpcError> {
    if world.get_resource::<regia_render::RenderDevice>().is_none() {
        if let Some(disabled) = world.get_resource::<crate::seeing::GpuDisabled>() {
            return Err(disabled.error());
        }
        let device = crate::seeing::headless_render_device().map_err(|e| {
            RpcError::new(
                protocol::UNSUPPORTED,
                "F0011",
                format!("no GPU for offscreen capture: {e}"),
                "install lavapipe (Vulkan software) or a GPU driver",
            )
        })?;
        world.insert_resource(device);
    }
    if world.get_resource::<RuntimeRenderer>().is_none() {
        return Err(RpcError::new(
            protocol::UNSUPPORTED,
            "F0011",
            "no RuntimeRenderer",
            "add regia_render::RenderPlugin { headless: true }",
        ));
    }
    world.resource_scope(|world, mut runtime: Mut<RuntimeRenderer>| {
        let device = world.resource::<regia_render::RenderDevice>();
        let extracted = world
            .get_resource::<ExtractedFrame>()
            .filter(|frame| frame.is_renderable_by(&runtime.0))
            .ok_or_else(nothing_to_render)?;
        let view_index = extracted
            .window_views()
            .first()
            .map(|(index, _)| *index)
            .unwrap_or(0);
        // Every side table the window frame hands over (ADR-14799), the outdoor portals among them:
        // a 16-bit render from inside a sealed tube culls the outdoor draw as the window frame does.
        regia_render::runtime::sync_view_tables(
            &mut runtime.0,
            extracted,
            regia_render::runtime::ViewTables {
                overrides: world.get_resource::<regia_render::ExtractedRenderOverrides>(),
                scalar_overlays: world.get_resource::<regia_render::ExtractedScalarOverlays>(),
                shading: world.get_resource::<regia_render::ExtractedMaterialShading>(),
                skinning: world.get_resource::<regia_render::ExtractedSkinning>(),
            },
        );
        let scene = extracted.frame_scene(view_index, width, height);
        let deep = match target.take() {
            Some(existing) if existing.fits(scene.width, scene.height) => existing,
            _ => DeepTarget::new(device, scene.width, scene.height),
        };
        runtime.0.set_next_view_up(extracted.view_up(view_index));
        let frame = runtime.0.render_offscreen_deep(device, &scene, &deep);
        *target = Some(deep);
        frame
            .map(|frame| frame.rgba16)
            .map_err(|e| RpcError::internal(format!("offscreen render failed: {e}")))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_deep_render_out_hands_the_shared_draw_the_outdoor_portals() {
        let Some((mut app, seen)) = crate::portal_probe::sealed_tube_app() else {
            return;
        };
        let mut target = None;
        let codes = offscreen_pixels_deep(app.world_mut(), 64, 48, &mut target).expect("deep render");
        assert_eq!(codes.len(), 64 * 48 * 4, "one RGBA16 code set per pixel");
        crate::portal_probe::assert_sealed_list_held(&seen);
    }
}
