// SPDX-License-Identifier: MPL-2.0
//! A warm job settles a complete graph on the single admitted compiler.

use std::num::{NonZeroU64, NonZeroUsize};

use regia_render::{
    CompileBudget, FrameRenderer, GraphCode, GraphTarget, PipelineWarmQueue, RenderDevice, SurfaceGraph,
    WarmTier,
};

#[test]
fn serial_warm_can_wait_for_a_real_graph_and_report_its_compile_memory() {
    CompileBudget {
        max_workers: NonZeroUsize::new(1),
        scratch_bytes: NonZeroU64::new(256 << 20),
    }
    .install()
    .expect("first render call in this process");
    let queue = PipelineWarmQueue::new(4);
    let device = RenderDevice::shared_headless().expect("headless device");
    queue.set_engine_jobs(false);
    let (send, receive) = std::sync::mpsc::channel();
    queue.push(WarmTier::Map, "complete material", move |device| {
        let mut renderer = FrameRenderer::new();
        renderer.set_async_material_graphs(true);
        let graph = SurfaceGraph::from_code(&GraphCode::surface(
            "fn material_surface(in: regia::pbr::surface::SurfaceInput) -> regia::pbr::surface::Surface {
                return regia::pbr::surface::Surface(vec3<f32>(0.25, 0.75, 0.5), 0.6, 0.0, 1.0,
                    in.world_normal, 1.0, vec3<f32>(0.0), 0.0);
            }",
        ));
        let started = renderer
            .prewarm_material_graphs(device, &[&graph], &[GraphTarget::HDR])
            .map_err(|err| err.to_string())?;
        renderer.settle_material_graphs();
        send.send((started, renderer.material_graph_stats()))
            .expect("test receiver");
        Ok(())
    });
    queue.start(&device);
    let (started, graphs) = receive.recv().expect("graph result");
    queue.shutdown();
    let stats = queue.compile_budget();
    eprintln!("serial compile: {stats:?}, graph: {graphs:?}");
    assert_eq!(started, 1);
    assert_eq!(
        (
            graphs.ready,
            graphs.pending,
            graphs.failed,
            graphs.built_off_frame_path
        ),
        (1, 0, 0, 1)
    );
    assert_eq!(
        (stats.queue_workers, stats.graph_workers, stats.fork_helpers),
        (1, 1, 0)
    );
    assert_eq!(
        (
            stats.active_compiles,
            stats.peak_compiles,
            stats.reserved_scratch_bytes
        ),
        (0, 1, 0)
    );
    #[cfg(any(target_os = "linux", windows, target_os = "macos", target_os = "android"))]
    assert!(stats.peak_compile_rss_growth_bytes.is_some());
}
