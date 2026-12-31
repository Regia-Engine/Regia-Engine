// SPDX-License-Identifier: MPL-2.0
//! `regia-editor` binary entry point (M10: the full editor shell).
//!
//! Owns the window (winit + wgpu + egui), the **edit world** (an `App` with the agent protocol
//! server and the editor's resources) and — with `--game <crate>` — a [`HotReloadHost`] whose
//! status shows in the toolbar (the M3 slice; the play-in-editor worlds arrive with `specs/19`
//! § 4 in M11). Agent `seeing.screenshot` requests are served from this window's present.

use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};

use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, ElementState, KeyEvent, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, NamedKey};
use winit::window::{Window, WindowId};

use regia_app::prelude::*;
use regia_editor::command::UndoStack;
use regia_editor::pie::{PieRequests, PieSession, PlayMode};
use regia_editor::play_window::{PlayWindow, PlayWindowEvent, PlayWindowGeometry, PlayWindowPlatform};
use regia_editor::shell::EditorShell;
use regia_editor::viewport::ViewportSettings;
use regia_editor::window_visibility::{HiddenFrame, HiddenNeeds, HiddenPacer, WindowVisibility};
use regia_editor::{HotReloadConfig, HotReloadHost, agent_ext};

mod det_pin_order;

/// Editor state: the shell, the edit world's app, the hot-reload host and the PIE session.
struct AppState {
    shell: EditorShell,
    app: App,
    frame_count: u64,
    exit_after: Option<u64>,
    host: Option<HotReloadHost>,
    /// The play-in-editor session (`None` while stopped). The session owns the play world app
    /// (`App` is not `Send`, so it lives here, not in a resource — see `regia_editor::pie`).
    pie: Option<PieSession>,
    /// The window entity the agent protocol addresses screenshots to.
    window_marker: Entity,
    /// Set when the shell decided the app should exit (checked in `about_to_wait`, which
    /// owns the event loop).
    exit_requested: bool,
    restart_normally: bool,
    /// The GPU device loss that ended the session (`regia_editor::gpu_recovery`).
    device_lost: Option<regia_editor::gpu_recovery::LossEvent>,
}

/// Wgpu rendering resources.
struct WgpuResources {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    egui_renderer: egui_wgpu::Renderer,
    /// The stand-in target frames draw into while the OS refuses the surface as occluded (ADR-7335),
    /// kept while its size and format match.
    stand_in: Option<wgpu::Texture>,
}

impl WgpuResources {
    /// The stand-in target at the surface's configured size and format (created or reused).
    fn stand_in_target(&mut self) -> wgpu::Texture {
        let (width, height) = (self.config.width.max(1), self.config.height.max(1));
        if let Some(texture) = &self.stand_in
            && texture.width() == width
            && texture.height() == height
            && texture.format() == self.config.format
        {
            return texture.clone();
        }
        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("editor occluded stand-in"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: self.config.format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        self.stand_in = Some(texture.clone());
        texture
    }
}

/// Updates `config` to `(width, height)` when both dimensions are non-zero and differ from the
/// current swapchain size, returning whether the surface must be reconfigured (ADR-13681).
fn sync_surface_size(config: &mut wgpu::SurfaceConfiguration, width: u32, height: u32) -> bool {
    if width == 0 || height == 0 || (config.width == width && config.height == height) {
        return false;
    }
    config.width = width;
    config.height = height;
    true
}

/// Whether a refused acquire still draws the frame, into the stand-in target: the OS reports the
/// window occluded (a locked console, a sleeping display) or gave no texture in time. The UI, the
/// viewport panes and agent screenshots keep working; nothing is presented (ADR-7335). Before, the
/// whole frame was skipped and `seeing.screenshot` waited until it timed out (F0006).
fn draws_into_stand_in(acquired: &wgpu::CurrentSurfaceTexture) -> bool {
    matches!(
        acquired,
        wgpu::CurrentSurfaceTexture::Occluded | wgpu::CurrentSurfaceTexture::Timeout
    )
}

/// How long the editor keeps drawing at full rate after the last input or agent request when the
/// viewport is not realtime: temporal anti-aliasing and the lighting history converge over these
/// frames, then the editor idles at the 1 Hz keep-alive (ADR-10809).
const SETTLE: std::time::Duration = std::time::Duration::from_secs(1);

/// Whether a window event is user input that changes what the editor shows: it draws a frame and
/// starts the settle window ([`SETTLE`]). A redraw, an occlusion or a window move is not: a redraw
/// counted as input would keep the editor drawing forever.
fn is_user_input(event: &WindowEvent) -> bool {
    matches!(
        event,
        WindowEvent::KeyboardInput { .. }
            | WindowEvent::ModifiersChanged(_)
            | WindowEvent::Ime(_)
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::CursorEntered { .. }
            | WindowEvent::CursorLeft { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::Touch(_)
            | WindowEvent::TouchpadPressure { .. }
            | WindowEvent::PinchGesture { .. }
            | WindowEvent::PanGesture { .. }
            | WindowEvent::RotationGesture { .. }
            | WindowEvent::DoubleTapGesture { .. }
            | WindowEvent::DroppedFile(_)
            | WindowEvent::HoveredFile(_)
            | WindowEvent::HoveredFileCancelled
            | WindowEvent::Resized(_)
            | WindowEvent::ScaleFactorChanged { .. }
            | WindowEvent::Focused(_)
    )
}

/// Why a proxy event woke the event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wake {
    /// A SpaceMouse sample or hot-plug, a native menu pick, or an agent request: draw a frame now
    /// and open the settle window ([`SETTLE`]).
    Input,
    /// An egui repaint request came while the loop slept toward a later wake (another thread's
    /// `request_repaint`, such as a finished asset preview): `about_to_wait` plans again and draws
    /// when the request is due. No settle window (ADR-10865).
    Egui,
}

/// The egui repaint requests and the wait the event loop committed to (ADR-10809, ADR-10865).
#[derive(Debug, Default)]
struct EguiWakeState {
    /// The earliest `now + delay` of every request since the last main pass began, `None` when
    /// nothing asked. Polling `Context::has_requested_repaint` instead drew at once for a request
    /// with a delay (a tooltip or a caret blink asks for a frame in half a second), so an untouched
    /// editor drew about three frames a second instead of idling.
    next: Option<std::time::Instant>,
    /// The wake time `about_to_wait` committed to while the loop sleeps; `None` while a pass runs
    /// or once a request already woke the loop.
    sleeping_until: Option<std::time::Instant>,
}

/// The shared [`EguiWakeState`]: egui's repaint callback writes it from any thread.
type EguiWake = std::sync::Arc<std::sync::Mutex<EguiWakeState>>;

fn lock_wake(wake: &std::sync::Mutex<EguiWakeState>) -> std::sync::MutexGuard<'_, EguiWakeState> {
    wake.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Records an egui repaint request due at `at` (keeps the earliest). `true` when the loop sleeps
/// toward a later wake and must be woken now ([`Wake::Egui`]); a request made while a pass runs,
/// or after the loop was already woken, is read by the next `about_to_wait` instead.
fn note_repaint_request(wake: &std::sync::Mutex<EguiWakeState>, at: std::time::Instant) -> bool {
    let mut state = lock_wake(wake);
    state.next = Some(state.next.map_or(at, |earlier| earlier.min(at)));
    if state.sleeping_until.is_some_and(|until| at < until) {
        state.sleeping_until = None;
        return true;
    }
    false
}

/// The recorded egui wake time.
#[cfg(test)]
fn egui_wake_at(wake: &std::sync::Mutex<EguiWakeState>) -> Option<std::time::Instant> {
    lock_wake(wake).next
}

/// A main pass begins: its own requests (and egui's follow-up frame) record the next wake, and
/// the loop is awake until it commits its next wait.
fn begin_egui_pass(wake: &std::sync::Mutex<EguiWakeState>) {
    let mut state = lock_wake(wake);
    state.next = None;
    state.sleeping_until = None;
}

/// Reads the egui wake and commits the loop's next wait under one lock, so a request made between
/// the two is never lost: the earliest of `keep_alive` and an egui request after `now`. Returns
/// the egui wake (to decide whether a frame is due now) and the wait.
fn commit_egui_wait(
    wake: &std::sync::Mutex<EguiWakeState>,
    now: std::time::Instant,
    keep_alive: std::time::Instant,
) -> (Option<std::time::Instant>, std::time::Instant) {
    let mut state = lock_wake(wake);
    let egui_wake = state.next;
    let wait = egui_wake
        .filter(|at| *at > now)
        .map_or(keep_alive, |at| at.min(keep_alive));
    state.sleeping_until = Some(wait);
    (egui_wake, wait)
}

/// Whether the settle window that started at the last input is still open at `now`.
fn settling(until: Option<std::time::Instant>, now: std::time::Instant) -> bool {
    until.is_some_and(|until| now < until)
}

/// Whether `about_to_wait` asks for a redraw. A realtime viewport or a playing session redraws at full
/// rate, but not while the surface is occluded: macOS answers redraws of an occluded window at once,
/// so that would spin. Egui repaint requests and the 1 Hz keep-alive draw either way.
fn editor_redraw_due(
    occluded: bool,
    full_rate: bool,
    egui_repaint: bool,
    since_last: std::time::Duration,
) -> bool {
    (full_rate && !occluded) || egui_repaint || since_last >= std::time::Duration::from_secs(1)
}

/// The main window is hidden: egui requests from other threads do not wake the loop.
fn ignore_egui_wakes(wake: &std::sync::Mutex<EguiWakeState>) {
    lock_wake(wake).sleeping_until = None;
}

/// Whether a window event proves the window is on screen (`WindowVisibility::in_use`).
fn shows_window(event: &WindowEvent) -> bool {
    matches!(
        event,
        WindowEvent::CursorEntered { .. }
            | WindowEvent::CursorMoved { .. }
            | WindowEvent::MouseInput { .. }
            | WindowEvent::MouseWheel { .. }
            | WindowEvent::Touch(_)
            | WindowEvent::Focused(true)
    )
}

/// Feeds one window event into the window's visibility.
fn note_visibility(visibility: &mut WindowVisibility, event: &WindowEvent) {
    match event {
        WindowEvent::Occluded(occluded) => visibility.occlusion_event(*occluded),
        WindowEvent::Resized(size) => visibility.resized(size.width, size.height),
        WindowEvent::RedrawRequested => visibility.redraw_arrived(),
        event if shows_window(event) => visibility.in_use(),
        _ => {}
    }
}

/// Reads the window's minimized state when it is due and marks withheld redraws. macOS answers
/// through the occlusion event instead: asking it for the minimized state can deadlock.
fn poll_visibility(visibility: &mut WindowVisibility, window: &Window, now: std::time::Instant) {
    if !cfg!(target_os = "macos") && visibility.poll_due(now) {
        visibility.poll(window.is_minimized(), now);
    }
    visibility.check_stall(now);
}

/// Window state: egui + wgpu + app data.
///
/// `wgpu.surface` holds a clone of `window`, so the window cannot die first; [`Drop`] still releases
/// them in that order, before the clipboard owner, whatever the field order.
struct EditorState {
    app: AppState,
    window: Option<Arc<Window>>,
    /// Last main title sent to the OS; some window systems cannot read it back.
    window_title: String,
    /// The main window's state has not been recorded since it was created (ADR-7753).
    observe_pending: bool,
    /// The window was created before a monitor was known, so the first configure applies the
    /// logical size (ADR-16562).
    launch_unplaced: bool,
    wgpu: Option<WgpuResources>,
    egui_ctx: egui::Context,
    egui_winit: Option<egui_winit::State>,
    /// The digits the physical numeric keypad sent since the last frame (egui reports them as
    /// number-row digits); handed to the world as `KeypadDigits` each frame.
    keypad_digits: regia_editor::camera_nav::KeypadDigits,
    /// When the last on-screen frame was drawn (the idle keep-alive paces against this).
    last_redraw: std::time::Instant,
    /// Until when the editor keeps drawing at full rate after the last input or agent request
    /// ([`SETTLE`], ADR-10809).
    settle_until: Option<std::time::Instant>,
    /// When egui next asked for a frame and the committed wait ([`EguiWake`]).
    egui_wake: EguiWake,
    /// The last frame's surface was refused as occluded (it drew into the stand-in target).
    occluded: bool,
    /// The editor's GPU device (instance, adapter, device, queue): the play window's surface is
    /// made on it.
    render_device: Option<regia_render::RenderDevice>,
    /// Blurs the frame behind the main window's overlays (`appearance.overlay_blur`, ADR-12879).
    overlay_blur: regia_editor::overlay_backdrop::BackdropBlur,
    /// The separate play window's state machine (`regia_editor::play_window`, ADR-7272).
    play_window: PlayWindow,
    /// The play window's OS window, surface and blit while it is open.
    play_gpu: Option<PlayWindowGpu>,
    /// The modifiers held over the play window (its key events carry them).
    play_modifiers: winit::keyboard::ModifiersState,
    /// When the editor frame last ran: the play window drives it when the editor window's redraws
    /// stop, as a compositor does for a hidden window (`regia_editor::play_window::FrameDriver`).
    frame_driver: regia_editor::play_window::FrameDriver,
    /// Whether the main window can be seen; a hidden one is not painted (ADR-16811).
    visibility: WindowVisibility,
    /// Paces the editor's frames while the main window is hidden.
    hidden_pacer: HiddenPacer,
    /// Floated panels' OS windows (ADR-7821).
    os_windows: Vec<OsWindowGpu>,
    /// The child viewports the last root pass announced, with their builders.
    os_viewports: Vec<(egui::ViewportId, egui::ViewportBuilder)>,
    /// Whether the last frame's root pass ran (its children only run after it).
    root_pass_ran: bool,
    /// A drag payload released outside its window, waiting for another window (ADR-7821).
    drop_carry: regia_editor::os_windows::DropCarry,
    /// The pointer over the main window, window pixels.
    main_cursor: Option<[f64; 2]>,
    /// The pipeline cache was checkpointed after the first viewport frame (ADR-8886).
    cache_checkpointed: bool,
    /// macOS Control+click and ⌫ remaps of the main window's events (ADR-10152).
    mac_remap: regia_editor::os_input::MacEventRemap,
    /// The main window's OS file-drop listener: on Wayland its own data device delivers the drops
    /// winit does not (ADR-14937). Stopped before the window and its connection go away.
    os_drop: Option<regia_platform::os_drop::OsDropListener>,
    /// Follows the OS contrast, text size and reduced motion (ADR-16831). Stopped with the window.
    os_accessibility: Option<regia_platform::OsAccessibilityWatcher>,
}

/// The separate play window's OS window and its own surface on the editor's shared device
/// (`specs/19` § 4, ADR-7272). A resize reconfigures the surface and a lost surface is made again
/// on the same window; the device and every other GPU resource stay. `surface` is declared first so
/// it drops before the window it was made from (it also holds its own clone of the window).
struct PlayWindowGpu {
    surface: wgpu::Surface<'static>,
    window: Arc<Window>,
    /// Whether the window can be seen; a hidden one is not painted (ADR-16811).
    visibility: WindowVisibility,
    config: wgpu::SurfaceConfiguration,
    /// The format the blit writes: the surface format without its sRGB suffix, because the play
    /// world's picture already holds sRGB-encoded bytes.
    view_format: wgpu::TextureFormat,
    /// Scales the play world's picture (at the chosen play resolution) into its letterbox rect
    /// (ADR-7283).
    blitter: regia_editor::play_blit::LetterboxBlit,
    device_overlay: regia_editor::play_device::DeviceOverlay,
}

impl PlayWindowGpu {
    /// A surface for `window` on `device`, configured at the window's size.
    fn new(device: &regia_render::RenderDevice, window: Arc<Window>) -> Result<Self, String> {
        let surface = device
            .instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| format!("play window surface: {e}"))?;
        let capabilities = surface.get_capabilities(&device.adapter);
        // A non-sRGB format takes the encoded bytes as they are; an sRGB-only surface gets a
        // non-sRGB view of the same texture.
        let format = capabilities
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| capabilities.formats.first().copied())
            .ok_or_else(|| "the play window's surface exposes no texture formats".to_owned())?;
        let view_format = format.remove_srgb_suffix();
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: if view_format == format {
                vec![]
            } else {
                vec![view_format]
            },
        };
        surface.configure(&device.device, &config);
        let blitter = regia_editor::play_blit::LetterboxBlit::new(device, view_format);
        Ok(Self {
            surface,
            window,
            visibility: WindowVisibility::default(),
            config,
            view_format,
            blitter,
            device_overlay: regia_editor::play_device::DeviceOverlay::new(device, view_format),
        })
    }
}

/// [`PlayWindowPlatform`] over the editor's event loop, device and the play window's GPU state.
struct WinitPlayWindow<'a> {
    event_loop: &'a ActiveEventLoop,
    device: Option<&'a regia_render::RenderDevice>,
    gpu: &'a mut Option<PlayWindowGpu>,
    /// The editor window (its monitor is a centered play window's default).
    editor: Option<&'a Window>,
}

impl PlayWindowPlatform for WinitPlayWindow<'_> {
    fn open(&mut self, geometry: PlayWindowGeometry) -> Result<u64, String> {
        let device = self
            .device
            .ok_or_else(|| "the editor has no GPU device for a play window".to_owned())?;
        // The editor's app-id family (`app_icon::PLAY_APP_ID`), so one window rule places both.
        let mut attributes = regia_editor::app_icon::with_play_window_identity(
            Window::default_attributes()
                .with_title(regia_editor::play_window::PLAY_WINDOW_TITLE)
                .with_inner_size(winit::dpi::PhysicalSize::new(geometry.width, geometry.height)),
        );
        if let Some([x, y]) = geometry.position {
            attributes = attributes.with_position(winit::dpi::PhysicalPosition::new(x, y));
        }
        let window = Arc::new(
            self.event_loop
                .create_window(attributes)
                .map_err(|e| format!("play window: {e}"))?,
        );
        let id = u64::from(window.id());
        *self.gpu = Some(PlayWindowGpu::new(device, window)?);
        Ok(id)
    }

    fn configure_surface(&mut self, width: u32, height: u32) {
        if let (Some(gpu), Some(device)) = (self.gpu.as_mut(), self.device) {
            gpu.config.width = width.max(1);
            gpu.config.height = height.max(1);
            gpu.surface.configure(&device.device, &gpu.config);
        }
    }

    fn recreate_surface(&mut self) -> Result<(), String> {
        let (Some(gpu), Some(device)) = (self.gpu.as_mut(), self.device) else {
            return Err("no play window".to_owned());
        };
        let size = gpu.window.inner_size();
        gpu.config.width = size.width.max(1);
        gpu.config.height = size.height.max(1);
        // The old surface goes first; the new one is made on the same window and device.
        gpu.surface = device
            .instance
            .create_surface(Arc::clone(&gpu.window))
            .map_err(|e| format!("play window surface: {e}"))?;
        gpu.surface.configure(&device.device, &gpu.config);
        Ok(())
    }

    fn set_capture(&mut self, captured: bool) {
        let Some(gpu) = self.gpu.as_ref() else {
            return;
        };
        if captured {
            let grabbed = gpu
                .window
                .set_cursor_grab(winit::window::CursorGrabMode::Confined)
                .or_else(|_| gpu.window.set_cursor_grab(winit::window::CursorGrabMode::Locked));
            if let Err(e) = grabbed {
                tracing::warn!(target: "regia_editor", "cannot capture the cursor in the play window: {e}");
            }
            gpu.window.set_cursor_visible(false);
        } else {
            let _ = gpu.window.set_cursor_grab(winit::window::CursorGrabMode::None);
            gpu.window.set_cursor_visible(true);
        }
    }

    fn close(&mut self) {
        // The surface drops before the window (field order, and it holds its own clone).
        *self.gpu = None;
    }

    fn monitors(&self) -> regia_editor::play_window::MonitorLayout {
        let handles: Vec<winit::monitor::MonitorHandle> = self.event_loop.available_monitors().collect();
        let editor_monitor = self.editor.and_then(Window::current_monitor);
        regia_editor::play_window::MonitorLayout {
            monitors: handles
                .iter()
                .map(|handle| {
                    let position = handle.position();
                    let size = handle.size();
                    regia_editor::play_window::MonitorRect {
                        x: position.x,
                        y: position.y,
                        width: size.width,
                        height: size.height,
                    }
                })
                .collect(),
            editor: editor_monitor.and_then(|current| handles.iter().position(|handle| *handle == current)),
        }
    }

    fn set_on_top(&mut self, on_top: bool) {
        if let Some(gpu) = self.gpu.as_ref() {
            gpu.window.set_window_level(if on_top {
                winit::window::WindowLevel::AlwaysOnTop
            } else {
                winit::window::WindowLevel::Normal
            });
        }
    }
}

/// A winit event of the play window in the engine's terms (`None`: nothing the play window uses).
fn play_window_event(
    event: &WindowEvent,
    modifiers: winit::keyboard::ModifiersState,
) -> Option<PlayWindowEvent> {
    Some(match event {
        WindowEvent::KeyboardInput { event, .. } => PlayWindowEvent::Key {
            physical: match event.physical_key {
                winit::keyboard::PhysicalKey::Code(code) => format!("{code:?}"),
                winit::keyboard::PhysicalKey::Unidentified(native) => format!("Unidentified({native:?})"),
            },
            logical: match &event.logical_key {
                Key::Character(text) => text.to_string(),
                Key::Named(named) => format!("{named:?}"),
                Key::Unidentified(native) => format!("Unidentified({native:?})"),
                Key::Dead(c) => format!("Dead({c:?})"),
            },
            pressed: event.state == ElementState::Pressed,
            repeat: event.repeat,
            shift: modifiers.shift_key(),
            ctrl: modifiers.control_key(),
            alt: modifiers.alt_key(),
        },
        WindowEvent::MouseInput { state, button, .. } => PlayWindowEvent::MouseButton {
            button: match button {
                winit::event::MouseButton::Left => regia_platform::MouseButton::Left,
                winit::event::MouseButton::Right => regia_platform::MouseButton::Right,
                winit::event::MouseButton::Middle => regia_platform::MouseButton::Middle,
                winit::event::MouseButton::Back => regia_platform::MouseButton::Back,
                winit::event::MouseButton::Forward => regia_platform::MouseButton::Forward,
                winit::event::MouseButton::Other(n) => regia_platform::MouseButton::Other(*n),
            },
            pressed: *state == ElementState::Pressed,
        },
        WindowEvent::CursorMoved { position, .. } => PlayWindowEvent::CursorMoved {
            x: position.x,
            y: position.y,
        },
        WindowEvent::MouseWheel { delta, .. } => match delta {
            winit::event::MouseScrollDelta::LineDelta(x, y) => PlayWindowEvent::Wheel {
                delta: (*x, *y),
                unit: regia_platform::WheelUnit::Line,
            },
            winit::event::MouseScrollDelta::PixelDelta(p) => PlayWindowEvent::Wheel {
                delta: (p.x as f32, p.y as f32),
                unit: regia_platform::WheelUnit::Pixel,
            },
        },
        WindowEvent::Focused(focused) => PlayWindowEvent::Focused(*focused),
        WindowEvent::Resized(size) => PlayWindowEvent::Resized {
            width: size.width,
            height: size.height,
        },
        WindowEvent::Moved(position) => PlayWindowEvent::Moved {
            x: position.x,
            y: position.y,
        },
        WindowEvent::CloseRequested => PlayWindowEvent::CloseRequested,
        _ => return None,
    })
}

impl EditorState {
    /// Applies a play input capture event (`specs/19` § 4, `regia_editor::play_input`): grabs and
    /// hides the cursor on capture, frees and shows it on release.
    fn apply_play_capture(&mut self, event: regia_editor::play_input::CaptureEvent) {
        let session_active = self.app.pie.is_some();
        let world = self.app.app.world_mut();
        let mut capture = world
            .get_resource::<regia_editor::play_input::PlayInputCapture>()
            .copied()
            .unwrap_or_default();
        let changed = regia_editor::play_input::on_event(&mut capture, session_active, event);
        world.insert_resource(capture);
        let (Some(grab), Some(window)) = (changed, &self.window) else {
            return;
        };
        if grab {
            // Confined where the platform has it, locked otherwise (macOS has no confine).
            let grabbed = window
                .set_cursor_grab(winit::window::CursorGrabMode::Confined)
                .or_else(|_| window.set_cursor_grab(winit::window::CursorGrabMode::Locked));
            if let Err(e) = grabbed {
                tracing::warn!(target: "regia_editor", "cannot capture the cursor for play: {e}");
            }
            window.set_cursor_visible(false);
            self.app
                .shell
                .set_toast("mouse captured by play — Shift+F1 releases it".to_string());
        } else {
            let _ = window.set_cursor_grab(winit::window::CursorGrabMode::None);
            window.set_cursor_visible(true);
        }
    }

    /// `wake_loop` sends [`Wake::Egui`] to the event loop (ADR-10865).
    fn new(app: AppState, wake_loop: Arc<dyn Fn() + Send + Sync>) -> Self {
        let egui_ctx = egui::Context::default();
        let egui_wake = EguiWake::default();
        let requests = std::sync::Arc::clone(&egui_wake);
        egui_ctx.set_request_repaint_callback(move |info| {
            if note_repaint_request(&requests, std::time::Instant::now() + info.delay) {
                wake_loop();
            }
        });
        Self {
            app,
            window: None,
            window_title: String::new(),
            observe_pending: false,
            launch_unplaced: false,
            wgpu: None,
            egui_ctx,
            egui_winit: None,
            keypad_digits: regia_editor::camera_nav::KeypadDigits::default(),
            last_redraw: std::time::Instant::now(),
            settle_until: None,
            egui_wake,
            render_device: None,
            overlay_blur: regia_editor::overlay_backdrop::BackdropBlur::default(),
            play_window: PlayWindow::default(),
            play_gpu: None,
            play_modifiers: winit::keyboard::ModifiersState::empty(),
            frame_driver: regia_editor::play_window::FrameDriver::default(),
            visibility: WindowVisibility::default(),
            hidden_pacer: HiddenPacer::default(),
            occluded: false,
            os_windows: Vec::new(),
            os_viewports: Vec::new(),
            root_pass_ran: false,
            drop_carry: regia_editor::os_windows::DropCarry::default(),
            main_cursor: None,
            os_drop: None,
            os_accessibility: None,
            cache_checkpointed: false,
            mac_remap: regia_editor::os_input::MacEventRemap::default(),
        }
    }

    /// Routes one event of a window that is not the editor's to the play window (ADR-7272).
    fn on_play_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window_id: WindowId,
        event: &WindowEvent,
    ) {
        if let Some(gpu) = self.play_gpu.as_mut()
            && gpu.window.id() == window_id
        {
            note_visibility(&mut gpu.visibility, event);
        }
        if let WindowEvent::ModifiersChanged(modifiers) = event {
            self.play_modifiers = modifiers.state();
            return;
        }
        if matches!(event, WindowEvent::RedrawRequested) {
            // A compositor stops the redraws of a hidden editor window (the play window may cover
            // it); the play window then runs the editor frame itself, so play keeps stepping. A
            // main window known to be hidden needs no stall first.
            let now = std::time::Instant::now();
            let hidden = self.visibility.hidden();
            if self.play_window.id() == Some(u64::from(window_id))
                && self.window.is_some()
                && ((hidden && self.playing()) || self.frame_driver.play_redraw_runs_frame(now, true))
            {
                // The driven frame does not reset the stall: every play-window redraw drives one
                // until the editor window redraws again (ADR-10172, KI-ED-002).
                self.frame_driver
                    .frame_ran(now, regia_editor::play_window::FrameSource::PlayWindow);
                let frame = hidden.then(|| {
                    let plan = self.hidden_pacer.plan(now, &self.hidden_needs(now));
                    plan.frame.unwrap_or(HiddenFrame::Step)
                });
                if let Some(frame) = frame {
                    self.hidden_pacer.ran(now, frame);
                }
                self.editor_frame(event_loop, frame);
            }
            return;
        }
        let Some(event) = play_window_event(event, self.play_modifiers) else {
            return;
        };
        self.deliver_play_window_event(event_loop, u64::from(window_id), event);
    }

    fn deliver_play_window_event(
        &mut self,
        event_loop: &ActiveEventLoop,
        window: u64,
        event: PlayWindowEvent,
    ) {
        let mut platform = WinitPlayWindow {
            event_loop,
            device: self.render_device.as_ref(),
            gpu: &mut self.play_gpu,
            editor: self.window.as_deref(),
        };
        let was_captured = self.play_window.captured();
        let routed = self.play_window.on_event(
            window,
            event,
            self.app.app.world_mut(),
            &mut self.app.pie,
            &mut platform,
        );
        match routed {
            regia_editor::play_window::Routed::Closed => {
                self.app
                    .shell
                    .set_toast("⏹ play window closed: play stopped".to_string());
            }
            regia_editor::play_window::Routed::Play if self.play_window.captured() && !was_captured => {
                self.app
                    .shell
                    .set_toast("mouse captured by the play window — Shift+F1 releases it".to_string());
            }
            _ => {}
        }
        if self.visibility.hidden() {
            // Input steps with play; a closed window or a stopped session needs a UI pass.
            if self.app.pie.is_none() || self.play_gpu.is_none() {
                self.hidden_pacer.wake();
            }
        } else if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    /// Opens, moves or closes the play window after the frame's play requests (ADR-7272).
    fn sync_play_window(&mut self, event_loop: &ActiveEventLoop) {
        let mut platform = WinitPlayWindow {
            event_loop,
            device: self.render_device.as_ref(),
            gpu: &mut self.play_gpu,
            editor: self.window.as_deref(),
        };
        self.play_window
            .sync(self.app.app.world_mut(), self.app.pie.as_mut(), &mut platform);
    }

    /// Draws the play world's camera into the play window: the frame renders offscreen at the
    /// chosen play resolution on the shared device and a letterbox blit scales it onto the window's
    /// surface. What to do with the surface is `PlayWindow::begin_frame`'s decision (a lost or
    /// outdated surface is recreated, only the surface, and the frame skipped; tests drive it).
    fn render_play_window(&mut self, event_loop: &ActiveEventLoop) {
        let Some(gpu) = self.play_gpu.as_mut() else {
            return;
        };
        if self.render_device.is_none() || self.app.pie.is_none() {
            return;
        }
        if gpu.visibility.hidden() {
            gpu.visibility.note_skipped();
            return;
        }
        let _span = tracing::info_span!(target: "regia_editor", "play_window_present").entered();
        let (output, acquire) = match gpu.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(tex) | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                (Some(tex), regia_editor::play_window::SurfaceAcquire::Ready)
            }
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                (None, regia_editor::play_window::SurfaceAcquire::Lost)
            }
            // Timeout, Occluded, Validation: skip the frame.
            _ => (None, regia_editor::play_window::SurfaceAcquire::Unavailable),
        };
        let mut platform = WinitPlayWindow {
            event_loop,
            device: self.render_device.as_ref(),
            gpu: &mut self.play_gpu,
            editor: self.window.as_deref(),
        };
        let decision = self.play_window.begin_frame(
            acquire,
            self.app.app.world_mut(),
            &mut self.app.pie,
            &mut platform,
        );
        let (regia_editor::play_window::PlayFrame::Render { size, picture }, Some(output)) =
            (decision, output)
        else {
            return;
        };
        let (Some(gpu), Some(device), Some(session)) = (
            self.play_gpu.as_mut(),
            self.render_device.as_ref(),
            self.app.pie.as_mut(),
        ) else {
            return;
        };
        let possess = session.options.kind == regia_editor::pie::PlayKind::Play;
        let Some(frame) =
            regia_editor::render::render_play_window_gpu(device, session.app.world_mut(), size, possess)
        else {
            return;
        };
        let view = output.texture.create_view(&wgpu::TextureViewDescriptor {
            format: Some(gpu.view_format),
            ..Default::default()
        });
        let mut encoder = device
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("play window blit"),
            });
        gpu.blitter
            .draw(device, &mut encoder, &frame.target.view, &view, picture);
        self.play_window.draw_device_overlay(
            &mut gpu.device_overlay,
            device,
            &mut encoder,
            &view,
            self.app.app.world(),
            gpu.window.scale_factor() as f32,
        );
        device.queue.submit([encoder.finish()]);
        gpu.window.pre_present_notify();
        device.queue.present(output);
        gpu.visibility.note_painted();
        self.play_window.presented(self.app.app.world_mut());
    }

    /// Docks a floated panel OS window back into the main dock, or closes a pinned Inspector OS
    /// window (the action of its close button and Cmd+W while focused, ADR-13682).
    fn close_os_window_viewport(&mut self, viewport: egui::ViewportId) {
        if let Some(serial) = self.app.shell.os_window_serial(viewport) {
            regia_editor::os_windows::OsWindowRequests::push(
                self.app.app.world_mut(),
                regia_editor::os_windows::OsWindowRequest::DockWindow(serial),
            );
        } else {
            // A pinned Inspector's OS window: closing it closes the pinned Inspector.
            regia_editor::inspector::pinned::close_os_viewport(self.app.app.world_mut(), viewport);
        }
    }

    /// One editor frame: hot reload, play, the panels' pumps, the edit world, then the UI and the
    /// windows. `hidden` is the kind of frame while the main window is hidden, `None` for a frame
    /// that presents.
    fn editor_frame(&mut self, event_loop: &ActiveEventLoop, hidden: Option<HiddenFrame>) {
        let _agent_frame = regia_editor::agent_sessions::mark_editor_frame(self.app.app.world());
        if hidden.is_some() {
            self.visibility.note_skipped();
        }
        self.publish_visibility(hidden);
        // Hot reload: poll the trigger/watch (PIE is paused around a swap, specs/20
        // § 3 step 3). The swap happens in the host's staging world; a running PIE
        // session keeps its generation until the next Play.
        let pie_mode = self.app.pause_pie_for_reload();
        // The toolbar's Compile button / Ctrl+Alt+F11 (specs/19 § 5).
        let compile = self
            .app
            .app
            .world_mut()
            .get_resource_mut::<regia_editor::code_reload::CompileRequest>()
            .is_some_and(|mut request| std::mem::take(&mut request.0));
        if compile && let Some(report) = self.app.host.as_mut().and_then(|host| host.request_compile()) {
            self.app.shell.set_toast(report.toast.clone());
        }
        if let Some(report) = self.app.host.as_mut().and_then(|host| host.poll()) {
            self.app.shell.set_toast(report.toast.clone());
            if report.accepted {
                self.app.refresh_current_game();
            }
        }
        // The game build's task row (its Cancel, `editor.cancel_task`, ADR-9770).
        regia_editor::tasks::sync_game_build(
            self.app.app.world_mut(),
            self.app.host.as_ref().and_then(HotReloadHost::compile_task),
        );
        let code = regia_editor::code_reload::CodeReloadStatus {
            game: self.app.host.as_ref().map(|host| host.package_name().to_string()),
            state: self.app.host.as_ref().map(HotReloadHost::compile_state),
            report_serial: self.app.host.as_ref().map_or(0, HotReloadHost::report_serial),
        };
        self.app.app.world_mut().insert_resource(code);
        regia_editor::code_reload::service_hot_reload_job(self.app.app.world_mut(), self.app.host.as_ref());
        self.app.resume_pie_after_reload(pie_mode);
        // PIE: apply queued requests (toolbar, agent surface), step the play world.
        self.app.apply_pie_requests();
        // PIE client worlds (ADR-2623): built before the play world's first frame, stepped in lockstep.
        regia_editor::pie_worlds::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        if let Some(session) = self.app.pie.as_mut()
            && let Some(panic) = session.frame()
        {
            tracing::error!(target: "regia_editor", "stopping play after a game panic: {panic}");
            if let Some(session) = self.app.pie.take() {
                regia_editor::pie::stop_after_panic(self.app.app.world_mut(), session);
            }
            self.app
                .shell
                .set_toast(format!("play stopped by a panic: {panic}"));
        }
        regia_editor::physics_recorder_panel::apply_to_play(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::pie::sync_status(self.app.app.world_mut(), self.app.pie.as_ref());
        let _ = regia_editor::launch_timing::observe(self.app.app.world_mut(), false);
        // The separate play window follows play (opens, moves to a restarted world, closes).
        self.sync_play_window(event_loop);
        // Play input capture (specs/19 § 4): a click on the possessed play view grabs the
        // mouse; play ending releases it. The drained click feeds `frame_event`: while
        // the session plays in the separate window the editor viewport's click owns
        // nothing here — the play window holds the mouse (ADR-7272).
        let clicked = self.app.pie.as_mut().is_some_and(|s| {
            s.app
                .world_mut()
                .remove_resource::<regia_editor::play_input::CaptureClick>()
                .is_some()
        }) | self
            .app
            .app
            .world_mut()
            .remove_resource::<regia_editor::play_input::CaptureClick>()
            .is_some();
        if let Some(event) = regia_editor::play_input::frame_event(
            self.app.pie.is_some(),
            self.app.pie.as_ref().is_some_and(|s| s.options.window),
            clicked,
        ) {
            self.apply_play_capture(event);
        }
        // Several-client PIE: the in-memory net session follows play and steps with it.
        let paused = self.app.pie.as_ref().is_some_and(|s| s.mode == PlayMode::Paused);
        regia_editor::pie_net::sync_with_play(self.app.app.world_mut(), self.app.pie.is_some());
        regia_editor::pie_net::step_frame(self.app.app.world_mut(), paused);
        regia_editor::abilities_panel::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::audio_mixer_panel::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::vfx_editor::debug::pump(
            self.app.app.world_mut(),
            self.app.pie.as_mut().map(|s| s.app.world_mut()),
        );
        regia_editor::xr_simulator::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::tests_panel::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::state_tree_panel::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::debug_overlay_selected::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::visual_log_panel::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::bt_editor::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::utility_editor::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::goap_editor::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::state_tree_editor::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::logic_graph_editor::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::smart_object_panel::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::camera_panel::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        // The Match strip's queued controls and the live match view (ADR-8738).
        regia_editor::match_rules_play::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        regia_editor::vehicle_tuning::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        // Live link: edit-world edits into the running session (ADR-7833).
        regia_editor::live_link::pump(
            self.app.app.world_mut(),
            self.app.pie.as_mut().map(|session| session.app.world_mut()),
        );
        // Judge open auto checklist items against the play world once.
        regia_editor::playtest_checklist::pump(self.app.app.world_mut(), self.app.pie.as_mut());
        // The edit world advances (agent requests, level lifecycle, propagation).
        self.app.app.update();
        let restart = self
            .app
            .app
            .world_mut()
            .get_resource_mut::<regia_editor::safe_mode::SafeMode>()
            .is_some_and(|mut state| std::mem::take(&mut state.restart_requested));
        if restart {
            self.app.restart_normally = true;
            self.app.request_close();
        }
        // `quit.request` (or an `AppExit`) in the edit world: exit like a close request.
        if self
            .app
            .app
            .world_mut()
            .get_resource_mut::<regia_editor::quit::EditorQuit>()
            .is_some_and(|mut quit| quit.take())
        {
            self.app.agent_quit();
        }
        // `agent.shutdown` (ADR-2412) saved the edit world's documents; the shell saves its own,
        // then the editor quits like `quit.request`.
        if self
            .app
            .app
            .world_mut()
            .remove_resource::<regia_editor::headless::ShutdownRequest>()
            .is_some()
        {
            let saved = if regia_editor::guarded_save::is_read_only(self.app.app.world()) {
                Ok(())
            } else {
                self.app.shell.save_other_documents(self.app.app.world_mut())
            };
            match saved {
                Ok(()) => self.app.agent_quit(),
                Err(err) => self
                    .app
                    .shell
                    .set_toast(format!("Shutdown canceled, save failed: {err}")),
            }
        }
        // The floated panels' OS windows the last root pass listed open or close first;
        // `render` runs their passes after the root pass and draws them (ADR-7821).
        if hidden != Some(HiddenFrame::Step) {
            self.sync_os_windows(event_loop);
            self.render(hidden);
        }
        self.run_app_actions(event_loop);
        self.render_play_window(event_loop);
        if regia_editor::launch_timing::observe(self.app.app.world_mut(), true) {
            self.app.exit_requested = true;
        }
        // A first launch's pipelines reach the disk soon after the viewport first drew,
        // off the frame path, not only at exit (ADR-8886, as ADR-5857 does for games).
        if !self.cache_checkpointed && regia_editor::last_viewport_frame::presented(self.app.app.world()) {
            self.cache_checkpointed = true;
            drop(regia_render::pipeline_cache::save_installed_in_background(
                "editor_first_viewport_frame",
            ));
        }

        self.app.frame_count += 1;
        if let Some(limit) = self.app.exit_after
            && self.app.frame_count >= limit
        {
            event_loop.exit();
        }
    }

    /// Tells the panes and the agent surface which windows can be seen this frame.
    fn publish_visibility(&mut self, hidden: Option<HiddenFrame>) {
        use regia_editor::window_visibility::{
            MainPanesPaused, WindowName, WindowRow, WindowVisibilityStatus,
        };
        let mut status = self
            .app
            .app
            .world_mut()
            .remove_resource::<WindowVisibilityStatus>()
            .unwrap_or_default();
        status.windows.clear();
        status.windows.push(WindowRow {
            name: WindowName::Main,
            visibility: self.visibility,
        });
        status
            .windows
            .extend(self.os_windows.iter().map(|window| WindowRow {
                name: WindowName::Panel(self.app.shell.os_window_serial(window.viewport)),
                visibility: window.visibility,
            }));
        status.windows.extend(self.play_gpu.as_ref().map(|gpu| WindowRow {
            name: WindowName::Play,
            visibility: gpu.visibility,
        }));
        let world = self.app.app.world_mut();
        world.insert_resource(status);
        world.insert_resource(MainPanesPaused(matches!(
            hidden,
            Some(HiddenFrame::Step | HiddenFrame::Ui)
        )));
    }

    /// Whether play is running (not paused).
    fn playing(&self) -> bool {
        self.app
            .pie
            .as_ref()
            .is_some_and(|session| session.mode == PlayMode::Playing)
    }

    /// Whether the main viewport redraws every frame.
    fn realtime(&self) -> bool {
        self.app
            .app
            .world()
            .get_resource::<ViewportSettings>()
            .is_some_and(|s| s.realtime)
    }

    /// Reacts once when the main window was hidden or shown: a shown window draws now and settles,
    /// so it repaints and takes input at once.
    fn sync_main_visibility(&mut self, now: std::time::Instant) {
        if self.visibility.hidden()
            && let Some(window) = &self.window
        {
            poll_visibility(&mut self.visibility, window, now);
        }
        match self.visibility.transition() {
            Some(true) => {
                tracing::debug!(target: "regia_editor", "main window hidden: painting stops");
                ignore_egui_wakes(&self.egui_wake);
                self.hidden_pacer.hidden_at(now);
            }
            Some(false) => {
                tracing::debug!(target: "regia_editor", "main window shown: painting resumes");
                self.settle_until = Some(now + SETTLE);
                self.last_redraw = now;
                if let Some(window) = &self.window {
                    window.request_redraw();
                    self.visibility.redraw_asked(now);
                }
            }
            None => {}
        }
    }

    /// Reads every window's visibility before the loop waits.
    fn poll_windows(&mut self, now: std::time::Instant) {
        if let Some(window) = &self.window {
            poll_visibility(&mut self.visibility, window, now);
        }
        for window in &mut self.os_windows {
            poll_visibility(&mut window.visibility, &window.window, now);
        }
        if let Some(gpu) = &mut self.play_gpu {
            poll_visibility(&mut gpu.visibility, &gpu.window, now);
        }
        self.sync_main_visibility(now);
    }

    /// What the hidden main window's frames are needed for.
    fn hidden_needs(&self, now: std::time::Instant) -> HiddenNeeds {
        let world = self.app.app.world();
        let playing = self.playing();
        let settling = settling(self.settle_until, now);
        HiddenNeeds {
            playing,
            play_window: self.play_gpu.as_ref().is_some_and(|gpu| !gpu.visibility.hidden()),
            // A measuring run and a run with a frame limit count drawn frames.
            picture: world
                .get_resource::<regia_render::ScreenshotRequests>()
                .is_some_and(|requests| !requests.is_empty())
                || regia_editor::launch_timing::wants_frames(world)
                || self.app.exit_after.is_some(),
            settling,
            panel: self.os_windows.iter().any(|window| !window.visibility.hidden()),
            panel_full_rate: playing || settling || self.realtime(),
            egui_at: lock_wake(&self.egui_wake).next,
        }
    }

    /// Runs the frame that is due while the main window is hidden, then sleeps until the next one.
    fn hidden_tick(&mut self, event_loop: &ActiveEventLoop, now: std::time::Instant) {
        let _span = tracing::info_span!(target: "regia_editor", "hidden_tick").entered();
        if let Some(frame) = self.hidden_pacer.plan(now, &self.hidden_needs(now)).frame {
            self.hidden_pacer.ran(now, frame);
            self.editor_frame(event_loop, Some(frame));
        }
        // The frame may have changed what is needed (a screenshot request, play started).
        let now = std::time::Instant::now();
        let needs = self.hidden_needs(now);
        let mut wait = self.hidden_pacer.plan(now, &needs).wait;
        if needs.playing
            && needs.play_window
            && let Some(play) = &mut self.play_gpu
            && !play.visibility.redraw_pending()
        {
            let at = self.hidden_pacer.play_redraw_at(now);
            if at <= now {
                play.window.request_redraw();
                play.visibility.redraw_asked(now);
            } else {
                wait = wait.min(at);
            }
        }
        if needs.panel {
            wait = commit_egui_wait(&self.egui_wake, now, wait).1;
        }
        let stalls = self
            .os_windows
            .iter()
            .map(|window| &window.visibility)
            .chain(self.play_gpu.as_ref().map(|gpu| &gpu.visibility))
            .filter_map(WindowVisibility::stall_at);
        wait = stalls.fold(wait, std::time::Instant::min);
        if self.app.exit_requested {
            wait = now;
        }
        event_loop.set_control_flow(ControlFlow::WaitUntil(wait));
    }

    /// Runs the standard app actions the frame queued (Cmd+Q, Cmd+W, Cmd+H, Cmd+M and the native
    /// menu bar's app menu; ADR-10152, ADR-13682). Quit goes through the close request so unsaved
    /// changes ask first; CloseWindow closes a focused floated OS window instead of the whole
    /// editor; Hide and Hide Others are macOS window-system calls.
    fn run_app_actions(&mut self, event_loop: &ActiveEventLoop) {
        use regia_editor::os_input::{AppAction, AppActionRequests, OsWindowCloseRequests};
        #[cfg(not(target_os = "macos"))]
        let _ = event_loop;
        for viewport in OsWindowCloseRequests::take(self.app.app.world_mut()) {
            self.close_os_window_viewport(viewport);
        }
        for action in AppActionRequests::take(self.app.app.world_mut()) {
            match action {
                AppAction::Quit => self.app.request_close(),
                AppAction::CloseWindow => {
                    if let Some(viewport) = self
                        .os_windows
                        .iter()
                        .find(|w| w.window.has_focus())
                        .map(|w| w.viewport)
                    {
                        self.close_os_window_viewport(viewport);
                    } else {
                        self.app.request_close();
                    }
                }
                AppAction::Minimize => {
                    if let Some(window) = self
                        .os_windows
                        .iter()
                        .find(|w| w.window.has_focus())
                        .map(|w| &w.window)
                        .or(self.window.as_ref())
                    {
                        window.set_minimized(true);
                    }
                }
                AppAction::Hide => {
                    #[cfg(target_os = "macos")]
                    {
                        use winit::platform::macos::ActiveEventLoopExtMacOS;
                        event_loop.hide_application();
                    }
                }
                AppAction::HideOthers => {
                    #[cfg(target_os = "macos")]
                    {
                        use winit::platform::macos::ActiveEventLoopExtMacOS;
                        event_loop.hide_other_applications();
                    }
                }
                // Run in the shell's frame (`window.preferences`).
                AppAction::Settings => {}
            }
        }
    }

    fn init_wgpu(&mut self, event_loop: &ActiveEventLoop) {
        // The Wayland app_id (`app_icon::APP_ID`) matches the owner's window rule
        // (`class = "^(regia\..*)$"`), so the editor always lands on the dedicated dev workspace,
        // never the active one, and equals the desktop entry's name, so docks show its icon
        // (ADR-20000). The window and taskbar icon come from the editor's icon set.
        self.window_title = regia_editor::window_session::main_title(self.app.app.world_mut());
        let mut attributes = regia_editor::app_icon::with_app_identity(
            Window::default_attributes().with_title(&self.window_title),
        );
        // Logical inner size from the monitor the window opens on (ADR-16562). A saved record is
        // physical pixels and is converted here; with none, the size is about 80% of that monitor.
        let (geometry, monitors) = launch_placement(event_loop, &mut self.app);
        self.launch_unplaced = geometry.monitor_unknown;
        attributes = attributes
            .with_inner_size(winit::dpi::LogicalSize::new(geometry.size.0, geometry.size.1))
            .with_min_inner_size(winit::dpi::LogicalSize::new(
                geometry.min_inner.0,
                geometry.min_inner.1,
            ))
            .with_maximized(geometry.maximized);
        if let Some((x, y)) = geometry.position {
            attributes = attributes.with_position(winit::dpi::LogicalPosition::new(x, y));
        }
        if geometry.fullscreen {
            let monitor = geometry.monitor.and_then(|i| monitors.get(i).cloned());
            attributes = attributes.with_fullscreen(Some(winit::window::Fullscreen::Borderless(monitor)));
        }
        // The screen-reader adapter (ADR-7746): Windows and macOS subclass the window before it is
        // first shown, so it starts hidden there and shows once the adapter is attached.
        let hidden = regia_editor::a11y_bridge::create_window_hidden();
        if hidden {
            attributes = attributes.with_visible(false);
        }
        let window = Arc::new(event_loop.create_window(attributes).unwrap_or_else(|e| {
            eprintln!("regia-editor: failed to create window: {e}");
            std::process::exit(1);
        }));
        // The editor's launch on `render.boot_timeline` (ADR-10800): window, surface, device,
        // first present, first viewport frame.
        regia_render::boot::mark(regia_render::BootMark::Resumed);
        regia_editor::a11y_bridge::attach_window(self.app.app.world_mut(), &window);
        if hidden {
            window.set_visible(true);
        }

        let size = window.inner_size();

        // Blocking helper for wgpu's async API — the native backend usually completes at once.
        // A pending future parks the thread (woken by the future, or after 1 ms in case it
        // never wakes) instead of spinning a core at 100 %.
        fn block_on<F: std::future::Future>(f: F) -> F::Output {
            struct ThreadWaker(std::thread::Thread);
            impl std::task::Wake for ThreadWaker {
                fn wake(self: Arc<Self>) {
                    self.0.unpark();
                }
            }
            let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
            let mut cx = Context::from_waker(&waker);
            let mut future = pin!(f);
            loop {
                match future.as_mut().poll(&mut cx) {
                    Poll::Ready(val) => return val,
                    Poll::Pending => std::thread::park_timeout(std::time::Duration::from_millis(1)),
                }
            }
        }

        // The persistent pipeline cache (ADR-8886): the editor keeps its own file in its
        // `cache://pipelines` (`<user cache>/RegiaEngine/regia-editor/pipelines`) unless
        // `REGIA_PIPELINE_CACHE_DIR` / `REGIA_PIPELINE_CACHE=0` say otherwise, under the rule
        // `RenderDevice::new` applies (backend, adapter feature, live/headless devices ADR-2073,
        // the Intel Windows skip ADR-3288). Without it every launch compiled every pipeline, and
        // so did every second renderer on this device (the screenshot slot, instance panes).
        // `paths::cache_dir` takes the activity on Android. The editor is desktop-only and only
        // type-checks there (the Android workspace check, ADR-10356, ADR-10910): no cache on Android.
        #[cfg(not(target_os = "android"))]
        let user_cache = regia_platform::paths::cache_dir();
        #[cfg(target_os = "android")]
        let user_cache: Option<std::path::PathBuf> = None;
        if regia_render::pipeline_cache::directory().is_none()
            && let Some(dir) = user_cache
        {
            regia_render::pipeline_cache::set_directory(Some(dir.join("pipelines")));
        }

        // The graphics start-up ladder (ADR-16006): a failed adapter or device request steps
        // down to the other native backend, the reduced limits, then the software adapter; the
        // rung that worked is recorded in the editor's settings folder and the next launch starts
        // there. Safe mode starts on the reduced rung at the highest.
        // Without a settings folder the rung is not recorded, and every launch tries the ladder anew.
        let record_dir = regia_editor::editor_prefs::user_config_dir().ok();
        let mut ladder = regia_render::startup_ladder::StartupLadder::from_env(record_dir.as_deref());
        // The user's backend, from the flag or the preference, is never replaced by another one
        // (ADR-16870); safe mode keeps it and lowers only the limits.
        let world = self.app.app.world();
        let choice = world
            .get_resource::<regia_render::startup_ladder::BackendChoice>()
            .copied()
            .or_else(|| {
                world
                    .get_resource::<regia_editor::editor_prefs::EditorPreferences>()
                    .map(regia_editor::editor_prefs::graphics_backend_choice)
            })
            .unwrap_or_default();
        ladder = ladder.with_backend_choice(choice);
        if regia_editor::safe_mode::enabled(world) {
            ladder = ladder.starting_at_most(regia_render::startup_ladder::StartupRung::Reduced);
        }
        let climbed = ladder.climb(|rung| {
            let backends = ladder.backends_for(rung) & regia_render::instance_backends();
            if backends.is_empty() {
                return Err("this platform does not open the backend".to_owned());
            }
            let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
            descriptor.backends = backends;
            // Under the engine's loader-list lock, like every engine instance (ADR-2113): the
            // editor opens headless devices of its own (previews, bakes) on other threads.
            let instance = regia_render::create_window_instance(descriptor);

            // A 'static surface: it owns a clone of the window, so both can live in the
            // same struct without a self-referential borrow, and the window cannot die first.
            let surface = instance
                .create_surface(Arc::clone(&window))
                .map_err(|err| format!("cannot create a GPU surface: {err}"))?;
            regia_render::boot::mark(regia_render::BootMark::Surface);

            // `REGIA_GPU_*` picks the card here as it does for every headless tool; without a
            // variable the default hardware pick (Vulkan first) applies, then wgpu's own choice.
            // The software rung asks wgpu for its fallback adapter only.
            let chosen = if rung.software_only() {
                None
            } else {
                let (chosen, selection) =
                    regia_render::adapter_for_surface(&instance, &surface).map_err(|err| err.to_string())?;
                tracing::info!(target: "regia_editor", "adapter selection: {selection:?}");
                chosen
            };
            let adapter = chosen
                .map_or_else(
                    || {
                        block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
                            compatible_surface: Some(&surface),
                            force_fallback_adapter: rung.software_only(),
                            ..Default::default()
                        }))
                    },
                    Ok,
                )
                .map_err(|err| format!("no suitable GPU adapter: {err}"))?;
            let info = adapter.get_info();
            let cache_dir = regia_render::pipeline_cache::device_cache_dir(&info, adapter.features(), true);
            // The same optional features `RenderDevice::new` asks for: without them every
            // `fallback_*` problem fires on a capable adapter (v0.2.4 retest on RADV). The reduced
            // rung clamps features and limits to the `Mobile` minimum-spec profile.
            let mut required_features = regia_render::baseline_optional_features(adapter.features());
            // The engine's own device path asks for the adapter's limits (see
            // `RenderDevice::new`); the viewport's forward pass needs the same headroom.
            let mut required_limits = adapter.limits();
            if let Some(profile) = rung.profile() {
                required_features &= profile.feature_mask();
                required_limits = profile.clamp_limits(&required_limits);
            }
            if cache_dir.is_some() {
                required_features |= wgpu::Features::PIPELINE_CACHE;
            }
            // The same lock for the device (ADR-2113): `vkCreateDevice` links it into the loader's
            // lists, which a concurrent engine creation walks.
            let (device, queue) = regia_render::request_device_locked(
                &adapter,
                &wgpu::DeviceDescriptor {
                    required_limits,
                    required_features,
                    ..Default::default()
                },
            )
            .map_err(|err| {
                format!(
                    "GPU device creation failed on {} ({:?}): {err}",
                    info.name, info.backend
                )
            })?;
            Ok::<_, String>((instance, surface, adapter, device, queue, cache_dir))
        });
        let (instance, surface, adapter, device, queue, cache_dir) = match climbed {
            Ok(landed) => landed.value,
            Err(failure) => refuse_launch(&failure),
        };
        regia_render::boot::mark(regia_render::BootMark::Device);

        let info = adapter.get_info();
        regia_platform::crash::set_gpu_info(format!(
            "{} ({:?}; driver {} {})",
            info.name, info.backend, info.driver, info.driver_info
        ));

        let capabilities = surface.get_capabilities(&adapter);
        let Some(format) = capabilities
            .formats
            .iter()
            .copied()
            .find(wgpu::TextureFormat::is_srgb)
            .or_else(|| capabilities.formats.first().copied())
        else {
            regia_platform::launch_refusal::LaunchRefusal::new(
                regia_platform::launch_refusal::RefusalReason::NoUsableGpu {
                    detail: format!("the window surface on {} exposes no texture formats", info.name),
                },
            )
            .report();
            regia_core::log::flush_installed();
            std::process::exit(regia_platform::launch_refusal::EXIT_LAUNCH_REFUSED);
        };

        // Screenshots copy the presented frame out; request COPY_SRC when the platform allows.
        let mut usage = wgpu::TextureUsages::RENDER_ATTACHMENT;
        if capabilities.usages.contains(wgpu::TextureUsages::COPY_SRC) {
            usage |= wgpu::TextureUsages::COPY_SRC;
        }

        let config = wgpu::SurfaceConfiguration {
            usage,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width,
            height: size.height,
            present_mode: wgpu::PresentMode::AutoVsync,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(&device, &config);

        let egui_renderer = egui_wgpu::Renderer::new(&device, format, Default::default());

        // The viewport renders through the engine's frame renderer on the same device.
        let capabilities = regia_render::RenderCapabilities::from_adapter(&adapter, &device);
        let mut render_device = regia_render::RenderDevice::from_parts(
            instance,
            adapter,
            device.clone(),
            queue.clone(),
            capabilities,
        );
        // Before any clone: the install lasts as long as the device's last clone (ADR-8886).
        let cached = render_device.attach_pipeline_cache(cache_dir.as_deref());
        tracing::info!(
            target: "regia_editor",
            "pipeline cache: {}",
            match (cached, cache_dir.as_deref()) {
                (true, Some(dir)) => format!("on ({})", dir.display()),
                (false, Some(dir)) => format!("could not be opened in {}", dir.display()),
                (_, None) => "off".to_owned(),
            }
        );
        regia_editor::gpu_recovery::adopt_device(self.app.app.world_mut(), &render_device);
        self.render_device = Some(render_device.clone());
        let _ = regia_editor::play_warm::ensure_warm_queue(self.app.app.world_mut(), &render_device);
        self.app.shell = EditorShell::new(Some(render_device), self.app.shell.project_root());
        self.app
            .shell
            .set_pending_reports(regia_editor::crash_reports::list());
        // A window system is here: `editor.play { window: true }` may open a play window (ADR-7272).
        self.app
            .app
            .world_mut()
            .insert_resource(regia_editor::play_window::PlayWindowSupport);
        // Viewport panes are shown from GPU textures registered with this egui renderer
        // (ADR-1555); REGIA_EDITOR_PANE_PATH=cpu keeps the readback path.
        self.app
            .app
            .world_mut()
            .insert_resource(regia_editor::pane_texture::PaneTextures::new(
                regia_editor::pane_texture::PanePath::from_env(),
            ));

        self.wgpu = Some(WgpuResources {
            surface,
            device,
            queue,
            config,
            egui_renderer,
            stand_in: None,
        });

        self.egui_winit = Some(egui_winit::State::new(
            self.egui_ctx.clone(),
            self.egui_ctx.viewport_id(),
            &window,
            None,
            None,
            None,
        ));

        // Floated panels may be OS windows (ADR-7821): this runner opens egui's child viewports.
        self.egui_ctx.set_embed_viewports(false);
        let monitors = os_monitor_rects(event_loop);
        self.app
            .app
            .world_mut()
            .insert_resource(regia_editor::os_windows::OsWindowSupport { monitors });

        // OS file drops: winit delivers them on X11, Windows and macOS; on Wayland the listener's
        // data device does (ADR-14937). Its thread wakes the loop through egui's repaint request.
        let wake_ctx = self.egui_ctx.clone();
        let listener = regia_platform::os_drop::OsDropListener::attach(
            Arc::clone(&window),
            Arc::new(move || wake_ctx.request_repaint()),
        );
        self.app
            .app
            .world_mut()
            .insert_resource(regia_editor::os_drop::OsDropStatus::new(listener.backend()));
        self.os_drop = Some(listener);
        let wake_ctx = self.egui_ctx.clone();
        self.os_accessibility = Some(regia_platform::OsAccessibilityWatcher::attach(
            &window,
            Arc::new(move || wake_ctx.request_repaint()),
        ));
        // What the keyboard layout prints on each key, for the shortcuts menus show (ADR-16754).
        regia_editor::letter_keys::refresh_labels(self.app.app.world_mut());
        // Stopping a macro recording from the palette asks where to save it (ADR-16754).
        self.app
            .app
            .world_mut()
            .insert_resource(regia_editor::macros::MacroSaveDialog::native());

        self.window = Some(window);
        self.observe_pending = true;
    }

    /// Runs the UI pass and draws the windows. `hidden` is the kind of frame while the main window
    /// is hidden: nothing is presented to it, and only a wanted picture draws it, off screen
    /// (ADR-16811).
    fn render(&mut self, hidden: Option<HiddenFrame>) {
        self.root_pass_ran = false;
        // Before the UI pass, so an OS change shows in this frame.
        if let Some(settings) = self.os_accessibility.as_mut().and_then(|watch| watch.poll()) {
            regia_editor::os_accessibility::report(self.app.app.world_mut(), settings);
        }
        // Collect data from the window before borrowing self for UI.
        let scale_factor;
        let mut raw_input;
        {
            let Some(window) = &self.window else {
                return;
            };
            scale_factor = window.scale_factor() as f32;
            let Some(egui_winit) = &mut self.egui_winit else {
                return;
            };
            raw_input = egui_winit.take_egui_input(window);
            // macOS: Control+click is a secondary click and ⌫ deletes outside text fields (ADR-10152).
            self.mac_remap.apply(
                &mut raw_input.events,
                regia_editor::os_input::KeyOs::host(),
                self.egui_ctx.egui_wants_keyboard_input(),
            );
            // The main window's desktop rectangle: an OS window opens relative to it (ADR-7821).
            let info = raw_input.viewports.entry(egui::ViewportId::ROOT).or_default();
            egui_winit::update_viewport_info(info, &self.egui_ctx, window, false);
            info.minimized = Some(self.visibility.minimized());
            // Drags and drops the platform listener saw since the last frame (ADR-14937).
            if let Some(listener) = &mut self.os_drop {
                let events = listener.drain();
                if !events.is_empty() {
                    let points_per_logical = scale_factor / self.egui_ctx.pixels_per_point();
                    let world = self.app.app.world_mut();
                    let status = world.get_resource_mut::<regia_editor::os_drop::OsDropStatus>();
                    regia_editor::os_drop::apply_listener_events(
                        &mut raw_input,
                        &events,
                        points_per_logical,
                        status.map(|s| s.into_inner()),
                    );
                }
            }
        }
        // The keypad digits of this frame's input, for the viewport's keypad layout.
        let keypad = std::mem::take(&mut self.keypad_digits);
        self.app.app.world_mut().insert_resource(keypad);

        // Take the wgpu resources out for the whole frame: the surface texture acquired below
        // must outlive the UI phase, which borrows self.app (a disjoint field, but the borrow
        // checker cannot see that through &mut self.wgpu).
        let mut wgpu = match self.wgpu.take() {
            Some(wgpu) => wgpu,
            None => return,
        };
        // Every path out of this scope must put the resources back; the inner function returns
        // `Result<(), ()>` only so `?` cannot skip the restore below.
        let _ = (|| -> Result<(), ()> {
            // Wayland WSI does not report `Outdated` when the compositor resizes the window, so
            // ensure the swapchain matches the current inner size before acquiring (ADR-13681).
            if let Some(window) = &self.window {
                let size = window.inner_size();
                if sync_surface_size(&mut wgpu.config, size.width, size.height) {
                    wgpu.surface.configure(&wgpu.device, &wgpu.config);
                }
            }
            let acquired = match hidden {
                None => wgpu.surface.get_current_texture(),
                Some(_) => wgpu::CurrentSurfaceTexture::Occluded,
            };
            self.occluded = draws_into_stand_in(&acquired);
            // `target` is `None` when the main window draws nothing at all this frame.
            let (target, output) = match acquired {
                wgpu::CurrentSurfaceTexture::Success(tex) | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                    (Some(tex.texture.clone()), Some(tex))
                }
                refused if draws_into_stand_in(&refused) => {
                    let draws = !matches!(hidden, Some(HiddenFrame::Ui | HiddenFrame::Step));
                    (draws.then(|| wgpu.stand_in_target()), None)
                }
                wgpu::CurrentSurfaceTexture::Outdated => {
                    if let Some(window) = &self.window {
                        let size = window.inner_size();
                        if size.width > 0 && size.height > 0 {
                            wgpu.config.width = size.width;
                            wgpu.config.height = size.height;
                        }
                    }
                    wgpu.surface.configure(&wgpu.device, &wgpu.config);
                    return Ok(());
                }
                _ => return Ok(()), // Lost, Validation: skip the frame.
            };
            let (width, height) = target
                .as_ref()
                .map_or((wgpu.config.width, wgpu.config.height), |target| {
                    (target.width(), target.height())
                });
            wgpu.config.width = width;
            wgpu.config.height = height;

            // egui's screen follows the real surface, every frame, in points of the window's scale
            // factor times the UI-scale preference (egui's zoom; ADR-8589).
            regia_editor::editor_prefs::frame_screen(
                &self.egui_ctx,
                &mut raw_input,
                scale_factor,
                [width, height],
            );
            // The scale the agent reports; a change means the window moved to another display (ADR-10152).
            {
                let ppp = scale_factor * self.egui_ctx.zoom_factor();
                let world = self.app.app.world_mut();
                let mut scale = world
                    .get_resource::<regia_editor::os_input::WindowScale>()
                    .copied()
                    .unwrap_or_default();
                if scale.observe(scale_factor, ppp, [width, height]) {
                    tracing::info!(target: "regia_editor", "window scale factor now {scale_factor}");
                }
                if world.get_resource::<regia_editor::os_input::WindowScale>() != Some(&scale) {
                    world.insert_resource(scale);
                }
            }

            // The overlay backdrop blur copies the target, so it needs a single-sample COPY_SRC
            // texture and the GPU device (ADR-12879); without them overlays keep opaque fills.
            if let Some(target) = &target {
                regia_editor::overlay_backdrop::set_supported(
                    &self.egui_ctx,
                    self.render_device.is_some()
                        && target.usage().contains(wgpu::TextureUsages::COPY_SRC)
                        && target.sample_count() == 1,
                );
            }

            // Phase 1: the editor UI over the edit world (and, while playing, the play world).
            // The requests of this pass (and egui's own follow-up frame) record the next wake.
            begin_egui_pass(&self.egui_wake);
            let egui_ctx = self.egui_ctx.clone();
            {
                // A recording's profile and size, and the user's own back after it (ADR-16955).
                let native = self
                    .window
                    .as_ref()
                    .map_or(1.0, |window| window.scale_factor() as f32);
                let world = self.app.app.world_mut();
                regia_editor::recording::apply_profile(world, native);
                if let Some(size) = regia_editor::recording::window_size(world, [width, height])
                    && let Some(window) = &self.window
                {
                    let _ = window.request_inner_size(winit::dpi::PhysicalSize::new(size[0], size[1]));
                }
            }
            self.drop_carry
                .before_pass(&egui_ctx, MAIN_WINDOW_KEY, self.app.frame_count);
            let mut egui_output = {
                let AppState {
                    shell,
                    app,
                    host,
                    pie,
                    ..
                } = &mut self.app;
                let _ = host.as_mut().map(|host| host.frame());
                regia_editor::asset_watch::pump_asset_watch(
                    app.world_mut(),
                    pie.as_mut().map(|session| session.app.world_mut()),
                );
                // Apply a finished DCC bake before the UI and before any agent poll this frame.
                regia_editor::dcc_feed::pump_bakes(app.world_mut());
                // Last frame's edits and undos feed the open level's dirty set (ADR-7203).
                regia_editor::level_dirty::feed_on_history_change(app.world_mut());
                let world = app.world_mut();
                let mut play_world = pie.as_mut().map(|session| session.app.world_mut());
                // Screen-reader requests become egui input; the frame's tree goes to the OS adapter (ADR-7746).
                regia_editor::a11y_bridge::before_frame(&egui_ctx, world, &mut raw_input);
                let mut output = egui_ctx.run_ui(raw_input, |ui| {
                    regia_editor::last_viewport_frame::begin_presentation(&egui_ctx);
                    shell.ui(ui, world, play_world.as_deref_mut());
                });
                regia_editor::a11y_bridge::after_frame(&egui_ctx, world, &mut output.platform_output);
                // Panels can queue per-frame side effects (viewport drops).
                shell.frame_effects(&egui_ctx, world);
                // The unsaved-changes modal may have collected a decision (specs/19 § 7).
                self.app.apply_close_decision();
                output
            };

            if let Some(window) = &self.window {
                let title = regia_editor::window_session::main_title(self.app.app.world_mut());
                if self.window_title != title {
                    window.set_title(&title);
                    self.window_title = title;
                }
            }

            // Snapshot only the root pass; floated windows paint their own passes below.
            let viewport_painted = regia_editor::last_viewport_frame::take_presentation(&self.egui_ctx);

            // The child viewports this pass announced: the floated panels' OS windows (ADR-7821).
            self.os_viewports.clear();
            for (id, viewport) in &egui_output.viewport_output {
                if *id != egui::ViewportId::ROOT {
                    self.os_viewports.push((*id, viewport.builder.clone()));
                }
            }
            self.root_pass_ran = true;

            // Handle platform output.
            if let (Some(window), Some(egui_winit)) = (&self.window, &mut self.egui_winit) {
                let ime = egui_output.platform_output.ime;
                let pixels_per_point = egui_output.pixels_per_point;
                egui_winit.handle_platform_output(window, egui_output.platform_output.clone());
                // A scrubbed number field wraps the pointer at the window edge
                // (`inspector::number_steps`). A platform that cannot move the pointer refuses;
                // the field then keeps the pointer where it is.
                if let Some(root) = egui_output.viewport_output.get(&egui::ViewportId::ROOT) {
                    for command in &root.commands {
                        if let egui::ViewportCommand::CursorPosition(pos) = command {
                            let scale = egui_output.pixels_per_point;
                            let _ = window.set_cursor_position(winit::dpi::PhysicalPosition::new(
                                f64::from(pos.x * scale),
                                f64::from(pos.y * scale),
                            ));
                        }
                    }
                }
                // The window integration anchors the candidate window on the whole field.
                // Place it on the caret instead (ADR-13934).
                if let Some(ime) = ime {
                    place_ime_candidate(window, pixels_per_point, &ime);
                }
            }
            // Each OS window's pass, before any texture is applied or freed (ADR-7821).
            let os_frames = self.run_os_window_passes();

            let mut paint_jobs = self
                .egui_ctx
                .tessellate(egui_output.shapes, egui_output.pixels_per_point);
            // View ▸ Color Vision filters the chrome's vertex colors (ADR-7838).
            regia_editor::chrome_color_vision::filter_paint_jobs(self.app.app.world(), &mut paint_jobs);

            // Phase 2: wgpu rendering. Texture deltas are applied (or cleared) before any
            // early return — dropping unapplied deltas panics in egui.
            let screen_descriptor = egui_wgpu::ScreenDescriptor {
                size_in_pixels: [width, height],
                // The pass's own scale: native x `appearance.ui_scale` (ADR-8589).
                pixels_per_point: egui_output.pixels_per_point,
            };

            // View ▸ Color Vision also filters the chrome's CPU images (icons, thumbnails) as they
            // upload, and re-uploads the stored ones when the filter changes (KI-AU-013).
            // The OS windows' passes may have grown shared textures (the font atlas).
            let uploads = {
                let world = self.app.app.world_mut();
                let filter = regia_editor::chrome_color_vision::current(world);
                let mut textures = world
                    .remove_resource::<regia_editor::chrome_color_vision::ChromeTextures>()
                    .unwrap_or_default();
                let mut uploads = textures.process(&filter, &egui_output.textures_delta);
                for frame in &os_frames {
                    uploads.extend(textures.process(&filter, &frame.output.textures_delta));
                }
                world.insert_resource(textures);
                uploads
            };
            for (id, delta) in &uploads {
                wgpu.egui_renderer
                    .update_texture(&wgpu.device, &wgpu.queue, *id, delta);
            }

            // Pane textures: register what the panes submitted this frame, free the rest.
            let pane_textures = self
                .app
                .app
                .world_mut()
                .get_resource::<regia_editor::pane_texture::PaneTextures>()
                .cloned();
            if let Some(textures) = pane_textures {
                textures.apply(&mut regia_editor::pane_texture::EguiNative {
                    renderer: &mut wgpu.egui_renderer,
                    device: &wgpu.device,
                });
            }

            let Some(target) = target else {
                // The uploads above wait for a submit; without one they pile up while hidden.
                if !uploads.is_empty() {
                    wgpu.queue.submit([]);
                }
                for id in egui_output.textures_delta.free.iter() {
                    wgpu.egui_renderer.free_texture(id);
                }
                egui_output.textures_delta.clear();
                self.paint_os_windows(&mut wgpu, os_frames);
                return Ok(());
            };
            let view = target.create_view(&wgpu::TextureViewDescriptor::default());

            // Agent screenshot requests are served from this present: copy the frame out before
            // presenting, read it back, hand it to the callbacks (specs/23 § 3.4).
            let mut callbacks = {
                let AppState {
                    app, window_marker, ..
                } = &mut self.app;
                let world = app.world_mut();
                if world.get_resource::<regia_render::ScreenshotRequests>().is_none() {
                    world.init_resource::<regia_render::ScreenshotRequests>();
                }
                if matches!(hidden, Some(HiddenFrame::Picture { serve: false })) {
                    // The off-screen picture has not settled yet.
                    Vec::new()
                } else {
                    world
                        .resource_mut::<regia_render::ScreenshotRequests>()
                        .take_for(*window_marker)
                }
            };
            // A recording takes its due frame the same way.
            callbacks.extend(regia_editor::recording::window_frame(self.app.app.world()));
            let (width, height) = (target.width(), target.height());
            let layout = regia_render::screenshot::readback_layout(width, height);
            let callbacks = match &layout {
                Ok(_) => callbacks,
                // Over the readback cap: every request is answered now, nothing is allocated.
                Err(refused) => {
                    for callback in callbacks {
                        callback(Err(refused.clone()));
                    }
                    Vec::new()
                }
            };
            let (padded_row, size) = layout.unwrap_or_default();
            let mut readbacks: Vec<(wgpu::Buffer, u32, u32, u32)> = Vec::new();
            for _ in &callbacks {
                let buffer = wgpu.device.create_buffer(&wgpu::BufferDescriptor {
                    label: Some("editor screenshot"),
                    size,
                    usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                    mapped_at_creation: false,
                });
                // The copy itself is encoded after the last render pass below, so it captures the
                // finished frame (commands in one encoder run in order).
                readbacks.push((buffer, width, height, padded_row));
            }

            // The paint list cut at the overlays that blur what is behind them (ADR-12879): one
            // segment, the whole list, when the blur is off. Each segment is its own submit: egui's
            // renderer holds one frame's vertex buffers, and a blur reads what the earlier
            // segments drew.
            let segments = regia_editor::overlay_backdrop::split_at_backdrops(paint_jobs);
            let last_segment = segments.len().saturating_sub(1);
            let mut backdrops_drawn = 0;
            for (index, segment) in segments.into_iter().enumerate() {
                let mut encoder = wgpu
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("egui encoder"),
                    });
                if !segment.backdrops.is_empty()
                    && let Some(device) = self.render_device.as_ref()
                {
                    let quads = regia_editor::overlay_backdrop::backdrop_quads(
                        &segment.backdrops,
                        egui_output.pixels_per_point,
                    );
                    backdrops_drawn += self
                        .overlay_blur
                        .draw(device, &mut encoder, &target, &view, quads);
                }

                wgpu.egui_renderer.update_buffers(
                    &wgpu.device,
                    &wgpu.queue,
                    &mut encoder,
                    &segment.jobs,
                    &screen_descriptor,
                );

                // The render pass borrows encoder; forget the lifetime for egui's 'static
                // requirement, then drop the pass before encoder.finish().
                {
                    let load = if index == 0 {
                        wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.02,
                            g: 0.02,
                            b: 0.025,
                            a: 1.0,
                        })
                    } else {
                        wgpu::LoadOp::Load
                    };
                    let mut rp = encoder
                        .begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("egui render pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &view,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load,
                                    store: wgpu::StoreOp::Store,
                                },
                                depth_slice: None,
                            })],
                            depth_stencil_attachment: None,
                            occlusion_query_set: None,
                            timestamp_writes: None,
                            multiview_mask: None,
                        })
                        .forget_lifetime();

                    wgpu.egui_renderer
                        .render(&mut rp, &segment.jobs, &screen_descriptor);
                }

                // The frame is drawn: encode the screenshot copies now (after the last pass,
                // before submit) so they capture the finished pixels.
                if index == last_segment {
                    for (buffer, width, height, padded_row) in &readbacks {
                        encoder.copy_texture_to_buffer(
                            wgpu::TexelCopyTextureInfo {
                                texture: &target,
                                mip_level: 0,
                                origin: wgpu::Origin3d::ZERO,
                                aspect: wgpu::TextureAspect::All,
                            },
                            wgpu::TexelCopyBufferInfo {
                                buffer,
                                layout: wgpu::TexelCopyBufferLayout {
                                    offset: 0,
                                    bytes_per_row: Some(*padded_row),
                                    rows_per_image: Some(*height),
                                },
                            },
                            wgpu::Extent3d {
                                width: *width,
                                height: *height,
                                depth_or_array_layers: 1,
                            },
                        );
                    }
                }

                wgpu.queue.submit([encoder.finish()]);
            }
            self.overlay_blur.end_frame(backdrops_drawn > 0);
            regia_editor::overlay_backdrop::record_drawn(
                &self.egui_ctx,
                self.app.app.world_mut(),
                backdrops_drawn,
            );
            if let Some(output) = output {
                // Wayland then holds back the next redraw until the compositor shows the window,
                // which is how a hidden window is noticed there (ADR-16811).
                if let Some(window) = &self.window {
                    window.pre_present_notify();
                }
                wgpu.queue.present(output);
                self.visibility.note_painted();
                regia_render::boot::mark(regia_render::BootMark::FirstPresent);
                if viewport_painted {
                    regia_render::boot::mark_named("first_viewport_frame");
                }
            }

            for id in egui_output.textures_delta.free.iter() {
                wgpu.egui_renderer.free_texture(id);
            }
            // All deltas are applied; epaint's debug-drop check wants them drained too.
            egui_output.textures_delta.clear();
            // The OS windows draw after the main window, one after another (ADR-7821).
            self.paint_os_windows(&mut wgpu, os_frames);

            // Finish the screenshot readbacks and answer the callbacks.
            for ((buffer, width, height, padded_row), callback) in readbacks.into_iter().zip(callbacks) {
                let result = read_back(
                    &wgpu.device,
                    buffer,
                    width,
                    height,
                    padded_row,
                    wgpu.config.format,
                );
                callback(result);
            }
            Ok(())
        })();
        self.wgpu = Some(wgpu);
    }
}
// End of impl EditorState

/// The drop carry's key of the main window (an OS window's key is its viewport id's hash).
const MAIN_WINDOW_KEY: u64 = 0;

/// An unrelated new primary gesture or Escape invalidates a pending cross-window drop.
fn cancels_drop_carry(event: &WindowEvent) -> bool {
    matches!(
        event,
        WindowEvent::MouseInput {
            state: ElementState::Pressed,
            button: winit::event::MouseButton::Left,
            ..
        }
    ) || matches!(event, WindowEvent::KeyboardInput { event, .. }
        if event.state == ElementState::Pressed
            && event.logical_key == winit::keyboard::Key::Named(winit::keyboard::NamedKey::Escape))
}

/// The release a carried drop lands with (ADR-7821).
fn carried_release(device_id: DeviceId) -> WindowEvent {
    WindowEvent::MouseInput {
        device_id,
        state: ElementState::Released,
        button: winit::event::MouseButton::Left,
    }
}

/// How many frames pass between refreshes of the monitor list the OS windows' placement reads.
const MONITOR_REFRESH_FRAMES: u64 = 120;

/// The monitors' rectangles `(x, y, width, height)`, physical pixels.
fn os_monitor_rects(event_loop: &ActiveEventLoop) -> Vec<[i32; 4]> {
    event_loop
        .available_monitors()
        .map(|monitor| os_monitor_rect(&monitor))
        .collect()
}

/// One monitor's bounds in physical desktop pixels.
fn os_monitor_rect(monitor: &winit::monitor::MonitorHandle) -> [i32; 4] {
    let at = monitor.position();
    let size = monitor.size();
    [
        at.x,
        at.y,
        i32::try_from(size.width).unwrap_or(i32::MAX),
        i32::try_from(size.height).unwrap_or(i32::MAX),
    ]
}

/// `window`'s X11 id, or `None` when the event loop does not run on X11.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn x11_window_id(event_loop: &ActiveEventLoop, window: &Window) -> Option<u32> {
    use winit::platform::x11::ActiveEventLoopExtX11;
    event_loop
        .is_x11()
        .then(|| u32::try_from(u64::from(window.id())).ok())
        .flatten()
}

/// Only X11 has X11 window ids.
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn x11_window_id(_: &ActiveEventLoop, _: &Window) -> Option<u32> {
    None
}

/// A floated panel group's OS window (ADR-7821): the winit window, its egui input state and its
/// surface on the editor's device. `surface` is declared first so it drops before the window.
struct OsWindowGpu {
    surface: wgpu::Surface<'static>,
    window: Arc<Window>,
    /// Whether the window can be seen; a hidden one runs no pass (ADR-16811).
    visibility: WindowVisibility,
    config: wgpu::SurfaceConfiguration,
    egui_winit: egui_winit::State,
    viewport: egui::ViewportId,
    title: Option<String>,
    /// The desktop position (points) the window was last opened or moved at, from its builder.
    position: Option<egui::Pos2>,
    /// The inner size (points) the window was last opened or resized at, from its builder.
    size: Option<egui::Vec2>,
    /// The pointer over this window, window pixels.
    cursor: Option<[f64; 2]>,
    /// macOS Control+click → secondary click and Backspace → Delete outside text fields (ADR-13682).
    mac_remap: regia_editor::os_input::MacEventRemap,
    /// Whether this child viewport wanted keyboard input at the end of its last `run_ui` pass.
    text_focused: bool,
}

impl OsWindowGpu {
    /// Opens the window `builder` describes as a tool window of `main`, with a surface in the
    /// egui renderer's `format`.
    fn open(
        ctx: &egui::Context,
        event_loop: &ActiveEventLoop,
        device: &regia_render::RenderDevice,
        viewport: egui::ViewportId,
        builder: &egui::ViewportBuilder,
        format: wgpu::TextureFormat,
        main: Option<&Window>,
    ) -> Result<Self, String> {
        // `egui_winit::create_window` step by step, with the tool-window attributes added: egui's
        // builder cannot carry them.
        let attributes = regia_editor::os_windows::tool_window_attributes(
            egui_winit::apply_monitor_to_window_attributes(
                egui_winit::create_winit_window_attributes(ctx, builder.clone()),
                builder,
                event_loop,
            ),
            main.and_then(|main| x11_window_id(event_loop, main)),
        );
        let window = event_loop
            .create_window(attributes)
            .map_err(|e| format!("panel window: {e}"))?;
        egui_winit::apply_viewport_builder_to_window(ctx, &window, builder);
        let window = Arc::new(window);
        if let Some(position) = builder.position {
            let main_pixels_per_point = main.map_or(1.0, |main| egui_winit::pixels_per_point(ctx, main));
            // The saved origin uses main-window points even when this window's monitor
            // has a different native scale. Keep the logical inner size from the builder.
            window.set_outer_position(winit::dpi::PhysicalPosition::new(
                (position.x * main_pixels_per_point).round() as i32,
                (position.y * main_pixels_per_point).round() as i32,
            ));
        }
        let surface = device
            .instance
            .create_surface(Arc::clone(&window))
            .map_err(|e| format!("panel window surface: {e}"))?;
        if !surface
            .get_capabilities(&device.adapter)
            .formats
            .contains(&format)
        {
            return Err(format!("the panel window's surface cannot show {format:?}"));
        }
        let size = window.inner_size();
        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: size.width.max(1),
            height: size.height.max(1),
            present_mode: wgpu::PresentMode::AutoVsync,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        surface.configure(&device.device, &config);
        let egui_winit = egui_winit::State::new(ctx.clone(), viewport, &window, None, None, None);
        Ok(Self {
            surface,
            window,
            visibility: WindowVisibility::default(),
            config,
            egui_winit,
            viewport,
            title: builder.title.clone(),
            position: builder.position,
            size: builder.inner_size,
            cursor: None,
            mac_remap: regia_editor::os_input::MacEventRemap::default(),
            text_focused: false,
        })
    }

    /// The drop carry's key of this window.
    fn key(&self) -> u64 {
        egui::Id::from(self.viewport).value()
    }
}

/// One OS window's finished pass, waiting for its paint.
struct OsFrame {
    at: usize,
    /// This pass painted a pane image; record its boot mark only after this surface presents.
    viewport_painted: bool,
    output: egui::FullOutput,
    texture: wgpu::SurfaceTexture,
    size: [u32; 2],
}

/// The floated panels' OS windows (ADR-7821): opened and closed after the viewports egui listed,
/// their passes run after the root pass, painted after the main window.
impl EditorState {
    /// Opens a window for every child viewport the last root pass listed and closes the rest. A
    /// restored window whose monitor is gone, or one that cannot open, docks back instead.
    #[tracing::instrument(target = "regia_editor", skip_all, name = "editor_sync_os_windows")]
    fn sync_os_windows(&mut self, event_loop: &ActiveEventLoop) {
        let _span = tracing::trace_span!(target: "regia_editor", "os_window_sync").entered();
        // Monitors come and go while the editor runs: the pinned Inspectors' placement reads this
        // list to bring a window whose monitor is gone back onto one, so it is refreshed about
        // every two seconds instead of only at start.
        if self.app.frame_count.is_multiple_of(MONITOR_REFRESH_FRAMES) {
            let monitors = os_monitor_rects(event_loop);
            let world = self.app.app.world_mut();
            if let Some(mut support) = world.get_resource_mut::<regia_editor::os_windows::OsWindowSupport>()
                && support.monitors != monitors
            {
                support.monitors = monitors;
            }
        }
        let wanted = std::mem::take(&mut self.os_viewports);
        self.os_windows
            .retain(|window| wanted.iter().any(|(id, _)| *id == window.viewport));
        let (Some(device), Some(format)) = (
            self.render_device.clone(),
            self.wgpu.as_ref().map(|wgpu| wgpu.config.format),
        ) else {
            self.os_viewports = wanted;
            return;
        };
        let main_pixels_per_point = self
            .window
            .as_ref()
            .map_or(1.0, |window| egui_winit::pixels_per_point(&self.egui_ctx, window));
        let scale = f64::from(main_pixels_per_point);
        for (id, builder) in &wanted {
            if let Some(open) = self.os_windows.iter_mut().find(|w| w.viewport == *id) {
                if builder.title != open.title {
                    if let Some(title) = &builder.title {
                        open.window.set_title(title);
                    }
                    open.title = builder.title.clone();
                }
                // A pinned Inspector's window keeps one announced rectangle while it is open and
                // changes it only to move the window (back onto a monitor, or an agent `rect`);
                // floated panels re-announce where the user dragged them, so only pinned windows
                // follow a changed position or size.
                if (builder.position != open.position || builder.inner_size != open.size)
                    && regia_editor::inspector::pinned::entity_of_viewport(self.app.app.world(), *id)
                        .is_some()
                {
                    let ppp = egui_winit::pixels_per_point(&self.egui_ctx, &open.window);
                    if builder.position != open.position
                        && let Some(pos) = builder.position
                    {
                        open.window
                            .set_outer_position(winit::dpi::PhysicalPosition::new(ppp * pos.x, ppp * pos.y));
                    }
                    if builder.inner_size != open.size
                        && let Some(size) = builder.inner_size
                    {
                        let _ = open
                            .window
                            .request_inner_size(winit::dpi::PhysicalSize::new(ppp * size.x, ppp * size.y));
                    }
                    open.position = builder.position;
                    open.size = builder.inner_size;
                }
                continue;
            }
            let serial = self.app.shell.os_window_serial(*id);
            if let Some(serial) = serial
                && self.app.shell.os_window_restored(serial)
            {
                if let (Some(pos), Some(size)) = (builder.position, builder.inner_size) {
                    let px = |v: f32| (f64::from(v) * scale).round() as i32;
                    let position = [px(pos.x), px(pos.y)];
                    let mut monitors = event_loop.available_monitors().peekable();
                    let visible = monitors.peek().is_none()
                        || monitors.any(|monitor| {
                            let window_scale =
                                monitor.scale_factor() * f64::from(self.egui_ctx.zoom_factor());
                            let size_px = |v: f32| (f64::from(v) * window_scale).round() as i32;
                            regia_editor::os_windows::visible_on_monitors(
                                position,
                                [size_px(size.x), size_px(size.y)],
                                &[os_monitor_rect(&monitor)],
                            )
                        });
                    if !visible {
                        // Its monitor is gone: the window docks back (ADR-7821).
                        regia_editor::os_windows::OsWindowRequests::push(
                            self.app.app.world_mut(),
                            regia_editor::os_windows::OsWindowRequest::DockWindow(serial),
                        );
                        continue;
                    }
                }
                self.app.shell.os_window_placed(serial);
            }
            let main = self.window.as_deref();
            match OsWindowGpu::open(&self.egui_ctx, event_loop, &device, *id, builder, format, main) {
                Ok(window) => self.os_windows.push(window),
                Err(err) => {
                    tracing::warn!(target: "regia_editor", "{err}");
                    if let Some(serial) = serial {
                        regia_editor::os_windows::OsWindowRequests::push(
                            self.app.app.world_mut(),
                            regia_editor::os_windows::OsWindowRequest::DockWindow(serial),
                        );
                        self.app.shell.set_toast(format!("{err}: the panels docked back"));
                    } else if let Some(entity) =
                        regia_editor::inspector::pinned::entity_of_viewport(self.app.app.world(), *id)
                    {
                        regia_editor::inspector::pinned::set_os_window(
                            self.app.app.world_mut(),
                            entity,
                            false,
                        );
                        self.app
                            .shell
                            .set_toast(format!("{err}: pinned Inspector moved into the editor window"));
                    } else {
                        self.app.shell.set_toast(format!("{err}: the panels docked back"));
                    }
                }
            }
        }
        self.os_viewports = wanted;
    }

    /// Runs each OS window's egui pass (after the root pass, before any paint).
    fn run_os_window_passes(&mut self) -> Vec<OsFrame> {
        let mut frames = Vec::new();
        if !self.root_pass_ran || self.os_windows.is_empty() {
            return frames;
        }
        let EditorState {
            os_windows,
            app,
            egui_ctx,
            render_device,
            os_viewports,
            drop_carry,
            ..
        } = self;
        for (at, window) in os_windows.iter_mut().enumerate() {
            // A window this frame's root pass no longer listed closes on the next frame: no pass.
            if !os_viewports.iter().any(|(id, _)| *id == window.viewport) {
                continue;
            }
            if window.visibility.hidden() {
                window.visibility.note_skipped();
                continue;
            }
            let _span = tracing::info_span!(target: "regia_editor", "os_window_pass").entered();
            let texture = match window.surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(tex) | wgpu::CurrentSurfaceTexture::Suboptimal(tex) => {
                    tex
                }
                wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                    // A resized or lost surface is made again on the same window; the frame is skipped.
                    if let Some(device) = render_device.as_ref() {
                        let size = window.window.inner_size();
                        window.config.width = size.width.max(1);
                        window.config.height = size.height.max(1);
                        window.surface.configure(&device.device, &window.config);
                    }
                    continue;
                }
                _ => continue,
            };
            let size = [texture.texture.width(), texture.texture.height()];
            let ppp = egui_winit::pixels_per_point(egui_ctx, &window.window);
            let mut raw = window.egui_winit.take_egui_input(&window.window);
            // macOS: Control+click is a secondary click and ⌫ deletes outside text fields (ADR-13682).
            window.mac_remap.apply(
                &mut raw.events,
                regia_editor::os_input::KeyOs::host(),
                window.text_focused,
            );
            let info = raw.viewports.entry(window.viewport).or_default();
            info.parent = Some(egui::ViewportId::ROOT);
            egui_winit::update_viewport_info(info, egui_ctx, &window.window, false);
            info.minimized = Some(false);
            raw.screen_rect = Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(size[0] as f32 / ppp, size[1] as f32 / ppp),
            ));
            let frame = app.frame_count;
            let AppState {
                shell,
                app: edit,
                pie,
                ..
            } = &mut *app;
            let world = edit.world_mut();
            let mut play = pie.as_mut().map(|session| session.app.world_mut());
            let viewport = window.viewport;
            drop_carry.before_pass(egui_ctx, window.key(), frame);
            let mut text_focused = false;
            let mut output = egui_ctx.run_ui(raw, |ui| {
                regia_editor::last_viewport_frame::begin_presentation(egui_ctx);
                shell.os_window_ui(ui, viewport, world, play.as_deref_mut());
                text_focused = ui.ctx().egui_wants_keyboard_input();
            });
            window.text_focused = text_focused;
            let viewport_painted = regia_editor::last_viewport_frame::take_presentation(egui_ctx);
            let ime = output.platform_output.ime;
            let pixels_per_point = output.pixels_per_point;
            window
                .egui_winit
                .handle_platform_output(&window.window, std::mem::take(&mut output.platform_output));
            if let Some(ime) = ime {
                place_ime_candidate(&window.window, pixels_per_point, &ime);
            }
            frames.push(OsFrame {
                at,
                viewport_painted,
                output,
                texture,
                size,
            });
        }
        frames
    }

    /// Paints the OS windows' passes with the shared egui renderer, one window after another.
    fn paint_os_windows(&mut self, wgpu: &mut WgpuResources, frames: Vec<OsFrame>) {
        for mut frame in frames {
            let _span = tracing::info_span!(target: "regia_editor", "os_window_present").entered();
            if let Some(window) = self.os_windows.get_mut(frame.at) {
                let jobs = self.egui_ctx.tessellate(
                    std::mem::take(&mut frame.output.shapes),
                    frame.output.pixels_per_point,
                );
                let screen = egui_wgpu::ScreenDescriptor {
                    size_in_pixels: frame.size,
                    pixels_per_point: frame.output.pixels_per_point,
                };
                let view = frame
                    .texture
                    .texture
                    .create_view(&wgpu::TextureViewDescriptor::default());
                let mut encoder = wgpu
                    .device
                    .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                        label: Some("panel window egui encoder"),
                    });
                wgpu.egui_renderer
                    .update_buffers(&wgpu.device, &wgpu.queue, &mut encoder, &jobs, &screen);
                {
                    let mut pass = encoder
                        .begin_render_pass(&wgpu::RenderPassDescriptor {
                            label: Some("panel window egui pass"),
                            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                                view: &view,
                                resolve_target: None,
                                ops: wgpu::Operations {
                                    load: wgpu::LoadOp::Clear(wgpu::Color {
                                        r: 0.02,
                                        g: 0.02,
                                        b: 0.025,
                                        a: 1.0,
                                    }),
                                    store: wgpu::StoreOp::Store,
                                },
                                depth_slice: None,
                            })],
                            depth_stencil_attachment: None,
                            occlusion_query_set: None,
                            timestamp_writes: None,
                            multiview_mask: None,
                        })
                        .forget_lifetime();
                    wgpu.egui_renderer.render(&mut pass, &jobs, &screen);
                }
                wgpu.queue.submit([encoder.finish()]);
                window.window.pre_present_notify();
                wgpu.queue.present(frame.texture);
                window.visibility.note_painted();
                // The delivery of this redraw tells that the window is still shown; it draws
                // nothing by itself (`on_os_window_event`).
                if !window.visibility.redraw_pending() {
                    window.visibility.redraw_asked(std::time::Instant::now());
                    window.window.request_redraw();
                }
                if frame.viewport_painted {
                    regia_render::boot::mark_named("first_viewport_frame");
                }
            }
            for id in &frame.output.textures_delta.free {
                wgpu.egui_renderer.free_texture(id);
            }
            frame.output.textures_delta.clear();
        }
    }

    /// One event of a floated panel's OS window: input goes to its egui state (with the drop carry
    /// between windows), the close button docks its panels back (or closes a pinned Inspector),
    /// and the main frame redraws.
    fn on_os_window_event(&mut self, at: usize, event: &WindowEvent) {
        let frame = self.app.frame_count;
        let Some(window) = self.os_windows.get_mut(at) else {
            return;
        };
        let key = window.key();
        // The redraw asked for after a paint only tells that the window is shown.
        let shown_probe = matches!(event, WindowEvent::RedrawRequested)
            && window.visibility.redraw_pending()
            && !window.visibility.hidden();
        note_visibility(&mut window.visibility, event);
        if shown_probe {
            return;
        }
        match event {
            WindowEvent::CloseRequested => {
                let viewport = window.viewport;
                self.close_os_window_viewport(viewport);
            }
            WindowEvent::Resized(size) => {
                if let Some(device) = self.render_device.as_ref() {
                    window.config.width = size.width.max(1);
                    window.config.height = size.height.max(1);
                    window.surface.configure(&device.device, &window.config);
                }
            }
            WindowEvent::RedrawRequested => {}
            _ => {
                let mut carried_in = None;
                if cancels_drop_carry(event) {
                    self.drop_carry.cancel(&self.egui_ctx);
                }
                match event {
                    WindowEvent::CursorLeft { .. } => window.cursor = Some([-1.0, -1.0]),
                    WindowEvent::CursorEntered { .. } => window.cursor = None,
                    WindowEvent::CursorMoved { device_id, position } => {
                        window.cursor = Some([position.x, position.y]);
                        if self.drop_carry.entered(&self.egui_ctx, key, frame) {
                            carried_in = Some(*device_id);
                        }
                    }
                    WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                        if let Some(digit) = keypad_digit(event.physical_key) {
                            self.keypad_digits.press(digit);
                        }
                    }
                    WindowEvent::MouseInput {
                        state: ElementState::Released,
                        button: winit::event::MouseButton::Left,
                        ..
                    } => {
                        let size = window.window.inner_size();
                        if window.cursor.is_some_and(|pos| {
                            regia_editor::os_windows::outside_window(pos, [size.width, size.height])
                        }) {
                            self.drop_carry.release_outside(&self.egui_ctx, key, frame);
                        }
                    }
                    _ => {}
                }
                let _ = window.egui_winit.on_window_event(&window.window, event);
                if let Some(device_id) = carried_in {
                    let _ = window
                        .egui_winit
                        .on_window_event(&window.window, &carried_release(device_id));
                }
            }
        }
        // Input in a floated panel settles like input in the main window (ADR-10809).
        if is_user_input(event) {
            self.settle_until = Some(std::time::Instant::now() + SETTLE);
        }
        // One frame drives every window. While the main window is hidden the settle window runs
        // them at full rate; a frame per event would follow a fast mouse.
        if self.visibility.hidden() {
            self.settle_until = Some(std::time::Instant::now() + SETTLE);
        } else if let Some(main) = &self.window {
            main.request_redraw();
        }
    }
}

/// AppState helpers for PIE: request draining, the host mirror and the reload pause/resume.
impl AppState {
    /// A close was requested (window X or Escape): with unsaved level edits the shell prompts
    /// (`specs/19` § 7), otherwise the app exits cleanly (autosaves cleared — nothing to
    /// recover; a crashed session leaves them behind).
    fn request_close(&mut self) {
        // Every document with edits counts, not only the level stack.
        let dirty = !self.shell.unsaved_documents(self.app.world()).is_empty();
        if dirty {
            self.shell.prompt_close();
        } else {
            self.clean_exit();
        }
    }

    /// An agent asked the editor to quit: unlike a window close it never waits on a prompt.
    /// Unsaved level edits keep their autosaves so the next session can recover them.
    /// A dirty level is autosaved first, so the next launch recovers the newest edits.
    fn agent_quit(&mut self) {
        // The dock layout is saved into the project on every exit (ADR-2321).
        let _ = self.shell.save_layout_on_exit(self.app.world());
        let _clean = self.shell.prepare_agent_quit(self.app.world_mut());
        self.exit_requested = true;
    }

    /// Marks the exit and clears the autosaves (the user closed the editor deliberately), except
    /// the crash-recovery autosaves still on offer: they are the only copy of a crashed session.
    fn clean_exit(&mut self) {
        let _ = self.shell.save_layout_on_exit(self.app.world());
        self.shell.exit_cleanup_with(self.app.world_mut());
        self.exit_requested = true;
    }

    /// Acts on the unsaved-changes decision the shell collected during the last UI pass.
    fn apply_close_decision(&mut self) {
        match self.shell.take_close_decision() {
            Some(regia_editor::autosave::CloseDecision::SaveAndExit) => {
                // A clean level is not rewritten (an untitled one would land in assets/ for
                // nothing when only another document had edits).
                let level_dirty = self
                    .app
                    .world()
                    .get_resource::<UndoStack>()
                    .is_some_and(UndoStack::is_dirty);
                let toast = if level_dirty {
                    self.shell_save_level()
                } else {
                    "Saved".to_string()
                };
                if toast.starts_with("Saved") {
                    // The other open documents save too; a failure keeps the editor open.
                    match self.shell.save_other_documents(self.app.world_mut()) {
                        Ok(()) => self.clean_exit(),
                        Err(err) => self.shell.set_toast(format!("Save failed: {err}")),
                    }
                } else {
                    // The save failed (cancelled/IO): keep editing, surface why.
                    self.shell.set_toast(toast);
                }
            }
            Some(regia_editor::autosave::CloseDecision::DiscardAndExit) => self.clean_exit(),
            Some(regia_editor::autosave::CloseDecision::Cancel) => self.restart_normally = false,
            None => {}
        }
    }

    /// The shell's File → Save path, callable without the egui borrow (the close decision).
    fn shell_save_level(&mut self) -> String {
        // EditorShell::save_level is UI-private (it may open a dialog); drive the same level_io
        // path directly, reusing the shell only for the toast.
        let world = self.app.world_mut();
        let mut open = world
            .get_resource::<regia_editor::level_io::OpenLevel>()
            .cloned()
            .unwrap_or_else(|| regia_editor::level_io::new_level(world));
        let before = open.clone();
        // A level with no path yet: park it in the project's assets (unsaved-levels folder is
        // a later milestone); the dialog-free fallback keeps the close flow moving.
        if open.path.is_none()
            && let Some(root) = self.shell.project_root()
        {
            open.path = Some(regia_editor::level_io::free_untitled_level_path(
                &root.join("assets"),
            ));
        }
        let Some(path) = open.path.clone() else {
            return "Save canceled".into();
        };
        match regia_editor::level_io::save_level_documents(world, &open, &path) {
            Ok(saved) => {
                if let Some(root) = self.shell.project_root() {
                    regia_editor::autosave::clear_autosave_after_save(&root, &before, &path);
                }
                let mut open = open;
                open.path = Some(path.clone());
                world.insert_resource(open);
                regia_editor::terrain_tool::commit_terrain_save(world);
                // Clean only once the tile map is written too (ADR-7412).
                let tiles = saved.mark_saved(world);
                format!("Saved {}{tiles}", path.display())
            }
            Err(err) => format!("Save failed: {err}"),
        }
    }

    /// Applies every queued PIE request (toolbar buttons, `editor.*` agent calls) once, in order.
    fn apply_pie_requests(&mut self) {
        let requests = std::mem::take(
            &mut self
                .app
                .world_mut()
                .get_resource_or_insert_with::<PieRequests>(Default::default)
                .queue,
        );
        if requests.is_empty() {
            return;
        }
        let game = self.current_game();
        for request in requests {
            let toast =
                regia_editor::pie::apply_request(self.app.world_mut(), &mut self.pie, request, game.clone());
            self.shell.set_toast(toast);
        }
    }

    /// The game library PIE registers, refreshed after every accepted hot reload.
    fn current_game(&self) -> Option<regia_editor::pie::CurrentGame> {
        self.app
            .world()
            .get_resource::<regia_editor::pie::CurrentGame>()
            .cloned()
    }

    /// Mirrors the host's current game library into the edit world (before the first PIE start
    /// and after every accepted reload).
    fn refresh_current_game(&mut self) {
        let current = self.host.as_ref().and_then(|host| {
            host.current_exports()
                .map(|(exports, generation)| regia_editor::pie::CurrentGame {
                    exports,
                    generation,
                    package: host.package_name().to_string(),
                })
        });
        if let Some(current) = current {
            self.app.world_mut().insert_resource(current);
        }
    }

    /// Pauses a running PIE session while a hot-reload swap runs (specs/20 § 3 step 3).
    fn pause_pie_for_reload(&mut self) -> Option<PlayMode> {
        self.pie.as_mut().map(PieSession::pause_for_reload)
    }

    /// Resumes the PIE session a reload paused (specs/20 § 3 step 10).
    fn resume_pie_after_reload(&mut self, previous: Option<PlayMode>) {
        if let (Some(session), Some(previous)) = (&mut self.pie, previous) {
            session.resume_after_reload(previous);
        }
    }
}

/// Packs the tightly-copied rows of a surface readback into RGBA8, swapping the R and B
/// channels per pixel when the surface stores them as BGRA — the DX12/Metal order that
/// `regia_render::screenshot` already converts.
fn pack_copied_rows(mapped: &[u8], width: u32, height: u32, padded_row: u32, bgra: bool) -> Vec<u8> {
    let row = (width * 4) as usize;
    let mut rgba = Vec::with_capacity(row * height as usize);
    for y in 0..height as usize {
        let start = y * padded_row as usize;
        rgba.extend_from_slice(&mapped[start..start + row]);
    }
    if bgra {
        for px in rgba.as_chunks_mut::<4>().0 {
            px.swap(0, 2);
        }
    }
    rgba
}

/// Maps the copy buffer and packs tightly-packed sRGB RGBA8 (converting BGRA surfaces).
/// Whether `format` stores pixels B,G,R,A (DX12 and Metal surfaces) rather than R,G,B,A:
/// the pack step swaps channels 0 and 2 for these (`regia_render::screenshot` converts the
/// same way). A pure function so the format set is unit-tested on every host (a
/// `matches!` arm dropped from the wiring must fail the suite anywhere).
fn is_bgra(format: wgpu::TextureFormat) -> bool {
    matches!(
        format,
        wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Bgra8UnormSrgb
    )
}

fn read_back(
    device: &wgpu::Device,
    buffer: wgpu::Buffer,
    width: u32,
    height: u32,
    padded_row: u32,
    format: wgpu::TextureFormat,
) -> Result<regia_render::CapturedImage, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    buffer.slice(..).map_async(wgpu::MapMode::Read, move |r| {
        let _ = tx.send(r);
    });
    regia_render::screenshot::wait_for_readback(device)?;
    rx.try_recv()
        .map_err(|_| "the map callback did not run".to_string())?
        .map_err(|e| format!("readback failed: {e}"))?;
    let mapped = buffer
        .slice(..)
        .get_mapped_range()
        .map_err(|e| format!("map failed: {e:?}"))?;
    let bgra = is_bgra(format);
    let rgba = pack_copied_rows(&mapped, width, height, padded_row, bgra);
    Ok(regia_render::CapturedImage { width, height, rgba })
}

impl Drop for EditorState {
    fn drop(&mut self) {
        self.play_gpu = None;
        self.os_drop = None;
        self.os_accessibility = None;
        release_for_exit(&mut self.wgpu, &mut self.window, &mut self.egui_winit);
    }
}

/// The full teardown order: GPU surface, then the window, then the clipboard owner (`egui_winit`).
///
/// Regression (v0.2.4 retest, Wayland): `EventLoop::run_app` consumes the loop, so winit closes the
/// Wayland connection when it returns, while `EditorState` is still alive in `main`. The
/// `smithay-clipboard` worker inside `egui_winit::State` then destroyed its primary-selection
/// manager on a dead connection and the process died with SIGSEGV after `quit.request`. This
/// runs from `ApplicationHandler::exiting`, while the connection is still open; `Drop` repeats
/// it as a no-op fallback.
fn release_for_exit<G, W, C>(gpu: &mut Option<G>, window: &mut Option<W>, clipboard: &mut Option<C>) {
    release_surface_then_window(gpu, window);
    *clipboard = None;
}

/// Drops the GPU state, whose surface uses the window's native handle, and then the window.
///
/// `EditorState` declares `window` before `wgpu`, and fields drop in declaration order, so
/// without this the window would be destroyed first and the surface would then release a dead
/// native handle. The surface also holds its own clone of the window (no raw handles, no
/// `unsafe`), so it cannot outlive it either way.
fn release_surface_then_window<G, W>(gpu: &mut Option<G>, window: &mut Option<W>) {
    *gpu = None;
    *window = None;
}

impl EditorState {
    /// One window event, drawing the frame for a redraw. [`gpu_recovery::guard`] runs it.
    ///
    /// [`gpu_recovery::guard`]: regia_editor::gpu_recovery::guard
    fn handle_window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        if self.observe_pending
            && let Some(window) = &self.window
        {
            self.observe_pending = false;
            observe_main_window(window, self.app.app.world_mut());
        }
        // A floated panel's OS window (ADR-7821).
        if let Some(at) = self.os_windows.iter().position(|w| w.window.id() == window_id) {
            self.on_os_window_event(at, &event);
            return;
        }
        // Another window's events (the play window's) never reach the editor's egui or shortcuts.
        if self
            .window
            .as_ref()
            .is_some_and(|window| window.id() != window_id)
        {
            self.on_play_window_event(event_loop, window_id, &event);
            return;
        }
        if self.egui_winit.is_none() || self.window.is_none() {
            return;
        }
        note_visibility(&mut self.visibility, &event);
        self.sync_main_visibility(std::time::Instant::now());
        let (Some(egui_winit), Some(window)) = (&mut self.egui_winit, &self.window) else {
            return;
        };

        // A drag that left the main window carries its payload to the window it is dropped on;
        // one carried here from another window lands (ADR-7821).
        let mut carried_in = None;
        if cancels_drop_carry(&event) {
            self.drop_carry.cancel(&self.egui_ctx);
        }
        match &event {
            WindowEvent::CursorLeft { .. } => self.main_cursor = Some([-1.0, -1.0]),
            WindowEvent::CursorEntered { .. } => self.main_cursor = None,
            WindowEvent::CursorMoved { device_id, position } => {
                self.main_cursor = Some([position.x, position.y]);
                if self
                    .drop_carry
                    .entered(&self.egui_ctx, MAIN_WINDOW_KEY, self.app.frame_count)
                {
                    carried_in = Some(*device_id);
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                if let Some(digit) = keypad_digit(event.physical_key) {
                    self.keypad_digits.press(digit);
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: winit::event::MouseButton::Left,
                ..
            } => {
                let size = window.inner_size();
                if self.main_cursor.is_some_and(|pos| {
                    regia_editor::os_windows::outside_window(pos, [size.width, size.height])
                }) {
                    self.drop_carry
                        .release_outside(&self.egui_ctx, MAIN_WINDOW_KEY, self.app.frame_count);
                }
            }
            _ => {}
        }
        let response = egui_winit.on_window_event(window, &event);
        // Input draws now and opens the settle window, realtime or not (ADR-10809). Before, an
        // editor with realtime off saw a click only at the next 1 Hz keep-alive.
        if response.repaint && is_user_input(&event) {
            self.settle_until = Some(std::time::Instant::now() + SETTLE);
            if self.visibility.hidden() {
                self.hidden_pacer.wake();
            } else {
                window.request_redraw();
            }
        }
        if let Some(pose) = regia_editor::brush_stroke::pen_pose_from_winit(&event) {
            self.app.app.world_mut().insert_resource(pose);
        }
        if let Some(device_id) = carried_in {
            let _ = egui_winit.on_window_event(window, &carried_release(device_id));
            window.request_redraw();
        }

        if response.consumed && !matches!(event, WindowEvent::CloseRequested) {
            return;
        }

        match event {
            WindowEvent::CloseRequested => self.app.request_close(),
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        logical_key: Key::Named(NamedKey::F11),
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            } if self.egui_ctx.input(|i| {
                regia_editor::os_input::primary_held(i.modifiers, regia_editor::os_input::KeyOs::host())
                    && i.modifiers.alt
            }) =>
            {
                self.app
                    .app
                    .world_mut()
                    .insert_resource(regia_editor::code_reload::CompileRequest(true));
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        logical_key: Key::Named(NamedKey::F1),
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            } if self.egui_ctx.input(|i| {
                regia_editor::play_input::is_release_key(
                    true,
                    i.modifiers.shift,
                    i.modifiers.ctrl,
                    i.modifiers.alt,
                )
            }) =>
            {
                self.apply_play_capture(regia_editor::play_input::CaptureEvent::ReleaseKey);
            }
            WindowEvent::Focused(false) => {
                self.apply_play_capture(regia_editor::play_input::CaptureEvent::Lost);
            }
            // The user may have changed the keyboard layout while another window had the focus.
            WindowEvent::Focused(true) => {
                regia_editor::letter_keys::refresh_labels(self.app.app.world_mut());
            }
            WindowEvent::KeyboardInput {
                event:
                    KeyEvent {
                        logical_key: Key::Named(NamedKey::Escape),
                        state: ElementState::Pressed,
                        ..
                    },
                ..
            } => {
                // Panels and an open drawer use Escape first. With a play session running,
                // Escape stops it (`specs/19` § 4); otherwise it asks to close like the window's
                // close button. Play stops before the full-screen viewport ends (ADR-7753).
                match regia_editor::workspaces::escape_action_full(
                    self.app.pie.is_some(),
                    regia_editor::drawers::drawer_open(self.app.app.world())
                        || regia_editor::first_hour_guide::wants_escape(self.app.app.world())
                        || self.egui_ctx.egui_wants_keyboard_input(),
                    regia_editor::workspaces::fullscreen_in(self.app.app.world()),
                ) {
                    regia_editor::shell::EscapeAction::Ignore => {}
                    regia_editor::shell::EscapeAction::StopPlay => self
                        .app
                        .app
                        .world_mut()
                        .get_resource_or_insert_with::<PieRequests>(Default::default)
                        .push(regia_editor::pie::PieRequest::Stop),
                    regia_editor::shell::EscapeAction::Close => self.app.request_close(),
                    regia_editor::shell::EscapeAction::LeaveFullscreen => {
                        regia_editor::workspaces::ViewRequests::push(
                            self.app.app.world_mut(),
                            regia_editor::workspaces::ViewRequest::LeaveFullscreen,
                        )
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                // A window system may still ask a hidden window to redraw: `about_to_wait` runs its
                // frames (ADR-16811).
                if self.visibility.hidden() {
                    return;
                }
                self.frame_driver.frame_ran(
                    std::time::Instant::now(),
                    regia_editor::play_window::FrameSource::EditorWindow,
                );
                self.editor_frame(event_loop, None);
            }
            WindowEvent::Resized(size) => {
                // Reconfigure the main swapchain immediately so compositors that never signal
                // `Outdated` (Wayland WSI) follow the window's inner size (ADR-13681).
                if let Some(wgpu) = &mut self.wgpu
                    && sync_surface_size(&mut wgpu.config, size.width, size.height)
                {
                    wgpu.surface.configure(&wgpu.device, &wgpu.config);
                }
                if self.launch_unplaced && place_on_known_monitor(event_loop, &mut self.app, &self.window) {
                    self.launch_unplaced = false;
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                    observe_main_window(window, self.app.app.world_mut());
                }
            }
            // The window state saved on exit follows the window (ADR-7753).
            WindowEvent::Moved(_) => {
                if let Some(window) = &self.window {
                    observe_main_window(window, self.app.app.world_mut());
                }
            }
            _ => {}
        }
    }
}

impl AppState {
    /// Saves the open documents to a recovery folder and ends the session. `main` starts the next
    /// one when the recorded event says so.
    fn end_after_device_loss(&mut self, loss: &regia_editor::gpu_recovery::Loss) {
        let world = self.app.world_mut();
        let documents = self.shell.recovery_snapshots(world);
        self.device_lost = Some(regia_editor::gpu_recovery::handle_loss(world, loss, documents));
        self.exit_requested = true;
    }
}

impl ApplicationHandler<Wake> for EditorState {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none() {
            self.init_wgpu(event_loop);
            regia_editor::launch_timing::note_ready(self.app.app.world_mut());
            // macOS: the editor's menus in the native menu bar, replacing winit's default menu,
            // whose Quit skipped the unsaved-changes prompt (ADR-10152). Nothing elsewhere.
            let wake = self
                .app
                .app
                .world()
                .get_resource::<regia_editor::spacemouse::SpaceMouseWaker>()
                .map(|waker| Arc::clone(&waker.0));
            if regia_editor::os_input::install_native_menu_bar(wake) {
                tracing::info!(target: "regia_editor", "native menu bar installed");
            }
        }
    }

    /// Every exit ends here with the display connection still open: release the Wayland
    /// clipboard worker now, not in `main` after `run_app` has closed the connection.
    fn exiting(&mut self, event_loop: &ActiveEventLoop) {
        // An exit with the play window open never runs the close path that remembers its
        // geometry: close it through the state machine once, then write
        // the preferences the close touched.
        if self.play_window.id().is_some() && self.app.device_lost.is_none() {
            let mut platform = WinitPlayWindow {
                event_loop,
                device: self.render_device.as_ref(),
                gpu: &mut self.play_gpu,
                editor: self.window.as_deref(),
            };
            self.play_window
                .sync(self.app.app.world_mut(), None, &mut platform);
            regia_editor::editor_prefs::persist_prefs(self.app.app.world_mut());
        }
        // The view state's last changes (ADR-7275). A finished play-on-start run saves nothing.
        if !regia_editor::launch_timing::suppresses_saves(self.app.app.world()) {
            regia_editor::view_state::flush(self.app.app.world_mut());
        }
        // The drop listener reads the window's Wayland connection: stop it while that is open.
        self.os_drop = None;
        self.os_accessibility = None;
        // The pipelines this session compiled are kept for the next launch (ADR-8886; nothing is
        // written when nothing is new, and never after a device loss), then the install lets go
        // of the device so no Vulkan device waits in the process's exit handlers for it.
        if let Some(Err(err)) = regia_render::pipeline_cache::save_installed() {
            tracing::warn!(target: "regia_editor", "pipeline cache save at exit failed: {err}");
        }
        regia_render::pipeline_cache::uninstall();
        // The last viewport frame (the exit thumbnail's source) holds a target on the device.
        regia_editor::last_viewport_frame::clear(self.app.app.world_mut());
        self.overlay_blur = regia_editor::overlay_backdrop::BackdropBlur::default();
        self.play_gpu = None;
        // Floated panels' windows: each surface drops before its window (field order).
        self.os_windows.clear();
        self.render_device = None;
        release_for_exit(&mut self.wgpu, &mut self.window, &mut self.egui_winit);
    }

    /// Raw mouse motion goes to the play world while the play window holds the mouse (ADR-7272).
    fn device_event(&mut self, event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta } = event
            && self.play_window.captured()
            && let Some(id) = self.play_window.id()
        {
            self.deliver_play_window_event(
                event_loop,
                id,
                PlayWindowEvent::MouseMotion {
                    dx: delta.0,
                    dy: delta.1,
                },
            );
        }
    }

    /// Every frame is drawn from here, so a lost device ends the session from here too.
    fn window_event(&mut self, event_loop: &ActiveEventLoop, window_id: WindowId, event: WindowEvent) {
        if self.app.device_lost.is_some() {
            return;
        }
        let loss = regia_editor::gpu_recovery::guard(|| {
            regia_editor::gpu_recovery::run_rehearsal(self.app.app.world_mut(), self.render_device.as_ref());
            self.handle_window_event(event_loop, window_id, event);
        });
        if let Some(loss) = loss {
            self.app.end_after_device_loss(&loss);
            event_loop.exit();
        }
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, wake: Wake) {
        // An egui request from another thread: `about_to_wait` runs next and draws it when due.
        if wake == Wake::Egui {
            return;
        }
        // A SpaceMouse sample or hot-plug, or an agent request (the waker): draw a frame now and
        // settle after it (ADR-10809).
        if let Some(window) = &self.window {
            let now = std::time::Instant::now();
            self.settle_until = Some(now + SETTLE);
            if self.visibility.hidden() {
                self.hidden_pacer.wake();
            } else {
                window.request_redraw();
                self.visibility.redraw_asked(now);
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        // The device can also be lost between frames.
        if self.app.device_lost.is_none()
            && let Some(loss) = regia_editor::gpu_recovery::guard(|| {})
        {
            self.app.end_after_device_loss(&loss);
        }
        // The shell decided the app should exit (close decision or a clean close request).
        if self.app.exit_requested {
            event_loop.exit();
            return;
        }
        if self.window.is_none() {
            return;
        }
        let now = std::time::Instant::now();
        self.poll_windows(now);
        if self.visibility.hidden() {
            // A hidden window's frames run from here, not from `window_event`.
            if let Some(loss) = regia_editor::gpu_recovery::guard(|| self.hidden_tick(event_loop, now)) {
                self.app.end_after_device_loss(&loss);
                event_loop.exit();
            }
            return;
        }
        // Repaint cadence: full rate while the viewport is realtime, PIE is playing, or the
        // settle window after input or an agent request is open (ADR-10809); otherwise a 1 Hz
        // keep-alive (cheap egui frames, agent edits become visible within a second, idle CPU
        // stays low — specs/19 § 8 M10). The redraw is only requested when the
        // deadline passed, so a quiet editor blocks in the event loop instead of spinning.
        let playing = self.playing();
        let measuring = regia_editor::launch_timing::wants_frames(self.app.app.world());
        let realtime = self.realtime();
        // The keep-alive is 1 Hz: the offscreen forward pass rebuilds its pipelines per call
        // (M5's readback path), so a 4 Hz wake would still cost ~15% CPU. User interaction and
        // egui repaint requests still draw at full rate, each when its delay ends (ADR-10809). A
        // floated panel's OS window asks through the same callback (ADR-7821).
        // Wake for the keep-alive, or sooner for a delayed egui request. The wait is committed
        // with the read, so a request from another thread while the loop sleeps wakes it
        // (ADR-10865).
        let keep_alive = now + std::time::Duration::from_secs(1);
        let (egui_wake, wake) = commit_egui_wait(&self.egui_wake, now, keep_alive);
        let due = editor_redraw_due(
            self.occluded,
            playing || realtime || settling(self.settle_until, now) || measuring,
            egui_wake.is_some_and(|at| at <= now),
            now.duration_since(self.last_redraw),
        );
        if due {
            self.last_redraw = now;
            if let Some(window) = &self.window {
                window.request_redraw();
                self.visibility.redraw_asked(now);
            }
            if let Some(play) = &mut self.play_gpu {
                play.window.request_redraw();
                play.visibility.redraw_asked(now);
            }
        }
        // A redraw the window system withholds shows that the window is hidden.
        let wake = self
            .visibility
            .stall_at()
            .map_or(wake, |stall_at| stall_at.min(wake));
        event_loop.set_control_flow(ControlFlow::WaitUntil(wake));
    }
}

struct Args {
    exit_after: Option<u64>,
    game: Option<String>,
    project: Option<String>,
    /// `--headless`: no window, offscreen views (ADR-2412).
    headless: bool,
    /// `--no-gpu` (headless only): no device; view methods answer `editor_headless`.
    no_gpu: bool,
    /// `--exit-on-stdin-eof` (headless only): end, saving, when stdin reaches its end (ADR-2821).
    exit_on_stdin_eof: bool,
    /// `--safe-mode`: suppress project code and automatic restores.
    safe_mode: bool,
    /// Explicit normal restart after the recovery prompt.
    normal_mode: bool,
    /// `--play-on-start`: open the default level and start play (ADR-16417).
    play_on_start: bool,
    /// `--exit-after-play-frames N`. `None` means 1 when play-on-start is set.
    exit_after_play_frames: Option<u64>,
    /// `--timing-stamp PATH`.
    timing_stamp: Option<String>,
    /// `--timing-cold`: the stamp records that the page cache was dropped.
    timing_cold: bool,
    /// `--after-device-loss JSON`: the loss this session was started after (ADR-16809).
    after_device_loss: Option<String>,
    /// `--evict-pages PATH`, repeatable. Advise the kernel to drop those pages, then exit.
    evict_pages: Vec<String>,
    /// `--render-job` with `--level` (headless only): render the job and exit (ADR-16650).
    render_job: Option<regia_editor::path_shot::RenderJobRequest>,
    /// `--graphics-backend NAME`: wins over the `graphics.backend` preference for this launch.
    graphics_backend: Option<regia_render::startup_ladder::BackendChoice>,
}

/// The line `--version`/`-V` prints: `regia-editor <version> (<short commit>)`, in a release build
/// `regia-editor <version> (<release tag>, <short commit>)`.
fn version_line() -> String {
    version_line_for(regia_core::engine_version::SNAPSHOT_TAG)
}

/// [`version_line`] for a build released as `tag`.
fn version_line_for(tag: Option<&str>) -> String {
    format!(
        "regia-editor {} ({}{})",
        env!("CARGO_PKG_VERSION"),
        tag.map(|tag| format!("{tag}, ")).unwrap_or_default(),
        env!("REGIA_EDITOR_GIT_SHORT")
    )
}

/// What `--help`/`-h` prints.
fn help_text() -> String {
    format!(
        "{version}
The Regia Engine editor.

Usage: regia-editor [OPTIONS] [PROJECT]

Arguments:
  [PROJECT]                     A project folder or its manifest to open

Options:
  --project <DIR>               Open this project (wins over PROJECT)
  --game <CRATE>                Host this game crate's library for hot reload
  --headless                    Run without a window (agent protocol only)
  --no-gpu                      Run without a render device
  --exit-after-frames <N>       Quit after N frames
  --exit-on-stdin-eof           Quit when standard input closes
  --render-job <FILE>           Render a .render_job.ron and exit (with --headless)
  --level <LEVEL>               The level --render-job renders (default: the startup level)
  --safe-mode                   Start with the defaults and the agent listener off
  --normal-mode                 Start normally even after failed starts
  {language} <CODE>      Use this interface language
  {backend} <NAME>     Start on auto, vulkan, dx12 or metal
  -h, --help                    Print this help and exit
  -V, --version                 Print the version and exit",
        version = version_line(),
        language = regia_editor::l10n::runtime::LANGUAGE_FLAG,
        backend = regia_editor::editor_prefs::GRAPHICS_BACKEND_FLAG,
    )
}

/// The text for an information flag among `args` (the command line without the program name):
/// the version line for `--version`/`-V`, the help for `--help`/`-h`, `None` to start the editor.
/// The first information flag wins.
fn info_flag_output(args: impl IntoIterator<Item = String>) -> Option<String> {
    args.into_iter().find_map(|arg| match arg.as_str() {
        "--version" | "-V" => Some(version_line()),
        "--help" | "-h" => Some(help_text()),
        _ => None,
    })
}

/// The `--render-job` request in `args` (the command line without the program name), `None` when
/// neither of its flags is given.
///
/// # Errors
/// A one-line message for a flag without its value, or a combination that cannot render.
fn render_job_args(args: &[String]) -> Result<Option<regia_editor::path_shot::RenderJobRequest>, String> {
    let value = |flag: &str| -> Result<Option<String>, String> {
        let Some(at) = args.iter().position(|arg| arg == flag) else {
            return Ok(None);
        };
        match args.get(at + 1) {
            Some(value) if !value.is_empty() && !value.starts_with("--") => Ok(Some(value.clone())),
            _ => Err(format!("{flag} needs a value")),
        }
    };
    let has = |flag: &str| args.iter().any(|arg| arg == flag);
    let level = value("--level")?;
    let Some(file) = value("--render-job")? else {
        return match level {
            Some(_) => Err("--level needs --render-job".into()),
            None => Ok(None),
        };
    };
    if !has("--headless") {
        return Err("--render-job needs --headless".into());
    }
    if has("--safe-mode") {
        return Err("--render-job does not run in safe mode, which turns the render host off".into());
    }
    Ok(Some(regia_editor::path_shot::RenderJobRequest { file, level }))
}

fn parse_args() -> Args {
    let args: Vec<String> = std::env::args().collect();
    let render_job = match render_job_args(&args[1..]) {
        Ok(request) => request,
        Err(message) => {
            eprintln!("regia-editor: {message}");
            std::process::exit(regia_editor::path_shot::EXIT_BAD_INPUT);
        }
    };
    let mut exit_after = None;
    let mut game = None;
    let mut project = None;
    let mut open_arg = None;
    let mut headless = false;
    let mut no_gpu = false;
    let mut exit_on_stdin_eof = false;
    let mut safe_mode = false;
    let mut normal_mode = false;
    let mut play_on_start = false;
    let mut exit_after_play_frames = None;
    let mut timing_stamp = None;
    let mut timing_cold = false;
    let mut after_device_loss = None;
    let mut evict_pages = Vec::new();
    let mut graphics_backend = None;
    let mut i = 1;
    while i < args.len() {
        if args[i] == "--safe-mode" {
            safe_mode = true;
            i += 1;
            continue;
        }
        if args[i] == "--normal-mode" {
            normal_mode = true;
            i += 1;
            continue;
        }
        // `--no-update-check` (ADR-16006): no network update check in this run, a play-in-editor
        // game's included (they share the process-wide switch).
        if args[i] == regia_core::update_check::NO_UPDATE_CHECK_FLAG {
            regia_core::update_check::disable();
            i += 1;
            continue;
        }
        if args[i] == "--headless" {
            headless = true;
            i += 1;
            continue;
        }
        if args[i] == "--no-gpu" {
            no_gpu = true;
            i += 1;
            continue;
        }
        if args[i] == "--exit-on-stdin-eof" {
            exit_on_stdin_eof = true;
            i += 1;
            continue;
        }
        if args[i] == regia_editor::gpu_recovery::RESTART_FLAG && i + 1 < args.len() {
            after_device_loss = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        if args[i] == "--exit-after-frames" && i + 1 < args.len() {
            exit_after = args[i + 1].parse::<u64>().ok();
            i += 2;
            continue;
        }
        if args[i] == "--play-on-start" {
            play_on_start = true;
            i += 1;
            continue;
        }
        if args[i] == "--exit-after-play-frames" && i + 1 < args.len() {
            exit_after_play_frames = args[i + 1].parse::<u64>().ok();
            i += 2;
            continue;
        }
        if args[i] == "--timing-stamp" && i + 1 < args.len() {
            timing_stamp = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        if args[i] == "--timing-cold" {
            timing_cold = true;
            i += 1;
            continue;
        }
        if args[i] == "--evict-pages" && i + 1 < args.len() {
            evict_pages.push(args[i + 1].clone());
            i += 2;
            continue;
        }
        // Read by `render_job_args`; their values are not a launcher path.
        if args[i] == "--render-job" || args[i] == "--level" {
            i += 2;
            continue;
        }
        if args[i] == regia_editor::editor_prefs::GRAPHICS_BACKEND_FLAG {
            let name = args.get(i + 1).map_or("", String::as_str);
            graphics_backend = regia_render::startup_ladder::BackendChoice::parse(name);
            if graphics_backend.is_none() {
                eprintln!(
                    "regia-editor: {} takes auto, vulkan, dx12 or metal, not `{name}`",
                    args[i]
                );
                std::process::exit(2);
            }
            i += 2;
            continue;
        }
        // `--editor-language <tag>` is read by `EditorLanguageHints::from_process`; its value is
        // not a launcher path.
        if args[i] == regia_editor::l10n::runtime::LANGUAGE_FLAG {
            i += 2;
            continue;
        }
        if args[i] == "--game" && i + 1 < args.len() {
            game = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        if args[i] == "--project" && i + 1 < args.len() {
            project = Some(args[i + 1].clone());
            i += 2;
            continue;
        }
        // A bare path from a desktop launcher (`Exec=... %F`, ADR-20000); `--project` wins.
        if open_arg.is_none() && !args[i].starts_with('-') {
            open_arg = regia_editor::app_icon::project_from_open_arg(std::path::Path::new(&args[i]))
                .map(|p| p.display().to_string());
        }
        i += 1;
    }
    let project = project.or(open_arg);
    Args {
        exit_after,
        game,
        project,
        headless,
        no_gpu,
        exit_on_stdin_eof,
        safe_mode,
        normal_mode,
        play_on_start,
        exit_after_play_frames,
        timing_stamp,
        timing_cold,
        after_device_loss,
        evict_pages,
        render_job,
        graphics_backend,
    }
}

/// Insert the launch-timing resource when a measuring flag is set.
fn install_launch_timing(app: &mut App, args: &Args) {
    let Some(options) = regia_editor::launch_timing::options_from_flags(
        args.play_on_start,
        args.exit_after_play_frames,
        args.timing_stamp.as_deref(),
        args.timing_cold,
        args.project.as_deref(),
    ) else {
        return;
    };
    regia_editor::launch_timing::install(app.world_mut(), options);
}

/// The edit world: minimal app + scene + agent protocol, with the editor's resources and the
/// `editor.*` extension methods installed.
fn edit_app(
    project: Option<&std::path::Path>,
    spacemouse_waker: Option<regia_editor::spacemouse::SpaceMouseWaker>,
    safe_mode: regia_editor::safe_mode::SafeMode,
    previous_unclean: bool,
) -> (App, Entity) {
    let mut app = App::new();
    let safe = safe_mode.enabled;
    // Acquire ownership before project plugins discover and load code, and before the
    // agent advertises an endpoint in a directory a live editor may already own.
    let mut restricted = false;
    let agent_project = if safe {
        project.map(std::path::Path::to_path_buf)
    } else {
        regia_agent::endpoint::resolve_project_dir(project)
    };
    if let Some(root) = agent_project
        .as_deref()
        .filter(|p| regia_core::brand::is_project_root(p))
    {
        match regia_editor::guarded_save::ProjectSession::open(root) {
            Ok(session) => {
                restricted = session.read_only();
                app.insert_resource(session);
            }
            Err(err) => {
                tracing::warn!(target: "regia_editor", "{err}");
                restricted = true;
            }
        }
        if restricted {
            app.insert_resource(regia_agent::PerUserAgentEndpoint);
        }
    }
    app.insert_resource(safe_mode);
    app.insert_resource(regia_editor::window_session::PreviousSession {
        unclean: previous_unclean,
    });
    app.add_plugins(MinimalPlugins);
    // The editor has a minimal app rather than DefaultPlugins. Share the logging profiler
    // with both the Profiler panel and the existing profiler.* agent methods.
    let profiler = regia::frame_profiler();
    app.insert_resource(regia::Profiler(profiler.clone()))
        .insert_resource(regia::telemetry::SpanProfiler(profiler))
        .add_systems(Last, |profiler: Res<regia::Profiler>| profiler.0.end_frame());
    // Native crash capture with the game defaults (Linux on, Windows opt-in). The monitor child
    // is started by `run_crash_monitor_if_requested` at the top of `main` (ADR-3931).
    app.add_plugins(regia_framework::feedback::FeedbackPlugin {
        config: regia_editor::crash_reports::editor_feedback_config(),
    });
    app.add_plugins(regia_scene::ScenePlugin);
    // SpaceMouse viewport navigation (specs/29): device samples wake the event loop.
    if let Some(waker) = spacemouse_waker {
        app.insert_resource(waker);
    }
    app.add_plugins(regia_editor::spacemouse::SpaceMousePlugin::default());
    // Live asset reload (specs/12 § 8): the asset server's messages and status in the edit
    // world, fed by the editor's live cooker (started when a project opens), engine shader
    // swaps for the viewport renderers.
    app.insert_resource(regia_asset::ExternalReloadSource)
        .insert_resource(regia_editor::asset_watch::LiveAssetReload::from_env())
        .add_plugins(regia_asset::AssetPlugin {
            settings: regia_asset::AssetServerSettings {
                project_root: project
                    .map_or_else(regia_asset::detect_project_root, std::path::Path::to_path_buf),
                platform: regia_asset::current_platform(),
                content_dir: None,
            },
        })
        .init_resource::<regia_render::shader_reload::ShaderReloadJobs>()
        .add_systems(Update, regia_render::shader_reload::reload_engine_shaders);
    if let Some(project) = project {
        app.insert_resource(regia_agent::AgentSettings {
            project_dir: Some(project.to_path_buf()),
        });
    }
    if !safe
        && (!restricted
            || app
                .world()
                .contains_resource::<regia_editor::guarded_save::ProjectSession>())
    {
        app.add_plugins(regia_agent::AgentPlugin);
    }
    // Lua script mods: the host, the `lua.*` agent methods and the script-component types
    // (ADR-3356). `mods/` of the open project loads below, once a project is open.
    if !safe {
        regia_editor::lua_mods::install(&mut app);
    }
    // `procgen.plant_build` writes through the asset pipeline (spec 68 § 6.3).
    app.insert_resource(regia_agent::PlantExportHook {
        write: regia_asset_pipeline::plant_export::host_write,
        load_mesh: regia_asset_pipeline::plant_export::host_load_mesh,
        load_plant: regia_asset_pipeline::plant_import::host_load_plant,
    });
    // `foliage.auto_rig` and `foliage.adopt` rig and cook through the asset pipeline (spec 141, ADR-10995).
    app.insert_resource(regia_agent::FoliageRigHook {
        auto_rig: regia_asset_pipeline::plant_dynamics::host::auto_rig_answer,
        adopt: regia_asset_pipeline::plant_dynamics::host::adopt_answer,
    });
    // `mesh.bake_maps` traces through the asset pipeline (ADR-15356).
    app.insert_resource(regia_agent::MeshBakeHook {
        bake: regia_asset_pipeline::mesh_map_bake::agent_bake,
        batch: regia_asset_pipeline::mesh_map_bake::agent_bake_batch,
        stale: regia_asset_pipeline::mesh_map_bake::agent_stale,
    });
    // `import.gltf` and `import.obj` in `fuzz.targets` (ADR-2084).
    regia_editor::import_fuzz::install(app.world_mut());
    // `editor.prefs`, `editor.keymap`, `editor.layout` (ADR-2321).
    regia_editor::baseline_fuzz::install(app.world_mut());
    // `editor.view_state`, `editor.autosave_index`, `editor.tool_manifest`.
    regia_editor::state_fuzz::install(app.world_mut());
    // Per-user preferences, keymap and default layout (ADR-2321); the shell reads them on its
    // first frame and writes them when they change.
    app.world_mut()
        .insert_resource(regia_editor::editor_prefs::EditorConfigPaths::user());
    regia_editor::editor_prefs::load_prefs(app.world_mut());
    regia_editor::editor_keymap::load_keymap(app.world_mut());
    // The start-up language hints (spec 126 § 7.4): flag, environment, operating system.
    app.world_mut()
        .insert_resource(regia_editor::l10n::EditorLanguageHints::from_process(
            &std::env::args().collect::<Vec<_>>(),
        ));
    // Extensions: `editor` audience, dynamic libraries behind the ABI stamp (specs/57).
    if !safe && !restricted {
        app.add_plugins(regia_editor::extension::EditorExtensionPlugin {
            project: project.map(std::path::Path::to_path_buf),
            target_dir: None,
            engine_dir: regia_editor::extension::host::default_engine_dir(),
            linked: Vec::new(),
        });
    }
    // `quit.request` has no platform runner behind it here: the editor turns it into an exit.
    regia_editor::quit::install(&mut app);
    // The game's renderer and its VFX layer (placed decals, particles): the viewport renders
    // through this `RuntimeRenderer`, so whatever draws in the game draws here.
    app.init_resource::<regia_render::RuntimeRenderer>()
        .init_resource::<regia_render::ExtractedFrame>()
        .add_plugins((regia_vfx::VfxPlugin, regia_vfx::VfxRuntimePlugin))
        // Start the warm queue before `VfxRuntimePlugin` runs in `Update` (KIF-1153).
        .add_systems(PreUpdate, regia_editor::play_warm::ensure_warm_queue_system)
        // The next play session's renderer, warmed for a game camera off the UI thread (PO-323).
        .add_systems(Update, regia_editor::play_warm::tick);

    // Editor resources the panels and the agent surface share.
    let window_marker = app.world_mut().spawn(regia_platform::PrimaryWindow).id();
    app.init_resource::<regia_render::ScreenshotRequests>()
        .init_resource::<UndoStack>()
        .init_resource::<regia_editor::selection::Selection>()
        .init_resource::<regia_editor::viewport::EditorCamera>()
        .init_resource::<regia_editor::viewport::GizmoState>()
        .init_resource::<ViewportSettings>()
        .init_resource::<regia_editor::pie::PieRequests>()
        .init_resource::<regia_editor::pie::PieStatus>()
        .init_resource::<regia_editor::pie_net::PieNet>()
        .init_resource::<regia_editor::prefab_edit::PrefabEditMode>()
        .insert_resource(regia_editor::agent_ext::EditorProject {
            root: project.map(std::path::Path::to_path_buf),
        });
    regia_editor::level_io::prepare_level_world(app.world_mut());
    let open = regia_editor::level_io::new_level(app.world_mut());
    app.world_mut().insert_resource(open);
    // Camera rig components are level content (`regia_framework::camera`): register the
    // types so the inspector and `scene.add_component` can author them. Their *systems* stay
    // out of the edit world (registering types runs no schedules).
    app.register_type::<regia_framework::camera::CameraRig>()
        .register_type::<regia_framework::camera::CameraMode>()
        .register_type::<regia_framework::camera::ThirdPerson>()
        .register_type::<regia_framework::camera::Overhead>()
        .register_type::<regia_framework::camera::FirstPerson>()
        .register_type::<regia_framework::camera::Free>()
        .register_type::<regia_framework::camera::ChaseCamera>()
        // Greybox shapes (Create ▸ Shape, `scene.spawn_primitive`) are level content too.
        .register_type::<regia_render::Primitive>()
        // The selection-root marker is saved with the level (ADR-7769).
        .register_type::<regia_editor::selection::EditorSelectionRoot>()
        .register_type::<regia_ai::smart_object::SmartObject>()
        .register_type::<regia_ai::smart_object::SmartObjectSlot>()
        // Logic authored on prefab and level entities (P-165, ADR-8566).
        .register_type::<regia_ai::logic::LogicGraphRef>()
        .register_type::<regia_ai::logic::LogicLocalOverride>()
        .register_type::<regia_ai::logic::LogicOverrideValue>()
        .init_resource::<regia_editor::state_tree_panel::StateTreePanel>()
        .init_resource::<regia_editor::smart_object_panel::SmartObjectPanel>()
        .init_resource::<regia_editor::camera_panel::CameraPanel>();
    // The Cameras panel's page: the registry and hot reload of `.camera.ron`, no driver. The edit
    // world has no game code, so it cannot know a game's director hook names.
    app.add_plugins(regia_framework::camera::load::CameraAssetsPlugin);
    // The open level's lightmap and its receivers, as in a game (ADR-2635).
    regia_editor::lightmap_panel::install_level_lightmaps(&mut app);
    app.world_mut()
        .resource_mut::<regia_framework::camera::director::CameraHooks>()
        .accept_any_name();
    // `--project` opens the folder and, when Regia.toml names one, the startup level.
    // A refused or unconfirmed startup project leaves the project browser visible.
    if let Some(project) = project {
        let opened = match regia_editor::project_upgrade::open_initial_project(app.world_mut(), project) {
            Ok(opened) => {
                if let Some(warning) = opened.warning {
                    tracing::warn!(target: "regia_editor", "{warning}");
                }
                true
            }
            Err(err) => {
                tracing::warn!(target: "regia_editor", "did not open project: {err}");
                false
            }
        };
        // The project's Lua mods (ADR-3356): declarations for the inspector, hot reload on save.
        if !safe && opened && !regia_editor::guarded_save::is_read_only(app.world()) {
            regia_editor::lua_mods::load_project_mods(app.world_mut(), project);
        }
    }
    // Procedural generators (spec 62) under the editor's staleness rules; the procedural graph
    // panel (spec 67) edits their graphs. The graph source follows the open project.
    app.insert_resource(regia_procgen::world::ProcGenSettings {
        editor: true,
        source: regia_procgen::world::ProcGraphSource::Dir(
            project.map_or_else(|| std::path::PathBuf::from("."), std::path::Path::to_path_buf),
        ),
        terrain_edits: project.is_some_and(regia_editor::project::procgen_terrain_edits),
        ..regia_procgen::world::ProcGenSettings::default()
    });
    app.add_plugins(regia_procgen::ProcGenPlugin);
    agent_ext::install(app.world_mut());
    // `editor.headless_status`, `editor.open_level`, `agent.shutdown`, `gen.*` (ADR-2412).
    regia_editor::headless::install(app.world_mut());
    // Editor tools (ADR-1523): reap exits, hand work to polls, expire calls, autostart on open.
    if !safe {
        app.add_systems(Last, regia_editor::tools::tick_tools);
        // Hosted agent sessions run external commands: off in safe mode like the other code hosts.
        app.add_systems(Last, regia_editor::agent_sessions::tick);
    }
    // The view state per project: restore on level open, record, write (ADR-7275).
    if !safe {
        app.add_systems(Last, regia_editor::view_state::tick);
    }
    // The save trigger of the asset validators (spec 32 § 4.5, ADR-2755): results arrive after the save.
    app.add_systems(Last, regia_editor::save_validation::tick_save_validation_system);
    app.add_systems(Last, regia_editor::write_check::tick_write_check_worker_system);
    // Editor worker jobs end on the editor thread: Import settings Apply, navigation preview (ADR-7664).
    app.add_systems(Last, regia_editor::editor_jobs::tick_system);
    // Level audio heard from a viewport pane's camera in edit mode (ADR-12904).
    app.add_systems(Last, regia_editor::viewport_audio::tick);
    // Revision-control status: a background `git status` when a change notification moved its key (ADR-7837).
    app.add_systems(Last, regia_editor::vcs::tick_vcs_status_system);

    // Render-out jobs draw the open level: extract it while one runs (ADR-16650).
    regia_editor::path_shot::install(&mut app);

    // Start the agent server (AgentPlugin::finish) and run one frame so the world settles.
    // Pin conflicting systems to this app's single-threaded order before the first build (ADR-16559).
    det_pin_order::install(&mut app);
    app.finish_plugins();
    app.update();
    // Classify bookkeeping entities (the window marker, protocol spawns) as editor-internal:
    // hidden from the outliner and never selectable. User content (name/guid/transform) is
    // never affected; `frame_effects` repeats the sweep each frame.
    regia_editor::visibility::mark_internal_entities(app.world_mut());
    (app, window_marker)
}

/// The digit of a numeric keypad key, by its physical position.
fn keypad_digit(key: winit::keyboard::PhysicalKey) -> Option<u8> {
    use winit::keyboard::{KeyCode, PhysicalKey};
    let PhysicalKey::Code(code) = key else {
        return None;
    };
    let digit = match code {
        KeyCode::Numpad0 => 0,
        KeyCode::Numpad1 => 1,
        KeyCode::Numpad2 => 2,
        KeyCode::Numpad3 => 3,
        KeyCode::Numpad4 => 4,
        KeyCode::Numpad5 => 5,
        KeyCode::Numpad6 => 6,
        KeyCode::Numpad7 => 7,
        KeyCode::Numpad8 => 8,
        KeyCode::Numpad9 => 9,
        _ => return None,
    };
    Some(digit)
}

/// Ends a launch on which no graphics rung, or the user's picked backend, worked (ADR-16006,
/// ADR-16870): one message on stderr and in the log, for a pick the command that accepts the
/// offered backend, then exit status [`regia_platform::launch_refusal::EXIT_LAUNCH_REFUSED`].
fn refuse_launch(failure: &regia_render::startup_ladder::LadderFailure) -> ! {
    failure.refusal().report();
    if let Some(picked) = &failure.picked {
        eprintln!(
            "regia-editor: start with `regia-editor {} {}`, then change the Graphics backend preference",
            regia_editor::editor_prefs::GRAPHICS_BACKEND_FLAG,
            picked.offer.name()
        );
    }
    regia_core::log::flush_installed();
    std::process::exit(regia_platform::launch_refusal::EXIT_LAUNCH_REFUSED)
}

/// Without `--game`, runs the editor on its own edit world. With `--game <crate>`, additionally
/// hosts the game dylib for hot reload.
fn main() {
    // `--version` and `--help` print and exit before anything else: no log, lock, config or window.
    if let Some(text) = info_flag_output(std::env::args().skip(1)) {
        println!("{text}");
        return;
    }
    // First: the crash-monitor child exits here. Everywhere else this returns at once (ADR-3931).
    regia_framework::feedback::run_crash_monitor_if_requested();
    let mut args = parse_args();
    // Page-cache drop for a cold measurement. No window and no device: the measured process is separate.
    if !args.evict_pages.is_empty() {
        let mut failed = false;
        for path in &args.evict_pages {
            if let Err(err) = regia_editor::launch_timing::evict_tree(std::path::Path::new(path)) {
                eprintln!("{err}");
                failed = true;
            }
        }
        if failed {
            eprintln!("evict_failed");
            std::process::exit(1);
        }
        return;
    }
    let _log = regia_editor::engine::core::log::init(regia_editor::engine::core::log::LogConfig {
        profiler: Some(regia::frame_profiler()),
        ..Default::default()
    });
    // Before the window: the same panic hook games use, aimed at this editor's log folder.
    regia_editor::crash_reports::install(regia_editor::crash_reports::default_log_dir());

    // Before any device: a session started after a device loss keeps the lost device's backend.
    let after_loss = regia_editor::gpu_recovery::take_restart(args.after_device_loss.as_deref());

    let begun = regia_editor::editor_prefs::user_config_dir()
        .map_err(std::io::Error::other)
        .and_then(|config_dir| {
            regia_editor::safe_mode::StartupAttempt::begin(&config_dir)
                .map(|(attempt, repeated)| (config_dir, attempt, repeated))
        });
    let (startup, repeated_failure) = match begun {
        Ok((config_dir, attempt, repeated)) => (
            Some(attempt),
            regia_editor::safe_mode::resolve_startup_safe_mode(
                &config_dir,
                args.safe_mode,
                args.normal_mode,
                repeated,
            ),
        ),
        Err(error) => {
            tracing::warn!(target: "regia_editor", %error, "startup attempt tracking unavailable");
            if args.safe_mode {
                tracing::info!(
                    target: "regia_editor",
                    "starting in safe mode (--safe-mode; agent listener disabled)"
                );
            }
            (None, false)
        }
    };
    args.safe_mode |= repeated_failure;
    // `--normal-mode` also forgets the graphics start-up rung (ADR-16006): the next window
    // device starts on the preferred rung again.
    if args.normal_mode
        && let Ok(config_dir) = regia_editor::editor_prefs::user_config_dir()
    {
        let record = config_dir.join(regia_render::startup_ladder::LADDER_RECORD_FILE);
        if record.exists()
            && let Err(error) = std::fs::remove_file(&record)
        {
            tracing::warn!(target: "regia_editor", %error, "cannot remove {}", record.display());
        }
    }
    // Before any project or asset is opened: the open-files limit (ADR-16006).
    if let Some(refusal) = regia_platform::open_files::raise_at_start().refusal() {
        refusal.report();
        regia_core::log::flush_installed();
        std::process::exit(regia_platform::launch_refusal::EXIT_LAUNCH_REFUSED);
    }
    // Opt-in log sharing (ADR-10631): off by default; with sharing on, report crashes and an
    // unclean previous run from a background thread, never from the crashing process.
    regia_crash::relay::send::spawn_launch_check(
        startup
            .as_ref()
            .is_some_and(regia_editor::safe_mode::StartupAttempt::previous_unclean),
    );
    let project = args.project.as_deref().map(std::path::Path::new);
    if args.headless {
        // A headless safe run deliberately starts no agent listener; explicit frame/EOF exit still works.
        let end = run_headless(&args, project, startup, after_loss);
        let mut status = end.status;
        if let Some(relaunch) = &end.relaunch {
            if let Ok(log) = &_log {
                log.flush();
            }
            status = restart_headless(relaunch);
        }
        regia_platform::finish_exit(status, || {
            if let Ok(log) = &_log {
                log.flush();
            }
        });
        // `finish_exit` returns once the GPU workers stopped; a failed save still ends non-zero.
        if status != 0 {
            std::process::exit(status);
        }
        return;
    }
    let event_loop = EventLoop::<Wake>::with_user_event().build().unwrap_or_else(|e| {
        eprintln!("regia-editor: failed to create event loop: {e}");
        std::process::exit(1);
    });
    // A SpaceMouse sample arrives on a reader thread; wake the (otherwise 1 Hz) idle loop.
    let proxy = event_loop.create_proxy();
    let egui_proxy = event_loop.create_proxy();
    let waker = regia_editor::spacemouse::SpaceMouseWaker::new(move || {
        let _ = proxy.send_event(Wake::Input);
    });
    // An agent request wakes it too (ADR-7393): the inbox is read in a frame, so an editor idling
    // with realtime off answered every call only at the next 1 Hz keep-alive.
    regia_agent::server::set_app_wake(Some(Arc::clone(&waker.0)));
    let (mut app, window_marker) = edit_app(
        project,
        Some(waker),
        regia_editor::safe_mode::SafeMode::new(args.safe_mode, repeated_failure),
        startup
            .as_ref()
            .is_some_and(regia_editor::safe_mode::StartupAttempt::previous_unclean),
    );
    regia_editor::gpu_recovery::begin(app.world_mut(), after_loss);
    install_launch_timing(&mut app, &args);
    if let Some(choice) = args.graphics_backend {
        app.insert_resource(choice);
    }
    if let Some(startup) = startup {
        app.insert_resource(startup);
    }
    let mut host = None;
    if !args.safe_mode
        && !regia_editor::guarded_save::is_read_only(app.world())
        && let Some(game) = &args.game
    {
        match HotReloadConfig::discover(std::path::Path::new(game)) {
            Ok(config) => {
                let mut loaded = HotReloadHost::new(config);
                // M11: the game runs inside play-in-editor (`specs/19` § 4), not in the host's
                // private world — that world is the reload staging world from here on.
                loaded.set_playing(false);
                let _ = loaded.reload();
                host = Some(loaded);
            }
            Err(error) => tracing::error!(target: "regia_editor", "{error}"),
        }
    }

    let opened_root = app
        .world()
        .get_resource::<regia_editor::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone());
    let mut shell = EditorShell::new(None, opened_root);
    shell.set_pending_reports(regia_editor::crash_reports::list());
    let mut app_state = AppState {
        shell,
        app,
        frame_count: 0,
        exit_after: args.exit_after,
        host,
        pie: None,
        window_marker,
        exit_requested: false,
        restart_normally: false,
        device_lost: None,
    };
    // A game crate is open: publish its library so `editor.play` registers it into PIE.
    app_state.refresh_current_game();

    event_loop.set_control_flow(ControlFlow::Poll);

    // An egui repaint request from another thread wakes the loop when it sleeps past it.
    let wake_loop: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        let _ = egui_proxy.send_event(Wake::Egui);
    });
    let mut editor_state = EditorState::new(app_state, wake_loop);
    event_loop.run_app(&mut editor_state).unwrap_or_else(|e| {
        eprintln!("regia-editor: event loop error: {e}");
        std::process::exit(1);
    });
    let restart = editor_state.app.restart_normally;
    let relaunch = editor_state
        .app
        .device_lost
        .as_ref()
        .and_then(|event| regia_editor::gpu_recovery::relaunch(editor_state.app.app.world(), event));
    let startup = editor_state
        .app
        .app
        .world_mut()
        .remove_resource::<regia_editor::safe_mode::StartupAttempt>();
    end_of_process(editor_state, || {
        regia_editor::safe_mode::clean_exit(startup);
        let current = std::env::args_os().skip(1);
        let arguments = match &relaunch {
            Some(relaunch) => Some(relaunch.arguments(current)),
            None if restart => Some(regia_editor::safe_mode::normal_arguments(current)),
            None => None,
        };
        if let Some(arguments) = arguments {
            let result = std::env::current_exe()
                .and_then(|exe| std::process::Command::new(exe).args(arguments).spawn());
            if let Err(error) = result {
                eprintln!("regia-editor: restart failed: {error}");
            }
        }
        regia_platform::finish_exit(0, || {
            if let Ok(log) = &_log {
                log.flush();
            }
        });
    });
}

/// The headless exit status when the `--project` given at startup did not open (it needs an
/// upgrade, needs a newer engine, or was refused).
const HEADLESS_PROJECT_REFUSED: i32 = 2;

/// `--headless` (ADR-2412): the edit world and the agent server without a window or an event
/// loop, until `agent.shutdown`, `quit.request`, a signal or a lost GPU device. The app, its
/// renderers and the game host are dropped before it returns, so the caller can wait for the GPU
/// workers (ADR-287).
fn run_headless(
    args: &Args,
    project: Option<&std::path::Path>,
    startup: Option<regia_editor::safe_mode::StartupAttempt>,
    after_loss: Option<regia_editor::gpu_recovery::LossEvent>,
) -> regia_editor::headless::HeadlessEnd {
    // The agent folder this run makes in the project, before it is known whether the project opens.
    let made_agent_dir = project
        .map(|root| (root, regia_agent::endpoint::agent_dir(root)))
        .filter(|(root, dir)| dir.starts_with(root) && !dir.exists())
        .map(|(_, dir)| dir);
    let (mut app, window_marker) = edit_app(
        project,
        None,
        regia_editor::safe_mode::SafeMode::new(args.safe_mode, false),
        startup
            .as_ref()
            .is_some_and(regia_editor::safe_mode::StartupAttempt::previous_unclean),
    );
    // No dialog can confirm an upgrade or show a refusal here: a `--project` that did not open
    // ends the run before the ready line instead of serving an empty editor with status 0.
    if project.is_some()
        && let Some(refusal) = regia_editor::project_upgrade::startup_refusal(app.world()).map(str::to_owned)
    {
        eprintln!(
            "regia-editor: --project did not open: {refusal}; run `regia upgrade-project` or open it in the windowed editor"
        );
        // The agent server already listens: withdraw its advertisement so clients find no app
        // instead of a refused connection (as a headless exit does, ADR-5131).
        if let Some(endpoint) = app.world().get_resource::<regia_agent::AgentEndpoint>() {
            regia_agent::endpoint::remove_if_advertising(&endpoint.dir, &endpoint.url);
            regia_agent::endpoint::remove_socket_if_ours(&endpoint.dir);
        }
        drop(app);
        // A refused project keeps its folder as it was: the token goes too, and the state folder when
        // nothing else is in it.
        if let Some(dir) = made_agent_dir {
            let _ = std::fs::remove_dir_all(&dir);
            if let Some(state) = dir.parent() {
                let _ = std::fs::remove_dir(state);
            }
        }
        // A deliberate refusal is not a crashed startup: it must not count toward safe mode.
        regia_editor::safe_mode::clean_exit(startup);
        return regia_editor::headless::HeadlessEnd {
            status: HEADLESS_PROJECT_REFUSED,
            ..Default::default()
        };
    }
    regia_editor::gpu_recovery::begin(app.world_mut(), after_loss);
    install_launch_timing(&mut app, args);
    regia_editor::headless::prepare(app.world_mut(), !args.no_gpu);
    let mut host = None;
    if !args.safe_mode
        && !regia_editor::guarded_save::is_read_only(app.world())
        && let Some(game) = &args.game
    {
        match HotReloadConfig::discover(std::path::Path::new(game)) {
            Ok(config) => {
                let mut loaded = HotReloadHost::new(config);
                loaded.set_playing(false);
                let _ = loaded.reload();
                host = Some(loaded);
            }
            Err(error) => tracing::error!(target: "regia_editor", "{error}"),
        }
    }
    let options = regia_editor::headless::HeadlessOptions {
        gpu: !args.no_gpu,
        exit_after: args.exit_after,
        exit_on_stdin_eof: args.exit_on_stdin_eof,
        render_job: args.render_job.clone(),
        ..regia_editor::headless::HeadlessOptions::default()
    };
    let end = regia_editor::headless::run(app, window_marker, host, &options);
    // A render job that ends with its own code ended deliberately: it is not a crashed startup.
    if end.status == 0 || end.device_lost || args.render_job.is_some() {
        regia_editor::safe_mode::clean_exit(startup);
    }
    end
}

/// Starts the session after a device loss in this process's place, so its caller keeps the same
/// child, output and input. Returns the exit status when there is one to pass on.
fn restart_headless(relaunch: &regia_editor::gpu_recovery::Relaunch) -> i32 {
    let mut command = match std::env::current_exe() {
        Ok(exe) => std::process::Command::new(exe),
        Err(error) => {
            eprintln!("regia-editor: restart failed: {error}");
            return 1;
        }
    };
    command.args(relaunch.arguments(std::env::args_os().skip(1)));
    replace_process(&mut command).unwrap_or_else(|error| {
        eprintln!("regia-editor: restart failed: {error}");
        1
    })
}

/// Runs `command` in this process's place; it returns only when that failed. `exec` runs no exit
/// handlers, so a GPU worker still inside the driver cannot crash them.
#[cfg(unix)]
fn replace_process(command: &mut std::process::Command) -> std::io::Result<i32> {
    Err(std::os::unix::process::CommandExt::exec(command))
}

/// Runs `command` to its end and returns its exit status.
#[cfg(not(unix))]
fn replace_process(command: &mut std::process::Command) -> std::io::Result<i32> {
    command.status().map(|status| status.code().unwrap_or(1))
}

/// The end of the editor's process: `state` owns the app, its renderers and the game host, so it
/// goes first; `finish` ([`regia_platform::finish_exit`]) then waits for the GPU worker threads
/// they stopped. This binary has its own event loop, so it does what `regia::run_with` does for a
/// game: `main` must not return into the exit handlers with a worker inside the driver (ADR-287).
fn end_of_process<S>(state: S, finish: impl FnOnce()) {
    drop(state);
    finish();
}

// The event-loop proxy type is unused but referenced in docs; keep the import list stable.
#[allow(dead_code)]
type UnusedProxy = EventLoopProxy<Wake>;

/// Logical geometry for the main window and the monitors it indexes (ADR-7753, ADR-16562).
fn launch_placement(
    event_loop: &ActiveEventLoop,
    app: &mut AppState,
) -> (
    regia_editor::window_session::LaunchGeometry,
    Vec<winit::monitor::MonitorHandle>,
) {
    let saved = read_saved_record(app);
    let monitors: Vec<winit::monitor::MonitorHandle> = event_loop.available_monitors().collect();
    let primary = event_loop.primary_monitor();
    let infos: Vec<regia_editor::window_state::MonitorInfo> = monitors
        .iter()
        .map(|m| regia_editor::window_state::MonitorInfo {
            name: m.name(),
            position: (m.position().x, m.position().y),
            size: (m.size().width, m.size().height),
            primary: primary.as_ref() == Some(m),
        })
        .collect();
    let scales: Vec<f64> = monitors.iter().map(|monitor| monitor.scale_factor()).collect();
    let geometry =
        regia_editor::window_session::initial_launch(app.app.world(), saved.as_ref(), &infos, &scales);
    app.app
        .world_mut()
        .insert_resource(regia_editor::window_session::AvailableMonitors { monitors: infos });
    (geometry, monitors)
}

fn read_saved_record(app: &AppState) -> Option<regia_editor::window_state::WindowRecord> {
    let root = app.shell.project_root();
    app.app
        .world()
        .get_resource::<regia_editor::editor_prefs::EditorConfigPaths>()
        .and_then(|paths| paths.dir.as_deref())
        .zip(root.as_deref())
        .and_then(|(config, root)| regia_editor::window_state::read_record(config, root))
}

/// Applies the logical size once a monitor exists. Returns whether a monitor was known.
fn place_on_known_monitor(
    event_loop: &ActiveEventLoop,
    app: &mut AppState,
    window: &Option<Arc<Window>>,
) -> bool {
    let Some(window) = window else {
        return false;
    };
    let Some(monitor) = window
        .current_monitor()
        .or_else(|| event_loop.primary_monitor())
        .or_else(|| event_loop.available_monitors().next())
    else {
        return false;
    };
    let scale = monitor.scale_factor();
    if !scale.is_finite() || scale <= 0.0 {
        return false;
    }
    let saved = read_saved_record(app);
    let info = regia_editor::window_state::MonitorInfo {
        name: monitor.name(),
        position: (monitor.position().x, monitor.position().y),
        size: (monitor.size().width, monitor.size().height),
        primary: event_loop.primary_monitor().as_ref() == Some(&monitor),
    };
    let geometry = regia_editor::window_session::initial_launch(
        app.app.world(),
        saved.as_ref(),
        std::slice::from_ref(&info),
        &[scale],
    );
    window.set_min_inner_size(Some(winit::dpi::LogicalSize::new(
        geometry.min_inner.0,
        geometry.min_inner.1,
    )));
    if geometry.fullscreen {
        window.set_fullscreen(Some(winit::window::Fullscreen::Borderless(Some(monitor))));
    } else if geometry.maximized {
        window.set_maximized(true);
    } else {
        let _ = window.request_inner_size(winit::dpi::LogicalSize::new(geometry.size.0, geometry.size.1));
    }
    if let Some((x, y)) = geometry.position {
        window.set_outer_position(winit::dpi::LogicalPosition::new(x, y));
    }
    app.app
        .world_mut()
        .insert_resource(regia_editor::window_session::AvailableMonitors { monitors: vec![info] });
    true
}

/// Records the main window's monitor, position, size and full-screen state for the exit's window
/// state save (ADR-7753).
fn observe_main_window(window: &Window, world: &mut World) {
    let size = window.inner_size();
    // A minimized window reports 0x0 (and -32000 positions on Windows): keep the last real
    // placement instead.
    if window.is_minimized() == Some(true) || size.width == 0 || size.height == 0 {
        return;
    }
    let observed = regia_editor::window_state::ObservedWindow {
        monitor: window.current_monitor().and_then(|m| m.name()),
        position: window.outer_position().ok().map(|p| (p.x, p.y)),
        size: (size.width, size.height),
        fullscreen: window.fullscreen().is_some(),
        maximized: window.is_maximized(),
    };
    if world.get_resource::<regia_editor::window_state::ObservedWindow>() != Some(&observed) {
        world.insert_resource(observed);
    }
    let scale = window.scale_factor();
    let scale = if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    };
    let metrics = regia_editor::window_state::WindowMetrics {
        scale,
        logical_size: (
            regia_editor::window_state::logical_extent(size.width, scale),
            regia_editor::window_state::logical_extent(size.height, scale),
        ),
    };
    if world.get_resource::<regia_editor::window_state::WindowMetrics>() != Some(&metrics) {
        world.insert_resource(metrics);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    /// ADR-16650: the flags of the path-shot host, and the combinations it refuses.
    #[test]
    fn a_render_job_is_read_with_headless_only() {
        let parse = |line: &str| {
            super::render_job_args(&line.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
        };
        let request = parse("--headless --render-job a.render_job.ron --level b.level.ron")
            .expect("parses")
            .expect("a request");
        assert_eq!(request.file, "a.render_job.ron");
        assert_eq!(request.level.as_deref(), Some("b.level.ron"));
        assert_eq!(parse("--headless --project p"), Ok(None));
        for line in [
            "--render-job a.render_job.ron",
            "--headless --render-job",
            "--headless --render-job --level b.level.ron",
            "--headless --level b.level.ron",
            "--headless --safe-mode --render-job a.render_job.ron",
        ] {
            assert!(parse(line).is_err(), "{line}");
        }
    }

    #[test]
    fn a_release_editor_prints_its_tag_before_the_commit() {
        let line = super::version_line_for(Some("2026.12.24"));
        let expected = format!("regia-editor {} (2026.12.24, ", env!("CARGO_PKG_VERSION"));
        assert!(line.starts_with(&expected) && line.ends_with(')'), "{line}");
        assert!(!super::version_line_for(None).contains(", "));
    }

    #[test]
    fn information_flags_win_over_everything_else() {
        let args = |list: &[&str]| list.iter().map(|arg| (*arg).to_string()).collect::<Vec<_>>();
        let version = super::version_line();
        assert!(version.starts_with(&format!("regia-editor {} (", env!("CARGO_PKG_VERSION"))));
        assert_eq!(
            super::info_flag_output(args(&["--version"])),
            Some(version.clone())
        );
        assert_eq!(
            super::info_flag_output(args(&["--headless", "-V", "--help"])),
            Some(version)
        );
        let help = super::info_flag_output(args(&["--project", "demo", "-h"])).expect("help");
        assert!(help.contains("Usage: regia-editor"), "{help}");
        assert_eq!(super::info_flag_output(args(&["--headless", "demo"])), None);
        assert_eq!(super::info_flag_output(args(&[])), None);
    }

    /// Surfaces on DX12 (Windows) and Metal (macOS) are usually
    /// `Bgra8UnormSrgb`; the copy buffer then holds B,G,R,A per pixel and the pack step must
    /// swap channels 0 and 2 or every editor screenshot and readback answers with red and
    /// blue swapped (`regia_render::screenshot` converts the same way).
    #[test]
    fn read_back_packs_bgra_as_rgba() {
        // Two 2-pixel rows with 8-byte padding (COPY_BYTES_PER_ROW_ALIGNMENT): BGRA source
        // pixels (B=10/50, G=20, R=30/60, A=40) on the first row.
        let mapped = [
            10u8, 20, 30, 40, 50, 20, 60, 40, // row 0: two BGRA pixels
            0, 0, 0, 0, 0, 0, 0, 0, // row 1: padding only
        ];
        let rgba = super::pack_copied_rows(&mapped, 2, 1, 8, true);
        assert_eq!(rgba, vec![30, 20, 10, 40, 60, 20, 50, 40], "BGRA swapped to RGBA");
        let identity = super::pack_copied_rows(&mapped, 2, 1, 8, false);
        assert_eq!(
            identity,
            vec![10, 20, 30, 40, 50, 20, 60, 40],
            "RGBA stays untouched"
        );
    }

    /// The format→BGRA wiring is tested
    /// on every host, so dropping a `Bgra8*` variant (or flipping the bool) fails the suite
    /// on Linux too, not silently on Windows CI.
    #[test]
    fn is_bgra_covers_the_surface_formats() {
        assert!(super::is_bgra(wgpu::TextureFormat::Bgra8Unorm));
        assert!(super::is_bgra(wgpu::TextureFormat::Bgra8UnormSrgb));
        assert!(!super::is_bgra(wgpu::TextureFormat::Rgba8Unorm));
        assert!(!super::is_bgra(wgpu::TextureFormat::Rgba8UnormSrgb));
    }

    /// Appends its name to a shared log when dropped.
    struct Noted(&'static str, Rc<RefCell<Vec<&'static str>>>);

    impl Drop for Noted {
        fn drop(&mut self) {
            self.1.borrow_mut().push(self.0);
        }
    }

    /// The editor's shutdown order: the surface goes before the window it was made from, even
    /// though `EditorState` declares the window first (field order would drop it first).
    #[test]
    fn the_surface_is_released_before_the_window() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut gpu = Some(Noted("surface", Rc::clone(&log)));
        let mut window = Some(Noted("window", Rc::clone(&log)));
        super::release_surface_then_window(&mut gpu, &mut window);
        assert_eq!(*log.borrow(), ["surface", "window"]);
        assert!(gpu.is_none() && window.is_none());

        // Field order alone, for contrast: a struct shaped like `EditorState` drops `window` first.
        struct Fields {
            _window: Option<Noted>,
            _gpu: Option<Noted>,
        }
        log.borrow_mut().clear();
        drop(Fields {
            _window: Some(Noted("window", Rc::clone(&log))),
            _gpu: Some(Noted("surface", Rc::clone(&log))),
        });
        assert_eq!(*log.borrow(), ["window", "surface"]);
    }

    /// The clipboard owner goes last, and a second release (the `Drop` fallback) is a no-op.
    #[test]
    fn the_clipboard_owner_is_released_after_surface_and_window() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut gpu = Some(Noted("surface", Rc::clone(&log)));
        let mut window = Some(Noted("window", Rc::clone(&log)));
        let mut clipboard = Some(Noted("clipboard", Rc::clone(&log)));
        super::release_for_exit(&mut gpu, &mut window, &mut clipboard);
        assert_eq!(*log.borrow(), ["surface", "window", "clipboard"]);
        super::release_for_exit(&mut gpu, &mut window, &mut clipboard);
        assert_eq!(log.borrow().len(), 3);
    }

    /// The end of the process waits for the GPU workers only once what stops them is gone.
    #[test]
    fn the_end_of_the_process_drops_the_app_before_it_waits_for_the_workers() {
        let log = Rc::new(RefCell::new(Vec::new()));
        let state = Noted("app", Rc::clone(&log));
        let finish_log = Rc::clone(&log);
        super::end_of_process(state, move || finish_log.borrow_mut().push("finish"));
        assert_eq!(*log.borrow(), ["app", "finish"]);
    }

    /// Apple M5 with the console locked (ADR-7335): every acquire is refused as occluded, and
    /// skipping those frames would draw nothing and time out `seeing.screenshot`. Occluded and
    /// timed-out acquires draw the frame into the stand-in target; lost and invalid surfaces skip it.
    #[test]
    fn occluded_and_timed_out_acquires_still_draw_the_frame() {
        use wgpu::CurrentSurfaceTexture as C;
        assert!(super::draws_into_stand_in(&C::Occluded));
        assert!(super::draws_into_stand_in(&C::Timeout));
        for skipped in [C::Lost, C::Validation, C::Outdated] {
            assert!(!super::draws_into_stand_in(&skipped));
        }
    }

    /// ADR-10809: egui repaint requests keep the earliest due time; a delayed request is not due
    /// before its time.
    #[test]
    fn egui_requests_keep_the_earliest_wake() {
        let wake = super::EguiWake::default();
        assert_eq!(super::egui_wake_at(&wake), None, "nothing asked");
        let now = std::time::Instant::now();
        let caret = now + std::time::Duration::from_millis(500);
        super::note_repaint_request(&wake, caret);
        assert_eq!(super::egui_wake_at(&wake), Some(caret));
        super::note_repaint_request(&wake, now + std::time::Duration::from_secs(2));
        assert_eq!(
            super::egui_wake_at(&wake),
            Some(caret),
            "a later request keeps the earlier"
        );
        super::note_repaint_request(&wake, now);
        assert_eq!(super::egui_wake_at(&wake), Some(now), "an immediate request wins");
        let due = |at: Option<std::time::Instant>, t| at.is_some_and(|at| at <= t);
        assert!(!due(Some(caret), now), "a delayed request waits for its time");
        assert!(due(Some(caret), caret));
    }

    /// ADR-10865: a request from another thread while the loop sleeps
    /// toward a later wake (the 1 Hz keep-alive) wakes it once; a request during a pass, a later
    /// request, or a second request before the loop plans again does not. The next plan reads the
    /// request and draws it when due.
    #[test]
    fn a_request_while_the_loop_sleeps_wakes_it_once() {
        let wake = super::EguiWake::default();
        let now = std::time::Instant::now();
        let keep_alive = now + std::time::Duration::from_secs(1);
        super::begin_egui_pass(&wake);
        assert!(
            !super::note_repaint_request(&wake, now),
            "a request during a pass is read by the next plan, not sent as a wake"
        );
        let (egui_wake, wait) = super::commit_egui_wait(&wake, now, keep_alive);
        assert_eq!(egui_wake, Some(now), "the plan reads the pass's request");
        assert_eq!(
            wait, keep_alive,
            "a request already due does not shorten the wait"
        );
        super::begin_egui_pass(&wake);
        let (egui_wake, wait) = super::commit_egui_wait(&wake, now, keep_alive);
        assert_eq!(
            (egui_wake, wait),
            (None, keep_alive),
            "an idle editor sleeps to the keep-alive"
        );
        assert!(
            !super::note_repaint_request(&wake, keep_alive + std::time::Duration::from_secs(1)),
            "a request after the committed wake waits for it"
        );
        let preview = now + std::time::Duration::from_millis(10);
        assert!(
            super::note_repaint_request(&wake, preview),
            "a finished preview's request before the keep-alive wakes the loop"
        );
        assert!(
            !super::note_repaint_request(&wake, preview),
            "the loop is already woken: one wake event"
        );
        let (egui_wake, wait) = super::commit_egui_wait(&wake, preview, keep_alive);
        assert_eq!(egui_wake, Some(preview), "the woken loop reads the request");
        assert!(
            egui_wake.is_some_and(|at| at <= preview),
            "and draws it: it is due"
        );
        assert_eq!(wait, keep_alive);
        let caret = preview + std::time::Duration::from_millis(500);
        super::begin_egui_pass(&wake);
        let _ = super::commit_egui_wait(&wake, preview, keep_alive);
        assert!(
            super::note_repaint_request(&wake, caret),
            "a delayed request before the keep-alive wakes"
        );
        let (_, wait) = super::commit_egui_wait(&wake, preview, keep_alive);
        assert_eq!(wait, caret, "and the loop then sleeps only until it is due");
    }

    /// ADR-10809: input opens the settle window; a redraw, an occlusion or a move never does (a
    /// redraw counted as input would keep the editor drawing forever).
    #[test]
    fn only_user_input_opens_the_settle_window() {
        use winit::dpi::{PhysicalPosition, PhysicalSize};
        use winit::event::WindowEvent as E;
        assert!(super::is_user_input(&E::Resized(PhysicalSize::new(800, 600))));
        assert!(super::is_user_input(&E::Focused(true)));
        assert!(super::is_user_input(&E::HoveredFileCancelled));
        for not_input in [
            E::RedrawRequested,
            E::Occluded(true),
            E::Moved(PhysicalPosition::new(4, 4)),
            E::CloseRequested,
            E::Destroyed,
        ] {
            assert!(!super::is_user_input(&not_input), "{not_input:?}");
        }
        let now = std::time::Instant::now();
        assert!(!super::settling(None, now), "no input yet: idle");
        assert!(
            super::settling(Some(now + super::SETTLE), now),
            "inside the window"
        );
        assert!(
            !super::settling(Some(now), now + super::SETTLE),
            "after the window"
        );
        // Settling draws at full rate through the same switch realtime uses.
        let soon = std::time::Duration::from_millis(10);
        assert!(super::editor_redraw_due(
            false,
            super::settling(Some(now + super::SETTLE), now),
            false,
            soon
        ));
    }

    /// ADR-13681: main-window resize updates the swapchain configuration for non-zero size
    /// changes and skips zero-sized (minimized) or unchanged events.
    #[test]
    fn main_surface_resize_reconfigures_only_for_nonzero_size_changes() {
        let mut config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format: wgpu::TextureFormat::Bgra8UnormSrgb,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: 800,
            height: 600,
            present_mode: wgpu::PresentMode::AutoVsync,
            desired_maximum_frame_latency: 2,
            alpha_mode: wgpu::CompositeAlphaMode::Auto,
            view_formats: vec![],
        };
        assert!(!super::sync_surface_size(&mut config, 800, 600), "same size");
        assert!(!super::sync_surface_size(&mut config, 0, 600), "minimized width");
        assert!(!super::sync_surface_size(&mut config, 800, 0), "minimized height");
        assert_eq!((config.width, config.height), (800, 600));
        assert!(
            super::sync_surface_size(&mut config, 2560, 1440),
            "new non-zero size reconfigures"
        );
        assert_eq!((config.width, config.height), (2560, 1440));
        assert!(
            !super::sync_surface_size(&mut config, 2560, 1440),
            "subsequent frame at same size does not reconfigure"
        );
    }

    #[test]
    fn an_occluded_editor_redraws_at_the_keep_alive_rate_even_in_realtime() {
        use std::time::Duration;
        let soon = Duration::from_millis(10);
        assert!(
            super::editor_redraw_due(false, true, false, soon),
            "visible realtime: full rate"
        );
        assert!(
            !super::editor_redraw_due(true, true, false, soon),
            "occluded realtime: no spin"
        );
        assert!(
            super::editor_redraw_due(true, true, false, Duration::from_secs(1)),
            "keep-alive"
        );
        assert!(
            super::editor_redraw_due(true, false, true, soon),
            "egui repaint requests still draw"
        );
        assert!(
            !super::editor_redraw_due(false, false, false, soon),
            "idle: waits for the keep-alive"
        );
    }
}

/// Anchors the input-method candidate window on the caret, in physical pixels (ADR-13934).
/// The window integration has already placed it on the field rectangle; this call replaces that.
fn place_ime_candidate(window: &Window, pixels_per_point: f32, ime: &egui::output::IMEOutput) {
    let [x, y, w, h] = regia_editor::ime_place::candidate_rect_px(ime, pixels_per_point);
    window.set_ime_cursor_area(
        winit::dpi::PhysicalPosition::new(f64::from(x), f64::from(y)),
        winit::dpi::PhysicalSize::new(f64::from(w), f64::from(h)),
    );
}

#[cfg(test)]
mod safe_startup_tests {
    #[test]
    fn safe_edit_app_starts_without_code_hosts_or_agent_listeners() {
        let project = regia_test_utils::unique_temp_dir("safe-editor-app");
        std::fs::create_dir_all(&project).expect("project");
        let (app, _) = super::edit_app(
            Some(&project),
            None,
            regia_editor::safe_mode::SafeMode::new(true, false),
            false,
        );
        let world = app.world();
        assert!(regia_editor::safe_mode::enabled(world));
        assert!(!world.contains_resource::<regia_agent::AgentInbox>());
        assert!(!world.contains_resource::<regia_editor::extension::EditorExtensions>());
        assert!(!world.contains_resource::<regia_script_lua::LuaMods>());
        assert!(
            world
                .resource::<regia_editor::tools::ToolHost>()
                .endpoint()
                .is_none(),
            "safe startup also leaves the external-tool listener stopped"
        );
        drop(app);
        let _ = std::fs::remove_dir_all(project);
    }
}

/// The editor's schedules stay eligible for `DeterministicParallel` (ADR-16559).
///
/// Builds `edit_app` with code hosts on (so Lua is in the schedules) and does not run a frame.
/// A name in `CLEARED` must have no ambiguous pair. `REGIA_EDITOR_CENSUS_OUT` writes every pair
/// and the executable system order.
#[cfg(test)]
mod schedule_census_tests {
    use std::fmt::Write as _;
    use std::io::Write as _;
    use std::path::Path;

    use regia_app::prelude::*;
    use regia_app::shuffle::AmbiguityReport;

    /// Schedules whose pair list must stay empty. Added only after that schedule is fully
    /// ordered and the per-tick hashes still match the single-threaded run.
    const CLEARED: &[&str] = &[
        "First",
        "FixedUpdate",
        "Render",
        "Startup",
        "Update",
        "PreUpdate",
        "PostUpdate",
        "Last",
    ];

    #[test]
    fn editor_keeps_cleared_schedules_unambiguous() {
        let project = regia_test_utils::unique_temp_dir("editor-schedule-census");
        let (mut app, _) = super::edit_app(
            Some(&project),
            None,
            regia_editor::safe_mode::SafeMode::new(false, false),
            false,
        );
        let report = app.ambiguity_report();
        if let Ok(path) = std::env::var("REGIA_EDITOR_CENSUS_OUT") {
            write_census(Path::new(&path), "editor", &app, &report);
        }
        for name in CLEARED {
            let found = report
                .schedules
                .iter()
                .find(|schedule| schedule.schedule == *name)
                .unwrap_or_else(|| panic!("{name} is not in the ambiguity report"));
            assert!(
                found.pairs.is_empty(),
                "{name} has {} ambiguous pairs again; the first is {:?}",
                found.pairs.len(),
                found.pairs.first()
            );
        }
        drop(app);
        let _ = std::fs::remove_dir_all(project);
    }

    /// The extraction of a render-out job replaces the frame, so whatever adds to the frame has to
    /// run after it.
    #[test]
    fn a_render_out_job_extracts_before_instances_and_particle_lights_are_added() {
        let project = regia_test_utils::unique_temp_dir("editor-render-out-order");
        let (mut app, _) = super::edit_app(
            Some(&project),
            None,
            regia_editor::safe_mode::SafeMode::new(false, false),
            false,
        );
        // The report builds every schedule, which fixes the order read below.
        let _ = app.ambiguity_report();
        let order: Vec<String> = app
            .world()
            .resource::<Schedules>()
            .get(Render)
            .expect("the editor has a Render schedule")
            .systems()
            .expect("the ambiguity report built the schedule")
            .map(|(_, system)| system.name().shortname().to_string())
            .collect();
        let at = |name: &str| {
            order
                .iter()
                .position(|system| system == name)
                .unwrap_or_else(|| panic!("{name} is not in Render: {order:?}"))
        };
        assert!(at("extract_for_render_out") < at("extract_proc_instances"));
        assert!(at("extract_skinning") < at("push_particle_lights"));
        drop(app);
        let _ = std::fs::remove_dir_all(project);
    }

    #[test]
    fn editor_accepts_every_heavy_schedule_in_deterministic_parallel() {
        const HEAVY: &[&str] = &["PreUpdate", "PostUpdate", "Last"];
        let project = regia_test_utils::unique_temp_dir("editor-heavy-detpar");
        let (mut app, _) = super::edit_app(
            Some(&project),
            None,
            regia_editor::safe_mode::SafeMode::new(false, false),
            false,
        );
        app.set_schedule_executor(regia_app::ScheduleExecutor::DeterministicParallel);
        app.world_mut()
            .get_resource_or_insert_with(regia_app::ScheduleExecutorSetting::default)
            .deterministic_threads = 4;
        app.update();

        let setting = app.world().resource::<regia_app::ScheduleExecutorSetting>();
        let rejections = setting.deterministic_rejections();
        let refused_heavy: Vec<String> = rejections
            .iter()
            .filter(|r| HEAVY.contains(&r.schedule.as_str()))
            .map(|r| {
                format!(
                    "deterministic_parallel refused schedule {} ({}, {} ambiguous pairs)",
                    r.schedule,
                    r.reason,
                    r.pairs.len()
                )
            })
            .collect();
        assert!(
            refused_heavy.is_empty(),
            "editor heavy schedules refused:\n{}",
            refused_heavy.join("\n")
        );
        assert!(
            rejections.is_empty(),
            "unexpected editor schedules refused: {rejections:?}"
        );
        let schedules = setting.deterministic_schedules();
        for report in &schedules {
            eprintln!(
                "editor det_parallel {}: mode={} systems={} waves={} widest={} pool={}",
                report.schedule,
                report.status.mode.as_str(),
                report.status.systems,
                report.status.waves,
                report.status.widest_wave,
                report.status.pool_systems,
            );
        }
        let accepted: std::collections::HashSet<&str> =
            schedules.iter().map(|s| s.schedule.as_str()).collect();
        for name in HEAVY {
            assert!(
                accepted.contains(name),
                "editor heavy schedule {name} was not accepted (accepted: {accepted:?})"
            );
        }
        drop(app);
        let _ = std::fs::remove_dir_all(project);
    }

    fn write_census(path: &Path, label: &str, app: &App, report: &AmbiguityReport) {
        let mut out = String::new();
        let _ = writeln!(out, "# {label}");
        let _ = writeln!(out, "{}", report.to_markdown(report.total().saturating_add(1)));
        let _ = writeln!(out, "# pairs");
        for schedule in &report.schedules {
            for pair in &schedule.pairs {
                let shared = if pair.exclusive {
                    "whole world".to_owned()
                } else {
                    pair.conflicts.join(", ")
                };
                let _ = writeln!(out, "{}\t{}\t{}\t{}", schedule.schedule, pair.a, pair.b, shared);
            }
        }
        let _ = writeln!(out, "# executable order");
        if let Some(schedules) = app.world().get_resource::<Schedules>() {
            let mut blocks = Vec::new();
            for (schedule_label, schedule) in schedules.iter() {
                let mut lines = Vec::new();
                match schedule.systems() {
                    Ok(systems) => {
                        for (_, system) in systems {
                            lines.push(system.name().shortname().to_string());
                        }
                    }
                    Err(_) => lines.push("(not initialized)".to_owned()),
                }
                blocks.push((format!("{schedule_label:?}"), lines));
            }
            blocks.sort_by(|a, b| a.0.cmp(&b.0));
            for (name, lines) in blocks {
                let _ = writeln!(out, "## {name}");
                for line in lines {
                    let _ = writeln!(out, "- {line}");
                }
            }
        }
        let tmp = path.with_extension("tmp");
        let mut file =
            std::fs::File::create(&tmp).unwrap_or_else(|err| panic!("create {}: {err}", tmp.display()));
        file.write_all(out.as_bytes())
            .unwrap_or_else(|err| panic!("write {}: {err}", tmp.display()));
        drop(file);
        std::fs::rename(&tmp, path).unwrap_or_else(|err| {
            panic!("rename {} -> {}: {err}", tmp.display(), path.display());
        });
    }
}
