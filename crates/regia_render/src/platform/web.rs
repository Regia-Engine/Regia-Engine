// SPDX-License-Identifier: MPL-2.0
//! Browser renderer services (ADR-11302): native process/driver facilities are unavailable.

/// Browsers have no native thread-priority API.
pub(crate) fn lower_current_thread_priority() -> bool {
    false
}

/// Not available here: the boot timeline counts from the renderer plugin's build instead.
pub(crate) fn process_age() -> Option<std::time::Duration> {
    None
}

/// Not registered here (`false`): no exit hook on this platform yet.
pub(crate) fn at_exit(_hook: extern "C" fn()) -> bool {
    false
}

/// Whether the renderer keeps its first Vulkan instance until the process ends (ADR-5794):
/// `false` here: no driver reload failure has been measured on this platform.
pub(crate) fn keeps_vulkan_drivers_loaded() -> bool {
    false
}

/// No Metal device on this platform (ADR-5860): the allocator report is the only GPU figure.
pub(crate) fn device_allocated_bytes(_device: &wgpu::Device) -> Option<u64> {
    None
}

/// Not macOS: no `SystemVersion.plist` (ADR-8896).
pub(crate) fn macos_system_version_plist() -> Option<String> {
    None
}

/// Browser WebGPU and WebGL2; never ask a browser instance to open native drivers.
pub(crate) fn browser_backends() -> wgpu::Backends {
    crate::backend_policy::instance_backends_for_os("web")
}

use regia_app::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::HtmlCanvasElement;

/// The requested browser graphics API.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WebBackend {
    /// Prefer WebGPU, then try WebGL2; replace a context-bound canvas before retrying.
    #[default]
    Auto,
    /// Require WebGPU.
    Webgpu,
    /// Require WebGL2.
    Webgl2,
}

/// A refused browser surface operation.
#[derive(Debug, thiserror::Error)]
#[error("{code}: {message}")]
pub struct WebSurfaceError {
    /// Stable diagnostic code.
    pub code: &'static str,
    /// Human-readable detail.
    pub message: String,
}

fn failure(code: &'static str, message: impl std::fmt::Display) -> WebSurfaceError {
    WebSurfaceError {
        code,
        message: message.to_string(),
    }
}

struct AttemptError {
    error: WebSurfaceError,
    bound_canvas: bool,
}

/// Browser-owned clear surface. Insert with `World::insert_non_send` before running the app.
/// It deliberately cannot be sent to a worker, even in a future atomic wasm build.
pub struct WebClearSurface {
    canvas: HtmlCanvasElement,
    _instance: wgpu::Instance,
    device: wgpu::Device,
    queue: wgpu::Queue,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    backend: &'static str,
    started: regia_core::clock::Instant,
}

/// Evidence from actual clear presentations. Unknown/unperformed operations are not counted.
#[derive(Resource, Debug, Clone, Default)]
pub struct WebSurfaceStats {
    /// Selected backend (`webgpu` or `webgl2`), absent before the first frame.
    pub backend: Option<&'static str>,
    /// Successfully presented frames.
    pub frames: u64,
    /// Temporarily unavailable frames after presentation started, or with a refused surface.
    pub skipped: u64,
    /// Frames that ran before the first present while the canvas had no layout size yet. winit's
    /// web backend reports a zero size until its first ResizeObserver callback, so the first
    /// frames can run without anything to present; once a frame has presented, a zero size counts
    /// as [`Self::skipped`] instead.
    pub awaiting_layout: u64,
    /// Last refused frame, if any.
    pub error: Option<String>,
    /// CPU milliseconds from async creation start to the first successful present submission.
    pub first_present_ms: Option<f64>,
}

impl WebClearSurface {
    /// Requests a browser device without blocking the event loop. An auto retry may replace
    /// `canvas` in its parent; call [`Self::canvas`] and attach input only after this resolves.
    pub async fn new(canvas: HtmlCanvasElement, backend: WebBackend) -> Result<Self, WebSurfaceError> {
        let started = regia_core::clock::Instant::now();
        let created = match backend {
            WebBackend::Webgl2 => Self::attempt(canvas, false).await.map_err(|e| e.error),
            WebBackend::Webgpu => Self::attempt(canvas, true).await.map_err(|e| e.error),
            WebBackend::Auto => match Self::attempt(canvas.clone(), true).await {
                Ok(surface) => Ok(surface),
                Err(webgpu) => {
                    let canvas = if webgpu.bound_canvas {
                        fresh_canvas(&canvas)?
                    } else {
                        canvas
                    };
                    Self::attempt(canvas, false).await.map_err(|webgl| {
                        failure(
                            "web_backend_unavailable",
                            format!("WebGPU: {}; WebGL2: {}", webgpu.error, webgl.error),
                        )
                    })
                }
            },
        };
        created.map(|mut surface| {
            surface.started = started;
            surface
        })
    }

    async fn attempt(canvas: HtmlCanvasElement, webgpu: bool) -> Result<Self, AttemptError> {
        let refused = |message: String, bound_canvas| AttemptError {
            error: failure("web_backend_unavailable", message),
            bound_canvas,
        };
        if webgpu && !wgpu::util::is_browser_webgpu_supported().await {
            return Err(refused("no WebGPU adapter".into(), false));
        }
        let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
        descriptor.backends = if webgpu {
            wgpu::Backends::BROWSER_WEBGPU
        } else {
            wgpu::Backends::GL
        };
        let instance = wgpu::Instance::new(descriptor);
        let early_surface = if webgpu {
            None
        } else {
            Some(
                instance
                    .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
                    .map_err(|e| refused(e.to_string(), true))?,
            )
        };
        let adapter = instance
            .request_adapter(&wgpu::RequestAdapterOptions {
                power_preference: wgpu::PowerPreference::LowPower,
                force_fallback_adapter: false,
                compatible_surface: early_surface.as_ref(),
                apply_limit_buckets: false,
            })
            .await
            .map_err(|e| refused(e.to_string(), !webgpu))?;
        let (device, queue) = adapter
            .request_device(&wgpu::DeviceDescriptor {
                label: Some("regia browser clear"),
                required_limits: wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits()),
                ..Default::default()
            })
            .await
            .map_err(|e| refused(e.to_string(), !webgpu))?;
        let surface = match early_surface {
            Some(surface) => surface,
            None => instance
                .create_surface(wgpu::SurfaceTarget::Canvas(canvas.clone()))
                .map_err(|e| refused(e.to_string(), true))?,
        };
        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|format| format.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| refused("no surface format".into(), true))?;
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            width: canvas.width().max(1),
            height: canvas.height().max(1),
            present_mode: wgpu::PresentMode::Fifo,
            desired_maximum_frame_latency: 2,
            alpha_mode: caps
                .alpha_modes
                .first()
                .copied()
                .unwrap_or(wgpu::CompositeAlphaMode::Auto),
            view_formats: Vec::new(),
            color_space: wgpu::SurfaceColorSpace::default(),
        };
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        surface.configure(&device, &config);
        if let Some(error) = validation.pop().await {
            return Err(refused(error.to_string(), true));
        }
        Ok(Self {
            canvas,
            _instance: instance,
            device,
            queue,
            surface,
            config,
            backend: if webgpu { "webgpu" } else { "webgl2" },
            started: regia_core::clock::Instant::now(),
        })
    }

    /// The final canvas, including any replacement made during backend fallback.
    #[must_use]
    pub fn canvas(&self) -> HtmlCanvasElement {
        self.canvas.clone()
    }

    fn paint(&mut self, size: (u32, u32), color: [f64; 4]) -> Result<bool, WebSurfaceError> {
        let _span = tracing::trace_span!("web_clear_surface").entered();
        if size.0 == 0 || size.1 == 0 {
            return Ok(false);
        }
        if size.0 > self.device.limits().max_texture_dimension_2d
            || size.1 > self.device.limits().max_texture_dimension_2d
        {
            return Err(failure(
                "web_frame_failed",
                "canvas exceeds device texture limits",
            ));
        }
        if color.iter().any(|component| !component.is_finite()) {
            return Err(failure("web_frame_failed", "clear color is not finite"));
        }
        if size != (self.config.width, self.config.height) {
            self.config.width = size.0;
            self.config.height = size.1;
            self.surface.configure(&self.device, &self.config);
        }
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame) | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => {
                frame
            }
            wgpu::CurrentSurfaceTexture::Timeout | wgpu::CurrentSurfaceTexture::Occluded => return Ok(false),
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                self.surface.configure(&self.device, &self.config);
                return Ok(false);
            }
            wgpu::CurrentSurfaceTexture::Validation => {
                return Err(failure("web_frame_failed", "surface refused the frame"));
            }
        };
        // WebGPU canvas formats may be unorm only. Apply the existing IEC sRGB transfer then;
        // an sRGB attachment performs it in hardware. Alpha remains linear in both cases.
        let encoded = if self.config.format.is_srgb() {
            color
        } else {
            regia_core::math::Color::new(color[0] as f32, color[1] as f32, color[2] as f32, color[3] as f32)
                .to_srgb()
                .map(f64::from)
        };
        let view = frame.texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("regia browser clear"),
            });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("regia browser clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: encoded[0],
                            g: encoded[1],
                            b: encoded[2],
                            a: encoded[3],
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
        regia_platform::note_gpu_submit();
        self.queue.submit([encoder.finish()]);
        self.queue.present(frame);
        Ok(true)
    }
}

fn fresh_canvas(canvas: &HtmlCanvasElement) -> Result<HtmlCanvasElement, WebSurfaceError> {
    let fresh: HtmlCanvasElement = canvas
        .clone_node_with_deep(false)
        .map_err(|e| failure("web_canvas_replace_failed", format!("{e:?}")))?
        .dyn_into()
        .map_err(|_| failure("web_canvas_replace_failed", "clone is not a canvas"))?;
    if let Some(parent) = canvas.parent_node() {
        parent
            .replace_child(&fresh, canvas)
            .map_err(|e| failure("web_canvas_replace_failed", format!("{e:?}")))?;
    }
    Ok(fresh)
}

/// Installs the browser clear pass using the normal platform window and [`crate::ClearColor`].
/// The host must insert a non-send [`WebClearSurface`] before the first frame.
pub struct WebClearPlugin;

impl Plugin for WebClearPlugin {
    fn build(&self, app: &mut App) {
        app.init_resource::<crate::ClearColor>()
            .init_resource::<WebSurfaceStats>()
            .add_systems(Render, clear_frame);
    }
}

fn clear_frame(
    surface: Option<NonSendMut<WebClearSurface>>,
    windows: Query<&regia_platform::Window, With<regia_platform::PrimaryWindow>>,
    clear: Res<crate::ClearColor>,
    mut stats: ResMut<WebSurfaceStats>,
) {
    if regia_platform::gpu_suspended() {
        return;
    }
    let Some(mut surface) = surface else {
        stats.error = Some("web_surface_missing".into());
        return;
    };
    let Some(window) = windows.iter().next() else {
        return;
    };
    stats.backend = Some(surface.backend);
    if stats.frames == 0 && (window.physical_size.0 == 0 || window.physical_size.1 == 0) {
        stats.awaiting_layout += 1;
        return;
    }
    match surface.paint(window.physical_size, clear.0) {
        Ok(true) => {
            stats.frames += 1;
            if stats.first_present_ms.is_none() {
                stats.first_present_ms = Some(surface.started.elapsed().as_secs_f64() * 1000.0);
            }
        }
        Ok(false) => stats.skipped += 1,
        Err(error) => stats.error = Some(error.to_string()),
    }
}
