// SPDX-License-Identifier: MPL-2.0
//! `render.upload_stats` (`book/agents/upload-stats.md`, ADR-16490): the renderer's cumulative
//! mesh, material and texture upload bytes and CPU time
//! ([`regia_render::FrameRenderer::upload_stats`]).
//!
//! The counters only grow; a caller takes two reads and subtracts them to see what one frame,
//! one spawn or one `prepare_materials` call uploaded. Reading them never waits on the GPU.

use regia_app::prelude::*;
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// `render.upload_stats`: the counters of the app's [`regia_render::RuntimeRenderer`].
#[doc(hidden)]
pub fn upload_stats(world: &mut World) -> Result<Value, RpcError> {
    let renderer = world
        .get_resource::<regia_render::RuntimeRenderer>()
        .ok_or_else(|| {
            RpcError::not_found(
                "no RuntimeRenderer resource in this app",
                "add regia_render::RenderPlugin (a host driving FrameRenderer itself reads \
                 FrameRenderer::upload_stats)",
            )
        })?;
    Ok(stats_json(&renderer.0.upload_stats()))
}

/// The JSON shape of a [`regia_render::RendererUploadStats`].
fn stats_json(stats: &regia_render::RendererUploadStats) -> Value {
    json!({
        "mesh_uploads": stats.mesh_uploads,
        "mesh_bytes": stats.mesh_bytes,
        "mesh_upload_cpu_ms": stats.mesh_upload_cpu_ms(),
        "material_uploads": stats.material_uploads,
        "material_bytes": stats.material_bytes,
        "material_upload_cpu_ms": stats.material_upload_cpu_ms(),
        "texture_bytes": stats.texture_bytes,
        "texture_upload_cpu_ms": stats.texture_upload_cpu_ms(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_stats_reads_zeros_from_a_fresh_renderer_and_needs_one() {
        let mut world = World::new();
        let err = upload_stats(&mut world).expect_err("no renderer");
        assert_eq!(err.code, crate::protocol::NOT_FOUND);
        world.insert_resource(regia_render::RuntimeRenderer::default());
        let v = upload_stats(&mut world).expect("upload stats");
        for key in [
            "mesh_uploads",
            "mesh_bytes",
            "material_uploads",
            "material_bytes",
            "texture_bytes",
        ] {
            assert_eq!(v[key], json!(0), "{key}");
        }
        for key in [
            "mesh_upload_cpu_ms",
            "material_upload_cpu_ms",
            "texture_upload_cpu_ms",
        ] {
            assert_eq!(v[key].as_f64(), Some(0.0), "{key}");
        }
    }
}
