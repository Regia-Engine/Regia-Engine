// SPDX-License-Identifier: MPL-2.0
//! Sprite sheet cutting (`book/agents/sprite-cut.md`, ADR-13237): a texture in the project is cut
//! into sprite images, either by a grid (cell size, gap between cells, offset of the first cell)
//! or by the islands of opaque pixels, and a frame animation is built from the chosen cells.
//!
//! The output uses existing formats only: one PNG per sprite in a `<stem>_sprites` folder next to
//! the sheet, one horizontal frame strip PNG for the animation (the row layout
//! `regia_2d::animation::AnimatedSprite` plays: frame `i` at column `i` of row 0), one
//! `<stem>.sprites.atlas.ron` that lists every sprite and the strip, and, when an animation is
//! requested, one `<stem>.spriteclip.data.ron` that stores the frame rate on a
//! `regia_2d::SpriteClip`. The whole cut is one file-only undo entry: undo restores every file
//! it replaced and removes every file and folder it created.

use std::path::{Component, Path, PathBuf};

use regia_2d::atlas::{ATLAS_FORMAT_VERSION, AtlasSource, AtlasSpriteSource, MAX_PAGE_SIZE};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::command::{EditorCommand, UndoStack};
use crate::viewport_agent::Handler;

/// Largest sheet accepted, in pixels (8192 × 8192).
pub const MAX_SHEET_PIXELS: u64 = 8192 * 8192;
/// Most sprites one cut makes.
pub const MAX_SPRITES: usize = 4096;
/// Longest animation name, in bytes.
pub const MAX_NAME_LEN: usize = 64;
/// Frame rate of a new animation when none is given.
pub const DEFAULT_FPS: f32 = 12.0;
/// Highest frame rate accepted.
pub const MAX_FPS: f32 = 240.0;
/// Name of the texture import preset the cut can save for pixel art.
pub const PIXEL_ART_PRESET: &str = "Pixel art";
/// Settings of [`PIXEL_ART_PRESET`]: color usage, no block compression (exact texels) and the
/// whole mip chain resident. 2D sprites are already drawn with nearest filtering from one mip
/// level, so the preset needs no filter or mip key.
pub const PIXEL_ART_SETTINGS: &str = "(usage: Some(color), compress: Some(false), stream: Some(false))";

/// One cut rectangle of the sheet, in pixels from its top-left corner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

/// How the sheet is cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CutMode {
    /// Equal cells, row by row.
    Grid {
        /// Cell size `[width, height]`.
        cell: [u32; 2],
        /// Gap between neighboring cells `[x, y]`.
        padding: [u32; 2],
        /// Position of the first cell's top-left corner `[x, y]`.
        offset: [u32; 2],
    },
    /// The bounding box of each 8-connected group of pixels whose alpha is above the threshold,
    /// in reading order (rows top to bottom, then left to right).
    Islands {
        /// Pixels with alpha at or below this are background.
        alpha_threshold: u8,
    },
}

/// A cut failure: a stable code (`book/agents/sprite-cut.md` § Error codes) and a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutError {
    /// Stable code.
    pub code: &'static str,
    /// What went wrong.
    pub message: String,
}

impl CutError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// The agent error: `invalid_params` with `data.reason` set to the code.
    #[must_use]
    pub fn to_rpc(&self) -> RpcError {
        crate::asset_ops_agent::reasoned(self.code, format!("{}: {}", self.code, self.message))
    }
}

/// A decoded sheet: RGBA8, row-major.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sheet {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// `width * height * 4` bytes.
    pub rgba: Vec<u8>,
}

impl Sheet {
    /// Decodes an image file's bytes, refusing a sheet above [`MAX_SHEET_PIXELS`] before the
    /// pixels are decoded.
    ///
    /// # Errors
    ///
    /// `sprite_cut_unreadable` or `sprite_cut_too_large`.
    pub fn decode(bytes: &[u8]) -> Result<Self, CutError> {
        let unreadable = |e: image::ImageError| CutError::new("sprite_cut_unreadable", e.to_string());
        let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
            .with_guessed_format()
            .map_err(|e| CutError::new("sprite_cut_unreadable", e.to_string()))?;
        let (width, height) = reader.into_dimensions().map_err(unreadable)?;
        if u64::from(width) * u64::from(height) > MAX_SHEET_PIXELS {
            return Err(CutError::new(
                "sprite_cut_too_large",
                format!("the sheet is {width}×{height}; at most {MAX_SHEET_PIXELS} pixels are cut"),
            ));
        }
        let decoded = image::load_from_memory(bytes).map_err(unreadable)?.to_rgba8();
        Ok(Self {
            width: decoded.width(),
            height: decoded.height(),
            rgba: decoded.into_raw(),
        })
    }

    fn index(&self, x: u32, y: u32) -> usize {
        (y as usize * self.width as usize + x as usize) * 4
    }

    fn alpha(&self, x: u32, y: u32) -> u8 {
        self.rgba.get(self.index(x, y) + 3).copied().unwrap_or(0)
    }

    /// The RGBA8 pixels of `cell` (clipped to the sheet).
    #[must_use]
    pub fn crop(&self, cell: Cell) -> Vec<u8> {
        let mut out = Vec::with_capacity(cell.width as usize * cell.height as usize * 4);
        for y in cell.y..cell.y.saturating_add(cell.height) {
            let start = self.index(cell.x, y);
            let end = start + cell.width as usize * 4;
            match self.rgba.get(start..end) {
                Some(row) => out.extend_from_slice(row),
                None => out.resize(out.len() + cell.width as usize * 4, 0),
            }
        }
        out
    }

    /// Whether every pixel of `cell` is fully transparent.
    #[must_use]
    pub fn is_empty(&self, cell: Cell) -> bool {
        (cell.y..cell.y + cell.height).all(|y| (cell.x..cell.x + cell.width).all(|x| self.alpha(x, y) == 0))
    }
}

/// The whole cells of a grid over a `width` × `height` sheet, row by row. A cell that does not
/// fit entirely inside the sheet is not cut.
///
/// # Errors
///
/// `sprite_cut_bad_grid` (a zero cell), `sprite_cut_no_cells` or `sprite_cut_too_many`.
pub fn grid_cells(
    width: u32,
    height: u32,
    cell: [u32; 2],
    padding: [u32; 2],
    offset: [u32; 2],
) -> Result<Vec<Cell>, CutError> {
    if cell[0] == 0 || cell[1] == 0 {
        return Err(CutError::new(
            "sprite_cut_bad_grid",
            "the cell size must be at least 1×1",
        ));
    }
    let fits = |start: u32, size: u32, limit: u32| start.checked_add(size).is_some_and(|end| end <= limit);
    let mut out = Vec::new();
    let mut y = offset[1];
    while fits(y, cell[1], height) {
        let mut x = offset[0];
        while fits(x, cell[0], width) {
            if out.len() == MAX_SPRITES {
                return Err(too_many());
            }
            out.push(Cell {
                x,
                y,
                width: cell[0],
                height: cell[1],
            });
            let Some(next) = x.checked_add(cell[0]).and_then(|v| v.checked_add(padding[0])) else {
                break;
            };
            x = next;
        }
        let Some(next) = y.checked_add(cell[1]).and_then(|v| v.checked_add(padding[1])) else {
            break;
        };
        y = next;
    }
    if out.is_empty() {
        return Err(CutError::new(
            "sprite_cut_no_cells",
            format!(
                "no whole {}×{} cell fits the {width}×{height} sheet at offset {:?}",
                cell[0], cell[1], offset
            ),
        ));
    }
    Ok(out)
}

fn too_many() -> CutError {
    CutError::new(
        "sprite_cut_too_many",
        format!("the cut makes more than {MAX_SPRITES} sprites"),
    )
}

/// The islands of `sheet`: the bounding box of each 8-connected group of pixels with alpha above
/// `alpha_threshold`, in reading order. Memory is one bit per pixel plus the fill stack.
///
/// # Errors
///
/// `sprite_cut_no_cells` (nothing above the threshold) or `sprite_cut_too_many`.
pub fn island_cells(sheet: &Sheet, alpha_threshold: u8) -> Result<Vec<Cell>, CutError> {
    let _span = tracing::info_span!("sprite_cut_islands").entered();
    let (w, h) = (sheet.width, sheet.height);
    let total = w as usize * h as usize;
    let mut seen = vec![0u64; total.div_ceil(64)];
    let visit = |seen: &mut [u64], i: usize| -> bool {
        let (word, bit) = (i / 64, 1u64 << (i % 64));
        let fresh = seen[word] & bit == 0;
        seen[word] |= bit;
        fresh
    };
    let solid = |x: u32, y: u32| sheet.alpha(x, y) > alpha_threshold;
    let mut boxes = Vec::new();
    let mut stack: Vec<(u32, u32)> = Vec::new();
    for y in 0..h {
        for x in 0..w {
            let i = y as usize * w as usize + x as usize;
            if !solid(x, y) || !visit(&mut seen, i) {
                continue;
            }
            if boxes.len() == MAX_SPRITES {
                return Err(too_many());
            }
            let (mut x0, mut y0, mut x1, mut y1) = (x, y, x, y);
            stack.push((x, y));
            while let Some((px, py)) = stack.pop() {
                x0 = x0.min(px);
                y0 = y0.min(py);
                x1 = x1.max(px);
                y1 = y1.max(py);
                for ny in py.saturating_sub(1)..=(py + 1).min(h - 1) {
                    for nx in px.saturating_sub(1)..=(px + 1).min(w - 1) {
                        let ni = ny as usize * w as usize + nx as usize;
                        if solid(nx, ny) && visit(&mut seen, ni) {
                            stack.push((nx, ny));
                        }
                    }
                }
            }
            boxes.push(Cell {
                x: x0,
                y: y0,
                width: x1 - x0 + 1,
                height: y1 - y0 + 1,
            });
        }
    }
    if boxes.is_empty() {
        return Err(CutError::new(
            "sprite_cut_no_cells",
            format!("no pixel has alpha above {alpha_threshold}"),
        ));
    }
    Ok(reading_order(boxes))
}

/// Sorts boxes into rows (a box whose top is below every box of the current row starts the next
/// row), then each row left to right.
fn reading_order(mut boxes: Vec<Cell>) -> Vec<Cell> {
    boxes.sort_by_key(|c| (c.y, c.x));
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    let mut bottom = 0;
    for cell in boxes {
        match rows.last_mut() {
            Some(row) if cell.y < bottom => {
                bottom = bottom.max(cell.y + cell.height);
                row.push(cell);
            }
            _ => {
                bottom = cell.y + cell.height;
                rows.push(vec![cell]);
            }
        }
    }
    rows.into_iter()
        .flat_map(|mut row| {
            row.sort_by_key(|c| (c.x, c.y));
            row
        })
        .collect()
}

/// What a cut makes.
#[derive(Debug, Clone, PartialEq)]
pub struct CutRequest {
    /// How the sheet is cut.
    pub mode: CutMode,
    /// Keep fully transparent grid cells (they are skipped by default).
    pub keep_empty: bool,
    /// The cells, by index into the cut, that become the animation's frames, in frame order
    /// (`None`: every cell in order).
    pub frames: Option<Vec<usize>>,
    /// The animation's name (`None`: no animation).
    pub animation: Option<String>,
    /// The animation's frames per second.
    pub fps: f32,
}

impl Default for CutRequest {
    fn default() -> Self {
        Self {
            mode: CutMode::Grid {
                cell: [16, 16],
                padding: [0, 0],
                offset: [0, 0],
            },
            keep_empty: false,
            frames: None,
            animation: None,
            fps: DEFAULT_FPS,
        }
    }
}

/// The animation a cut makes: a horizontal strip of equal frames.
#[derive(Debug, Clone, PartialEq)]
pub struct PlannedAnimation {
    /// Name (the strip's sprite name in the atlas).
    pub name: String,
    /// Project-relative strip image.
    pub image: String,
    /// The cells used, in frame order.
    pub frames: Vec<usize>,
    /// Size of each frame: the largest frame cell; smaller cells sit bottom-centered.
    pub frame_size: [u32; 2],
    /// Frames per second.
    pub fps: f32,
}

/// Everything a cut writes, computed without touching the disk.
#[derive(Debug, Clone, PartialEq)]
pub struct CutPlan {
    /// The cut cells, in sprite order.
    pub cells: Vec<Cell>,
    /// Sprite name of each cell.
    pub names: Vec<String>,
    /// Project-relative image of each cell.
    pub images: Vec<String>,
    /// Project-relative `.atlas.ron`.
    pub atlas: String,
    /// The animation, if one was asked for.
    pub animation: Option<PlannedAnimation>,
    /// Every file: project-relative path and bytes (cell images, strip, atlas last).
    pub files: Vec<(String, Vec<u8>)>,
}

/// A project-relative path with `/` separators that stays inside the project.
fn checked_rel(path: &str) -> Result<String, CutError> {
    let rel = path.trim().replace('\\', "/");
    let ok = !rel.is_empty()
        && Path::new(&rel)
            .components()
            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
    if ok {
        Ok(rel.trim_start_matches("./").to_owned())
    } else {
        Err(CutError::new(
            "sprite_cut_bad_path",
            format!("`{path}` must be a project-relative path without `..`"),
        ))
    }
}

/// The folder and file stem of a project-relative sheet path.
fn split_sheet(rel: &str) -> Result<(String, String), CutError> {
    let (dir, file) = rel.rsplit_once('/').map_or(("", rel), |(d, f)| (d, f));
    let stem = file.split('.').next().unwrap_or_default();
    if stem.is_empty() {
        return Err(CutError::new(
            "sprite_cut_bad_path",
            format!("`{rel}` has no file name"),
        ));
    }
    Ok((dir.to_owned(), stem.to_owned()))
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// Milliseconds one frame shows at `fps`, rounded and clamped to a legal clip duration.
/// Playback uses that duration; the clip also stores `fps` so the requested rate is not lost
/// to the rounding.
fn frame_duration_ms(fps: f32) -> u32 {
    let ms = (1000.0 / fps).round();
    if !ms.is_finite() || ms < 1.0 {
        return 1;
    }
    let capped = ms.min(regia_2d::frame_clip::MAX_FRAME_DURATION_MS as f32);
    (capped as u32).max(1)
}

fn png_bytes(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, CutError> {
    let io = |e: png::EncodingError| CutError::new("sprite_cut_io", format!("PNG encode: {e}"));
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().map_err(io)?;
    writer.write_image_data(rgba).map_err(io)?;
    drop(writer);
    Ok(bytes)
}

fn animation_name_problem(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return Some(format!("must be 1 to {MAX_NAME_LEN} bytes"));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Some("may hold only ASCII letters, digits, `_` and `-`".into());
    }
    None
}

/// Cuts `sheet` (found at the project-relative `path`) as `request` asks and returns every file
/// the cut writes. Nothing touches the disk.
///
/// # Errors
///
/// Any `sprite_cut_*` code of `book/agents/sprite-cut.md`.
pub fn plan(sheet: &Sheet, path: &str, request: &CutRequest) -> Result<CutPlan, CutError> {
    let _span = tracing::info_span!("sprite_cut_plan").entered();
    let rel = checked_rel(path)?;
    let (dir, stem) = split_sheet(&rel)?;
    let mut cells = match request.mode {
        CutMode::Grid {
            cell,
            padding,
            offset,
        } => grid_cells(sheet.width, sheet.height, cell, padding, offset)?,
        CutMode::Islands { alpha_threshold } => island_cells(sheet, alpha_threshold)?,
    };
    if !request.keep_empty && matches!(request.mode, CutMode::Grid { .. }) {
        cells.retain(|c| !sheet.is_empty(*c));
        if cells.is_empty() {
            return Err(CutError::new(
                "sprite_cut_no_cells",
                "every grid cell is fully transparent (keep_empty keeps them)",
            ));
        }
    }
    let folder = format!("{stem}_sprites");
    let names: Vec<String> = (0..cells.len()).map(|i| format!("{stem}_{i}")).collect();
    let local: Vec<String> = names.iter().map(|n| format!("{folder}/{n}.png")).collect();
    let mut files = Vec::with_capacity(cells.len() + 3);
    for (cell, image) in cells.iter().zip(&local) {
        files.push((
            join(&dir, image),
            png_bytes(cell.width, cell.height, &sheet.crop(*cell))?,
        ));
    }
    let mut sprites: Vec<AtlasSpriteSource> = names
        .iter()
        .zip(&local)
        .map(|(name, image)| AtlasSpriteSource {
            name: name.clone(),
            image: image.clone(),
            pivot: [0.5, 0.5],
            nine_slice: None,
            grid: None,
            normal: None,
        })
        .collect();
    let mut largest = cells.iter().map(|c| c.width.max(c.height)).max().unwrap_or(1);
    // Every sprite must fit one atlas page with the packing padding on both sides; the
    // sheet pixel cap alone allows a long sheet whose cells are wider than a page.
    if u64::from(largest) + 2 > u64::from(MAX_PAGE_SIZE) {
        return Err(CutError::new(
            "sprite_cut_too_large",
            format!(
                "a {largest} px sprite does not fit an atlas page ({} px)",
                MAX_PAGE_SIZE - 2
            ),
        ));
    }
    let animation = match &request.animation {
        None => None,
        Some(name) => {
            if let Some(problem) = animation_name_problem(name) {
                return Err(CutError::new(
                    "sprite_cut_bad_animation",
                    format!("the animation name `{name}` {problem}"),
                ));
            }
            if names.contains(name) {
                return Err(CutError::new(
                    "sprite_cut_bad_animation",
                    format!("the animation name `{name}` is also a sprite name"),
                ));
            }
            if !(request.fps.is_finite() && request.fps > 0.0 && request.fps <= MAX_FPS) {
                return Err(CutError::new(
                    "sprite_cut_bad_animation",
                    format!("fps {} must be above 0 and at most {MAX_FPS}", request.fps),
                ));
            }
            let frames = request
                .frames
                .clone()
                .unwrap_or_else(|| (0..cells.len()).collect());
            if frames.is_empty() {
                return Err(CutError::new(
                    "sprite_cut_bad_selection",
                    "the animation needs at least one frame",
                ));
            }
            if let Some(bad) = frames.iter().find(|&&i| i >= cells.len()) {
                return Err(CutError::new(
                    "sprite_cut_bad_selection",
                    format!("frame cell {bad} is outside the {} cut cells", cells.len()),
                ));
            }
            let frame_w = frames.iter().map(|&i| cells[i].width).max().unwrap_or(1);
            let frame_h = frames.iter().map(|&i| cells[i].height).max().unwrap_or(1);
            let strip_w = u64::from(frame_w) * frames.len() as u64;
            if strip_w + 2 > u64::from(MAX_PAGE_SIZE) {
                return Err(CutError::new(
                    "sprite_cut_strip_too_wide",
                    format!(
                        "{} frames of {frame_w} px make a {strip_w} px strip; an atlas page holds {} px",
                        frames.len(),
                        MAX_PAGE_SIZE - 2
                    ),
                ));
            }
            let strip_w = frame_w * frames.len() as u32;
            let mut strip = vec![0u8; strip_w as usize * frame_h as usize * 4];
            for (slot, &i) in frames.iter().enumerate() {
                let cell = cells[i];
                let pixels = sheet.crop(cell);
                let left = slot as u32 * frame_w + (frame_w - cell.width) / 2;
                let top = frame_h - cell.height;
                for row in 0..cell.height {
                    let src = row as usize * cell.width as usize * 4;
                    let dst = ((top + row) as usize * strip_w as usize + left as usize) * 4;
                    let len = cell.width as usize * 4;
                    strip[dst..dst + len].copy_from_slice(&pixels[src..src + len]);
                }
            }
            let image = format!("{folder}/{name}.png");
            files.push((join(&dir, &image), png_bytes(strip_w, frame_h, &strip)?));
            sprites.push(AtlasSpriteSource {
                name: name.clone(),
                image: image.clone(),
                pivot: [0.5, 0.5],
                nine_slice: None,
                grid: None,
                normal: None,
            });
            largest = largest.max(strip_w).max(frame_h);
            Some(PlannedAnimation {
                name: name.clone(),
                image: join(&dir, &image),
                frames,
                frame_size: [frame_w, frame_h],
                fps: request.fps,
            })
        }
    };
    // The page must hold the largest sprite plus the packing padding on both sides.
    let max_size = (largest + 2).next_power_of_two().clamp(2048, MAX_PAGE_SIZE);
    let atlas = AtlasSource {
        version: ATLAS_FORMAT_VERSION,
        max_size,
        padding: 1,
        extrude: 0,
        trim: false,
        filter: regia_2d::atlas::AtlasFilter::Nearest,
        sprites,
    };
    let text = atlas
        .validate()
        .and_then(|()| atlas.to_ron())
        .map_err(|e| CutError::new("sprite_cut_bad_animation", e.to_string()))?;
    let atlas_path = join(&dir, &format!("{stem}.sprites.atlas.ron"));
    files.push((atlas_path.clone(), text.into_bytes()));
    if let Some(anim) = &animation {
        let ms = frame_duration_ms(anim.fps);
        let clip = regia_2d::SpriteClip {
            sheet: anim.image.clone(),
            cell_width: anim.frame_size[0],
            cell_height: anim.frame_size[1],
            sheet_offset: [0, 0],
            spacing: [0, 0],
            frames: (0..anim.frames.len() as u32)
                .map(|column| regia_2d::ClipFrame::new(column, 0, ms))
                .collect(),
            looping: true,
            fps: anim.fps,
        };
        let clip_text = crate::sprite_clip_editor::clip_to_ron(&clip)
            .map_err(|e| CutError::new("sprite_cut_bad_animation", e.message))?;
        files.push((
            join(&dir, &format!("{stem}.spriteclip.data.ron")),
            clip_text.into_bytes(),
        ));
    }
    Ok(CutPlan {
        cells,
        names,
        images: local.iter().map(|l| join(&dir, l)).collect(),
        atlas: atlas_path,
        animation,
        files,
    })
}

/// One file of a cut: its new bytes and what was there before (`None`: the cut created it).
struct FileWrite {
    full: PathBuf,
    new: Vec<u8>,
    old: Option<Vec<u8>>,
}

/// The undo entry of a sprite cut: file-only, so it never marks the level dirty.
pub struct CutSprites {
    label: String,
    files: Vec<FileWrite>,
    /// Folders the cut created, outermost first.
    dirs: Vec<PathBuf>,
    applied: bool,
}

impl CutSprites {
    fn write(&self) -> Result<(), String> {
        for file in &self.files {
            if let Some(parent) = file.full.parent() {
                std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
            }
            crate::atomic_write::write_atomic(&file.full, &file.new)?;
        }
        Ok(())
    }

    fn restore(&self) -> Result<(), String> {
        let mut first = Ok(());
        for file in &self.files {
            let done = match &file.old {
                Some(old) => crate::atomic_write::write_atomic(&file.full, old),
                None => match crate::atomic_write::remove_file(&file.full) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        Err(format!("{}: {e}", file.full.display()))
                    }
                    _ => Ok(()),
                },
            };
            if first.is_ok() {
                first = done;
            }
        }
        // Only empty folders go: a file someone else put there keeps its folder.
        for dir in self.dirs.iter().rev() {
            let _ = std::fs::remove_dir(dir);
        }
        first
    }
}

impl EditorCommand for CutSprites {
    fn apply(&mut self, world: &mut World) {
        if self.applied {
            return;
        }
        if let Err(e) = self.write() {
            tracing::warn!(target: "regia_editor", "redo {}: {e}", self.label);
        }
        self.applied = true;
        crate::content_index::invalidate(world);
    }

    fn revert(&mut self, world: &mut World) {
        if !self.applied {
            return;
        }
        if let Err(e) = self.restore() {
            tracing::warn!(target: "regia_editor", "undo {}: {e}", self.label);
        }
        self.applied = false;
        crate::content_index::invalidate(world);
    }

    fn merge(&mut self, _next: &dyn EditorCommand) -> bool {
        false
    }

    fn changes_level_state(&self) -> bool {
        false
    }

    fn description(&self) -> String {
        self.label.clone()
    }
}

/// Writes `plan` under `root` as one undo entry.
///
/// # Errors
///
/// `sprite_cut_io`: a write failed; the files already written are rolled back.
pub fn write_plan(world: &mut World, root: &Path, sheet_path: &str, plan: &CutPlan) -> Result<(), CutError> {
    let mut files = Vec::with_capacity(plan.files.len());
    let mut dirs: Vec<PathBuf> = Vec::new();
    for (rel, bytes) in &plan.files {
        let full = root.join(rel);
        let mut missing = Vec::new();
        let mut parent = full.parent();
        while let Some(dir) = parent {
            if dir == root || dir.exists() {
                break;
            }
            missing.push(dir.to_path_buf());
            parent = dir.parent();
        }
        for dir in missing.into_iter().rev() {
            if !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
        let old = match regia_agent::confined_fs::read(&full) {
            Ok(old) => Some(old),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => {
                return Err(CutError::new("sprite_cut_io", format!("cannot read {rel}: {e}")));
            }
        };
        files.push(FileWrite {
            full,
            new: bytes.clone(),
            old,
        });
    }
    let mut command = CutSprites {
        label: format!("Cut {sheet_path} into {} sprites", plan.cells.len()),
        files,
        dirs,
        applied: false,
    };
    if let Err(e) = command.write() {
        let _ = command.restore();
        return Err(CutError::new("sprite_cut_io", e));
    }
    command.applied = true;
    crate::content_index::invalidate(world);
    let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    stack.seal();
    stack.push(Box::new(command));
    stack.seal();
    Ok(())
}

/// Reads the sheet at the project-relative `path`, cuts it and (unless `dry_run`) writes the
/// result as one undo entry; with `pixel_art` also saves the [`PIXEL_ART_PRESET`] texture import
/// preset (a project setting, not undone). Answers the `editor.sprite_cut` result.
///
/// # Errors
///
/// Any `sprite_cut_*` code, the project-root error, or an import-preset error.
pub fn cut(
    world: &mut World,
    path: &str,
    request: &CutRequest,
    dry_run: bool,
    pixel_art: bool,
) -> Result<Value, RpcError> {
    let root = crate::agent_ext::project_root(world)?;
    let rel = checked_rel(path).map_err(|e| e.to_rpc())?;
    let bytes = regia_agent::confined_fs::read(root.join(&rel))
        .map_err(|e| CutError::new("sprite_cut_unreadable", format!("cannot read {rel}: {e}")).to_rpc())?;
    let sheet = Sheet::decode(&bytes).map_err(|e| e.to_rpc())?;
    let plan = plan(&sheet, &rel, request).map_err(|e| e.to_rpc())?;
    let mut preset = Value::Null;
    if !dry_run {
        // The preset is saved first so a preset failure leaves no cut behind.
        if pixel_art {
            let settings = regia_asset::import_rules::SettingsObject::parse(PIXEL_ART_SETTINGS)
                .map_err(|e| RpcError::internal(e.message))?;
            crate::import_presets::save(
                &root,
                crate::import_settings_panel::ImporterKind::Texture,
                PIXEL_ART_PRESET,
                &settings,
            )?;
            preset = json!(PIXEL_ART_PRESET);
        }
        write_plan(world, &root, &rel, &plan).map_err(|e| e.to_rpc())?;
    }
    let sprites: Vec<Value> = plan
        .cells
        .iter()
        .zip(plan.names.iter().zip(&plan.images))
        .map(|(c, (name, image))| json!({ "name": name, "image": image, "rect": [c.x, c.y, c.width, c.height] }))
        .collect();
    let animation = plan.animation.as_ref().map_or(Value::Null, |a| {
        json!({
            "name": a.name,
            "image": a.image,
            "frames": a.frames.len(),
            "cells": a.frames,
            "frame_size": a.frame_size,
            "fps": a.fps,
            "row": 0,
        })
    });
    let written: Vec<&str> = if dry_run {
        Vec::new()
    } else {
        plan.files.iter().map(|(p, _)| p.as_str()).collect()
    };
    Ok(json!({
        "atlas": plan.atlas,
        "sprites": sprites,
        "animation": animation,
        "written": written,
        "dry_run": dry_run,
        "preset": preset,
        "undo_depth": world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth),
    }))
}

fn pair(params: &Value, key: &str, default: [u32; 2]) -> Result<[u32; 2], RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Array(items)) if items.len() == 2 => {
            let mut out = [0u32; 2];
            for (slot, item) in out.iter_mut().zip(items) {
                *slot = item
                    .as_u64()
                    .and_then(|v| u32::try_from(v).ok())
                    .ok_or_else(|| RpcError::wrong_type(key, "array of 2 non-negative integers"))?;
            }
            Ok(out)
        }
        Some(_) => Err(RpcError::wrong_type(key, "array of 2 non-negative integers")),
    }
}

fn opt_bool(params: &Value, key: &str) -> Result<bool, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err(RpcError::wrong_type(key, "boolean")),
    }
}

/// The request of an `editor.sprite_cut` call: `(path, request, dry_run, pixel_art)`.
fn parse(params: &Value) -> Result<(String, CutRequest, bool, bool), RpcError> {
    let path = match params.get("path") {
        Some(Value::String(s)) => s.clone(),
        _ => return Err(RpcError::wrong_type("path", "string")),
    };
    let mode = match params.get("mode") {
        None | Some(Value::Null) => "grid",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(RpcError::wrong_type("mode", "string")),
    };
    let mode = match mode {
        "grid" => {
            if params.get("cell").is_none_or(Value::is_null) {
                return Err(
                    CutError::new("sprite_cut_bad_grid", "grid mode needs `cell` [width, height]").to_rpc(),
                );
            }
            CutMode::Grid {
                cell: pair(params, "cell", [0, 0])?,
                padding: pair(params, "padding", [0, 0])?,
                offset: pair(params, "offset", [0, 0])?,
            }
        }
        "islands" => CutMode::Islands {
            alpha_threshold: match params.get("alpha_threshold") {
                None | Some(Value::Null) => 0,
                Some(v) => v
                    .as_u64()
                    .and_then(|t| u8::try_from(t).ok())
                    .filter(|&t| t < 255)
                    .ok_or_else(|| RpcError::wrong_type("alpha_threshold", "integer 0..=254"))?,
            },
        },
        other => {
            return Err(CutError::new(
                "sprite_cut_bad_mode",
                format!("mode `{other}` is not `grid` or `islands`"),
            )
            .to_rpc());
        }
    };
    let frames = match params.get("select") {
        None | Some(Value::Null) => None,
        Some(Value::Array(items)) => Some(
            items
                .iter()
                .map(|v| {
                    v.as_u64()
                        .and_then(|i| usize::try_from(i).ok())
                        .ok_or_else(|| RpcError::wrong_type("select", "array of cell indexes"))
                })
                .collect::<Result<Vec<_>, _>>()?,
        ),
        Some(_) => return Err(RpcError::wrong_type("select", "array of cell indexes")),
    };
    let stem = split_sheet(&checked_rel(&path).map_err(|e| e.to_rpc())?)
        .map_err(|e| e.to_rpc())?
        .1;
    let animation = match params.get("animation") {
        None | Some(Value::Null) => Some(format!("{stem}_anim")),
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return Err(RpcError::wrong_type("animation", "string")),
    };
    let fps = match params.get("fps") {
        None | Some(Value::Null) => DEFAULT_FPS,
        Some(v) => v
            .as_f64()
            .map(|f| f as f32)
            .ok_or_else(|| RpcError::wrong_type("fps", "number"))?,
    };
    let request = CutRequest {
        mode,
        keep_empty: opt_bool(params, "keep_empty")?,
        frames,
        animation,
        fps,
    };
    Ok((
        path,
        request,
        opt_bool(params, "dry_run")?,
        opt_bool(params, "pixel_art")?,
    ))
}

/// `editor.sprite_cut`.
fn sprite_cut(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (path, request, dry_run, pixel_art) = parse(params)?;
    cut(world, &path, &request, dry_run, pixel_art)
}

/// The sprite-cut protocol method; the asset viewer's Cut button uses the same [`cut`].
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![(
        MethodSchema {
            name: "editor.sprite_cut",
            tool: "editor_sprite_cut",
            description: "Cut a texture into sprite images (grid or opaque islands) plus a frame-strip animation, one .atlas.ron and, when an animation is requested, one .spriteclip.data.ron that stores the frame rate, as one undo entry.",
            params: &[
                ParamSchema {
                    name: "path",
                    kind: "string",
                    required: true,
                    description: "Project-relative sheet image.",
                },
                ParamSchema {
                    name: "mode",
                    kind: "string",
                    required: false,
                    description: "grid (default) or islands.",
                },
                ParamSchema {
                    name: "cell",
                    kind: "array",
                    required: false,
                    description: "Grid cell [width, height] in pixels (grid mode, required there).",
                },
                ParamSchema {
                    name: "padding",
                    kind: "array",
                    required: false,
                    description: "Gap between grid cells [x, y] in pixels (default [0, 0]).",
                },
                ParamSchema {
                    name: "offset",
                    kind: "array",
                    required: false,
                    description: "Top-left corner of the first grid cell [x, y] (default [0, 0]).",
                },
                ParamSchema {
                    name: "alpha_threshold",
                    kind: "integer",
                    required: false,
                    description: "Islands mode: alpha at or below this is background (0..=254, default 0).",
                },
                ParamSchema {
                    name: "keep_empty",
                    kind: "boolean",
                    required: false,
                    description: "Keep fully transparent grid cells (skipped by default).",
                },
                ParamSchema {
                    name: "select",
                    kind: "array",
                    required: false,
                    description: "Cell indexes of the animation's frames, in frame order (default: every cell).",
                },
                ParamSchema {
                    name: "animation",
                    kind: "string",
                    required: false,
                    description: "Animation name (default <stem>_anim; empty: no animation).",
                },
                ParamSchema {
                    name: "fps",
                    kind: "number",
                    required: false,
                    description: "Animation frames per second (default 12, at most 240).",
                },
                ParamSchema {
                    name: "dry_run",
                    kind: "boolean",
                    required: false,
                    description: "Answer the cut without writing anything.",
                },
                ParamSchema {
                    name: "pixel_art",
                    kind: "boolean",
                    required: false,
                    description: "Also save the \"Pixel art\" texture import preset (uncompressed, unstreamed).",
                },
            ],
            result: "{atlas, sprites: [{name, image, rect}], animation: {name, image, frames, cells, frame_size, fps, row}|null, written, dry_run, preset, undo_depth}",
            mutating: true,
            permission: Permission::Assets,
        },
        sprite_cut as Handler,
    )]
}

/// The asset viewer's Cut into sprites form (view state: nothing here is undone).
#[derive(Debug, Clone, PartialEq)]
pub struct SpriteCutForm {
    /// Cut by opaque islands instead of a grid.
    pub islands: bool,
    /// Grid cell size.
    pub cell: [u32; 2],
    /// Gap between grid cells.
    pub padding: [u32; 2],
    /// First grid cell's corner.
    pub offset: [u32; 2],
    /// Islands: alpha at or below this is background.
    pub alpha_threshold: u8,
    /// Make a frame animation.
    pub animate: bool,
    /// Its frame cells, as typed (`0-3, 8`; empty: every cell).
    pub frames: String,
    /// Its frames per second.
    pub fps: f32,
    /// Also save the pixel-art import preset.
    pub pixel_art: bool,
    /// The Cut button was pressed; the shell runs the cut with the world (`run_form`).
    pub requested: bool,
    /// What the last cut did (or why it did not).
    pub toast: Option<String>,
}

impl Default for SpriteCutForm {
    fn default() -> Self {
        Self {
            islands: false,
            cell: [16, 16],
            padding: [0, 0],
            offset: [0, 0],
            alpha_threshold: 0,
            animate: true,
            frames: String::new(),
            fps: DEFAULT_FPS,
            pixel_art: false,
            requested: false,
            toast: None,
        }
    }
}

/// Parses a frame list such as `0-3, 8, 6-4` (a descending range plays backwards).
///
/// # Errors
///
/// The part that is not an index or a range.
pub fn parse_frames(text: &str) -> Result<Option<Vec<usize>>, String> {
    if text.trim().is_empty() {
        return Ok(None);
    }
    let mut out = Vec::new();
    for part in text.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let number = |s: &str| {
            s.trim()
                .parse::<usize>()
                .map_err(|_| format!("`{part}` is not a cell index or a range"))
        };
        match part.split_once('-') {
            Some((a, b)) => {
                let (a, b) = (number(a)?, number(b)?);
                if a.abs_diff(b) >= MAX_SPRITES {
                    return Err(format!("`{part}` is longer than {MAX_SPRITES} frames"));
                }
                if a <= b {
                    out.extend(a..=b);
                } else {
                    out.extend((b..=a).rev());
                }
            }
            None => out.push(number(part)?),
        }
        if out.len() > MAX_SPRITES {
            return Err(format!("more than {MAX_SPRITES} frames"));
        }
    }
    Ok(Some(out))
}

impl SpriteCutForm {
    /// The request the form describes, for a sheet whose file stem is `stem`.
    ///
    /// # Errors
    ///
    /// The frame list does not parse.
    pub fn request(&self, stem: &str) -> Result<CutRequest, String> {
        Ok(CutRequest {
            mode: if self.islands {
                CutMode::Islands {
                    alpha_threshold: self.alpha_threshold.min(254),
                }
            } else {
                CutMode::Grid {
                    cell: self.cell,
                    padding: self.padding,
                    offset: self.offset,
                }
            },
            keep_empty: false,
            frames: if self.animate {
                parse_frames(&self.frames)?
            } else {
                None
            },
            animation: self.animate.then(|| format!("{stem}_anim")),
            fps: self.fps,
        })
    }
}

/// Runs the form's cut on the sheet at `path` and answers the line the viewer shows.
pub fn run_form(world: &mut World, path: &str, form: &SpriteCutForm) -> String {
    let stem = checked_rel(path)
        .and_then(|rel| split_sheet(&rel))
        .map(|(_, stem)| stem)
        .unwrap_or_default();
    let request = match form.request(&stem) {
        Ok(request) => request,
        Err(e) => return e,
    };
    match cut(world, path, &request, false, form.pixel_art) {
        Ok(out) => {
            let sprites = out["sprites"].as_array().map_or(0, Vec::len);
            match out["animation"]["frames"].as_u64() {
                Some(frames) => tr!(
                    "ed-sprite-cut-done-anim",
                    "{ $sprites } sprites and a { $frames }-frame animation in { $atlas }",
                    sprites = sprites,
                    frames = frames,
                    atlas = out["atlas"].as_str().unwrap_or_default()
                ),
                None => tr!(
                    "ed-sprite-cut-done",
                    "{ $sprites } sprites in { $atlas }",
                    sprites = sprites,
                    atlas = out["atlas"].as_str().unwrap_or_default()
                ),
            }
        }
        Err(e) => e.message,
    }
}

fn pair_row(ui: &mut egui::Ui, label: &str, value: &mut [u32; 2], min: u32) {
    ui.horizontal(|ui| {
        ui.label(label);
        for (axis, v) in ["x", "y"].iter().zip(value.iter_mut()) {
            let response = ui.add(egui::DragValue::new(v).range(min..=MAX_PAGE_SIZE));
            crate::a11y_audit::named_drag_value(response, &format!("{label} {axis}"), f64::from(*v));
        }
    });
}

/// Draws the Cut into sprites section for an open `width` × `height` sheet. The Cut button only
/// sets [`SpriteCutForm::requested`]; the shell runs it with the world.
pub fn form_ui(ui: &mut egui::Ui, form: &mut SpriteCutForm, width: u32, height: u32) {
    egui::CollapsingHeader::new(tr!("ed-sprite-cut-title", "Cut into sprites"))
        .id_salt("asset-viewer-sprite-cut")
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.radio_value(&mut form.islands, false, tr!("ed-sprite-cut-by-grid", "By grid"));
                ui.radio_value(&mut form.islands, true, tr!("ed-sprite-cut-by-islands", "By islands"));
            });
            if form.islands {
                ui.horizontal(|ui| {
                    let label = tr!("ed-sprite-cut-alpha", "Alpha threshold");
                    ui.label(&label);
                    let response = ui.add(egui::DragValue::new(&mut form.alpha_threshold).range(0..=254));
                    crate::a11y_audit::named_drag_value(response, &label, f64::from(form.alpha_threshold));
                });
            } else {
                pair_row(ui, &tr!("ed-sprite-cut-cell", "Cell size"), &mut form.cell, 1);
                pair_row(ui, &tr!("ed-sprite-cut-padding", "Padding"), &mut form.padding, 0);
                pair_row(ui, &tr!("ed-sprite-cut-offset", "Offset"), &mut form.offset, 0);
                // Arithmetic only: the count of whole cells, no pixel is read per frame.
                let count = |size: u32, cell: u32, gap: u32, offset: u32| {
                    if cell == 0 || size < offset.saturating_add(cell) {
                        0
                    } else {
                        (size - offset - cell) / cell.saturating_add(gap).max(1) + 1
                    }
                };
                let columns = count(width, form.cell[0], form.padding[0], form.offset[0]);
                let rows = count(height, form.cell[1], form.padding[1], form.offset[1]);
                ui.weak(tr!(
                    "ed-sprite-cut-grid-count",
                    "{ $columns } × { $rows } cells",
                    columns = columns,
                    rows = rows
                ));
            }
            ui.checkbox(
                &mut form.animate,
                tr!("ed-sprite-cut-animate", "Make a frame animation"),
            );
            if form.animate {
                ui.horizontal(|ui| {
                    let label = tr!("ed-sprite-cut-frames", "Frames");
                    ui.label(&label);
                    let response = ui.add(
                        crate::controls::floor_singleline(ui, &mut form.frames)
                            .hint_text(tr!("ed-sprite-cut-frames-hint", "all, or 0-3, 8")),
                    );
                    crate::a11y_audit::name(response, egui::WidgetType::TextEdit, &label);
                });
                ui.horizontal(|ui| {
                    let label = tr!("ed-sprite-cut-fps", "Frames per second");
                    ui.label(&label);
                    let response = ui.add(egui::DragValue::new(&mut form.fps).range(1.0..=MAX_FPS));
                    crate::a11y_audit::named_drag_value(response, &label, f64::from(form.fps));
                });
            }
            ui.checkbox(
                &mut form.pixel_art,
                tr!("ed-sprite-cut-pixel-art", "Save the pixel-art import preset"),
            )
            .on_hover_text(tr!(
                "ed-sprite-cut-pixel-art-tip",
                "A texture import preset with no compression and no mip streaming; 2D sprites already draw with nearest filtering"
            ));
            if ui.button(tr!("ed-sprite-cut-run", "Cut")).clicked() {
                form.requested = true;
            }
            if let Some(toast) = &form.toast {
                ui.label(toast);
            }
        });
}

#[cfg(test)]
mod tests;
