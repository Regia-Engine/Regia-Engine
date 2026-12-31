// SPDX-License-Identifier: MPL-2.0
//! High-resolution screenshots of the main viewport (spec addendum § 3.8, ADR-7768,
//! `book/agents/viewport-tools.md`).
//!
//! **File ▸ Screenshot…** opens a dialog: the size as a multiplier of the perspective pane's size
//! (1x to 8x) or an explicit width and height (16 to 16384 pixels a side), editor helpers on or off
//! (grid, icons, outline and gizmo painted in, or the plain game look), and a file name. The
//! picture is rendered through its own renderer slot (so no pane's history is touched, and its
//! targets are freed afterwards) and written as a PNG into the project's `Saved/Screenshots`
//! folder, atomically (a temporary file renamed into place). A toast names the file and offers
//! **Open folder**. `editor.screenshot` does the same for agents.
//!
//! The capture is one render when both sides fit the tile limit ([`device_limit`], or
//! [`ScreenshotTileLimit`] when a test forces a smaller one). A larger size is stitched from
//! tiles on a worker (ADR-8378). The live renderer is not moved. A hook with no capture
//! snapshot refuses the capture before it starts (`screenshot_hook_snapshot`).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};

use regia_agent::protocol::{INVALID_PARAMS, RpcError};
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::viewport::EditorCamera;
use crate::viewport_agent::Handler;

/// The largest side a screenshot may have, pixels.
pub const MAX_SIDE: u32 = 16384;
/// The smallest side a screenshot may have, pixels.
pub const MIN_SIDE: u32 = 16;
/// The largest multiplier of the pane size.
pub const MAX_MULTIPLIER: u32 = 8;
/// The renderer slot (a viewport instance id no panel uses) screenshots draw through.
pub const SCREENSHOT_INSTANCE: u64 = u64::MAX - 0x0053_484F;
/// The folder under the project root screenshots go to.
pub const SCREENSHOT_FOLDER: &str = "Saved/Screenshots";

/// How big a screenshot is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShotSize {
    /// A whole multiple (1 to [`MAX_MULTIPLIER`]) of the pane's size.
    Multiplier(u32),
    /// An explicit width and height in pixels.
    Exact([u32; 2]),
}

/// Why a screenshot was refused or failed. [`Self::code`] is the agent error reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShotError {
    /// The multiplier is outside 1..=8.
    BadMultiplier(u64),
    /// A side is outside 16..=16384 (or the multiplied pane size is).
    BadSize([u64; 2]),
    /// The file name is empty or has a path separator or a reserved character.
    BadName(String),
    /// No project is open (there is no `Saved/Screenshots` to write to).
    NoProject,
    /// The size needs more than one tile under the device limit.
    ///
    /// Kept so existing matches compile. A side in 16..=16384 is tiled instead of returning
    /// this (ADR-8378).
    NeedsTiles {
        /// The requested size.
        size: [u32; 2],
        /// The device's largest texture side.
        limit: u32,
        /// Tiles the size needs.
        tiles: u32,
    },
    /// An active hook has no capture snapshot (ADR-8378).
    HookSnapshot {
        /// Hook names, in the order the renderer reported them.
        missing: Vec<String>,
    },
    /// The capture was cancelled before it finished.
    Cancelled,
    /// The render produced no picture (no adapter).
    RenderFailed,
    /// Writing the file failed.
    Write(String),
}

impl ShotError {
    /// The stable agent error reason.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::BadMultiplier(_) => "screenshot_bad_multiplier",
            Self::BadSize(_) => "screenshot_bad_size",
            Self::BadName(_) => "screenshot_bad_name",
            Self::NoProject => "screenshot_no_project",
            Self::NeedsTiles { .. } => "screenshot_needs_tiles",
            Self::HookSnapshot { .. } => "screenshot_hook_snapshot",
            Self::Cancelled => "screenshot_cancelled",
            Self::RenderFailed => "screenshot_render_failed",
            Self::Write(_) => "screenshot_write_failed",
        }
    }

    /// A sentence for the dialog and the toast.
    #[must_use]
    pub fn message(&self) -> String {
        match self {
            Self::BadMultiplier(m) => format!("multiplier {m} is outside 1 to {MAX_MULTIPLIER}"),
            Self::BadSize([w, h]) => format!("{w}x{h} is outside {MIN_SIDE} to {MAX_SIDE} pixels a side"),
            Self::BadName(name) => format!("`{name}` is not a plain file name"),
            Self::NoProject => {
                "open a project first; screenshots go to its Saved/Screenshots folder".to_owned()
            }
            Self::NeedsTiles { size, limit, tiles } => format!(
                "{}x{} needs {tiles} tiles (largest side {limit})",
                size[0], size[1]
            ),
            Self::HookSnapshot { missing } => format!(
                "screenshot capture refused: these hooks have no capture snapshot: {}",
                missing.join(", ")
            ),
            Self::Cancelled => "the screenshot capture was cancelled".to_owned(),
            Self::RenderFailed => "the viewport render produced no picture".to_owned(),
            Self::Write(err) => format!("cannot write the screenshot: {err}"),
        }
    }

    /// The agent error for this refusal.
    #[must_use]
    pub fn to_rpc(&self) -> RpcError {
        RpcError::new(
            INVALID_PARAMS,
            self.code(),
            self.message(),
            match self {
                Self::NoProject => "start the editor with --project <dir>",
                Self::NeedsTiles { .. } => "ask for a size within the device limit",
                Self::HookSnapshot { .. } => {
                    "implement capture_snapshot and capture_name on the hook; see book/agents/viewport-tools.md"
                }
                Self::Cancelled => "start the capture again",
                _ => "see book/agents/viewport-tools.md",
            },
        )
    }
}

/// The pixel size `size` means for a pane of `base` pixels.
///
/// # Errors
///
/// [`ShotError::BadMultiplier`] or [`ShotError::BadSize`] outside the ranges.
pub fn resolve_size(size: ShotSize, base: [u32; 2]) -> Result<[u32; 2], ShotError> {
    let [width, height] = match size {
        ShotSize::Multiplier(m) => {
            if !(1..=MAX_MULTIPLIER).contains(&m) {
                return Err(ShotError::BadMultiplier(u64::from(m)));
            }
            [
                u64::from(base[0]) * u64::from(m),
                u64::from(base[1]) * u64::from(m),
            ]
        }
        ShotSize::Exact([w, h]) => [u64::from(w), u64::from(h)],
    };
    let side = u64::from(MIN_SIDE)..=u64::from(MAX_SIDE);
    if !side.contains(&width) || !side.contains(&height) {
        return Err(ShotError::BadSize([width, height]));
    }
    Ok([width as u32, height as u32])
}

/// A tile grid: `columns` x `rows` tiles of at most `tile` pixels; the last column and row are
/// cut to the picture's edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TilePlan {
    /// The picture size.
    pub size: [u32; 2],
    /// The largest tile.
    pub tile: [u32; 2],
    /// Tiles across.
    pub columns: u32,
    /// Tiles down.
    pub rows: u32,
}

impl TilePlan {
    /// Tiles in the grid.
    #[must_use]
    pub fn count(&self) -> u32 {
        self.columns * self.rows
    }

    /// The pixel rectangle `[x, y, width, height]` of tile (`column`, `row`).
    #[must_use]
    pub fn tile_rect(&self, column: u32, row: u32) -> [u32; 4] {
        let x = column * self.tile[0];
        let y = row * self.tile[1];
        [
            x,
            y,
            self.tile[0].min(self.size[0].saturating_sub(x)),
            self.tile[1].min(self.size[1].saturating_sub(y)),
        ]
    }
}

/// The fewest equal-width columns and equal-height rows of tiles no larger than `limit` that
/// cover `size`.
#[must_use]
pub fn plan_tiles(size: [u32; 2], limit: u32) -> TilePlan {
    let limit = limit.max(1);
    let columns = size[0].max(1).div_ceil(limit);
    let rows = size[1].max(1).div_ceil(limit);
    TilePlan {
        size,
        tile: [size[0].div_ceil(columns), size[1].div_ceil(rows)],
        columns,
        rows,
    }
}

/// The largest side one render may have on `device` (its 2D texture limit, at most [`MAX_SIDE`]).
#[must_use]
pub fn device_limit(device: &regia_render::RenderDevice) -> u32 {
    device.device.limits().max_texture_dimension_2d.min(MAX_SIDE)
}

/// Forces the tile side a screenshot plans with, capped by the device limit when a device is
/// known (ADR-8378). Tests insert this so a small picture still stitches.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScreenshotTileLimit(pub u32);

/// A tiled capture the dialog started and has not joined. The frame loop keeps drawing.
///
/// The result channel sits in a mutex: `std::sync::mpsc::Receiver` is not `Sync`, and a resource must be.
#[derive(Resource)]
pub struct ScreenshotCapture {
    /// Tiles finished.
    pub progress: Arc<AtomicU32>,
    /// Tiles in the plan.
    pub total: u32,
    /// Set by Cancel or Esc. The worker checks it between tiles.
    pub cancel: Arc<AtomicBool>,
    receiver: Mutex<Receiver<Result<crate::render::TiledPixels, ShotError>>>,
    /// Editor helpers painted when the pixels arrive.
    helpers: bool,
    /// File name inside `Saved/Screenshots`, already validated.
    file_name: String,
    /// Project root the file is written under.
    root: PathBuf,
}

/// The label the dialog shows while tile `done` of `total` is in progress.
///
/// `done` is how many tiles have finished, so the label names the tile being worked.
#[must_use]
pub fn progress_label(done: u32, total: u32) -> String {
    let total = total.max(1);
    let tile = done.saturating_add(1).min(total);
    format!("tile {tile} of {total}")
}

/// Refuses the capture when the world's runtime renderer has an active hook with no snapshot.
///
/// An editor with no [`regia_render::RuntimeRenderer`] has nothing to copy. This does not
/// extract a frame and does not draw.
///
/// # Errors
///
/// [`ShotError::HookSnapshot`] naming every hook that returned no snapshot.
pub fn snapshot_for_capture(world: &mut World) -> Result<(), ShotError> {
    if !world.contains_resource::<regia_render::RuntimeRenderer>() {
        return Ok(());
    }
    match world.resource_scope(
        |_world, runtime: regia_ecs::prelude::Mut<regia_render::RuntimeRenderer>| {
            runtime.0.capture_hook_snapshots()
        },
    ) {
        Ok(_) => Ok(()),
        Err(refusal) => Err(ShotError::HookSnapshot {
            missing: refusal.missing,
        }),
    }
}

/// The tile plan when `size` needs more than one tile, after the snapshot check.
///
/// `device` is `None` in the device-free refusal test: a [`ScreenshotTileLimit`] is the limit,
/// and a missing hook returns before any render. With a device, the forced limit is capped by
/// [`device_limit`].
///
/// # Errors
///
/// [`ShotError::HookSnapshot`] when the plan has more than one tile and a hook has no snapshot.
/// [`ShotError::RenderFailed`] when there is neither a device nor a tile limit.
pub fn gate_tiled(
    world: &mut World,
    size: [u32; 2],
    device: Option<&regia_render::RenderDevice>,
) -> Result<Option<TilePlan>, ShotError> {
    let limit = if let Some(forced) = world
        .get_resource::<ScreenshotTileLimit>()
        .map(|limit| limit.0.max(1))
    {
        match device {
            Some(device) => forced.min(device_limit(device)).max(1),
            None => forced,
        }
    } else if let Some(device) = device {
        device_limit(device)
    } else {
        return Err(ShotError::RenderFailed);
    };
    let plan = plan_tiles(size, limit);
    if plan.count() > 1 {
        snapshot_for_capture(world)?;
        Ok(Some(plan))
    } else {
        Ok(None)
    }
}

fn tile_rects(plan: TilePlan) -> Vec<[u32; 4]> {
    let mut rects = Vec::with_capacity(plan.count() as usize);
    for row in 0..plan.rows {
        for column in 0..plan.columns {
            rects.push(plan.tile_rect(column, row));
        }
    }
    rects
}

fn map_tiled(err: crate::render::TiledCaptureError) -> ShotError {
    match err {
        crate::render::TiledCaptureError::HookSnapshot { missing } => ShotError::HookSnapshot { missing },
        crate::render::TiledCaptureError::Cancelled => ShotError::Cancelled,
        crate::render::TiledCaptureError::Failed(message) => {
            tracing::warn!(target: "regia_editor", "tiled screenshot: {message}");
            ShotError::RenderFailed
        }
    }
}

fn screenshot_request(
    world: &World,
    size: [u32; 2],
    helpers: bool,
    debug_view: regia_render::DebugViewMode,
) -> (crate::render::PaneRequest, crate::views::ViewportLayout) {
    let camera = world
        .get_resource::<EditorCamera>()
        .cloned()
        .unwrap_or_else(EditorCamera::default);
    let mut layout = world
        .get_resource::<crate::views::ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    layout.quad = false;
    if !helpers {
        layout.game_view = true;
    }
    let request = crate::render::PaneRequest {
        pane: 0,
        kind: crate::views::ViewKind::Perspective,
        camera,
        width: size[0],
        height: size[1],
        ids: helpers,
        warm_frames: 0,
        debug_view,
        reference: None,
    };
    (request, layout)
}

fn color_image(pixels: &[u8], size: [u32; 2]) -> Result<egui::ColorImage, ShotError> {
    if pixels.len() != size[0] as usize * size[1] as usize * 4 {
        return Err(ShotError::RenderFailed);
    }
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [size[0] as usize, size[1] as usize],
        pixels,
    ))
}

fn paint_if_helpers(
    image: &mut egui::ColorImage,
    world: &mut World,
    helpers: bool,
    view: crate::views::ViewCamera,
    info: crate::render::PaneInfo,
    ids: Option<crate::picking::IdBuffer>,
    layout: &crate::views::ViewportLayout,
) {
    if !helpers {
        return;
    }
    crate::render::paint_stitched_helpers(
        image,
        world,
        view,
        info,
        ids,
        crate::views::ViewKind::Perspective,
        layout,
    );
}

/// Renders the main viewport's perspective view at `size` pixels, with or without the editor
/// helpers.
///
/// One tile uses the live viewport renderer. More than one tile snapshots hooks, then stitches
/// on a worker. The caller joins that worker.
///
/// # Errors
///
/// [`ShotError::HookSnapshot`] when a tiled capture's hook has no snapshot.
/// [`ShotError::Cancelled`] when the capture is cancelled. [`ShotError::RenderFailed`] without
/// a picture.
pub fn render(
    device: &regia_render::RenderDevice,
    world: &mut World,
    size: [u32; 2],
    helpers: bool,
) -> Result<egui::ColorImage, ShotError> {
    let _span =
        tracing::info_span!(target: "regia_editor", "screenshot_render", width = size[0], height = size[1])
            .entered();
    if let Some(plan) = gate_tiled(world, size, Some(device))? {
        return render_tiles(
            device,
            world,
            size,
            helpers,
            plan,
            regia_render::DebugViewMode::Lit,
        );
    }
    let camera = world.get_resource_or_insert_with(EditorCamera::default).clone();
    let mut layout = world
        .get_resource::<crate::views::ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    layout.quad = false;
    if !helpers {
        layout.game_view = true;
    }
    let instance = crate::viewport_instance::ViewportInstance {
        id: SCREENSHOT_INSTANCE,
        camera: camera.clone(),
        layout,
        settings: world
            .get_resource::<crate::viewport::ViewportSettings>()
            .cloned()
            .unwrap_or_default(),
        link: None,
    };
    let request = crate::render::PaneRequest {
        pane: 0,
        kind: crate::views::ViewKind::Perspective,
        camera,
        width: size[0],
        height: size[1],
        ids: helpers,
        warm_frames: 0,
        debug_view: regia_render::DebugViewMode::Lit,
        reference: None,
    };
    let frame = if helpers {
        crate::render::capture_instance_pane(device, world, &instance, &request)
    } else {
        crate::render::render_instance_pane(device, world, &instance, &request)
    };
    // A large capture's targets are freed at once rather than kept for the next one.
    crate::render::release_instance_renderers(SCREENSHOT_INSTANCE);
    let image = frame.ok_or(ShotError::RenderFailed)?.image;
    if image.size != [size[0] as usize, size[1] as usize] {
        return Err(ShotError::RenderFailed);
    }
    Ok(image)
}

fn render_tiles(
    device: &regia_render::RenderDevice,
    world: &mut World,
    size: [u32; 2],
    helpers: bool,
    plan: TilePlan,
    debug_view: regia_render::DebugViewMode,
) -> Result<egui::ColorImage, ShotError> {
    let (request, layout) = screenshot_request(world, size, helpers, debug_view);
    let progress = Arc::new(AtomicU32::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    let job = crate::render::prepare_tiled_job(
        device,
        world,
        &request,
        &layout,
        tile_rects(plan),
        Arc::clone(&progress),
        Arc::clone(&cancel),
    )
    .map_err(map_tiled)?;
    let view = job.view;
    let info = job.info.clone();
    let layout_paint = layout.clone();
    let handle = std::thread::spawn(move || crate::render::run_tiled_job(job));
    let tiled = match handle.join() {
        Ok(Ok(pixels)) => pixels,
        Ok(Err(err)) => return Err(map_tiled(err)),
        Err(_) => return Err(ShotError::RenderFailed),
    };
    let mut image = color_image(&tiled.pixels, [tiled.width, tiled.height])?;
    paint_if_helpers(&mut image, world, helpers, view, info, tiled.ids, &layout_paint);
    Ok(image)
}

/// Renders the main viewport's perspective view at `size` through the stitch path, in tiles of
/// at most `tile` pixels a side (capped by [`device_limit`]), and returns the image and the tile
/// count.
///
/// Unlike [`render`], one tile also takes the stitch path: the same still policy
/// ([`regia_render::FrameRenderer::render_camera_window`]) over the whole image, with the same
/// proxies, backdrop sky, studio exposure and id buffer. That one-window capture is what a
/// stitched capture of the same size matches (ADR-12776).
///
/// # Errors
///
/// The same errors as [`render`].
pub fn render_stitched(
    device: &regia_render::RenderDevice,
    world: &mut World,
    size: [u32; 2],
    helpers: bool,
    tile: u32,
) -> Result<(egui::ColorImage, u32), ShotError> {
    let _span = tracing::info_span!(target: "regia_editor", "screenshot_render_stitched", width = size[0], height = size[1])
        .entered();
    let plan = plan_tiles(size, tile.max(1).min(device_limit(device)));
    let image = render_tiles(
        device,
        world,
        size,
        helpers,
        plan,
        regia_render::DebugViewMode::Lit,
    )?;
    Ok((image, plan.count()))
}

/// Stitches `request` and returns the image plus the tile count. One tile stays on the live
/// renderer (`capture_pane` when `helpers` is set).
///
/// # Errors
///
/// The same errors as [`render`].
pub(crate) fn render_pane_tiles(
    device: &regia_render::RenderDevice,
    world: &mut World,
    request: &crate::render::PaneRequest,
    helpers: bool,
) -> Result<(egui::ColorImage, u32, crate::render::PaneInfo), ShotError> {
    let size = [request.width, request.height];
    match gate_tiled(world, size, Some(device))? {
        None => {
            let frame = if helpers {
                crate::render::capture_pane(device, world, request)
            } else {
                crate::render::render_pane(device, world, request)
            }
            .ok_or(ShotError::RenderFailed)?;
            Ok((frame.image, 1, frame.info))
        }
        Some(plan) => {
            let tiles = plan.count();
            let mut request = request.clone();
            request.width = size[0];
            request.height = size[1];
            let layout = world
                .get_resource::<crate::views::ViewportLayout>()
                .cloned()
                .unwrap_or_default();
            let progress = Arc::new(AtomicU32::new(0));
            let cancel = Arc::new(AtomicBool::new(false));
            let job = crate::render::prepare_tiled_job(
                device,
                world,
                &request,
                &layout,
                tile_rects(plan),
                progress,
                cancel,
            )
            .map_err(map_tiled)?;
            let view = job.view;
            let info = job.info.clone();
            let handle = std::thread::spawn(move || crate::render::run_tiled_job(job));
            let tiled = match handle.join() {
                Ok(Ok(pixels)) => pixels,
                Ok(Err(err)) => return Err(map_tiled(err)),
                Err(_) => return Err(ShotError::RenderFailed),
            };
            let mut image = color_image(&tiled.pixels, [tiled.width, tiled.height])?;
            paint_if_helpers(&mut image, world, helpers, view, info.clone(), tiled.ids, &layout);
            Ok((image, tiles, info))
        }
    }
}

/// The PNG bytes of `image` (8-bit RGBA).
///
/// # Errors
///
/// The encoder's message.
pub fn png_bytes(image: &egui::ColorImage) -> Result<Vec<u8>, String> {
    let mut raw = Vec::with_capacity(image.pixels.len() * 4);
    for pixel in &image.pixels {
        raw.extend_from_slice(&[pixel.r(), pixel.g(), pixel.b(), pixel.a()]);
    }
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, image.width() as u32, image.height() as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(|err| err.to_string())?;
    writer.write_image_data(&raw).map_err(|err| err.to_string())?;
    drop(writer);
    Ok(bytes)
}

/// Writes `bytes` to `path` atomically: a temporary file next to it, then a rename.
///
/// # Errors
///
/// The IO error of the write or the rename.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temp = path.with_file_name(format!(".{file_name}.{}.tmp", std::process::id()));
    regia_agent::confined_fs::write(&temp, bytes)?;
    regia_agent::confined_fs::rename(&temp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&temp);
    })
}

/// The screenshot folder of a project.
#[must_use]
pub fn screenshots_dir(root: &Path) -> PathBuf {
    root.join(SCREENSHOT_FOLDER)
}

/// The first free `screenshot-NNNN.png` in `dir`.
#[must_use]
pub fn next_name(dir: &Path) -> String {
    (1u32..)
        .map(|n| format!("screenshot-{n:04}.png"))
        .find(|name| !dir.join(name).exists())
        .unwrap_or_else(|| "screenshot.png".to_owned())
}

/// A user file name made safe: `.png` added when missing; empty names and names with a path
/// separator, `..` or a reserved character are refused.
///
/// # Errors
///
/// [`ShotError::BadName`].
pub fn file_name(name: &str) -> Result<String, ShotError> {
    let trimmed = name.trim();
    let bad = trimmed.is_empty()
        || trimmed.starts_with('.')
        || trimmed.contains("..")
        || trimmed
            .chars()
            .any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control());
    if bad {
        return Err(ShotError::BadName(name.to_owned()));
    }
    Ok(if trimmed.to_ascii_lowercase().ends_with(".png") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}.png")
    })
}

/// What a screenshot wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shot {
    /// The PNG file.
    pub path: PathBuf,
    /// Its size, pixels.
    pub size: [u32; 2],
    /// Tiles rendered.
    pub tiles: u32,
}

/// Renders and writes one screenshot into the project's screenshot folder (`name`: a file name,
/// or the next free `screenshot-NNNN.png`).
///
/// # Errors
///
/// Any [`ShotError`].
pub fn take(
    device: &regia_render::RenderDevice,
    world: &mut World,
    size: [u32; 2],
    helpers: bool,
    name: Option<&str>,
) -> Result<Shot, ShotError> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .ok_or(ShotError::NoProject)?;
    let dir = screenshots_dir(&root);
    let name = match name {
        Some(name) => file_name(name)?,
        None => next_name(&dir),
    };
    // The 2D scene view draws one sprite pass at the requested size (spec 86 § 17.8).
    let (image, tiles) = if crate::mode2d::scene_view::is_active(world) {
        (crate::mode2d::scene_view::render_image(device, world, size)?, 1)
    } else {
        let tiles = gate_tiled(world, size, Some(device))?
            .map(|plan| plan.count())
            .unwrap_or(1);
        (render(device, world, size, helpers)?, tiles)
    };
    let bytes = png_bytes(&image).map_err(ShotError::Write)?;
    std::fs::create_dir_all(&dir).map_err(|err| ShotError::Write(err.to_string()))?;
    let path = dir.join(name);
    write_atomic(&path, &bytes).map_err(|err| ShotError::Write(err.to_string()))?;
    Ok(Shot { path, size, tiles })
}

/// Opens the OS file manager at `folder` (Linux `xdg-open`, Windows `explorer`, macOS `open`).
pub(crate) fn open_folder(folder: &Path) {
    #[cfg(windows)]
    let program = "explorer";
    #[cfg(target_os = "macos")]
    let program = "open";
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let program = "xdg-open";
    if regia_core::program::command_at(program)
        .arg(folder)
        .spawn()
        .is_err()
    {
        tracing::warn!(target: "regia_editor", "cannot open a file manager at {}", folder.display());
    }
}

/// The pane size multipliers apply to: the main viewport's perspective pane as last drawn, else
/// 1280x720.
#[must_use]
pub fn pane_size(world: &World) -> [u32; 2] {
    if let Some(view) = world.get_resource::<crate::mode2d::scene_view::SceneView2d>()
        && view.active
    {
        return view.pane;
    }
    world
        .get_resource::<ScreenshotDialog>()
        .and_then(|d| d.pane)
        .unwrap_or([1280, 720])
}

/// The Screenshot dialog's state (File ▸ Screenshot…).
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct ScreenshotDialog {
    /// The window shows.
    pub open: bool,
    /// Multiplier mode when true, explicit size when false.
    pub by_multiplier: bool,
    /// The multiplier, 1..=8.
    pub multiplier: u32,
    /// The explicit size.
    pub exact: [u32; 2],
    /// Editor helpers in the picture.
    pub helpers: bool,
    /// The file name (empty: the next free `screenshot-NNNN.png`).
    pub name: String,
    /// The perspective pane's size in pixels when last drawn.
    pub pane: Option<[u32; 2]>,
    /// The last result line, and the folder the last screenshot went to.
    pub toast: Option<(String, Option<PathBuf>)>,
}

impl Default for ScreenshotDialog {
    fn default() -> Self {
        Self {
            open: false,
            by_multiplier: true,
            multiplier: 2,
            exact: [3840, 2160],
            helpers: false,
            name: String::new(),
            pane: None,
            toast: None,
        }
    }
}

/// Opens the dialog (File ▸ Screenshot…, the `file.screenshot` command).
pub fn open_dialog(world: &mut World) {
    world.get_resource_or_insert_with(ScreenshotDialog::default).open = true;
}

/// Pixel sizes of drawn panes, keyed by `(is_instance, instance id, pane)`.
///
/// Kept off [`ScreenshotDialog`] so existing dialog literals stay valid. `pane` on the dialog
/// remains the main perspective pane 0 (and the `editor.screenshot` `pane` pixel override).
#[derive(Resource, Default)]
pub(crate) struct AddressedPaneSizes {
    sizes: std::collections::BTreeMap<(bool, u64, u8), [u32; 2]>,
    /// Instances whose size was noted, including one that was never published.
    noted_instances: std::collections::BTreeSet<u64>,
    /// Last focused viewport pane `(instance, pane_index)`, used by the Screenshot dialog.
    focused: Option<(Option<u64>, u8)>,
}

/// The pixel size a screenshot multiplier uses for `instance` pane `pane`.
///
/// `instance` `None` is the main viewport. An unnoted main pane 0 uses [`pane_size`]. Any other
/// unnoted pane is 1280×720. An instance that was never noted and is not in
/// [`crate::viewport_instance::ViewportInstances`] is not found (`no viewport instance {id}`).
pub fn addressed_shot_base(
    world: &World,
    instance: Option<u64>,
    pane: usize,
) -> Result<[u32; 2], regia_agent::protocol::RpcError> {
    let Some(index) = u8::try_from(pane).ok().filter(|index| *index <= 3) else {
        return Ok([1280, 720]);
    };
    let stored = |key: (bool, u64, u8)| {
        world
            .get_resource::<AddressedPaneSizes>()
            .and_then(|sizes| sizes.sizes.get(&key).copied())
    };
    match instance {
        None => {
            if pane == 0 {
                if let Some(size) = stored((false, 0, 0)) {
                    return Ok(size);
                }
                return Ok(pane_size(world));
            }
            Ok(stored((false, 0, index)).unwrap_or([1280, 720]))
        }
        Some(id) => {
            let noted = world
                .get_resource::<AddressedPaneSizes>()
                .is_some_and(|sizes| sizes.noted_instances.contains(&id));
            let published = world
                .get_resource::<crate::viewport_instance::ViewportInstances>()
                .is_some_and(|registry| registry.get(id).is_some());
            if !noted && !published {
                return Err(RpcError::not_found(
                    format!("no viewport instance {id}"),
                    "list them with editor.viewport_instances",
                ));
            }
            Ok(stored((true, id, index)).unwrap_or([1280, 720]))
        }
    }
}

/// Records the pixel size of one drawn pane for [`addressed_shot_base`].
///
/// Does not write [`ScreenshotDialog::pane`]. The main perspective pane 0 still calls
/// [`note_pane_size`] itself.
pub fn note_addressed_pane_size(world: &mut World, instance: Option<u64>, pane: usize, size: [u32; 2]) {
    let Some(index) = u8::try_from(pane).ok() else {
        return;
    };
    let mut map = world.get_resource_or_insert_with(AddressedPaneSizes::default);
    match instance {
        None => {
            map.sizes.insert((false, 0, index), size);
        }
        Some(id) => {
            map.noted_instances.insert(id);
            map.sizes.insert((true, id, index), size);
        }
    }
}

/// Records the focused viewport pane whose size the Screenshot dialog should follow.
pub fn note_focused_pane(world: &mut World, instance: Option<u64>, pane: usize) {
    let Some(index) = u8::try_from(pane).ok().filter(|index| *index <= 3) else {
        return;
    };
    let mut map = world.get_resource_or_insert_with(AddressedPaneSizes::default);
    map.focused = Some((instance, index));
}

/// The pane size the Screenshot dialog's multiplier applies to: the last focused pane's noted
/// size, else [`ScreenshotDialog::pane`], else main pane 0's noted size (including orthographic
/// pane 0), else 1280×720.
#[must_use]
pub fn dialog_pane_size(world: &World) -> [u32; 2] {
    if let Some(sizes) = world.get_resource::<AddressedPaneSizes>()
        && let Some((instance, index)) = sizes.focused
    {
        let key = match instance {
            None => (false, 0, index),
            Some(id) => (true, id, index),
        };
        if let Some(&size) = sizes.sizes.get(&key) {
            return size;
        }
    }
    if let Some(size) = world.get_resource::<ScreenshotDialog>().and_then(|d| d.pane) {
        return size;
    }
    if let Some(&size) = world
        .get_resource::<AddressedPaneSizes>()
        .and_then(|sizes| sizes.sizes.get(&(false, 0, 0)))
    {
        return size;
    }
    [1280, 720]
}

/// Notes the main viewport's perspective pane size, in pixels (multipliers apply to it).
pub fn note_pane_size(world: &mut World, size: [u32; 2]) {
    let mut dialog = world.get_resource_or_insert_with(ScreenshotDialog::default);
    if dialog.pane != Some(size) {
        dialog.pane = Some(size);
    }
}

fn poll_capture(world: &mut World) {
    let incoming = {
        let Some(mut job) = world.get_resource_mut::<ScreenshotCapture>() else {
            return;
        };
        let receiver = job
            .receiver
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner());
        match receiver.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(ShotError::RenderFailed)),
        }
    };
    let Some(result) = incoming else {
        return;
    };
    let Some(job) = world.remove_resource::<ScreenshotCapture>() else {
        return;
    };
    let toast = match result {
        Ok(tiled) => finish_async_shot(world, &job, tiled),
        Err(err) => (format!("Screenshot failed: {}", err.message()), None),
    };
    world.get_resource_or_insert_with(ScreenshotDialog::default).toast = Some(toast);
}

fn finish_async_shot(
    world: &mut World,
    job: &ScreenshotCapture,
    tiled: crate::render::TiledPixels,
) -> (String, Option<PathBuf>) {
    let mut image = match color_image(&tiled.pixels, [tiled.width, tiled.height]) {
        Ok(image) => image,
        Err(err) => return (format!("Screenshot failed: {}", err.message()), None),
    };
    let layout = world
        .get_resource::<crate::views::ViewportLayout>()
        .cloned()
        .unwrap_or_default();
    paint_if_helpers(
        &mut image,
        world,
        job.helpers,
        tiled.view,
        tiled.info,
        tiled.ids,
        &layout,
    );
    let dir = screenshots_dir(&job.root);
    if let Err(err) = std::fs::create_dir_all(&dir) {
        return (ShotError::Write(err.to_string()).message(), None);
    }
    let path = dir.join(&job.file_name);
    let bytes = match png_bytes(&image) {
        Ok(bytes) => bytes,
        Err(err) => return (ShotError::Write(err).message(), None),
    };
    if let Err(err) = write_atomic(&path, &bytes) {
        return (ShotError::Write(err.to_string()).message(), None);
    }
    (
        format!("Saved {} ({} x {})", job.file_name, tiled.width, tiled.height),
        Some(dir),
    )
}

fn start_async_capture(
    device: &regia_render::RenderDevice,
    world: &mut World,
    size: [u32; 2],
    helpers: bool,
    name: Option<&str>,
    plan: TilePlan,
) -> Result<(), ShotError> {
    let root = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|project| project.root.clone())
        .ok_or(ShotError::NoProject)?;
    let dir = screenshots_dir(&root);
    let file_name = match name {
        Some(name) => file_name(name)?,
        None => next_name(&dir),
    };
    let (request, layout) = screenshot_request(world, size, helpers, regia_render::DebugViewMode::Lit);
    let progress = Arc::new(AtomicU32::new(0));
    let cancel = Arc::new(AtomicBool::new(false));
    let job = crate::render::prepare_tiled_job(
        device,
        world,
        &request,
        &layout,
        tile_rects(plan),
        Arc::clone(&progress),
        Arc::clone(&cancel),
    )
    .map_err(map_tiled)?;
    let (tx, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(crate::render::run_tiled_job(job).map_err(map_tiled));
    });
    world.insert_resource(ScreenshotCapture {
        progress,
        total: plan.count(),
        cancel,
        receiver: Mutex::new(receiver),
        helpers,
        file_name,
        root,
    });
    Ok(())
}

/// Tracks the notification posted for [`ScreenshotDialog::toast`] so repeated frames never
/// duplicate it and `"open_folder"` actions open the saved folder.
#[derive(Resource, Default)]
struct ScreenshotNotificationState {
    last_posted: Option<(String, Option<PathBuf>)>,
    id: Option<crate::notifications::NotificationId>,
    folder: Option<PathBuf>,
}

/// Syncs [`ScreenshotDialog::toast`] into the shared notification center once per distinct
/// message and executes triggered `"open_folder"` actions.
pub(crate) fn sync_notifications(world: &mut World) {
    let triggered = world
        .get_resource_mut::<crate::notifications::Notifications>()
        .map(|mut center| center.take_triggered("screenshot"))
        .unwrap_or_default();
    if triggered.iter().any(|t| t.action == "open_folder")
        && let Some(folder) = world
            .get_resource::<ScreenshotNotificationState>()
            .and_then(|s| s.folder.clone())
    {
        open_folder(&folder);
    }

    let current = world
        .get_resource::<ScreenshotDialog>()
        .and_then(|d| d.toast.clone());
    let Some((text, folder)) = current else {
        if let Some(mut state) = world.get_resource_mut::<ScreenshotNotificationState>() {
            state.last_posted = None;
        }
        return;
    };
    let already_posted = world
        .get_resource::<ScreenshotNotificationState>()
        .is_some_and(|state| {
            state
                .last_posted
                .as_ref()
                .is_some_and(|(last_text, last_folder)| last_text == &text && last_folder == &folder)
        });
    if already_posted {
        return;
    }

    let level = if folder.is_some() {
        crate::notifications::NotificationLevel::Info
    } else {
        crate::notifications::NotificationLevel::infer(&text)
    };
    let id = {
        let mut center = world.get_resource_or_insert_with(crate::notifications::Notifications::default);
        let id = center.post(level, "screenshot", &text);
        if folder.is_some() {
            center.add_action(
                id,
                "open_folder",
                crate::agent_parity::SCREENSHOT_OPEN_FOLDER.label,
            );
        }
        id
    };
    let mut state = world.get_resource_or_insert_with(ScreenshotNotificationState::default);
    state.last_posted = Some((text, folder.clone()));
    state.id = Some(id);
    state.folder = folder;
}

/// Draws the Screenshot dialog (the shell calls it every frame through `crate::menus::windows`)
/// and routes result messages to the shared notification center. Every control is a focusable
/// widget: Tab walks the dialog, Enter on **Take screenshot** captures, Esc closes. Esc or
/// **Cancel** during a tiled capture sets the cancel flag and leaves the dialog open.
pub fn window(ctx: &egui::Context, world: &mut World) {
    poll_capture(world);
    let Some(mut dialog) = world.get_resource::<ScreenshotDialog>().cloned() else {
        sync_notifications(world);
        return;
    };
    if dialog.open {
        let mut take_now = false;
        let mut open = true;
        let running = world.get_resource::<ScreenshotCapture>().map(|job| {
            (
                progress_label(job.progress.load(Ordering::Acquire), job.total),
                Arc::clone(&job.cancel),
            )
        });
        let dialog_base = dialog_pane_size(world);
        egui::Window::new(tr!("ed-screenshot-screenshot", "Screenshot"))
            .default_pos(crate::tool_windows::default_pos(ctx, "Screenshot"))
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                let base = dialog_base;
                ui.horizontal(|ui| {
                    let mut by = dialog.by_multiplier;
                    crate::agent_parity::action_toggle(
                        ui,
                        &crate::agent_parity::SCREENSHOT_BY_MULTIPLIER,
                        &mut by,
                    );
                    dialog.by_multiplier = by;
                });
                if dialog.by_multiplier {
                    ui.horizontal(|ui| {
                        ui.label(tr!("ed-screenshot-multiplier", "Multiplier"));
                        ui.add(egui::Slider::new(&mut dialog.multiplier, 1..=MAX_MULTIPLIER).suffix("x"));
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.label(tr!("ed-screenshot-width", "Width"));
                        ui.add(egui::DragValue::new(&mut dialog.exact[0]).range(MIN_SIDE..=MAX_SIDE));
                        ui.label(tr!("ed-screenshot-height", "Height"));
                        ui.add(egui::DragValue::new(&mut dialog.exact[1]).range(MIN_SIDE..=MAX_SIDE));
                    });
                }
                let size = if dialog.by_multiplier {
                    ShotSize::Multiplier(dialog.multiplier)
                } else {
                    ShotSize::Exact(dialog.exact)
                };
                match resolve_size(size, base) {
                    Ok([w, h]) => ui.label(tr!(
                        "ed-screenshot-output-x-pixels",
                        "Output: { $w } x { $h } pixels",
                        w = w,
                        h = h
                    )),
                    Err(err) => ui.colored_label(ui.visuals().error_fg_color, err.message()),
                };
                crate::agent_parity::action_toggle(
                    ui,
                    &crate::agent_parity::SCREENSHOT_HELPERS,
                    &mut dialog.helpers,
                );
                ui.horizontal(|ui| {
                    ui.label(tr!("ed-screenshot-file-name", "File name"));
                    let field = ui.add(
                        crate::controls::floor_singleline(ui, &mut dialog.name)
                            .hint_text(tr!("ed-screenshot-screenshot-nnnn-png", "screenshot-NNNN.png")),
                    );
                    crate::a11y_audit::spoken_only(
                        field,
                        egui::WidgetType::TextEdit,
                        &tr!("ed-screenshot-screenshot-file-name", "Screenshot file name"),
                    );
                });
                ui.label(tr!(
                    "ed-screenshot-saved-to-the-project-s",
                    "Saved to the project's { $folder } folder",
                    folder = SCREENSHOT_FOLDER
                ));
                if let Some((label, cancel)) = &running {
                    ui.label(label);
                    if crate::agent_parity::action_button(ui, &crate::agent_parity::SCREENSHOT_CANCEL)
                        .clicked()
                    {
                        cancel.store(true, Ordering::Release);
                    }
                } else if crate::agent_parity::action_button(ui, &crate::agent_parity::SCREENSHOT_TAKE)
                    .clicked()
                {
                    take_now = true;
                }
            });
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if let Some((_, cancel)) = &running {
                cancel.store(true, Ordering::Release);
                // A running stitch stays on screen. Esc only raises the cancel flag.
                open = true;
            } else {
                open = false;
            }
        }
        let mut keep_open = false;
        dialog.open = open;
        world.insert_resource(dialog.clone());
        if take_now && running.is_none() {
            let base = dialog_pane_size(world);
            let size = if dialog.by_multiplier {
                ShotSize::Multiplier(dialog.multiplier)
            } else {
                ShotSize::Exact(dialog.exact)
            };
            let name = (!dialog.name.trim().is_empty()).then(|| dialog.name.clone());
            let result = resolve_size(size, base).and_then(|size| {
                let device = crate::agent_ext::viewport_device(world).map_err(|_| ShotError::RenderFailed)?;
                match gate_tiled(world, size, Some(&device))? {
                    Some(plan) => {
                        start_async_capture(&device, world, size, dialog.helpers, name.as_deref(), plan)?;
                        keep_open = true;
                        Ok(None)
                    }
                    None => take(&device, world, size, dialog.helpers, name.as_deref()).map(Some),
                }
            });
            if keep_open {
                return;
            }
            if let Some(mut stored) = world.get_resource_mut::<ScreenshotDialog>() {
                stored.open = false;
            }
            let toast = match result {
                Ok(Some(shot)) => (
                    format!(
                        "Saved {} ({} x {})",
                        shot.path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        shot.size[0],
                        shot.size[1]
                    ),
                    shot.path.parent().map(Path::to_path_buf),
                ),
                Ok(None) => return,
                Err(err) => (format!("Screenshot failed: {}", err.message()), None),
            };
            world.get_resource_or_insert_with(ScreenshotDialog::default).toast = Some(toast);
        }
    }
    sync_notifications(world);
}

// ---------------------------------------------------------------------------
// Agent protocol
// ---------------------------------------------------------------------------

/// `editor.screenshot`.
fn screenshot_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    // `close: true` is the window's close button and the toast's Dismiss (ADR-8583): no shot.
    if params.get("close").and_then(Value::as_bool) == Some(true) {
        let others = params
            .as_object()
            .is_some_and(|object| object.keys().any(|key| key != "close"));
        if others {
            return Err(RpcError::invalid_params("`close` takes no other parameters"));
        }
        let dialog_was = world
            .get_resource_mut::<ScreenshotDialog>()
            .is_some_and(|mut dialog| {
                let was = dialog.open || dialog.toast.is_some();
                dialog.open = false;
                dialog.toast = None;
                was
            });
        let active_id = world
            .get_resource_mut::<ScreenshotNotificationState>()
            .and_then(|mut state| {
                state.last_posted = None;
                state.id.take()
            });
        let toast_was = active_id.is_some_and(|id| {
            world
                .get_resource_mut::<crate::notifications::Notifications>()
                .is_some_and(|mut center| {
                    let showing = center
                        .get(id)
                        .is_some_and(crate::notifications::Notification::toast);
                    center.dismiss(id);
                    showing
                })
        });
        return Ok(json!({ "closed": dialog_was || toast_was }));
    }
    // `size: [width, height]` is the same as `width` and `height`.
    let pair = params.get("size").and_then(Value::as_array).cloned();
    let (width, height) = match pair.as_deref() {
        Some([w, h]) if params.get("width").is_none() && params.get("height").is_none() => (Some(w), Some(h)),
        Some(_) => {
            return Err(RpcError::invalid_params(
                "`size` is [width, height], without `width` or `height`",
            ));
        }
        None => (params.get("width"), params.get("height")),
    };
    let size = match (params.get("multiplier"), width, height) {
        (Some(m), None, None) => {
            let m = m
                .as_u64()
                .ok_or_else(|| RpcError::invalid_params("`multiplier` is a whole number 1 to 8"))?;
            ShotSize::Multiplier(u32::try_from(m).map_err(|_| ShotError::BadMultiplier(m).to_rpc())?)
        }
        (None, Some(w), Some(h)) => {
            let side = |v: &Value| v.as_u64().map(|v| u32::try_from(v).unwrap_or(u32::MAX));
            match (side(w), side(h)) {
                (Some(w), Some(h)) => ShotSize::Exact([w, h]),
                _ => return Err(RpcError::invalid_params("`width` and `height` are whole numbers")),
            }
        }
        (None, None, None) => ShotSize::Multiplier(1),
        _ => {
            return Err(RpcError::invalid_params(
                "pass `multiplier`, or `width` and `height`, not both",
            ));
        }
    };
    if let Some(base) = params.get("pane") {
        let pair: Option<Vec<u32>> = base.as_array().map(|a| {
            a.iter()
                .filter_map(Value::as_u64)
                .filter_map(|v| u32::try_from(v).ok())
                .collect()
        });
        match pair.as_deref() {
            Some([w, h]) => note_pane_size(world, [*w, *h]),
            _ => return Err(RpcError::invalid_params("`pane` is [width, height] in pixels")),
        }
    }
    let helpers = params.get("helpers").and_then(Value::as_bool).unwrap_or(false);
    let name = params.get("name").and_then(Value::as_str);
    let base = shot_base(world, params)?;
    let size = resolve_size(size, base).map_err(|err| err.to_rpc())?;
    let device = crate::agent_ext::viewport_device(world)?;
    let shot = take(&device, world, size, helpers, name).map_err(|err| err.to_rpc())?;
    let relative = world
        .get_resource::<crate::agent_ext::EditorProject>()
        .and_then(|p| p.root.clone())
        .and_then(|root| {
            shot.path
                .strip_prefix(root)
                .ok()
                .map(|p| p.to_string_lossy().replace('\\', "/"))
        })
        .unwrap_or_else(|| shot.path.to_string_lossy().into_owned());
    Ok(json!({
        "path": relative,
        "width": shot.size[0],
        "height": shot.size[1],
        "tiles": shot.tiles,
        "multiple": shot.tiles > 1,
        "helpers": helpers,
        // The window's scale when the pane size was noted (2 on a Retina display: the pane size, and
        // so a multiplier's size, is in pixels; ADR-10152). `null` headless.
        "pixels_per_point": world
            .get_resource::<crate::os_input::WindowScale>()
            .map(|scale| scale.pixels_per_point),
    }))
}

/// The pane size a shot multiplies, after `pane` has been applied when present.
fn shot_base(world: &mut World, params: &Value) -> Result<[u32; 2], RpcError> {
    if params.get("pane").is_some() {
        return Ok(pane_size(world));
    }
    let instance_present = params.get("instance").is_some_and(|value| !value.is_null());
    let index_present = params.get("pane_index").is_some_and(|value| !value.is_null());
    if !instance_present && !index_present {
        return Ok(pane_size(world));
    }
    let instance = match params.get("instance") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .ok_or_else(|| RpcError::wrong_type("instance", "a viewport instance id"))?,
        ),
    };
    let pane = match params.get("pane_index") {
        None | Some(Value::Null) => 0,
        Some(value) => {
            let index = value
                .as_u64()
                .ok_or_else(|| RpcError::wrong_type("pane_index", "an integer 0..=3"))?;
            if index > 3 {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "bad_pane",
                    "`pane_index` must be an integer 0..=3",
                    "see book/agents/viewport-tools.md",
                ));
            }
            index as usize
        }
    };
    addressed_shot_base(world, instance, pane)
}

/// The agent method of the screenshot (`book/agents/viewport-tools.md`).
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.screenshot",
            tool: "editor_screenshot",
            description: "File ▸ Screenshot… (ADR-7768): render a viewport pane at a multiple of that pane's size or an explicit size (up to 16384 a side) and write a PNG to the project's Saved/Screenshots folder, atomically. `instance` and `pane_index` choose the pane (omitted: the main viewport's perspective pane). `pane` is still a pixel size override, not a pane index.",
            params: &[
                ParamSchema {
                    name: "multiplier",
                    kind: "number",
                    required: false,
                    description: "1 to 8 times the pane size (default 1 when no width/height).",
                },
                ParamSchema {
                    name: "width",
                    kind: "number",
                    required: false,
                    description: "Explicit width, 16 to 16384 (with height; not with multiplier).",
                },
                ParamSchema {
                    name: "height",
                    kind: "number",
                    required: false,
                    description: "Explicit height, 16 to 16384.",
                },
                ParamSchema {
                    name: "size",
                    kind: "array",
                    required: false,
                    description: "[width, height]: the same as width and height.",
                },
                ParamSchema {
                    name: "pane",
                    kind: "array",
                    required: false,
                    description: "[width, height] the multiplier applies to (default: the addressed pane as last drawn, else the main perspective pane, else 1280x720). This is a pixel size, not a pane index.",
                },
                ParamSchema {
                    name: "instance",
                    kind: "integer",
                    required: false,
                    description: "Viewport instance id whose pane size the multiplier uses. Omit for the main viewport. An unknown id is not found (`no viewport instance {id}`) and takes no shot.",
                },
                ParamSchema {
                    name: "pane_index",
                    kind: "integer",
                    required: false,
                    description: "Pane index 0..=3 on `instance` (or the main viewport). 0 may be orthographic. Outside 0..=3 is `bad_pane`.",
                },
                ParamSchema {
                    name: "helpers",
                    kind: "boolean",
                    required: false,
                    description: "Paint the editor helpers (grid, icons, outline, gizmo) in; default false (the game look).",
                },
                ParamSchema {
                    name: "name",
                    kind: "string",
                    required: false,
                    description: "File name in Saved/Screenshots (.png added); default the next free screenshot-NNNN.png.",
                },
                ParamSchema {
                    name: "close",
                    kind: "boolean",
                    required: false,
                    description: "true closes the Screenshot window and dismisses the result toast instead of taking a shot (alone; `closed` says whether either showed).",
                },
            ],
            result: "{ path (project-relative), width, height, tiles, multiple (true when tiles > 1), helpers, pixels_per_point }, or { closed } with close",
            mutating: true,
            permission: Permission::Assets,
        },
        screenshot_method as Handler,
    )]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// KIF-1823: each pane of each viewport instance keeps the size the screenshot dialog uses.
    #[test]
    fn kib_editor_layout_state_screenshot_sizes_follow_the_addressed_pane() {
        let mut world = World::new();
        note_addressed_pane_size(&mut world, None, 0, [111, 222]);
        note_addressed_pane_size(&mut world, Some(4), 2, [640, 480]);
        note_addressed_pane_size(&mut world, Some(4), 0, [320, 240]);
        assert_eq!(
            addressed_shot_base(&world, None, 0).expect("main pane 0"),
            [111, 222],
            "noting another pane must not replace the main pane's size"
        );
        assert_eq!(
            addressed_shot_base(&world, Some(4), 2).expect("instance pane 2"),
            [640, 480]
        );
        assert_eq!(
            addressed_shot_base(&world, Some(4), 0).expect("instance ortho pane 0"),
            [320, 240],
            "an orthographic pane 0 has its own size"
        );
    }

    /// KIF-1822: an instance id the widget does not have is refused, and is not the main pane.
    #[test]
    fn kib_editor_layout_state_screenshot_refuses_an_unknown_instance() {
        let mut world = World::new();
        note_addressed_pane_size(&mut world, None, 0, [111, 222]);
        let err = addressed_shot_base(&world, Some(99), 0).expect_err("unknown instance");
        assert!(
            err.message.contains("no viewport instance"),
            "invalid id must match the widget, got {err:?}"
        );
        assert_eq!(addressed_shot_base(&world, None, 0).expect("main"), [111, 222]);
    }

    /// KIF-1823: the Screenshot dialog's pane size follows the focused pane across main panes
    /// (including orthographic pane 0) and independent viewport instances.
    #[test]
    fn kib_editor_layout_state_screenshot_dialog_follows_focused_pane() {
        let mut world = World::new();
        note_addressed_pane_size(&mut world, None, 0, [111, 222]);
        assert_eq!(
            dialog_pane_size(&world),
            [111, 222],
            "an orthographic main pane 0 feeds the dialog even without note_pane_size"
        );
        note_addressed_pane_size(&mut world, None, 2, [500, 400]);
        note_addressed_pane_size(&mut world, Some(4), 0, [320, 240]);
        note_focused_pane(&mut world, None, 2);
        assert_eq!(dialog_pane_size(&world), [500, 400]);
        note_focused_pane(&mut world, Some(4), 0);
        assert_eq!(dialog_pane_size(&world), [320, 240]);
        assert_eq!(
            addressed_shot_base(&world, None, 0).expect("main pane 0"),
            [111, 222]
        );
    }

    #[test]
    fn sizes_resolve_from_the_multiplier_or_exactly_and_refuse_outside_the_ranges() {
        assert_eq!(resolve_size(ShotSize::Multiplier(1), [640, 360]), Ok([640, 360]));
        assert_eq!(
            resolve_size(ShotSize::Multiplier(8), [640, 360]),
            Ok([5120, 2880])
        );
        assert_eq!(
            resolve_size(ShotSize::Exact([16384, 16]), [1, 1]),
            Ok([16384, 16])
        );
        assert_eq!(
            resolve_size(ShotSize::Multiplier(0), [640, 360]),
            Err(ShotError::BadMultiplier(0))
        );
        assert_eq!(
            resolve_size(ShotSize::Multiplier(9), [640, 360]).map_err(|e| e.code()),
            Err("screenshot_bad_multiplier")
        );
        assert_eq!(
            resolve_size(ShotSize::Multiplier(8), [4000, 360]),
            Err(ShotError::BadSize([32000, 2880]))
        );
        assert_eq!(
            resolve_size(ShotSize::Exact([15, 100]), [1, 1]).map_err(|e| e.code()),
            Err("screenshot_bad_size")
        );
    }

    #[test]
    fn the_tile_plan_covers_the_picture_with_the_fewest_tiles() {
        let one = plan_tiles([2048, 1024], 2048);
        assert_eq!((one.columns, one.rows, one.count()), (1, 1, 1));
        assert_eq!(one.tile_rect(0, 0), [0, 0, 2048, 1024]);
        // A 2x capture of a pane has the same tile count as the 1x one while both fit.
        assert_eq!(
            plan_tiles([1280, 720], 8192).count(),
            plan_tiles([2560, 1440], 8192).count()
        );
        let grid = plan_tiles([16384, 9000], 8192);
        assert_eq!((grid.columns, grid.rows), (2, 2));
        assert_eq!(grid.tile, [8192, 4500]);
        assert_eq!(grid.tile_rect(1, 1), [8192, 4500, 8192, 4500]);
        let uneven = plan_tiles([10000, 100], 4096);
        assert_eq!(uneven.columns, 3);
        assert_eq!(uneven.tile[0], 3334);
        let last = uneven.tile_rect(2, 0);
        assert_eq!(last[0] + last[2], 10000, "the last tile ends at the edge");
    }

    #[test]
    fn file_names_are_plain_and_get_png() {
        assert_eq!(file_name("hero shot"), Ok("hero shot.png".to_owned()));
        assert_eq!(file_name("a.PNG"), Ok("a.PNG".to_owned()));
        for bad in ["", "  ", "../x", "a/b", "a\\b", ".hidden", "c:x"] {
            assert_eq!(
                file_name(bad).map_err(|e| e.code()),
                Err("screenshot_bad_name"),
                "{bad}"
            );
        }
    }

    #[test]
    fn writes_are_atomic_and_names_count_up() {
        let dir = regia_test_utils::unique_temp_dir("screenshot-write");
        assert_eq!(next_name(&dir), "screenshot-0001.png");
        let image = egui::ColorImage::filled([4, 3], egui::Color32::from_rgb(10, 20, 30));
        let bytes = png_bytes(&image).expect("png");
        let path = dir.join(next_name(&dir));
        write_atomic(&path, &bytes).expect("write");
        assert_eq!(std::fs::read(&path).expect("read"), bytes);
        assert_eq!(next_name(&dir), "screenshot-0002.png");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("dir")
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "no temporary file is left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// ADR-8583: the window an agent opened with
    /// `editor.command { run: "file.screenshot" }` closes with `editor.screenshot { close: true }`
    /// (the window's close button and Esc; it also dismisses the result toast), and no shot is
    /// taken.
    #[test]
    fn agent_can_close_the_screenshot_window() {
        let dispatch = |world: &mut World, method: &str, params: Value| {
            let (_, handler) = crate::agent_ext::all_methods()
                .into_iter()
                .find(|(m, _)| m.name == method)
                .expect("registered");
            handler(world, &params)
        };
        let mut world = World::new();
        dispatch(&mut world, "editor.command", json!({ "run": "file.screenshot" })).expect("open");
        assert!(world.resource::<ScreenshotDialog>().open, "the window opened");
        world.resource_mut::<ScreenshotDialog>().toast = Some(("Saved a.png (1 x 1)".into(), None));
        let out = dispatch(&mut world, "editor.screenshot", json!({ "close": true })).expect("close");
        assert_eq!(out["closed"], true, "{out}");
        let dialog = world.resource::<ScreenshotDialog>();
        assert!(!dialog.open, "the window closed");
        assert!(dialog.toast.is_none(), "the toast went too");
        let out = dispatch(&mut world, "editor.screenshot", json!({ "close": true })).expect("again");
        assert_eq!(out["closed"], false, "nothing was open");
        let err = dispatch(
            &mut world,
            "editor.screenshot",
            json!({ "close": true, "multiplier": 2 }),
        )
        .expect_err("close takes nothing else");
        assert_eq!(err.code, regia_agent::protocol::INVALID_PARAMS);
    }

    /// A frame pass that does not opt into a capture snapshot.
    struct SilentPass;

    impl regia_render::FramePass for SilentPass {
        fn name(&self) -> &str {
            "silent_hook"
        }
        fn slot(&self) -> regia_render::GraphSlot {
            regia_render::GraphSlot::Overlay
        }
        fn record(&mut self, _ctx: &mut regia_render::FramePassContext<'_>) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_tiled_capture_refuses_before_extract_when_a_hook_has_no_snapshot() {
        let mut world = World::new();
        world.insert_resource(regia_render::RuntimeRenderer::default());
        world
            .resource_mut::<regia_render::RuntimeRenderer>()
            .0
            .register_pass(Box::new(SilentPass))
            .expect("register");
        world.insert_resource(ScreenshotTileLimit(64));
        let err = gate_tiled(&mut world, [128, 96], None).expect_err("refused");
        assert_eq!(err.code(), "screenshot_hook_snapshot");
        assert!(err.message().contains("silent_hook"), "{}", err.message());
        assert!(!world.contains_resource::<regia_render::ExtractedFrame>());
    }

    #[test]
    fn the_progress_label_names_the_tile_in_progress() {
        assert_eq!(progress_label(0, 4), "tile 1 of 4");
        assert_eq!(progress_label(3, 4), "tile 4 of 4");
        assert_eq!(progress_label(4, 4), "tile 4 of 4");
    }

    fn running_capture(
        world: &mut World,
    ) -> (
        Arc<AtomicBool>,
        mpsc::Sender<Result<crate::render::TiledPixels, ShotError>>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        let (keep_open, receiver) = mpsc::channel();
        world.insert_resource(ScreenshotCapture {
            progress: Arc::new(AtomicU32::new(1)),
            total: 4,
            cancel: Arc::clone(&cancel),
            receiver: Mutex::new(receiver),
            helpers: false,
            file_name: "shot.png".into(),
            root: PathBuf::from("."),
        });
        (cancel, keep_open)
    }

    fn press_escape(ctx: &egui::Context, world: &mut World) {
        let draw = ctx.clone();
        let mut out = ctx.run_ui(
            crate::canvas_keys::test_input::raw(
                [800.0, 600.0],
                vec![crate::canvas_keys::test_input::key(
                    egui::Key::Escape,
                    egui::Modifiers::NONE,
                )],
            ),
            |_ui| window(&draw, world),
        );
        out.textures_delta.clear();
    }

    #[test]
    fn escape_cancels_a_running_capture_and_leaves_the_dialog_open() {
        let mut world = World::new();
        let dialog = ScreenshotDialog {
            open: true,
            ..Default::default()
        };
        world.insert_resource(dialog);
        let (cancel, _keep_open) = running_capture(&mut world);
        let ctx = egui::Context::default();
        press_escape(&ctx, &mut world);
        assert!(cancel.load(Ordering::Acquire), "Esc sets the cancel flag");
        assert!(world.resource::<ScreenshotDialog>().open, "the dialog stays open");
        assert!(world.contains_resource::<ScreenshotCapture>());
    }

    #[test]
    fn escape_closes_an_idle_screenshot_dialog() {
        let mut world = World::new();
        let dialog = ScreenshotDialog {
            open: true,
            ..Default::default()
        };
        world.insert_resource(dialog);
        let ctx = egui::Context::default();
        press_escape(&ctx, &mut world);
        assert!(!world.resource::<ScreenshotDialog>().open);
    }

    fn rpc_code(err: &RpcError) -> String {
        err.data
            .as_ref()
            .and_then(|data| data.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    }

    #[test]
    fn a_forced_tile_limit_returns_multiple_tiles_and_a_bad_size_does_not_render() {
        let device = crate::render::headless_device().expect("lavapipe");
        let root = regia_test_utils::unique_temp_dir("screenshot-tiles");
        let mut world = World::new();
        world.insert_resource(device.clone());
        world.insert_resource(crate::agent_ext::EditorProject {
            root: Some(root.clone()),
        });
        world.insert_resource(ScreenshotTileLimit(64));
        let screenshot = methods().into_iter().next().expect("editor.screenshot").1;
        let bad = screenshot(&mut world, &json!({ "multiplier": 0 })).expect_err("multiplier");
        assert_eq!(rpc_code(&bad), "screenshot_bad_multiplier");
        let bad = screenshot(&mut world, &json!({ "width": 8, "height": 96 })).expect_err("size");
        assert_eq!(rpc_code(&bad), "screenshot_bad_size");
        assert!(!world.contains_resource::<ScreenshotCapture>());
        assert!(!world.contains_resource::<regia_render::ExtractedFrame>());
        assert_ne!(rpc_code(&bad), "screenshot_needs_tiles");

        let shot = take(&device, &mut world, [128, 96], false, Some("tiled")).expect("take");
        assert_eq!(shot.tiles, 4);
        assert!(shot.path.is_file(), "{}", shot.path.display());

        let out = screenshot(
            &mut world,
            &json!({ "width": 128, "height": 96, "name": "agent" }),
        )
        .expect("agent");
        assert_eq!(out["tiles"], 4);
        assert_eq!(out["multiple"], true);
        assert!(out.get("reason").is_none());

        let capture = crate::viewport_agent::methods()
            .into_iter()
            .next()
            .expect("editor.capture_viewport")
            .1;
        let out = capture(&mut world, &json!({ "width": 128, "height": 96 })).expect("capture");
        assert_eq!(out["tiles"], 4);
        assert_eq!(out["multiple"], true);
        let _ = std::fs::remove_dir_all(&root);
    }
}
