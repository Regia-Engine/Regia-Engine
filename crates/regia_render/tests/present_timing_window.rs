// SPDX-License-Identifier: MPL-2.0
//! Present timing in a real window (ADR-14604): presents a cleared swapchain image a number of
//! times through `present_with_timing` and checks the stamps `PresentTimes::take` returns.
//!
//! Ignored by default because it opens a window. On lavapipe under a virtual X display the stamps
//! must be CPU stamps:
//!
//! ```text
//! VK_ICD_FILENAMES=/usr/share/vulkan/icd.d/lvp_icd.json xvfb-run -a \
//!     cargo test -p regia_render --test present_timing_window -- --ignored --nocapture
//! ```
//!
//! On a driver with `VK_GOOGLE_display_timing` or `VK_KHR_present_wait` (Linux or Android, Vulkan),
//! set `REGIA_EXPECT_PRESENT_SOURCE=vulkan` to require driver stamps instead.

#[test]
#[ignore = "opens a window"]
fn presents_in_a_window_are_stamped() {
    window::run();
}

#[cfg(not(any(target_os = "linux", windows)))]
mod window {
    /// The test needs a winit event loop off the main thread (Linux and Windows only).
    pub fn run() {
        println!("present_timing_window: skipped (Linux and Windows only)");
    }
}

#[cfg(any(target_os = "linux", windows))]
mod window {
    use std::sync::Arc;
    use std::time::Instant;

    use regia_render::{
        PresentTimeSource, PresentTimes, RenderDevice, create_window_instance, instance_backends,
        present_with_timing,
    };
    use winit::application::ApplicationHandler;
    use winit::dpi::PhysicalSize;
    use winit::event::WindowEvent;
    use winit::event_loop::{ActiveEventLoop, EventLoop};
    use winit::platform::run_on_demand::EventLoopExtRunOnDemand;
    use winit::window::{Window, WindowId};

    /// Presents made: enough for a driver to report the early ones several frames later.
    const PRESENTS: u64 = 90;

    /// Opens the window once.
    struct Setup {
        window: Option<Arc<Window>>,
        error: Option<String>,
    }

    impl ApplicationHandler for Setup {
        fn resumed(&mut self, event_loop: &ActiveEventLoop) {
            if self.window.is_none() {
                let attributes = Window::default_attributes()
                    .with_title("Regia present timing")
                    .with_inner_size(PhysicalSize::new(320, 240))
                    .with_resizable(false);
                match event_loop.create_window(attributes) {
                    Ok(window) => self.window = Some(Arc::new(window)),
                    Err(err) => self.error = Some(err.to_string()),
                }
            }
            event_loop.exit();
        }

        fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
    }

    fn event_loop() -> EventLoop<()> {
        let mut builder = EventLoop::builder();
        #[cfg(target_os = "linux")]
        {
            use winit::platform::wayland::EventLoopBuilderExtWayland;
            EventLoopBuilderExtWayland::with_any_thread(&mut builder, true);
        }
        #[cfg(windows)]
        {
            use winit::platform::windows::EventLoopBuilderExtWindows;
            builder.with_any_thread(true);
        }
        match builder.build() {
            Ok(event_loop) => event_loop,
            Err(err) => panic!("no event loop (no display? run under xvfb-run -a): {err}"),
        }
    }

    /// The source the stamps must carry: `REGIA_EXPECT_PRESENT_SOURCE=vulkan`, else CPU.
    fn expected_source() -> PresentTimeSource {
        match std::env::var("REGIA_EXPECT_PRESENT_SOURCE")
            .as_deref()
            .map(str::trim)
        {
            Ok("vulkan") => PresentTimeSource::Vulkan,
            _ => PresentTimeSource::Cpu,
        }
    }

    pub fn run() {
        let mut event_loop = event_loop();
        let mut setup = Setup {
            window: None,
            error: None,
        };
        if let Err(err) = event_loop.run_app_on_demand(&mut setup) {
            panic!("event loop: {err}");
        }
        let window = match (setup.window, setup.error) {
            (Some(window), _) => window,
            (None, error) => panic!("no window: {}", error.unwrap_or_default()),
        };
        let mut descriptor =
            wgpu::InstanceDescriptor::new_with_display_handle(Box::new(event_loop.owned_display_handle()));
        descriptor.backends = instance_backends();
        descriptor.flags = wgpu::InstanceFlags::from_build_config().with_env();
        let instance = create_window_instance(descriptor);
        let surface = match instance.create_surface(Arc::clone(&window)) {
            Ok(surface) => surface,
            Err(err) => panic!("no surface: {err}"),
        };
        let device = match RenderDevice::new(instance, Some(&surface)) {
            Ok(device) => device,
            Err(err) => panic!("no device for the window: {err}"),
        };
        let size = window.inner_size();
        let Some(mut config) = surface.get_default_config(&device.adapter, size.width, size.height) else {
            panic!("the adapter cannot present to this window");
        };
        config.present_mode = wgpu::PresentMode::Fifo;
        surface.configure(&device.device, &config);
        let info = device.adapter.get_info();
        let display_timing = device
            .device
            .features()
            .contains(wgpu::Features::VULKAN_GOOGLE_DISPLAY_TIMING);
        println!(
            "present timing on {} ({:?}, driver {} {}), display timing feature {display_timing}",
            info.name, info.backend, info.driver, info.driver_info
        );

        let mut times = PresentTimes::default();
        let start = Instant::now();
        for frame in 0..PRESENTS {
            let texture = match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(texture)
                | wgpu::CurrentSurfaceTexture::Suboptimal(texture) => texture,
                other => panic!("frame {frame}: no swapchain image: {other:?}"),
            };
            let view = texture
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder = device
                .device
                .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                    label: Some("present timing"),
                });
            {
                let shade = (frame % 32) as f64 / 32.0;
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("present timing clear"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: shade,
                                g: 0.2,
                                b: 0.3,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            }
            device.queue.submit([encoder.finish()]);
            present_with_timing(&mut times, &device, &surface, frame, texture);
        }
        let end = Instant::now();
        let stamps = times.take();
        let sources: Vec<&str> = stamps.iter().map(|s| s.source.as_str()).collect();
        println!(
            "{} presents, {} stamps (unreported {}, out of order {}, overflowed {}), source {:?}, driver timing {}, refresh period {:?} ({:?}), mean interval {:?}",
            times.presents(),
            stamps.len(),
            times.unreported(),
            times.out_of_order(),
            times.overflowed(),
            times.source(),
            times.driver_timing_active(),
            times.refresh_period(),
            times.refresh_period_source(),
            times.mean_interval(),
        );

        assert_eq!(times.presents(), PRESENTS);
        assert!(!stamps.is_empty(), "no stamps after {PRESENTS} presents");
        let expected = expected_source();
        assert!(
            stamps.iter().all(|s| s.source == expected),
            "every stamp should be {expected:?}: {sources:?}"
        );
        for pair in stamps.windows(2) {
            assert!(pair[0].at <= pair[1].at, "stamps go backwards: {pair:?}");
            assert!(pair[0].frame < pair[1].frame, "frames out of order: {pair:?}");
        }
        assert_eq!(times.out_of_order(), 0);
        match expected {
            PresentTimeSource::Cpu => {
                assert_eq!(stamps.len() as u64, PRESENTS, "one CPU stamp per present");
                assert!(stamps.iter().all(|s| s.at >= start && s.at <= end));
            }
            _ => {
                assert!(times.driver_timing_active(), "driver timing turned itself off");
                assert!(stamps.iter().all(|s| s.at <= Instant::now()));
            }
        }
        assert!(times.take().is_empty(), "take drains");
    }
}
