// SPDX-License-Identifier: MPL-2.0
//! Hook snapshots and the still-image tile stitch (ADR-8378).
//!
//! A tiled screenshot builds a fresh [`FrameRenderer`] on a worker and feeds it copies of the
//! hooks the live renderer is drawing. The live renderer is not moved or locked. A hook that
//! cannot provide a copy refuses the capture before any tile is drawn.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use super::FrameRenderer;
use crate::{ForwardResult, FrameScene, RenderDevice, RenderError, SharedPassDraw};

/// Why a tiled capture refused to start (ADR-8378).
///
/// Every active hook that returned no snapshot is named. The capture does not draw a partial
/// set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureHookRefusal {
    /// Hook names, in draw order. A repeated name gains `_2`, `_3`, and so on.
    pub missing: Vec<String>,
}

impl CaptureHookRefusal {
    /// Agent error reason (`screenshot_hook_snapshot`).
    #[must_use]
    pub fn code(&self) -> &'static str {
        "screenshot_hook_snapshot"
    }

    /// Sentence for a toast and an agent error. Names every entry of [`Self::missing`].
    #[must_use]
    pub fn message(&self) -> String {
        format!(
            "screenshot capture refused: these hooks have no capture snapshot: {}",
            self.missing.join(", ")
        )
    }
}

impl std::fmt::Display for CaptureHookRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message())
    }
}

/// Owned hook copies a screenshot worker installs on a fresh renderer (ADR-8378).
///
/// Empty means the live renderer had no active hook. The worker does not read the live
/// renderer again.
#[derive(Default)]
pub struct CaptureHookSet {
    /// The shared draw, when the live renderer had one.
    pub shared: Option<Box<dyn SharedPassDraw + Send + Sync>>,
    /// Active translucent layers, in draw order. Inactive layers are omitted.
    pub layers: Vec<Arc<dyn crate::TranslucentLayer>>,
    /// Registered frame passes, in registration order.
    pub passes: Vec<Box<dyn crate::FramePass>>,
}

impl std::fmt::Debug for CaptureHookSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CaptureHookSet")
            .field("shared", &self.shared.is_some())
            .field("layers", &self.layers.len())
            .field("passes", &self.passes.len())
            .finish()
    }
}

/// Handshake for a test that draws on the live renderer while a stitch waits (ADR-8378).
///
/// [`FrameRenderer::render_stitched_windows`] stores `started` and then waits until `release`
/// before the first tile. Production captures pass no gate.
#[derive(Debug, Clone)]
pub struct CaptureGate {
    /// Set once the worker is inside the stitch and has not submitted a tile yet.
    pub started: Arc<AtomicBool>,
    /// The test sets this after it has drawn its live frames.
    pub release: Arc<AtomicBool>,
}

fn unique_name(used: &mut HashSet<String>, name: &str) -> String {
    if used.insert(name.to_string()) {
        return name.to_string();
    }
    let mut n = 2u32;
    loop {
        let candidate = format!("{name}_{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n = n.saturating_add(1);
        if n == 0 {
            return format!("{name}_overflow");
        }
    }
}

impl FrameRenderer {
    /// Copies every active hook, or names each one that has no snapshot (ADR-8378).
    ///
    /// Active means the installed shared draw, each translucent layer whose `is_active` is
    /// true, and every registered frame pass. Inactive layers are not required and are not
    /// copied. The live hooks stay installed.
    ///
    /// # Errors
    ///
    /// [`CaptureHookRefusal`] when any active hook returns no snapshot. The error lists every
    /// such hook; no partial set is returned.
    pub fn capture_hook_snapshots(&self) -> Result<CaptureHookSet, CaptureHookRefusal> {
        let mut used = HashSet::new();
        let mut missing = Vec::new();
        let shared = if let Some(draw) = self.shared_draw.as_ref() {
            let name = unique_name(&mut used, draw.capture_name());
            match draw.capture_snapshot() {
                Some(copy) => Some(copy),
                None => {
                    missing.push(name);
                    None
                }
            }
        } else {
            None
        };
        let mut layers = Vec::new();
        for layer in &self.translucent {
            if !layer.is_active() {
                continue;
            }
            let name = unique_name(&mut used, layer.capture_name());
            match layer.capture_snapshot() {
                Some(copy) => layers.push(copy),
                None => missing.push(name),
            }
        }
        let mut passes = Vec::new();
        for snap in self.extension_passes.capture_snapshots() {
            match snap {
                Ok(pass) => {
                    let _ = unique_name(&mut used, pass.name());
                    passes.push(pass);
                }
                Err(name) => missing.push(unique_name(&mut used, &name)),
            }
        }
        if missing.is_empty() {
            Ok(CaptureHookSet {
                shared,
                layers,
                passes,
            })
        } else {
            Err(CaptureHookRefusal { missing })
        }
    }

    /// Installs `set` on this renderer: shared draw, translucent layers, then each pass.
    ///
    /// A pass that cannot register is removed along with the passes this call already added.
    /// The shared draw and the layers stay. Callers use a fresh renderer, so a failed install
    /// is discarded with it.
    ///
    /// # Errors
    ///
    /// [`crate::PassRegisterError`] from [`Self::register_pass`].
    pub fn install_capture_hooks(&mut self, set: CaptureHookSet) -> Result<(), crate::PassRegisterError> {
        self.set_shared_draw(set.shared);
        self.set_translucent_layers(set.layers);
        let mut installed: Vec<String> = Vec::new();
        for pass in set.passes {
            let name = pass.name().to_string();
            if let Err(err) = self.register_pass(pass) {
                for added in installed.iter().rev() {
                    let _ = self.remove_pass(added.as_str());
                }
                return Err(err);
            }
            installed.push(name);
        }
        Ok(())
    }

    /// Renders `rects` of `scene` with [`Self::render_camera_window`] and stitches them into
    /// one tightly packed RGBA8 image of `scene.width` by `scene.height` (ADR-8378).
    ///
    /// `progress` becomes the number of tiles finished. `cancel` checked before the first tile
    /// and between tiles returns without drawing the remaining tiles and without advancing
    /// `progress` for the tile that did not start. `gate` waits before any tile so a test can
    /// draw on another renderer first.
    ///
    /// # Errors
    ///
    /// [`RenderError::Readback`] when the capture is cancelled or a tile is rejected, otherwise
    /// the errors of [`Self::render_camera_window`].
    #[tracing::instrument(skip_all)]
    pub fn render_stitched_windows(
        &mut self,
        device: &RenderDevice,
        scene: &FrameScene<'_>,
        rects: &[[u32; 4]],
        progress: &AtomicU32,
        cancel: &AtomicBool,
        gate: Option<&CaptureGate>,
    ) -> Result<ForwardResult, RenderError> {
        if cancel.load(Ordering::Acquire) {
            return Err(RenderError::Readback("screenshot capture cancelled".into()));
        }
        if let Some(gate) = gate {
            gate.started.store(true, Ordering::Release);
            while !gate.release.load(Ordering::Acquire) {
                if cancel.load(Ordering::Acquire) {
                    return Err(RenderError::Readback("screenshot capture cancelled".into()));
                }
                std::hint::spin_loop();
            }
        }
        let width = scene.width;
        let height = scene.height;
        let bytes = (width as usize)
            .checked_mul(height as usize)
            .and_then(|pixels| pixels.checked_mul(4))
            .ok_or_else(|| RenderError::Readback("screenshot is too large".into()))?;
        let mut pixels = vec![0u8; bytes];
        for rect in rects {
            if cancel.load(Ordering::Acquire) {
                return Err(RenderError::Readback("screenshot capture cancelled".into()));
            }
            let tile = self.render_camera_window(device, scene, *rect)?;
            let [x, y, w, h] = *rect;
            for row in 0..h as usize {
                let to = ((y as usize + row) * width as usize + x as usize) * 4;
                let from = row * w as usize * 4;
                let n = w as usize * 4;
                if to.checked_add(n).is_some_and(|end| end <= pixels.len())
                    && from.checked_add(n).is_some_and(|end| end <= tile.pixels.len())
                {
                    pixels[to..to + n].copy_from_slice(&tile.pixels[from..from + n]);
                }
            }
            progress.fetch_add(1, Ordering::Release);
        }
        Ok(ForwardResult {
            width,
            height,
            pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use super::*;
    use crate::{
        DirectionalLightUniform, FramePass, FramePassContext, FrameQuality, GraphSlot, LabMaterial, LabMesh,
        LabScene, LabVertex, RenderDevice, SharedFrameInfo, SharedPass, SharedUpload, TranslucentLayer,
    };

    struct BareDraw {
        name: &'static str,
    }

    impl SharedPassDraw for BareDraw {
        fn capture_name(&self) -> &str {
            self.name
        }
        fn prepare(&mut self, _info: &SharedFrameInfo, _upload: &mut SharedUpload<'_>) {}
        fn draw<'a>(&'a self, _pass: &mut wgpu::RenderPass<'a>, _kind: SharedPass) {}
    }

    struct BareLayer {
        name: &'static str,
        active: bool,
        snap: bool,
    }

    impl TranslucentLayer for BareLayer {
        fn capture_name(&self) -> &str {
            self.name
        }
        fn is_active(&self) -> bool {
            self.active
        }
        fn capture_snapshot(&self) -> Option<Arc<dyn TranslucentLayer>> {
            self.snap.then(|| {
                Arc::new(BareLayer {
                    name: self.name,
                    active: self.active,
                    snap: true,
                }) as Arc<dyn TranslucentLayer>
            })
        }
        fn simulate(
            &self,
            _depth: &wgpu::TextureView,
            _camera: &crate::LayerCamera,
            _encoder: &mut wgpu::CommandEncoder,
        ) {
        }
        fn draw(&self, _pass: &mut wgpu::RenderPass<'_>, _format: wgpu::TextureFormat) {}
    }

    struct BarePass {
        name: &'static str,
        snap: bool,
    }

    impl FramePass for BarePass {
        fn name(&self) -> &str {
            self.name
        }
        fn slot(&self) -> GraphSlot {
            GraphSlot::Overlay
        }
        fn capture_snapshot(&self) -> Option<Box<dyn FramePass>> {
            self.snap.then(|| {
                Box::new(BarePass {
                    name: self.name,
                    snap: true,
                }) as Box<dyn FramePass>
            })
        }
        fn record(&mut self, _ctx: &mut FramePassContext<'_>) -> Result<(), String> {
            Ok(())
        }
    }

    fn lab_scene() -> crate::FrameScene<'static> {
        // Held for the process: the scene borrows the mesh lists.
        use std::sync::OnceLock;
        static SCENE: OnceLock<LabScene> = OnceLock::new();
        let lab = SCENE.get_or_init(|| {
            let quad = |z: f32, half: f32, material: usize| LabMesh {
                vertices: [
                    [-half, -half, z],
                    [half, -half, z],
                    [half, half, z],
                    [-half, half, z],
                ]
                .into_iter()
                .map(|p| LabVertex::from_pos_normal_uv(p, [0.0, 0.0, 1.0], [0.0, 0.0]))
                .collect(),
                indices: vec![0, 1, 2, 0, 2, 3],
                material,
                ..LabMesh::unskinned()
            };
            LabScene {
                width: 128,
                height: 96,
                eye: [0.0; 3],
                target: [0.0, 0.0, -1.0],
                fov_y: 1.0,
                near: 0.1,
                far: 100.0,
                depth_prepass: true,
                directional_shadows: true,
                ibl: false,
                exposure_ev: 12.0,
                ambient_lux: 4000.0,
                double_sided: true,
                post: Some(crate::PostSettings {
                    enabled: true,
                    exposure_ev: 12.0,
                    auto_exposure: true,
                    bloom: true,
                    fxaa: true,
                    taa: true,
                    vignette: 0.8,
                    film_grain: 0.3,
                    ..crate::PostSettings::default()
                }),
                directional: DirectionalLightUniform::new([0.2, -0.4, -1.0], [1.0; 3], 20000.0),
                local_lights: vec![],
                materials: vec![
                    LabMaterial {
                        base_color: [0.2, 0.7, 0.3, 1.0],
                        ..Default::default()
                    },
                    LabMaterial {
                        base_color: [0.8, 0.2, 0.1, 1.0],
                        ..Default::default()
                    },
                ],
                meshes: vec![quad(-8.0, 6.0, 0), quad(-2.0, 0.35, 1)],
            }
        });
        lab.as_frame_scene_with_quality(FrameQuality::LAB)
    }

    #[test]
    fn capture_refuses_every_hook_that_has_no_snapshot_and_keeps_an_inactive_layer() {
        let mut renderer = FrameRenderer::new();
        renderer.set_shared_draw(Some(Box::new(BareDraw { name: "hook" })));
        renderer.set_translucent_layers(vec![
            Arc::new(BareLayer {
                name: "asleep",
                active: false,
                snap: false,
            }),
            Arc::new(BareLayer {
                name: "hook",
                active: true,
                snap: false,
            }),
        ]);
        renderer
            .register_pass(Box::new(BarePass {
                name: "hook",
                snap: false,
            }))
            .expect("register");
        let err = renderer.capture_hook_snapshots().expect_err("refused");
        assert_eq!(err.code(), "screenshot_hook_snapshot");
        assert_eq!(
            err.missing,
            vec!["hook".to_string(), "hook_2".to_string(), "hook_3".to_string()]
        );
        assert!(err.message().contains("hook_3"));
        assert!(!err.message().contains("asleep"));
        assert!(renderer.has_shared_draw(), "the live draw stays installed");
    }

    #[test]
    fn a_snapshot_installs_on_a_fresh_renderer() {
        let mut live = FrameRenderer::new();
        live.set_shared_draw(Some(Box::new(BareDraw { name: "ground" })));
        // The default snapshot is none; replace with a copying draw via a layer and a pass
        // that do copy, plus a draw that copies.
        struct CopyDraw;
        impl SharedPassDraw for CopyDraw {
            fn capture_name(&self) -> &str {
                "ground"
            }
            fn capture_snapshot(&self) -> Option<Box<dyn SharedPassDraw + Send + Sync>> {
                Some(Box::new(CopyDraw))
            }
            fn prepare(&mut self, _info: &SharedFrameInfo, _upload: &mut SharedUpload<'_>) {}
            fn draw<'a>(&'a self, _pass: &mut wgpu::RenderPass<'a>, _kind: SharedPass) {}
        }
        live.set_shared_draw(Some(Box::new(CopyDraw)));
        live.set_translucent_layers(vec![Arc::new(BareLayer {
            name: "drops",
            active: true,
            snap: true,
        })]);
        live.register_pass(Box::new(BarePass {
            name: "snap_pass",
            snap: true,
        }))
        .expect("register");
        let set = live.capture_hook_snapshots().expect("snapshots");
        let mut worker = FrameRenderer::new();
        worker.install_capture_hooks(set).expect("install");
        assert!(worker.has_shared_draw());
        assert_eq!(worker.translucent_layers().len(), 1);
        assert_eq!(worker.registered_passes(), vec!["snap_pass".to_string()]);
        assert!(live.has_shared_draw(), "the live draw was not moved");
    }

    #[test]
    fn lens_effects_on_a_runtime_renderer_have_a_snapshot() {
        let mut renderer = FrameRenderer::new();
        assert!(renderer.enable_lens_effects());
        let set = renderer.capture_hook_snapshots().expect("lens snapshots");
        assert!(set.passes.iter().any(|pass| pass.name() == "lens_effects"));
    }

    #[test]
    fn cancel_before_the_first_tile_draws_nothing() {
        let device = RenderDevice::shared_headless().expect("lavapipe");
        let scene = lab_scene();
        let mut renderer = FrameRenderer::new();
        let progress = AtomicU32::new(0);
        let cancel = AtomicBool::new(true);
        let err = renderer
            .render_stitched_windows(
                &device,
                &scene,
                &[[0, 0, 64, 48], [64, 0, 64, 48], [0, 48, 64, 48], [64, 48, 64, 48]],
                &progress,
                &cancel,
                None,
            )
            .expect_err("cancelled");
        let RenderError::Readback(message) = err else {
            panic!("readback");
        };
        assert!(message.contains("cancelled"), "{message}");
        assert_eq!(progress.load(Ordering::Acquire), 0);
    }

    #[test]
    fn stitched_tiles_match_one_camera_window() {
        let device = RenderDevice::shared_headless().expect("lavapipe");
        let scene = lab_scene();
        let mut renderer = FrameRenderer::new();
        let full = renderer
            .render_camera_window(&device, &scene, [0, 0, 128, 96])
            .expect("full");
        let progress = AtomicU32::new(0);
        let cancel = AtomicBool::new(false);
        let stitched = renderer
            .render_stitched_windows(
                &device,
                &scene,
                &[[0, 0, 64, 48], [64, 0, 64, 48], [0, 48, 64, 48], [64, 48, 64, 48]],
                &progress,
                &cancel,
                None,
            )
            .expect("stitch");
        assert_eq!(progress.load(Ordering::Acquire), 4);
        assert_eq!((stitched.width, stitched.height), (128, 96));
        let (mut interior_sum, mut interior_n, mut seam_max) = (0u64, 0u64, 0u8);
        for y in 0..96usize {
            for x in 0..128usize {
                for c in 0..3 {
                    let at = (y * 128 + x) * 4 + c;
                    let diff = full.pixels[at].abs_diff(stitched.pixels[at]);
                    if (62..=65).contains(&x) || (46..=49).contains(&y) {
                        seam_max = seam_max.max(diff);
                    } else {
                        interior_sum += u64::from(diff);
                        interior_n += 1;
                    }
                }
            }
        }
        let mean = interior_sum as f64 / interior_n as f64;
        assert!(mean <= 0.5, "interior {mean}");
        assert!(seam_max <= 3, "seam {seam_max}");
    }

    struct CountingDraw {
        frames: Arc<AtomicU64>,
    }

    impl SharedPassDraw for CountingDraw {
        fn capture_name(&self) -> &str {
            "counter"
        }
        fn capture_snapshot(&self) -> Option<Box<dyn SharedPassDraw + Send + Sync>> {
            Some(Box::new(CountingDraw {
                frames: Arc::new(AtomicU64::new(0)),
            }))
        }
        fn prepare(&mut self, _info: &SharedFrameInfo, _upload: &mut SharedUpload<'_>) {
            self.frames.fetch_add(1, Ordering::AcqRel);
        }
        fn draw<'a>(&'a self, _pass: &mut wgpu::RenderPass<'a>, _kind: SharedPass) {}
    }

    #[test]
    fn the_live_renderer_draws_while_a_capture_is_in_progress() {
        let device = RenderDevice::shared_headless().expect("lavapipe");
        let live_frames = Arc::new(AtomicU64::new(0));
        let mut full = FrameRenderer::new();
        full.set_shared_draw(Some(Box::new(CountingDraw {
            frames: Arc::new(AtomicU64::new(0)),
        })));
        let reference = full
            .render_camera_window(&device, &lab_scene(), [0, 0, 128, 96])
            .expect("reference");
        let mut live = FrameRenderer::new();
        live.set_shared_draw(Some(Box::new(CountingDraw {
            frames: Arc::clone(&live_frames),
        })));
        let hooks = live.capture_hook_snapshots().expect("snapshot");
        let started = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let gate = CaptureGate {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        };
        let progress = Arc::new(AtomicU32::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let progress_worker = Arc::clone(&progress);
        let cancel_worker = Arc::clone(&cancel);
        let device_worker = device.clone();
        let worker = std::thread::spawn(move || {
            let mut renderer = FrameRenderer::new();
            renderer.install_capture_hooks(hooks).expect("install");
            renderer.render_stitched_windows(
                &device_worker,
                &lab_scene(),
                &[[0, 0, 64, 48], [64, 0, 64, 48], [0, 48, 64, 48], [64, 48, 64, 48]],
                &progress_worker,
                &cancel_worker,
                Some(&gate),
            )
        });
        while !started.load(Ordering::Acquire) {
            std::hint::spin_loop();
            std::thread::yield_now();
        }
        let scene = lab_scene();
        for _ in 0..4 {
            live.render_offscreen(&device, &scene).expect("live frame");
        }
        assert_eq!(live_frames.load(Ordering::Acquire), 4);
        release.store(true, Ordering::Release);
        let stitched = worker.join().expect("worker").expect("stitch");
        assert_eq!(
            live_frames.load(Ordering::Acquire),
            4,
            "the worker does not share the counter"
        );
        assert_eq!(progress.load(Ordering::Acquire), 4);
        let mut interior_sum = 0u64;
        let mut interior_n = 0u64;
        let mut seam_max = 0u8;
        for y in 0..96usize {
            for x in 0..128usize {
                for c in 0..3 {
                    let at = (y * 128 + x) * 4 + c;
                    let diff = reference.pixels[at].abs_diff(stitched.pixels[at]);
                    if (62..=65).contains(&x) || (46..=49).contains(&y) {
                        seam_max = seam_max.max(diff);
                    } else {
                        interior_sum += u64::from(diff);
                        interior_n += 1;
                    }
                }
            }
        }
        let mean = interior_sum as f64 / interior_n as f64;
        assert!(mean <= 0.5, "interior {mean}");
        assert!(seam_max <= 3, "seam {seam_max}");
    }
}
