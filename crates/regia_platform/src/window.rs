// SPDX-License-Identifier: MPL-2.0
//! Windows (`docs/specs/11-platform-and-input.md` § 1): the data half, which a headless build
//! keeps. The OS half is `window_os`.

use regia_app::prelude::*;
use regia_ecs::reflect::Reflect;
use regia_ecs::reflect::std_traits::ReflectDefault;

/// Settings for the primary window, created on the first resume.
#[derive(Resource, Debug, Clone, Default)]
pub struct WindowSettings {
    /// Initial window description.
    pub window: Window,
}

/// When the platform runner shows the primary window (ADR-11184). Optional resource; without it
/// the window is shown when it is created.
///
/// [`WindowReveal::AfterFirstFrame`] creates the window hidden and shows it once its first frame
/// has run (that frame rendered and presented into the hidden window), so the desktop never shows
/// an empty or half-drawn window. [`WindowReveal::Hidden`] keeps it hidden until the host sets
/// another value (a launcher that shows its window when its first stage has loaded). Desktop only:
/// Android and iOS show their one window themselves, and a Wayland window has no hidden state, so it
/// appears with its first presented frame anyway.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WindowReveal {
    /// Shown when created (the default).
    #[default]
    AtCreation,
    /// Created hidden, shown after the first frame.
    AfterFirstFrame,
    /// Created hidden and kept hidden while the resource says so; shown after the first frame
    /// that ends with another value.
    Hidden,
}

impl WindowReveal {
    /// The window is created hidden.
    #[must_use]
    pub fn creates_hidden(self) -> bool {
        self != Self::AtCreation
    }

    /// A window created hidden is shown at the end of a frame that ends with this value.
    #[must_use]
    pub fn shows_after_frame(self) -> bool {
        self != Self::Hidden
    }
}

/// A renderer's acknowledgment that it presented a frame into the primary window's surface.
///
/// The platform initializes this resource. [`WindowReveal::AfterFirstFrame`] waits for it before
/// showing the window; an app update that acquired no surface image does not count. A custom
/// renderer calls [`Self::note`] after its primary-window present returns. The engine renderer
/// does this for both boot splashes and ordinary frames.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PrimaryWindowPresented(bool);

impl PrimaryWindowPresented {
    /// Records a completed primary-window present. Repeated calls are harmless.
    pub fn note(&mut self) {
        self.0 = true;
    }

    /// Whether any primary-window frame has been presented in this world.
    #[must_use]
    pub fn is_presented(self) -> bool {
        self.0
    }
}

/// Which way up a phone or tablet game may be held (spec 140 § 4 rule 5, `[platforms.ios]
/// orientation`). A rotation within the allowed set is a resize, never a new surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
pub enum ScreenOrientation {
    /// Landscape left and right.
    Landscape,
    /// Portrait (and upside down where the device allows it).
    Portrait,
    /// Every orientation the app's `Info.plist` lists.
    #[default]
    All,
}

impl ScreenOrientation {
    /// The `Regia.toml` spelling: `landscape`, `portrait` or `all`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Landscape => "landscape",
            Self::Portrait => "portrait",
            Self::All => "all",
        }
    }

    /// Parses the `Regia.toml` spelling; anything else is refused with
    /// [`MANIFEST_IOS_ORIENTATION`].
    ///
    /// # Errors
    ///
    /// [`MANIFEST_IOS_ORIENTATION`] for an unknown value.
    pub fn parse(value: &str) -> Result<Self, &'static str> {
        match value {
            "landscape" => Ok(Self::Landscape),
            "portrait" => Ok(Self::Portrait),
            "all" => Ok(Self::All),
            _ => Err(MANIFEST_IOS_ORIENTATION),
        }
    }
}

/// Error code of an unknown `[platforms.ios] orientation` value (spec 140 § 5.1).
pub const MANIFEST_IOS_ORIENTATION: &str = "manifest_ios_orientation";

/// How a full-screen mobile window treats the system around it (spec 140 § 4 rule 5, § 6.1).
/// The window is created with it, and a later change is applied to the open window at the end of the
/// frame that made it; [`MobileScreenApplied`] says what the window has. iOS only, other platforms
/// ignore it. A stage change keeps the value unless the next stage inserts its own.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq, Reflect)]
pub struct MobileScreen {
    /// The orientations the window may take, within what `Info.plist` allows.
    pub orientation: ScreenOrientation,
    /// The first swipe from any screen edge goes to the game, and a second one to the system
    /// (Control Center, Notification Center, the home gesture), so a thumb on a virtual stick near
    /// an edge does not leave the game.
    pub defer_system_edge_gestures: bool,
    /// The home indicator bar fades out while the player is not touching near it.
    pub hide_home_indicator: bool,
}

/// The [`MobileScreen`] the open window has; `None` on platforms that ignore it and before the
/// window exists. The orientation is what the window allows: UIKit rotates to it when the device
/// and `Info.plist` allow it too.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MobileScreenApplied(pub Option<MobileScreen>);

impl Default for MobileScreen {
    fn default() -> Self {
        Self {
            orientation: ScreenOrientation::All,
            defer_system_edge_gestures: true,
            hide_home_indicator: true,
        }
    }
}

/// Fullscreen mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[reflect(Default)]
pub enum WindowMode {
    /// A normal window.
    #[default]
    Windowed,
    /// Borderless fullscreen on the current monitor, at its desktop mode.
    BorderlessFullscreen,
    /// Exclusive fullscreen (ADR-10274): the monitor switches to the video mode closest to the
    /// request ([`crate::choose_video_mode`]). Where the platform has no exclusive mode (Wayland,
    /// Android) it is applied as borderless and [`WindowStatus::fullscreen_fallback`] says why.
    ExclusiveFullscreen(crate::VideoModeRequest),
}

impl WindowMode {
    /// The mode's stable lowercase name: `windowed`, `borderless_fullscreen` or
    /// `exclusive_fullscreen` (agent protocol, telemetry).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Windowed => "windowed",
            Self::BorderlessFullscreen => "borderless_fullscreen",
            Self::ExclusiveFullscreen(_) => "exclusive_fullscreen",
        }
    }

    /// Whether the mode is a fullscreen one (borderless or exclusive).
    #[must_use]
    pub fn is_fullscreen(self) -> bool {
        !matches!(self, Self::Windowed)
    }
}

/// Presentation mode, read by the renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[reflect(Default)]
pub enum PresentMode {
    /// Wait for vertical blank (no tearing).
    #[default]
    Vsync,
    /// Vsync, but late frames may tear.
    VsyncRelaxed,
    /// No waiting (may tear).
    Immediate,
}

/// Cursor grab mode.
///
/// winit 0.30 does not implement every mode on every backend. The platform seam rewrites or falls
/// back before failing: [`Locked`](Self::Locked) is applied as [`Confined`](Self::Confined) on X11
/// (including Xwayland), and steps to `Confined` on Windows and Wayland only when the toolkit
/// returns `NotSupported` for `Locked`; [`Confined`](Self::Confined) is applied as
/// [`Locked`](Self::Locked) on macOS.
/// [`CursorGrabState`](crate::CursorGrabState) reports the effective mode in effect and any typed
/// [`CursorGrabError`](crate::CursorGrabError). A transient OS refusal stays pending and is
/// retried on a later frame (`docs/specs/11-platform-and-input.md` § 1, ADR-11565).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Reflect)]
#[reflect(Default)]
pub enum CursorGrab {
    /// Free cursor.
    #[default]
    None,
    /// Kept inside the window. On macOS this falls back to [`Locked`](Self::Locked).
    Confined,
    /// Locked in place (mouse-look). Falls back to [`Confined`](Self::Confined) on X11, and on
    /// other desktop backends only when the toolkit reports `Locked` as not supported.
    Locked,
}

impl CursorGrab {
    /// Stable lowercase grab mode name (`none`, `confined` or `locked`).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Confined => "confined",
            Self::Locked => "locked",
        }
    }
}

/// While `true`, every OS window gets a visible, free cursor, whatever its [`Window`] component
/// asks for (ADR-7349). The components keep the game's own `cursor_grab` and `cursor_visible`
/// and the game may keep writing them; the window layer only stops passing them to the OS. When it
/// turns `false`, the components' current values are applied again on the next `PostUpdate`.
///
/// A system overlay that draws inside the game's window and needs the mouse sets it, so the game
/// cannot take the pointer back while the overlay is open: the Steam plugin sets it from
/// `OverlayOpened` to `OverlayClosed`.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CursorRelease(pub bool);

impl CursorRelease {
    /// The grab the OS gets for a window whose component asks for `grab`.
    #[must_use]
    pub fn grab(self, grab: CursorGrab) -> CursorGrab {
        if self.0 { CursorGrab::None } else { grab }
    }

    /// Whether the OS cursor is shown for a window whose component asks for `visible`.
    #[must_use]
    pub fn visible(self, visible: bool) -> bool {
        self.0 || visible
    }
}

/// What the window layer has asked the OS for, counted (ADR-7349): each `set_cursor_grab` and
/// `set_cursor_visible` call the window layer made, and the last value of each. A trace or a test
/// reads it to see whether the game re-grabbed the pointer (for example while the Steam overlay is
/// open). Stays at zero in a build without the window feature.
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CursorCalls {
    /// `set_cursor_grab` calls made (refused ones included).
    pub grab_calls: u64,
    /// The grab the last call asked for (before the per-backend rewrite of `Locked`/`Confined`).
    pub last_grab: CursorGrab,
    /// `set_cursor_visible` calls made.
    pub visible_calls: u64,
    /// The value the last `set_cursor_visible` call passed (`false` before the first call).
    pub last_visible: bool,
    /// Custom cursors created from a [`CursorImage`] (each distinct image once while cached).
    pub image_creates: u64,
    /// `set_cursor` calls made for a [`Window::cursor_image`] change (custom or back to default).
    pub image_calls: u64,
    /// Whether the last of those calls set a custom image (`false`: the default arrow).
    pub last_image_custom: bool,
}

/// A window. Lives on an entity; changes are applied to the OS window in `PostUpdate`.
#[derive(Component, Debug, Clone, Reflect)]
#[reflect(Component, Default)]
pub struct Window {
    /// Title bar text.
    pub title: String,
    /// Requested size in logical pixels.
    pub logical_size: (f64, f64),
    /// Fullscreen mode.
    pub mode: WindowMode,
    /// The monitor a fullscreen mode covers; `None` is [`MonitorSelector::Current`](crate::MonitorSelector).
    /// Read when the window is created fullscreen and on every fullscreen request; a change while
    /// fullscreen moves the window. An exclusive request whose
    /// [`VideoModeRequest::monitor`](crate::VideoModeRequest) names a monitor uses that one.
    /// [`WindowStatus::fullscreen_monitor`] says which monitor was used.
    pub monitor: Option<crate::MonitorSelector>,
    /// Presentation mode.
    pub present_mode: PresentMode,
    /// User can resize.
    pub resizable: bool,
    /// OS decorations.
    pub decorations: bool,
    /// Cursor visible over the window.
    pub cursor_visible: bool,
    /// Cursor grab.
    pub cursor_grab: CursorGrab,
    /// IME input enabled.
    pub ime_enabled: bool,
    /// Application id the desktop uses to group, match and place windows (Wayland `app_id`, X11
    /// `WM_CLASS`). `None` = `regia.<executable name>`. Set at window creation only.
    pub app_id: Option<String>,
    /// Current surface size in physical pixels (kept up to date by the platform layer).
    pub physical_size: (u32, u32),
    /// Current scale factor (kept up to date by the platform layer).
    pub scale_factor: f64,
    /// A custom OS cursor image shown over the window; `None` is the system's default arrow.
    /// Desktop only (Android and iOS have no pointer cursor to replace). Not reflected: the pixels
    /// are not editor data.
    #[reflect(ignore)]
    pub cursor_image: Option<CursorImage>,
}

/// The largest cursor image side [`CursorImage::new`] accepts, in pixels. Desktop compositors
/// scale or refuse larger cursors.
pub const MAX_CURSOR_IMAGE_SIZE: u32 = 256;

/// An RGBA8 cursor image with its hotspot (the pixel that points), for [`Window::cursor_image`].
///
/// Built with [`CursorImage::new`], which checks the size, the byte count and the hotspot, so the
/// platform layer can hand it to the OS without a second check. The pixels are shared: cloning
/// is cheap, and the same image set on several windows is uploaded to the OS once.
#[derive(Clone, Eq)]
pub struct CursorImage {
    rgba: std::sync::Arc<[u8]>,
    size: (u32, u32),
    hotspot: (u32, u32),
}

/// Why [`CursorImage::new`] refused an image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorImageError {
    /// A side is 0 or larger than [`MAX_CURSOR_IMAGE_SIZE`].
    BadSize {
        /// The size given.
        size: (u32, u32),
    },
    /// The byte count is not `width * height * 4`.
    BadLength {
        /// The bytes the size needs.
        expected: usize,
        /// The bytes given.
        actual: usize,
    },
    /// The hotspot is not inside the image.
    HotspotOutside {
        /// The hotspot given.
        hotspot: (u32, u32),
        /// The image size.
        size: (u32, u32),
    },
}

impl CursorImageError {
    /// A stable machine-readable code for the error.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadSize { .. } => "cursor_image_bad_size",
            Self::BadLength { .. } => "cursor_image_bad_length",
            Self::HotspotOutside { .. } => "cursor_image_hotspot_outside",
        }
    }
}

impl std::fmt::Display for CursorImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BadSize { size } => write!(
                f,
                "{}: cursor image is {}x{}; each side must be 1..={MAX_CURSOR_IMAGE_SIZE}",
                self.code(),
                size.0,
                size.1
            ),
            Self::BadLength { expected, actual } => write!(
                f,
                "{}: cursor image has {actual} bytes; RGBA8 at its size needs {expected}",
                self.code()
            ),
            Self::HotspotOutside { hotspot, size } => write!(
                f,
                "{}: cursor hotspot ({}, {}) is outside the {}x{} image",
                self.code(),
                hotspot.0,
                hotspot.1,
                size.0,
                size.1
            ),
        }
    }
}

impl std::error::Error for CursorImageError {}

impl CursorImage {
    /// An image from tightly packed RGBA8 rows (top row first, straight alpha), `size` as
    /// `(width, height)` and the `hotspot` pixel as `(x, y)` from the top-left.
    ///
    /// # Errors
    /// [`CursorImageError`] when a side is 0 or above [`MAX_CURSOR_IMAGE_SIZE`], the byte count is
    /// not `width * height * 4`, or the hotspot is outside the image.
    pub fn new(
        rgba: impl Into<std::sync::Arc<[u8]>>,
        size: (u32, u32),
        hotspot: (u32, u32),
    ) -> Result<Self, CursorImageError> {
        let rgba = rgba.into();
        let side_ok = |s: u32| (1..=MAX_CURSOR_IMAGE_SIZE).contains(&s);
        if !side_ok(size.0) || !side_ok(size.1) {
            return Err(CursorImageError::BadSize { size });
        }
        // Both sides are at most 256, so the product fits any usize.
        let expected = size.0 as usize * size.1 as usize * 4;
        if rgba.len() != expected {
            return Err(CursorImageError::BadLength {
                expected,
                actual: rgba.len(),
            });
        }
        if hotspot.0 >= size.0 || hotspot.1 >= size.1 {
            return Err(CursorImageError::HotspotOutside { hotspot, size });
        }
        Ok(Self { rgba, size, hotspot })
    }

    /// The RGBA8 pixels, rows top first.
    #[must_use]
    pub fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    /// `(width, height)` in pixels.
    #[must_use]
    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The hotspot pixel `(x, y)` from the top-left.
    #[must_use]
    pub fn hotspot(&self) -> (u32, u32) {
        self.hotspot
    }
}

impl PartialEq for CursorImage {
    fn eq(&self, other: &Self) -> bool {
        // The shared-pixels check first: a window that keeps its image compares in O(1) per frame.
        self.size == other.size
            && self.hotspot == other.hotspot
            && (std::sync::Arc::ptr_eq(&self.rgba, &other.rgba) || self.rgba == other.rgba)
    }
}

impl std::hash::Hash for CursorImage {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.size.hash(state);
        self.hotspot.hash(state);
        self.rgba.hash(state);
    }
}

impl std::fmt::Debug for CursorImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The pixels are left out: a 32x32 image is 4 KiB of bytes in a log line.
        f.debug_struct("CursorImage")
            .field("size", &self.size)
            .field("hotspot", &self.hotspot)
            .finish_non_exhaustive()
    }
}

impl Default for Window {
    fn default() -> Self {
        Self {
            title: "Regia Engine".into(),
            logical_size: (1280.0, 720.0),
            mode: WindowMode::Windowed,
            monitor: None,
            present_mode: PresentMode::Vsync,
            resizable: true,
            decorations: true,
            cursor_visible: true,
            cursor_grab: CursorGrab::None,
            ime_enabled: false,
            app_id: None,
            physical_size: (0, 0),
            scale_factor: 1.0,
            cursor_image: None,
        }
    }
}

/// Where the focused text field's caret (or IME composition) is, in the window's physical
/// pixels, so the OS can open the input method's candidate window next to it (ADR-7208). The
/// runtime UI writes it every frame a text field is focused; the platform layer hands changes to
/// the OS window (`set_ime_cursor_area` on desktop and iOS; Android has no candidate window to
/// place, so it is ignored there).
#[derive(Resource, Debug, Clone, Copy, PartialEq, Default)]
pub struct ImeCursorArea {
    /// The window the rect belongs to (`None`: the primary window).
    pub window: Option<Entity>,
    /// `[x, y, w, h]` in physical px from the window's top-left; `None` while no field is focused.
    pub rect: Option<[f32; 4]>,
}

/// Marks the primary window.
#[derive(Component, Debug, Clone, Copy, Default, Reflect)]
#[reflect(Component, Default)]
pub struct PrimaryWindow;

/// `regia.<executable name>`, the default [`Window::app_id`].
pub fn default_app_id() -> String {
    format!("regia.{}", crate::paths::exe_stem())
}

/// The smallest window the window layer asks the OS for, in logical pixels (ADR-7880). A smaller
/// [`Window::logical_size`] is refused with [`WINDOW_SIZE_TOO_SMALL`].
pub const MIN_WINDOW_LOGICAL_SIZE: (f64, f64) = (320.0, 180.0);

/// Refusal code: a [`Window::logical_size`] that is not finite or not positive.
pub const WINDOW_SIZE_INVALID: &str = "window_size_invalid";
/// Refusal code: a [`Window::logical_size`] below [`MIN_WINDOW_LOGICAL_SIZE`] on either axis.
pub const WINDOW_SIZE_TOO_SMALL: &str = "window_size_too_small";
/// Refusal code: the platform's window is the whole screen and cannot be resized (Android).
pub const WINDOW_SIZE_FIXED: &str = "window_size_fixed";
/// Refusal code: the platform's window is always fullscreen, so [`WindowMode::Windowed`] cannot
/// be applied (Android).
pub const WINDOW_MODE_FIXED: &str = "window_mode_fixed";

/// The monitor a window is on, as the OS reports it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MonitorExtent {
    /// Monitor size in physical pixels.
    pub physical_size: (u32, u32),
    /// The monitor's scale factor (physical pixels per logical pixel).
    pub scale_factor: f64,
}

impl MonitorExtent {
    /// The monitor size in logical pixels (physical size over the scale factor; a scale factor
    /// that is not finite and positive counts as 1).
    #[must_use]
    pub fn logical_size(&self) -> (f64, f64) {
        let scale = if self.scale_factor.is_finite() && self.scale_factor > 0.0 {
            self.scale_factor
        } else {
            1.0
        };
        (
            f64::from(self.physical_size.0) / scale,
            f64::from(self.physical_size.1) / scale,
        )
    }
}

/// A size or mode request the window layer did not pass to the OS, and why (ADR-7880). The
/// window keeps the size and mode it had.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowRefusal {
    /// Stable lowercase code: [`WINDOW_SIZE_INVALID`], [`WINDOW_SIZE_TOO_SMALL`],
    /// [`WINDOW_SIZE_FIXED`], [`WINDOW_MODE_FIXED`] or
    /// [`FULLSCREEN_NO_MONITOR`](crate::FULLSCREEN_NO_MONITOR).
    pub code: &'static str,
    /// The requested logical size.
    pub requested_size: (f64, f64),
    /// The requested mode.
    pub requested_mode: WindowMode,
}

/// Whether the OS last reported the window hidden from view (winit `Occluded`), kept on every OS
/// window entity by the window layer. It starts `false`. macOS, iOS, X11 and the web report
/// occlusion; Windows, Wayland and Android send none and keep it `false`. A minimized window is
/// [`crate::WindowMinimized`] where the OS answers. Every change also writes a
/// [`WindowOccluded`](crate::WindowOccluded).
#[derive(Component, Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowOcclusion {
    /// True when the OS says the window cannot be seen.
    pub occluded: bool,
}

/// What the window layer last did with a [`Window`]'s size and mode (ADR-7880). The window layer
/// keeps it on every OS window entity; a build without the window feature never writes it.
///
/// A size request is clamped to the monitor the window is on (when the OS reports one) before it
/// reaches the OS, and a size or mode the platform cannot take is refused: the window keeps the
/// old one and [`Self::refused`] says why. [`Window::logical_size`] keeps the request as written.
#[derive(Component, Debug, Clone, Default, PartialEq)]
pub struct WindowStatus {
    /// The monitor the window was on at the last size or mode request (or its creation); `None`
    /// when the OS reports none.
    pub monitor: Option<MonitorExtent>,
    /// The logical size last passed to the OS (after the clamp); `None` until a request.
    pub applied_logical_size: Option<(f64, f64)>,
    /// The mode last passed to the OS; `None` until a mode change.
    pub applied_mode: Option<WindowMode>,
    /// The last refused request; cleared by the next request that is applied.
    pub refused: Option<WindowRefusal>,
    /// Size requests passed to the OS so far.
    pub size_requests: u64,
    /// Mode changes passed to the OS so far.
    pub mode_requests: u64,
    /// Moves of the window the OS reported so far (`WindowEvent::Moved`; telemetry's hitch
    /// record counts them as `window_events.moved`, KI-RN-027). Wayland reports none.
    pub moves: u64,
    /// The video mode an exclusive request switched the monitor to (ADR-10274); `None` in
    /// windowed and borderless mode.
    pub applied_video_mode: Option<crate::VideoModeInfo>,
    /// Why the last exclusive request was applied as borderless (an `EXCLUSIVE_*` code), or
    /// [`crate::MONITOR_NOT_FOUND`] when a fullscreen request went to the fallback monitor instead
    /// of the selected one ([`Window::monitor`], [`crate::VideoModeRequest::monitor`]).
    pub fullscreen_fallback: Option<&'static str>,
    /// The exclusive window has given the display back while unfocused (Windows: left fullscreen
    /// and minimized; ADR-10274). Cleared when focus returns and exclusive is entered again.
    pub exclusive_yielded: bool,
    /// Times an exclusive window gave the display back on focus loss.
    pub exclusive_yields: u64,
    /// The index in [`crate::Monitors::monitors`] of the monitor the last fullscreen request
    /// covered (borderless or exclusive); `None` in windowed mode and before a fullscreen request.
    pub fullscreen_monitor: Option<usize>,
    /// That monitor's OS name, when the OS gives one.
    pub fullscreen_monitor_name: Option<String>,
}

/// Refusal code: the platform has one fixed OS window (Android, iOS), so a non-primary
/// [`Window`] gets no OS window of its own (ADR-14074).
pub const WINDOW_EXTRA_FIXED_PLATFORM: &str = "window_extra_fixed_platform";
/// Refusal code: the OS refused to create a non-primary [`Window`]'s OS window (ADR-14074).
pub const WINDOW_EXTRA_CREATE_FAILED: &str = "window_extra_create_failed";

/// Why a non-primary [`Window`] was given no OS window (ADR-14074).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtraWindowRefusal {
    /// The platform has one fixed OS window (Android, iOS).
    FixedWindowPlatform,
    /// The OS refused to create the window.
    CreateFailed,
}

impl ExtraWindowRefusal {
    /// The stable lowercase code: [`WINDOW_EXTRA_FIXED_PLATFORM`] or [`WINDOW_EXTRA_CREATE_FAILED`].
    pub fn code(self) -> &'static str {
        match self {
            Self::FixedWindowPlatform => WINDOW_EXTRA_FIXED_PLATFORM,
            Self::CreateFailed => WINDOW_EXTRA_CREATE_FAILED,
        }
    }
}

/// Set by the window layer on a non-primary [`Window`] that was given no OS window (ADR-14074).
///
/// The runner does not ask the OS again while this component is present, so a refused create is
/// not retried every frame. Removing the component (and keeping the `Window`) asks once more.
#[derive(Component, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtraWindowRefused {
    /// Why the window was refused.
    pub reason: ExtraWindowRefusal,
}

/// The logical size the window layer asks the OS for when a window requests `requested`
/// (ADR-7880): each axis clamped to `monitor` (the monitor's logical size, when known). `fixed`
/// is a platform whose window is the screen. The error is a refusal code ([`WINDOW_SIZE_FIXED`],
/// [`WINDOW_SIZE_INVALID`], [`WINDOW_SIZE_TOO_SMALL`]); a refused size leaves the window as it is.
pub fn plan_window_size(
    requested: (f64, f64),
    monitor: Option<(f64, f64)>,
    fixed: bool,
) -> Result<(f64, f64), &'static str> {
    if fixed {
        return Err(WINDOW_SIZE_FIXED);
    }
    let (w, h) = requested;
    if !(w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0) {
        return Err(WINDOW_SIZE_INVALID);
    }
    if w < MIN_WINDOW_LOGICAL_SIZE.0 || h < MIN_WINDOW_LOGICAL_SIZE.1 {
        return Err(WINDOW_SIZE_TOO_SMALL);
    }
    let Some((mw, mh)) =
        monitor.filter(|(mw, mh)| mw.is_finite() && mh.is_finite() && *mw >= 1.0 && *mh >= 1.0)
    else {
        return Ok((w, h));
    };
    // A monitor smaller than the minimum still gets a window that fits it.
    Ok((w.min(mw), h.min(mh)))
}

/// The monitor extent a size request is clamped to, given the window's current logical size
/// (ADR-7880). Some platforms report a rotated panel unrotated: the Steam Deck's 800x1280 panel,
/// shown landscape, reads as 800x1280 through winit on Wayland. When the current window does not fit
/// the report but fits it rotated, the rotated extent is the screen; when it fits neither, the
/// report is not trusted and `None` (no clamp) is returned. A window size of zero (not reported
/// yet) cannot tell the orientation either, so it is `None` too: the window layer applies the
/// request unclamped and applies it again once the OS reports a size (ADR-7979), instead of
/// locking a portrait clamp (a Deck's saved 1280x800 cut to width 800) on the first apply.
#[must_use]
pub fn orient_monitor(monitor: (f64, f64), current: (f64, f64)) -> Option<(f64, f64)> {
    if current.0 <= 0.0 || current.1 <= 0.0 {
        return None;
    }
    let fits = |extent: (f64, f64)| current.0 <= extent.0 + 0.5 && current.1 <= extent.1 + 0.5;
    if fits(monitor) {
        Some(monitor)
    } else if fits((monitor.1, monitor.0)) {
        Some((monitor.1, monitor.0))
    } else {
        None
    }
}

/// What the window layer does on a new window's first frame with the size it was created at
/// (ADR-14499). The creation request goes out before the window has a monitor to clamp to, so it
/// is planned once the window exists.
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(not(has_window), allow(dead_code))]
pub(crate) enum CreationSize {
    /// The creation size fits: it is the applied size and no further request goes out.
    Keep((f64, f64)),
    /// The creation size is larger than the monitor: this clamped size is requested.
    Clamp((f64, f64)),
    /// The OS has not reported the window's size, so the monitor's orientation is unknown: the
    /// creation size stands until the size arrives and the request is planned again (ADR-7979).
    Unoriented((f64, f64)),
}

/// Plans a new window's creation size `requested` against `monitor` (its logical size, when the OS
/// reports one) and the window's `current` logical size. `None` when the size would be refused
/// ([`plan_window_size`]): the window keeps what the OS made of the creation request.
///
/// The monitor is oriented by the window's size as for any request ([`orient_monitor`]). When that
/// fails because the OS kept a window larger than the monitor both ways (X11 makes a 10000x10000
/// window as asked), the window's size says nothing about the orientation, and the request's own
/// aspect picks it: a landscape request gets the landscape extent, a portrait one the portrait
/// extent, a square one the report as is.
#[cfg_attr(not(has_window), allow(dead_code))]
pub(crate) fn plan_creation_size(
    requested: (f64, f64),
    monitor: Option<(f64, f64)>,
    current: (f64, f64),
) -> Option<CreationSize> {
    let known = current.0 > 0.0 && current.1 > 0.0;
    let extent = match monitor {
        Some(_) if !known => {
            return plan_window_size(requested, None, false)
                .ok()
                .map(CreationSize::Unoriented);
        }
        Some(monitor) => {
            Some(orient_monitor(monitor, current).unwrap_or_else(|| aspect_extent(monitor, requested)))
        }
        None => None,
    };
    let size = plan_window_size(requested, extent, false).ok()?;
    Some(if size == requested {
        CreationSize::Keep(size)
    } else {
        CreationSize::Clamp(size)
    })
}

/// `monitor` turned to the aspect of `requested`; a square request keeps the report as is.
#[cfg_attr(not(has_window), allow(dead_code))]
fn aspect_extent(monitor: (f64, f64), requested: (f64, f64)) -> (f64, f64) {
    let (long, short) = (monitor.0.max(monitor.1), monitor.0.min(monitor.1));
    if requested.0 > requested.1 {
        (long, short)
    } else if requested.0 < requested.1 {
        (short, long)
    } else {
        monitor
    }
}

/// Whether the window layer passes `mode` to the OS: `fixed` is a platform whose window is always
/// fullscreen, where [`WindowMode::Windowed`] is refused with [`WINDOW_MODE_FIXED`].
pub fn plan_window_mode(mode: WindowMode, fixed: bool) -> Result<WindowMode, &'static str> {
    match mode {
        WindowMode::Windowed if fixed => Err(WINDOW_MODE_FIXED),
        mode => Ok(mode),
    }
}

#[cfg(has_window)]
pub use crate::window_os::{DisplayHandle, WindowHandles};
#[cfg(has_window)]
pub(crate) use crate::window_os::{
    apply_ime_cursor_area, apply_window_changes, exclusive_focus, focus_windows, refresh_monitors,
    window_attributes,
};

#[cfg(test)]
mod tests {
    use super::*;

    /// ADR-11184: only `AtCreation` opens the window visible; `Hidden` is the one value that keeps
    /// a hidden window hidden after a frame.
    #[test]
    fn window_reveal_creates_hidden_and_shows_after_a_frame() {
        assert_eq!(WindowReveal::default(), WindowReveal::AtCreation);
        assert!(!WindowReveal::AtCreation.creates_hidden());
        assert!(WindowReveal::AfterFirstFrame.creates_hidden());
        assert!(WindowReveal::Hidden.creates_hidden());
        assert!(WindowReveal::AfterFirstFrame.shows_after_frame());
        assert!(WindowReveal::AtCreation.shows_after_frame());
        assert!(!WindowReveal::Hidden.shows_after_frame());
    }

    /// Spec 140 § 5.1: the three `orientation` spellings round-trip; anything else is refused
    /// with its code. The default screen defers edges and hides the home indicator (§ 6.1).
    #[test]
    fn orientation_spellings_round_trip() {
        for o in [
            ScreenOrientation::Landscape,
            ScreenOrientation::Portrait,
            ScreenOrientation::All,
        ] {
            assert_eq!(ScreenOrientation::parse(o.as_str()), Ok(o));
        }
        for bad in ["Landscape", "landscape_left", "", "both"] {
            assert_eq!(
                ScreenOrientation::parse(bad),
                Err(MANIFEST_IOS_ORIENTATION),
                "{bad:?}"
            );
        }
        let screen = MobileScreen::default();
        assert_eq!(screen.orientation, ScreenOrientation::All);
        assert!(screen.defer_system_edge_gestures && screen.hide_home_indicator);
    }

    #[test]
    fn a_size_larger_than_the_monitor_is_clamped_to_it() {
        // 2560x1440 physical at scale 1.25 is a 2048x1152 logical monitor.
        let monitor = MonitorExtent {
            physical_size: (2560, 1440),
            scale_factor: 1.25,
        };
        assert_eq!(monitor.logical_size(), (2048.0, 1152.0));
        let planned = plan_window_size((3840.0, 2160.0), Some(monitor.logical_size()), false);
        assert_eq!(planned, Ok((2048.0, 1152.0)));
        // One axis over: only that axis is clamped.
        let planned = plan_window_size((1600.0, 1400.0), Some(monitor.logical_size()), false);
        assert_eq!(planned, Ok((1600.0, 1152.0)));
        // A size that fits is passed as is.
        assert_eq!(
            plan_window_size((1280.0, 720.0), Some(monitor.logical_size()), false),
            Ok((1280.0, 720.0))
        );
    }

    #[test]
    fn without_a_monitor_report_the_size_is_passed_unclamped() {
        assert_eq!(
            plan_window_size((7680.0, 4320.0), None, false),
            Ok((7680.0, 4320.0))
        );
        // A monitor report of zero (some compositors before the first output event) is ignored.
        assert_eq!(
            plan_window_size((1920.0, 1080.0), Some((0.0, 0.0)), false),
            Ok((1920.0, 1080.0))
        );
    }

    #[test]
    fn bad_sizes_are_refused_with_their_codes() {
        for bad in [
            (0.0, 720.0),
            (1280.0, -1.0),
            (f64::NAN, 720.0),
            (f64::INFINITY, 720.0),
        ] {
            assert_eq!(
                plan_window_size(bad, None, false),
                Err(WINDOW_SIZE_INVALID),
                "{bad:?}"
            );
        }
        assert_eq!(
            plan_window_size((319.0, 720.0), None, false),
            Err(WINDOW_SIZE_TOO_SMALL)
        );
        assert_eq!(
            plan_window_size((1280.0, 179.0), None, false),
            Err(WINDOW_SIZE_TOO_SMALL)
        );
        assert_eq!(
            plan_window_size(MIN_WINDOW_LOGICAL_SIZE, None, false),
            Ok(MIN_WINDOW_LOGICAL_SIZE)
        );
    }

    #[test]
    fn a_fixed_platform_refuses_sizes_and_windowed_mode() {
        assert_eq!(
            plan_window_size((1280.0, 720.0), None, true),
            Err(WINDOW_SIZE_FIXED)
        );
        assert_eq!(
            plan_window_mode(WindowMode::Windowed, true),
            Err(WINDOW_MODE_FIXED)
        );
        assert_eq!(
            plan_window_mode(WindowMode::BorderlessFullscreen, true),
            Ok(WindowMode::BorderlessFullscreen)
        );
        assert_eq!(
            plan_window_mode(WindowMode::Windowed, false),
            Ok(WindowMode::Windowed)
        );
    }

    #[test]
    fn refusal_codes_are_protocol_safe() {
        for code in [
            WINDOW_SIZE_INVALID,
            WINDOW_SIZE_TOO_SMALL,
            WINDOW_SIZE_FIXED,
            WINDOW_MODE_FIXED,
        ] {
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
    }

    #[test]
    fn a_monitor_with_a_bad_scale_reads_at_scale_one() {
        let monitor = MonitorExtent {
            physical_size: (1920, 1080),
            scale_factor: 0.0,
        };
        assert_eq!(monitor.logical_size(), (1920.0, 1080.0));
    }

    /// The Steam Deck pass (ADR-7880): the 800x1280 panel reads unrotated while the 1278x720 window
    /// shows landscape, and a 1024x600 request was clamped to 800x600 before this.
    #[test]
    fn a_rotated_panel_report_is_turned_to_the_window() {
        let deck = MonitorExtent {
            physical_size: (800, 1280),
            scale_factor: 1.0,
        };
        let oriented = orient_monitor(deck.logical_size(), (1278.0, 720.0));
        assert_eq!(oriented, Some((1280.0, 800.0)));
        assert_eq!(
            plan_window_size((1024.0, 600.0), oriented, false),
            Ok((1024.0, 600.0))
        );
        assert_eq!(
            plan_window_size((4000.0, 3000.0), oriented, false),
            Ok((1280.0, 800.0))
        );
        // A landscape monitor and a window inside it: the report as is.
        assert_eq!(
            orient_monitor((1920.0, 1080.0), (1280.0, 720.0)),
            Some((1920.0, 1080.0))
        );
        // No window size yet: the orientation is unknown, so no clamp (a Deck's saved 1280x800
        // must not be cut to the unrotated report's width 800 on the first apply).
        assert_eq!(orient_monitor((800.0, 1280.0), (0.0, 0.0)), None);
        assert_eq!(orient_monitor((1920.0, 1080.0), (0.0, 720.0)), None);
        // A window larger than the monitor either way: the report is not trusted, no clamp.
        assert_eq!(orient_monitor((1280.0, 720.0), (2560.0, 1440.0)), None);
    }

    /// A window created at 10000x10000 on a 1920x1080 monitor (ADR-14499): its first frame plans
    /// the creation size, whether the OS clamped the window itself (Win32 caps it near the desktop)
    /// or kept it as asked (X11).
    #[test]
    fn an_oversized_creation_size_is_clamped_on_the_first_frame() {
        let monitor = Some((1920.0, 1080.0));
        let request = (10000.0, 10000.0);
        let win32 = plan_creation_size(request, monitor, (1920.0, 1057.0));
        assert_eq!(win32, Some(CreationSize::Clamp((1920.0, 1080.0))));
        let x11 = plan_creation_size(request, monitor, request);
        assert_eq!(x11, Some(CreationSize::Clamp((1920.0, 1080.0))));
        // A 1920x1080 request on a 1024x768 session.
        let small = plan_creation_size((1920.0, 1080.0), Some((1024.0, 768.0)), (1920.0, 1080.0));
        assert_eq!(small, Some(CreationSize::Clamp((1024.0, 768.0))));
    }

    #[test]
    fn a_creation_size_that_fits_is_kept_and_an_unknown_window_size_waits() {
        let monitor = Some((1920.0, 1080.0));
        assert_eq!(
            plan_creation_size((1280.0, 720.0), monitor, (1280.0, 720.0)),
            Some(CreationSize::Keep((1280.0, 720.0)))
        );
        assert_eq!(
            plan_creation_size((1280.0, 720.0), None, (1280.0, 720.0)),
            Some(CreationSize::Keep((1280.0, 720.0)))
        );
        assert_eq!(
            plan_creation_size((4000.0, 3000.0), monitor, (0.0, 0.0)),
            Some(CreationSize::Unoriented((4000.0, 3000.0)))
        );
        assert_eq!(plan_creation_size((10.0, 10.0), monitor, (10.0, 10.0)), None);
    }

    /// An unrotated panel report (the Steam Deck's 800x1280) and an oversized window the OS kept:
    /// the request's aspect orients the clamp, so a landscape request is not cut to width 800.
    #[test]
    fn an_oversized_creation_size_takes_the_monitor_turned_to_its_aspect() {
        let deck = Some((800.0, 1280.0));
        assert_eq!(
            plan_creation_size((4000.0, 3000.0), deck, (4000.0, 3000.0)),
            Some(CreationSize::Clamp((1280.0, 800.0)))
        );
        assert_eq!(
            plan_creation_size((3000.0, 4000.0), Some((1920.0, 1080.0)), (3000.0, 4000.0)),
            Some(CreationSize::Clamp((1080.0, 1920.0)))
        );
        // The window fits the report once turned: the ordinary orientation, as for any request.
        assert_eq!(
            plan_creation_size((1280.0, 800.0), deck, (1280.0, 800.0)),
            Some(CreationSize::Keep((1280.0, 800.0)))
        );
    }
}
