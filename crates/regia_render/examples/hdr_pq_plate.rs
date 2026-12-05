// SPDX-License-Identifier: MPL-2.0
//! HDR10 window proof (S-19, ADR-10221): opens a window on one backend, plans an HDR10 swapchain
//! with the engine's planner, draws the PQ test plate through the display stage into the
//! swapchain texture, reads it back BEFORE present, decodes it to cd/m² and checks every patch
//! against the reference, then presents the plate for a number of frames (the owner's by-eye
//! check on an HDR monitor).
//!
//! ```text
//! cargo run -p regia_render --example hdr_pq_plate -- --backend dx12 [--frames 300] [--ignore-display]
//! cargo run -p regia_render --example hdr_pq_plate -- --backend vulkan
//! ```
//!
//! Prints the adapter, every (format, color space) pair the surface lists, what the OS reports
//! about the display (DXGI output on Windows, for DX12 and Vulkan alike), the swapchain plan
//! (or the fallback code), the configured swapchain and the plate table.
//! `--ignore-display` plans as if the display state were unknown, so DX12 configures PQ even with
//! Windows HDR off (the compositor tone-maps it; the read-back still measures the encoder).
//!
//! Exit codes: 0 the plate passes, 1 it fails or an error, 2 HDR10 not active (the reason is
//! printed: `not_offered`, `display_sdr`, `hdr_unsupported_on_backend`; the plate then runs on an
//! offscreen 10-bit texture instead, so the device's encoder is still measured).

use std::sync::Arc;

use regia_render::RenderDevice;
use regia_render::output::HdrOutput;
use regia_render::pq_plate::render_pq_plate;
use regia_render::swapchain::{DisplayHdrSummary, HdrFallback, SwapchainInfo, SwapchainRequest};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::window::{Window, WindowId};

struct Args {
    backend: wgpu::Backends,
    frames: u32,
    ignore_display: bool,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        backend: if cfg!(windows) {
            wgpu::Backends::DX12
        } else {
            wgpu::Backends::VULKAN
        },
        frames: 180,
        ignore_display: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--backend" => {
                args.backend = match it.next().as_deref() {
                    Some("dx12") => wgpu::Backends::DX12,
                    Some("vulkan") => wgpu::Backends::VULKAN,
                    Some("metal") => wgpu::Backends::METAL,
                    other => return Err(format!("--backend dx12|vulkan|metal, got {other:?}")),
                }
            }
            "--frames" => {
                args.frames = it.next().and_then(|v| v.parse().ok()).ok_or("--frames <count>")?;
            }
            "--ignore-display" => args.ignore_display = true,
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(args)
}

struct Live {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    device: RenderDevice,
    presented: u32,
}

struct App {
    args: Args,
    live: Option<Live>,
    exit_code: i32,
}

impl App {
    fn fail(&mut self, event_loop: &ActiveEventLoop, code: i32, message: &str) {
        println!("{message}");
        self.exit_code = code;
        event_loop.exit();
    }

    fn start(&mut self, event_loop: &ActiveEventLoop) -> Result<(), String> {
        let attrs = Window::default_attributes()
            .with_title("Regia HDR10 PQ plate")
            .with_inner_size(winit::dpi::PhysicalSize::new(1280u32, 720u32));
        let window = Arc::new(event_loop.create_window(attrs).map_err(|e| e.to_string())?);
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = self.args.backend;
        let instance = wgpu::Instance::new(descriptor);
        let surface = instance
            .create_surface(window.clone())
            .map_err(|e| format!("create_surface: {e}"))?;
        let device = RenderDevice::new(instance, Some(&surface)).map_err(|e| format!("device: {e}"))?;
        let info = device.adapter.get_info();
        println!(
            "adapter: {} ({:?}, driver {} {})",
            info.name, info.backend, info.driver, info.driver_info
        );
        let caps = surface.get_capabilities(&device.adapter);
        println!("surface formats (Auto-configurable): {:?}", caps.formats);
        for fc in &caps.format_capabilities {
            println!("surface pair: {:?} {:?}", fc.format, fc.color_spaces);
        }
        let raw = surface.display_hdr_info(&device.adapter);
        println!("os display report (before configure): {raw:?}");
        let display = DisplayHdrSummary::from_info(&raw);
        let planned_display = if self.args.ignore_display {
            DisplayHdrSummary {
                hdr_mode: None,
                ..display
            }
        } else {
            display
        };
        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        let request = SwapchainRequest {
            backend: info.backend,
            present: regia_render::output::PresentPolicy::Vsync,
            window_present: regia_platform::PresentMode::Vsync,
            hdr: HdrOutput::Hdr10,
            display_hdr: None,
        };
        let plan = SwapchainInfo::plan(&caps, request, planned_display, (w, h))
            .ok_or("the surface lists no format")?;
        println!("plan: {:?}", plan.plan);
        if !plan.plan.hdr_active {
            let code = plan.plan.hdr_fallback.map_or("none", HdrFallback::code);
            // The swapchain stays SDR; still measure this device's HDR10 encoder on an
            // offscreen 10-bit target so the log shows whether the encode itself is right.
            offscreen_plate(&device);
            return Err(format!("HDR10 not active: fallback {code}"));
        }
        let config = plan.plan.configuration(w, h);
        let scope = device.device.push_error_scope(wgpu::ErrorFilter::Validation);
        surface.configure(&device.device, &config);
        if let Some(err) = regia_core::tasks::block_on(scope.pop()) {
            return Err(format!(
                "configure {:?} {:?} failed: {err}",
                config.format, config.color_space
            ));
        }
        println!(
            "configured swapchain: {:?} {:?} {w}x{h} present {:?} usage {:?}",
            config.format, config.color_space, config.present_mode, config.usage
        );
        let after = surface.display_hdr_info(&device.adapter);
        println!("os display report (after configure): {after:?}");
        println!(
            "os output in HDR mode: {:?}",
            after.coarse.and_then(|c| c.high_dynamic_range)
        );
        self.live = Some(Live {
            window,
            surface,
            device,
            presented: 0,
        });
        Ok(())
    }

    /// Draws the plate into the next swapchain texture; the first frame reads it back and
    /// checks it before it is presented.
    fn frame(&mut self, event_loop: &ActiveEventLoop) {
        let Some(live) = self.live.as_mut() else {
            return;
        };
        let frame = match live.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(f) | wgpu::CurrentSurfaceTexture::Suboptimal(f) => f,
            other => {
                println!("acquire: {other:?}, retrying");
                live.window.request_redraw();
                return;
            }
        };
        match render_pq_plate(&live.device, &frame.texture) {
            Ok(report) if live.presented == 0 => {
                println!("plate read back from the swapchain texture before present:");
                print!("{}", report.table());
                if !report.passes() {
                    self.exit_code = 1;
                }
            }
            Ok(_) => {}
            Err(e) => {
                live.device.queue.present(frame);
                self.fail(event_loop, 1, &format!("plate: {e}"));
                return;
            }
        }
        live.device.queue.present(frame);
        live.presented += 1;
        if live.presented >= self.args.frames {
            println!("presented {} HDR10 frames", live.presented);
            event_loop.exit();
        } else {
            live.window.request_redraw();
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.live.is_some() {
            return;
        }
        if let Err(e) = self.start(event_loop) {
            let code = if e.starts_with("HDR10 not active") { 2 } else { 1 };
            self.fail(event_loop, code, &e);
            return;
        }
        if let Some(live) = &self.live {
            live.window.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::RedrawRequested => self.frame(event_loop),
            _ => {}
        }
    }
}

/// Runs the plate on an offscreen `Rgb10a2Unorm` texture (no swapchain) and prints the table.
fn offscreen_plate(device: &RenderDevice) {
    let (w, h) = regia_render::pq_plate::pq_plate_size();
    let target = device.device.create_texture(&wgpu::TextureDescriptor {
        label: Some("pq plate offscreen"),
        size: wgpu::Extent3d {
            width: w,
            height: h,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: regia_render::pq_plate::PQ_PLATE_FORMAT,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    });
    match render_pq_plate(device, &target) {
        Ok(report) => {
            println!("plate on an offscreen Rgb10a2Unorm texture (the swapchain is SDR):");
            print!("{}", report.table());
        }
        Err(e) => println!("offscreen plate: {e}"),
    }
}

/// Prints wgpu's own warnings (for example why its DXGI display query found no output), so the
/// proof log shows them.
struct StdoutLog;

impl log::Log for StdoutLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Warn && metadata.target().starts_with("wgpu")
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            println!("[{} {}] {}", record.level(), record.target(), record.args());
        }
    }

    fn flush(&self) {}
}

static LOGGER: StdoutLog = StdoutLog;

fn main() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1);
        }
    };
    let event_loop = match EventLoop::new() {
        Ok(l) => l,
        Err(e) => {
            eprintln!("event loop: {e}");
            std::process::exit(1);
        }
    };
    let mut app = App {
        args,
        live: None,
        exit_code: 0,
    };
    if let Err(e) = event_loop.run_app(&mut app) {
        eprintln!("event loop: {e}");
        std::process::exit(1);
    }
    std::process::exit(app.exit_code);
}
