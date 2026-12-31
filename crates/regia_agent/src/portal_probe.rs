// SPDX-License-Identifier: MPL-2.0
//! Test fixture: an eye inside a sealed tube (ADR-8413) and a shared draw that records the outdoor
//! portal list it holds at each prepare. Shared by the tests of every method that draws the
//! extracted frame offscreen (`seeing.frame_aov`, the reference trace's export, the render-out's
//! 16-bit render), which must hand
//! the shared draw the frame's list as the window frame does (ADR-10158, ADR-14135).

use std::sync::{Arc, Mutex, PoisonError};

use regia_app::prelude::*;
use regia_render::viscells::{OutdoorPortals, VisCellStats, VisCells, cull_unreachable_cells};

/// What the probe saw at each prepare: whether the list last handed over restricts the frame's
/// eye, and its frusta.
#[doc(hidden)]
pub type Seen = Arc<Mutex<Vec<(bool, usize)>>>;

/// A shared draw that draws nothing and records the outdoor portal list at each prepare.
struct Probe {
    portals: OutdoorPortals,
    seen: Seen,
}

impl regia_render::SharedPassDraw for Probe {
    fn prepare(
        &mut self,
        info: &regia_render::SharedFrameInfo,
        _upload: &mut regia_render::SharedUpload<'_>,
    ) {
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((self.portals.restricts(info.eye), self.portals.frusta().len()));
    }
    fn draw<'a>(&'a self, _pass: &mut wgpu::RenderPass<'a>, _kind: regia_render::SharedPass) {}
    fn set_outdoor_portals(&mut self, portals: Option<&OutdoorPortals>) {
        match portals {
            Some(portals) => self.portals.clone_from(portals),
            None => self.portals.clear(),
        }
    }
}

/// An app whose extracted frame has its eye in the middle of a 4 m wide, 3 m tall tube (cell 1)
/// along -Z from z 0 to z -20, looking at the sealed far end, with a triangle ahead to draw; its
/// render device, and a runtime renderer whose shared draw is the probe. The frame's portal walk
/// seals the view (restricted, no frusta), which the fixture asserts. `None` without an adapter.
#[doc(hidden)]
pub fn sealed_tube_app() -> Option<(App, Seen)> {
    let Ok(device) = crate::seeing::headless_render_device() else {
        eprintln!("skipping: no GPU adapter (lavapipe) available");
        return None;
    };
    let mut app = App::new();
    app.init_resource::<regia_render::ExtractedFrame>();
    app.init_resource::<VisCellStats>();
    app.insert_resource(regia_render::LodViewport {
        width: 64,
        height: 48,
    });
    app.insert_resource(
        VisCells::from_ron(
            "(cells: [
                (id: 1, bounds: [(center: (0.0, 1.5, -10.0), half_extents: (2.0, 1.5, 10.0))]),
             ],
             portals: [(a: 1, b: 0, quad: [(-1.0, 0.0, 0.0), (1.0, 0.0, 0.0), (1.0, 2.0, 0.0), (-1.0, 2.0, 0.0)])])",
        )
        .expect("valid cells"), // invariant: the RON is a fixed valid test fixture, not external input.
    );
    app.add_systems(PostUpdate, regia_scene::propagate::propagate_transforms);
    app.add_systems(
        Render,
        (regia_render::extract_frame, cull_unreachable_cells).chain(),
    );
    app.world_mut().spawn((
        regia_scene::Transform::from_translation(regia_core::math::Vec3::new(0.0, 1.0, -10.0)),
        regia_render::Camera::default(),
    ));
    let vertex =
        |p: [f32; 3], uv: [f32; 2]| regia_render::LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], uv);
    app.world_mut().spawn((
        regia_scene::Transform::from_translation(regia_core::math::Vec3::new(0.0, 1.0, -14.0)),
        regia_render::MeshRenderer::new(
            Arc::new(regia_render::CpuMesh {
                vertices: vec![
                    vertex([-0.5, 0.0, 0.0], [0.0, 0.0]),
                    vertex([0.5, 0.0, 0.0], [1.0, 0.0]),
                    vertex([0.0, 1.0, 0.0], [0.5, 1.0]),
                ],
                indices: vec![0, 1, 2],
            }),
            Arc::new(regia_render::CpuMaterial::default()),
        ),
    ));
    app.update();
    {
        let list = &app
            .world()
            .resource::<regia_render::ExtractedFrame>()
            .outdoor_portals;
        assert!(
            list.is_restricted() && list.frusta().is_empty(),
            "the frame's walk seals the view: restricted {}, {} frusta",
            list.is_restricted(),
            list.frusta().len()
        );
    }
    let seen = Seen::default();
    let mut runtime = regia_render::runtime::RuntimeRenderer::default();
    runtime.0.set_shared_draw(Some(Box::new(Probe {
        portals: OutdoorPortals::default(),
        seen: Arc::clone(&seen),
    })));
    app.insert_resource(runtime);
    app.insert_resource(device);
    Some((app, seen))
}

/// Asserts the probe was prepared and every prepare held the frame's sealed list.
#[doc(hidden)]
pub fn assert_sealed_list_held(seen: &Seen) {
    let seen = seen.lock().unwrap_or_else(PoisonError::into_inner).clone();
    assert!(!seen.is_empty(), "the draw prepared the shared draw");
    assert!(
        seen.iter().all(|entry| *entry == (true, 0)),
        "every prepare holds the frame's list (restricted, no frusta): {seen:?}"
    );
}
