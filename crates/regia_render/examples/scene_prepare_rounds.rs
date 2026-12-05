// SPDX-License-Identifier: MPL-2.0
//! Measures prepares of a resident canonical frame whose material instance changes during each
//! round. Pass a pipeline-cache directory to compare cold and warm launches. Set `RUST_LOG`
//! to `regia_render=info` to include span-close timings in the output. An optional graph count
//! after the cache directory queues that many distinct surface graphs during the initial warm.

use std::{error::Error, sync::Arc, time::Duration};

use regia_render::{
    GameFrameWarm, PipelineWarmQueue, RenderDevice, RuntimeRenderer, SCENE_PREPARE_MAX_ROUNDS,
    SceneReadiness, WarmTier, frame_path_counters, pipeline_warm::canonical_frame,
};

fn measure(
    device: &RenderDevice,
    late_mesh: bool,
    graphs: usize,
) -> Result<regia_render::SceneReadyStatus, Box<dyn Error>> {
    let mut runtime = RuntimeRenderer::default().0;
    let mut warm = GameFrameWarm::default();
    let mut readiness = SceneReadiness::default();
    let mut frame = canonical_frame();
    let level_graphs: Vec<_> = (0..graphs)
        .map(|i| {
            let graph = regia_render::GraphCode::surface(format!(
                    "fn material_surface(in: regia::pbr::surface::SurfaceInput) -> regia::pbr::surface::Surface {{
                     return regia::pbr::surface::Surface(vec3<f32>({:.6}, 0.8, 0.8), 1.0, 0.0, 1.0,
                     in.world_normal, 1.0, vec3<f32>(0.0), 0.0); }}",
                    (i + 1) as f32 / graphs as f32
            ));
            Arc::new(regia_render::SurfaceGraph::from_code(&graph))
        })
        .collect();
    if let Some(first) = level_graphs.first() {
        Arc::make_mut(&mut frame.meshes[0].material).surface_graph = Some(first.clone());
        runtime.set_level_material_graphs(level_graphs);
    }
    let queue = PipelineWarmQueue::new(1);
    queue.start(device);
    for name in ["initial", "resident"] {
        readiness.prepare(name);
        for _ in 0..=SCENE_PREPARE_MAX_ROUNDS {
            let tick = warm.host_tick(
                &queue,
                &mut runtime,
                &frame,
                (wgpu::TextureFormat::Rgba8Unorm, true, (64, 48)),
                device,
                Some(&mut readiness),
            );
            if tick.draw {
                let before = frame_path_counters();
                let scene = frame.frame_scene(frame.window_views()[0].0, 64, 48);
                runtime.render_offscreen(device, &scene)?;
                let pipelines = frame_path_counters().since(before).pipelines;
                let edge = warm.host_presented(tick, pipelines, Some(&mut readiness));
                let ready = edge.ok_or("scene drew before the prepare reached its present edge")?;
                println!(
                    "{name}: {ready:?}, worker_ms={:.3}, graphs={:?}",
                    readiness.status().ms,
                    runtime.material_graph_stats()
                );
                break;
            }
            if name == "resident" {
                if !late_mesh {
                    frame.meshes[0].material = Arc::new((*frame.meshes[0].material).clone());
                } else if frame.meshes.len() == 1 {
                    // A distinct mesh arriving during the empty round must still upload.
                    let mut extra = frame.meshes[0].clone();
                    let mut vertices = extra.mesh.vertices.clone();
                    vertices[0].position[0] += 0.25;
                    extra.mesh = Arc::new(regia_render::CpuMesh {
                        vertices,
                        indices: extra.mesh.indices.clone(),
                    });
                    frame.meshes.push(extra);
                }
            }
            queue.try_wait_tier(WarmTier::Map, Duration::from_secs(600))?;
        }
        if !readiness.is_ready() {
            return Err("prepare exceeded its round cap".into());
        }
    }
    queue.shutdown();
    Ok(readiness.status().clone())
}

fn main() -> Result<(), Box<dyn Error>> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_span_events(tracing_subscriber::fmt::format::FmtSpan::CLOSE)
        .with_writer(std::io::stderr)
        .try_init();
    regia_render::pipeline_cache::set_directory(std::env::args_os().nth(1).map(Into::into));
    let device = RenderDevice::headless()?;
    println!("adapter: {:?}", device.adapter.get_info());
    let graphs = std::env::args()
        .nth(2)
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(0);
    measure(&device, false, graphs)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_resident_scene_settles_after_the_first_empty_round() {
        let device = super::RenderDevice::shared_headless().expect("render device");
        let ready = super::measure(&device, false, 0).expect("resident fixture");
        assert_eq!((ready.pipelines, ready.meshes, ready.uploaded_mb), (0, 0, 0.0));
        assert_eq!(ready.warms, 1, "a resident scene needs one empty warm round");
        assert_eq!(ready.complete, Some(true));
    }

    #[test]
    fn a_new_mesh_after_an_empty_round_still_warms_before_drawing() {
        let device = super::RenderDevice::shared_headless().expect("render device");
        let ready = super::measure(&device, true, 0).expect("late mesh fixture");
        assert_eq!(ready.meshes, 1);
        assert_eq!(ready.warms, 2);
        assert_eq!(ready.complete, Some(true));
    }
}
