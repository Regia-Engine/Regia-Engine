// SPDX-License-Identifier: MPL-2.0
//! Tileset editing in the 2D mode: per-tile data and tilesets made from an image.
//!
//! Every per-tile field the tilemap file carries is editable here: the class, the collision kind,
//! custom properties and animation frames (a list, or a grid of `count` frames read across
//! `columns` atlas cells), plus the collision, navigation and occlusion polygons and the
//! alternative tiles that `regia_2d::tile_data` stores in reserved property keys (ADR-12836).
//!
//! Each edit is one [`TileDataEditCommand`] on the editor's undo stack. It swaps the edited
//! tileset's tile list, so the tileset image is not reloaded and the brush is not touched.
//! [`tileset_from_image`] cuts a dropped image into a tileset (non-empty cells, margin and spacing
//! guessed by [`super::tileset_image`]); binding it is a `tilemap_new::BindingOp` edit.

use std::path::{Path, PathBuf};

use regia_2d::atlas::RgbaImage;
use regia_2d::tile_data::{
    self, TileAlternative, TilePolygon, TileShapeKind, is_reserved_key, set_tile_alternatives,
    set_tile_polygons, tile_alternatives, tile_polygons,
};
use regia_2d::tilemap::{PropertyValue, TileCollision, TileDef, TileFrame, TileMapAsset, TilesetDef};
use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_ecs::prelude::*;
use serde_json::{Map, Value, json};

use super::tilemap_new::{BindingOp, MAX_NEW_TILE_SIDE, edit_binding, relative_path};
use super::tileset_image::{MAX_IMAGE_CELLS, SliceGrid, detect_grid, visible_cells};
use super::{Mode2d, Mode2dError, bad, mode2d_error, param, resolve_path};
use crate::command::{EditorCommand, UndoStack};
use crate::viewport_agent::{Handler, str_param};

/// Most frames one animation holds (the tilemap format's limit).
pub const MAX_TILE_ANIMATION_FRAMES: u32 = 4_096;
/// Largest image side [`load_rgba`] decodes, in pixels.
pub const MAX_SOURCE_IMAGE_SIDE: u32 = 16_384;
/// Largest image file [`load_rgba`] reads, in bytes.
const MAX_SOURCE_IMAGE_BYTES: u64 = 256 << 20;

/// One edit of one tile's data.
#[derive(Debug, Clone, PartialEq)]
pub enum TileOp {
    /// Sets the class string (empty clears it).
    Class(String),
    /// Sets the collision kind.
    Collision(TileCollision),
    /// Replaces the polygons of one shape kind (an empty list clears them).
    Shapes(TileShapeKind, Vec<TilePolygon>),
    /// Sets a custom property (a key outside the reserved prefix).
    Property(String, PropertyValue),
    /// Removes a custom property.
    RemoveProperty(String),
    /// Replaces the animation frames (empty: a static tile).
    Animation(Vec<TileFrame>),
    /// Replaces the animation with `count` frames of `duration_ms` each, read from the atlas
    /// starting at the edited tile, `columns` cells across and then down one atlas row.
    AnimationGrid {
        /// Frames (0 clears the animation).
        count: u32,
        /// Duration of every frame in milliseconds.
        duration_ms: u32,
        /// Atlas cells per frame row.
        columns: u32,
    },
    /// Replaces the alternatives (flipped or transposed variants).
    Alternatives(Vec<TileAlternative>),
    /// Sets or clears the relative scene or prefab path placed at each painted cell (`None` clears).
    Scene(Option<String>),
    /// Removes every field of the tile.
    Clear,
}

impl TileOp {
    /// The op's name in agent requests and coalescing (`class`, `collision`, `shape`, ...).
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Class(_) => "class",
            Self::Collision(_) => "collision",
            Self::Shapes(..) => "shape",
            Self::Property(..) => "property",
            Self::RemoveProperty(_) => "property_remove",
            Self::Animation(_) => "animation",
            Self::AnimationGrid { .. } => "animation_grid",
            Self::Alternatives(_) => "alternatives",
            Self::Scene(_) => "scene",
            Self::Clear => "clear",
        }
    }
}

/// The frames of an animation grid: frame `i` shows local tile
/// `base + i % columns + (i / columns) * set.columns`, each for `duration_ms`.
///
/// # Errors
///
/// [`Mode2dError::BadParams`] when `count` exceeds [`MAX_TILE_ANIMATION_FRAMES`], `duration_ms` or
/// `columns` is 0 with frames asked for, the frame row runs past the atlas row of `base`, or a
/// frame falls past the tileset's last tile.
pub fn animation_grid(
    set: &TilesetDef,
    base: u32,
    count: u32,
    duration_ms: u32,
    columns: u32,
) -> Result<Vec<TileFrame>, Mode2dError> {
    let fail = |m: String| Err(Mode2dError::BadParams(m));
    if count == 0 {
        return Ok(Vec::new());
    }
    if count > MAX_TILE_ANIMATION_FRAMES {
        return fail(format!(
            "an animation holds at most {MAX_TILE_ANIMATION_FRAMES} frames"
        ));
    }
    if duration_ms == 0 || columns == 0 {
        return fail("`duration_ms` and `columns` are at least 1".into());
    }
    if set.columns == 0 || columns > set.columns - base % set.columns {
        return fail(format!(
            "{columns} frame columns from tile {base} run past the atlas row ({} columns)",
            set.columns
        ));
    }
    // Each frame row starts a whole atlas row after the previous one and `columns` fits in a row,
    // so the last frame is the largest tile id.
    let n = count - 1;
    let last = u64::from(base) + u64::from(n % columns) + u64::from(n / columns) * u64::from(set.columns);
    if last >= u64::from(set.tile_count) {
        return fail(format!(
            "the animation reaches tile {last}, past the tileset's {} tiles",
            set.tile_count
        ));
    }
    Ok((0..count)
        .map(|i| TileFrame {
            tile: base + i % columns + (i / columns) * set.columns,
            duration_ms,
        })
        .collect())
}

fn is_blank(def: &TileDef) -> bool {
    def.class.is_empty()
        && def.collision == TileCollision::Empty
        && def.animation.is_empty()
        && def.properties.is_empty()
        && def.scene.is_none()
}

fn shape_error(error: tile_data::TileDataError) -> Mode2dError {
    Mode2dError::BadParams(error.to_string())
}

/// `map` with `op` applied to local tile `tile` of tileset `tileset`, validated. A tile left with
/// no data is dropped from the tileset's list; the list stays sorted by id. The input is unchanged.
///
/// # Errors
///
/// [`Mode2dError::BadParams`] for a tileset or tile out of range, a reserved or empty property
/// key, a shape or alternative the encoding refuses, a bad animation, or a result the format
/// refuses.
pub fn apply_tile_op(
    map: &TileMapAsset,
    tileset: usize,
    tile: u32,
    op: &TileOp,
) -> Result<TileMapAsset, Mode2dError> {
    let fail = |m: String| Err(Mode2dError::BadParams(m));
    let Some(set) = map.tilesets.get(tileset) else {
        return fail(format!(
            "tileset {tileset} does not exist ({} in the map)",
            map.tilesets.len()
        ));
    };
    if tile >= set.tile_count {
        return fail(format!(
            "tile {tile} is past tileset {}'s {} tiles",
            set.name, set.tile_count
        ));
    }
    let mut out = map.clone();
    let tiles = &mut out.tilesets[tileset].tiles;
    let slot = match tiles.binary_search_by_key(&tile, |t| t.id) {
        Ok(i) => i,
        Err(i) => {
            tiles.insert(
                i,
                TileDef {
                    id: tile,
                    ..TileDef::default()
                },
            );
            i
        }
    };
    let def = &mut tiles[slot];
    match op {
        TileOp::Class(class) => def.class.clone_from(class),
        TileOp::Collision(kind) => def.collision = *kind,
        TileOp::Shapes(kind, polygons) => set_tile_polygons(def, *kind, polygons).map_err(shape_error)?,
        TileOp::Property(key, value) => {
            if key.is_empty() || is_reserved_key(key) {
                return fail(format!(
                    "property key `{key}` is empty or reserved (keys starting with `{}` are the tile's \
                     shapes and alternatives)",
                    tile_data::RESERVED_PREFIX
                ));
            }
            def.properties.insert(key.clone(), value.clone());
        }
        TileOp::RemoveProperty(key) => {
            if is_reserved_key(key) {
                return fail(format!("property key `{key}` is reserved"));
            }
            def.properties.remove(key);
        }
        TileOp::Animation(frames) => def.animation.clone_from(frames),
        TileOp::AnimationGrid {
            count,
            duration_ms,
            columns,
        } => def.animation = animation_grid(&map.tilesets[tileset], tile, *count, *duration_ms, *columns)?,
        TileOp::Alternatives(alts) => set_tile_alternatives(def, alts).map_err(shape_error)?,
        TileOp::Scene(scene) => {
            def.scene = scene
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| s.replace('\\', "/"));
        }
        TileOp::Clear => {
            *def = TileDef {
                id: tile,
                ..TileDef::default()
            }
        }
    }
    if is_blank(&tiles[slot]) {
        tiles.remove(slot);
    }
    out.validate()
        .map_err(|e| Mode2dError::BadParams(e.to_string()))?;
    Ok(out)
}

/// One per-tile data edit on the undo stack: the edited tileset's tile list before and after.
#[derive(Debug, Clone)]
pub struct TileDataEditCommand {
    /// The document's path (the command does nothing once another map is loaded).
    pub path: PathBuf,
    /// The edited tileset's index.
    pub tileset: usize,
    /// Its tile list before the edit.
    pub before: Vec<TileDef>,
    /// Its tile list after the edit.
    pub after: Vec<TileDef>,
    /// When set, a following command with the same key (tile and op name) merges into this one:
    /// the continuous edits of a drag become one entry.
    pub coalesce: Option<(u32, &'static str)>,
    /// What it did ("Set tile 3 collision").
    pub what: String,
}

impl TileDataEditCommand {
    fn write(&self, world: &mut World, tiles: &[TileDef]) {
        let Some(mut mode) = world.get_resource_mut::<Mode2d>() else {
            return;
        };
        let Some(doc) = mode.doc.as_mut().filter(|d| d.path == self.path) else {
            tracing::warn!(target: "regia_editor::mode2d", "tile data edit on {} skipped: another map is loaded", self.path.display());
            return;
        };
        let Some(set) = doc.map.tilesets.get_mut(self.tileset) else {
            tracing::warn!(target: "regia_editor::mode2d", "tile data edit skipped: tileset {} is gone", self.tileset);
            return;
        };
        set.tiles = tiles.to_vec();
        doc.dirty = true;
    }
}

impl EditorCommand for TileDataEditCommand {
    fn apply(&mut self, world: &mut World) {
        self.write(world, &self.after);
    }

    fn revert(&mut self, world: &mut World) {
        self.write(world, &self.before);
    }

    fn merge(&mut self, next: &dyn EditorCommand) -> bool {
        let Some(next) = crate::command::downcast_to::<Self>(next) else {
            return false;
        };
        if self.coalesce.is_none()
            || self.coalesce != next.coalesce
            || self.path != next.path
            || self.tileset != next.tileset
        {
            return false;
        }
        self.after.clone_from(&next.after);
        true
    }

    fn description(&self) -> String {
        self.what.clone()
    }
}

/// Applies `op` to tile `tile` of tileset `tileset` of the 2D mode's map as one undo entry (already
/// applied when pushed). With `coalesce`, the entry stays open: the next coalescing edit of the
/// same tile and op merges into it until the stack is sealed (the end of a drag). Returns the
/// command's description.
///
/// # Errors
///
/// [`Mode2dError::NoMap`] with no map loaded, or the errors of [`apply_tile_op`].
pub fn edit_tile(
    world: &mut World,
    tileset: usize,
    tile: u32,
    op: &TileOp,
    coalesce: bool,
) -> Result<String, Mode2dError> {
    let mode = world.get_resource::<Mode2d>().ok_or(Mode2dError::NoMap)?;
    let doc = mode.doc.as_ref().ok_or(Mode2dError::NoMap)?;
    let after = apply_tile_op(&doc.map, tileset, tile, op)?;
    let set_name = &doc.map.tilesets[tileset].name;
    let what = match op {
        TileOp::Shapes(kind, _) => format!("Set {set_name} tile {tile} {} shape", kind.name()),
        TileOp::Property(key, _) => format!("Set {set_name} tile {tile} property {key}"),
        TileOp::RemoveProperty(key) => format!("Remove {set_name} tile {tile} property {key}"),
        TileOp::Clear => format!("Clear {set_name} tile {tile}"),
        other => format!("Set {set_name} tile {tile} {}", other.name().replace('_', " ")),
    };
    let command = TileDataEditCommand {
        path: doc.path.clone(),
        tileset,
        before: doc.map.tilesets[tileset].tiles.clone(),
        after: after.tilesets[tileset].tiles.clone(),
        coalesce: coalesce.then(|| (tile, op.name())),
        what: what.clone(),
    };
    let mut boxed: Box<dyn EditorCommand> = Box::new(command);
    boxed.apply_or_unwind(world);
    let mut stack = world.get_resource_or_insert_with::<UndoStack>(UndoStack::new);
    stack.push(boxed);
    if !coalesce {
        stack.seal();
    }
    Ok(what)
}

// ---- Tilesets from an image ---------------------------------------------------------------

/// How [`tileset_from_image`] cuts an image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageSlice {
    /// Cell size in pixels.
    pub tile_size: [u32; 2],
    /// Margin in pixels; `None` guesses it (with the spacing) from the image.
    pub margin: Option<u32>,
    /// Spacing in pixels; `None` guesses it (with the margin) from the image.
    pub spacing: Option<u32>,
    /// A cell counts as non-empty when a pixel's alpha is above this.
    pub alpha_threshold: u8,
    /// Ends the tileset after its last non-empty cell (trailing empty cells are not tiles).
    pub trim: bool,
}

impl Default for ImageSlice {
    fn default() -> Self {
        Self {
            tile_size: [16, 16],
            margin: None,
            spacing: None,
            alpha_threshold: 0,
            trim: false,
        }
    }
}

/// A tileset cut from an image, with what the cut found.
#[derive(Debug, Clone, PartialEq)]
pub struct ImageTileset {
    /// The tileset (`first_gid` 1; binding renumbers it).
    pub tileset: TilesetDef,
    /// The grid used (guessed or given).
    pub grid: SliceGrid,
    /// `[columns, rows]` of whole cells in the image.
    pub cells: [u32; 2],
    /// Local ids of the tileset's cells with no visible pixel.
    pub empty: Vec<u32>,
}

/// An image file decoded to RGBA8, within [`MAX_SOURCE_IMAGE_SIDE`] per side.
///
/// # Errors
///
/// [`Mode2dError::Load`] when the file cannot be read or decoded, or is too large.
pub fn load_rgba(path: &Path) -> Result<RgbaImage, Mode2dError> {
    let load = |m: String| Mode2dError::Load(format!("{}: {m}", path.display()));
    let meta = std::fs::metadata(path).map_err(|e| load(e.to_string()))?;
    if meta.len() > MAX_SOURCE_IMAGE_BYTES {
        return Err(load(format!("larger than {MAX_SOURCE_IMAGE_BYTES} bytes")));
    }
    let (w, h) = image::image_dimensions(path).map_err(|e| load(e.to_string()))?;
    if w > MAX_SOURCE_IMAGE_SIDE || h > MAX_SOURCE_IMAGE_SIDE {
        return Err(load(format!(
            "{w}x{h} is larger than {MAX_SOURCE_IMAGE_SIDE} pixels per side"
        )));
    }
    let decoded = image::open(path).map_err(|e| load(e.to_string()))?.to_rgba8();
    Ok(RgbaImage {
        width: decoded.width(),
        height: decoded.height(),
        rgba8: decoded.into_raw(),
    })
}

/// The tileset of `image` (stored at `image_path`) for a map at `map_path`, cut by `slice`.
///
/// # Errors
///
/// [`Mode2dError::BadParams`] for a tile size outside `1..=4096`, a grid that holds no whole cell,
/// or an image with no non-empty cell when `trim` is set.
pub fn tileset_from_image(
    map_path: &Path,
    image_path: &Path,
    image: &RgbaImage,
    name: Option<&str>,
    slice: &ImageSlice,
) -> Result<ImageTileset, Mode2dError> {
    let fail = |m: String| Err(Mode2dError::BadParams(m));
    let [tw, th] = slice.tile_size;
    if !(1..=MAX_NEW_TILE_SIDE).contains(&tw) || !(1..=MAX_NEW_TILE_SIDE).contains(&th) {
        return fail(format!(
            "the tile size is 1..={MAX_NEW_TILE_SIDE} pixels per side"
        ));
    }
    let guess = detect_grid(image, tw, th);
    let grid = match (slice.margin, slice.spacing) {
        (Some(margin), Some(spacing)) => SliceGrid {
            tile_width: tw,
            tile_height: th,
            margin,
            spacing,
        },
        (Some(margin), None) => SliceGrid { margin, ..guess },
        (None, Some(spacing)) => SliceGrid { spacing, ..guess },
        (None, None) => guess,
    };
    let cells = grid.dims(image.width, image.height);
    let [columns, rows] = cells;
    if columns == 0 || rows == 0 {
        return fail(format!(
            "{} ({}x{}) holds no whole {tw}x{th} tile with margin {} and spacing {}",
            image_path.display(),
            image.width,
            image.height,
            grid.margin,
            grid.spacing
        ));
    }
    if u64::from(columns) * u64::from(rows) > MAX_IMAGE_CELLS {
        return fail(format!(
            "{columns}x{rows} cells is more than {MAX_IMAGE_CELLS}; use a larger tile_size"
        ));
    }
    let visible = visible_cells(image, &grid, slice.alpha_threshold);
    let mut tile_count = columns.saturating_mul(rows);
    if slice.trim {
        let Some(last) = visible.iter().rposition(|&v| v) else {
            return fail(format!("{} has no visible pixel", image_path.display()));
        };
        tile_count = u32::try_from(last + 1).unwrap_or(tile_count);
    }
    let empty = visible
        .iter()
        .take(tile_count as usize)
        .enumerate()
        .filter(|(_, v)| !**v)
        .filter_map(|(i, _)| u32::try_from(i).ok())
        .collect();
    let stem = image_path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.split('.').next())
        .filter(|s| !s.is_empty())
        .unwrap_or("tileset");
    let map_dir = map_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map_or_else(|| PathBuf::from("."), Path::to_path_buf);
    Ok(ImageTileset {
        tileset: TilesetDef {
            name: name.map_or_else(|| stem.to_string(), str::to_string),
            first_gid: 1,
            image: relative_path(&map_dir, image_path),
            image_width: image.width,
            image_height: image.height,
            tile_width: tw,
            tile_height: th,
            columns,
            tile_count,
            spacing: grid.spacing,
            margin: grid.margin,
            tiles: Vec::new(),
            properties: std::collections::BTreeMap::new(),
        },
        grid,
        cells,
        empty,
    })
}

// ---- Agent methods ------------------------------------------------------------------------

/// A tileset of the loaded map by index or name.
fn tileset_index(map: &TileMapAsset, value: Option<&Value>) -> Result<usize, RpcError> {
    let index = match value {
        Some(Value::String(name)) => map
            .tilesets
            .iter()
            .position(|s| s.name == *name)
            .ok_or_else(|| bad(format!("the map has no tileset `{name}`")))?,
        Some(v) => v
            .as_u64()
            .and_then(|i| usize::try_from(i).ok())
            .ok_or_else(|| bad("`tileset` is a name or an index"))?,
        None => return Err(bad("`tileset` (name or index) is required")),
    };
    if index >= map.tilesets.len() {
        return Err(bad(format!(
            "tileset {index} does not exist ({} in the map)",
            map.tilesets.len()
        )));
    }
    Ok(index)
}

fn u32_param(params: &Value, key: &str) -> Result<Option<u32>, RpcError> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| bad(format!("`{key}` is a non-negative integer"))),
    }
}

fn required_u32(params: &Value, key: &str) -> Result<u32, RpcError> {
    u32_param(params, key)?.ok_or_else(|| bad(format!("`{key}` is required")))
}

fn loaded_map(world: &World) -> Result<(TileMapAsset, PathBuf), RpcError> {
    world
        .get_resource::<Mode2d>()
        .and_then(|m| m.doc.as_ref())
        .map(|d| (d.map.clone(), d.path.clone()))
        .ok_or_else(|| mode2d_error(&Mode2dError::NoMap))
}

fn collision_name(kind: TileCollision) -> &'static str {
    match kind {
        TileCollision::Empty => "empty",
        TileCollision::Solid => "solid",
        TileCollision::OneWay => "one_way",
    }
}

fn parse_collision(value: &Value) -> Result<TileCollision, RpcError> {
    match value.as_str() {
        Some("empty") => Ok(TileCollision::Empty),
        Some("solid") => Ok(TileCollision::Solid),
        Some("one_way") => Ok(TileCollision::OneWay),
        _ => Err(bad("`value` is empty, solid or one_way")),
    }
}

/// A property value as JSON: booleans, numbers and strings as themselves; colors, files and
/// object ids as `{color}`, `{file}`, `{object}` so they read back with their type.
fn property_json(value: &PropertyValue) -> Value {
    match value {
        PropertyValue::Bool(b) => json!(b),
        PropertyValue::Int(i) => json!(i),
        PropertyValue::Float(f) => json!(f),
        PropertyValue::String(s) => json!(s),
        PropertyValue::Color(s) => json!({ "color": s }),
        PropertyValue::File(s) => json!({ "file": s }),
        PropertyValue::Object(id) => json!({ "object": id }),
    }
}

fn parse_property(value: &Value) -> Result<PropertyValue, RpcError> {
    let typed = |key: &str| {
        value
            .get(key)
            .filter(|_| value.as_object().is_some_and(|o| o.len() == 1))
    };
    match value {
        Value::Bool(b) => Ok(PropertyValue::Bool(*b)),
        Value::Number(n) => match n.as_i64() {
            Some(i) => Ok(PropertyValue::Int(i)),
            None => n
                .as_f64()
                .filter(|f| f.is_finite())
                .map(PropertyValue::Float)
                .ok_or_else(|| bad("a float property is finite")),
        },
        Value::String(s) => Ok(PropertyValue::String(s.clone())),
        Value::Object(_) => {
            if let Some(s) = typed("color").and_then(Value::as_str) {
                Ok(PropertyValue::Color(s.to_string()))
            } else if let Some(s) = typed("file").and_then(Value::as_str) {
                Ok(PropertyValue::File(s.to_string()))
            } else if let Some(id) = typed("object")
                .and_then(Value::as_u64)
                .and_then(|i| u32::try_from(i).ok())
            {
                Ok(PropertyValue::Object(id))
            } else {
                Err(bad(
                    "a typed property is {color: string}, {file: string} or {object: id}",
                ))
            }
        }
        _ => Err(bad(
            "a property value is a boolean, a number, a string, {color}, {file} or {object}",
        )),
    }
}

fn parse_polygons(value: &Value) -> Result<Vec<TilePolygon>, RpcError> {
    let shape = "`value` is a list of polygons, each a list of [x, y] points";
    value
        .as_array()
        .ok_or_else(|| bad(shape))?
        .iter()
        .map(|polygon| {
            polygon
                .as_array()
                .ok_or_else(|| bad(shape))?
                .iter()
                .map(|point| match point.as_array().map(Vec::as_slice) {
                    Some([x, y]) => match (x.as_f64(), y.as_f64()) {
                        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Ok([x as f32, y as f32]),
                        _ => Err(bad(shape)),
                    },
                    _ => Err(bad(shape)),
                })
                .collect()
        })
        .collect()
}

fn parse_frames(value: &Value) -> Result<Vec<TileFrame>, RpcError> {
    let shape = "`value` is a list of {tile, duration_ms}";
    value
        .as_array()
        .ok_or_else(|| bad(shape))?
        .iter()
        .map(|frame| {
            let field = |key: &str| {
                frame
                    .get(key)
                    .and_then(Value::as_u64)
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| bad(shape))
            };
            Ok(TileFrame {
                tile: field("tile")?,
                duration_ms: field("duration_ms")?,
            })
        })
        .collect()
}

fn parse_alternatives(value: &Value) -> Result<Vec<TileAlternative>, RpcError> {
    let shape = "`value` is a list of flip tokens (x, y, d, xy, xd, yd, xyd)";
    value
        .as_array()
        .ok_or_else(|| bad(shape))?
        .iter()
        .map(|token| {
            token
                .as_str()
                .and_then(TileAlternative::parse)
                .ok_or_else(|| bad(format!("{shape}; got {token}")))
        })
        .collect()
}

/// The JSON of tile `tile` of `set`: every field, shapes and alternatives decoded.
fn tile_json(set: &TilesetDef, tile: u32) -> Result<Value, RpcError> {
    let blank = TileDef {
        id: tile,
        ..TileDef::default()
    };
    let def = set.tile(tile).unwrap_or(&blank);
    let mut shapes = Map::new();
    for kind in TileShapeKind::ALL {
        let polygons = tile_polygons(def, kind).map_err(|e| bad(e.to_string()))?;
        shapes.insert(kind.name().to_string(), json!(polygons));
    }
    let gid = set.first_gid.saturating_add(tile);
    let alternatives: Vec<Value> = tile_alternatives(def)
        .map_err(|e| bad(e.to_string()))?
        .into_iter()
        .map(|alt| json!({ "flip": alt.token(), "gid": alt.apply(gid) }))
        .collect();
    let properties: Map<String, Value> = def
        .properties
        .iter()
        .filter(|(key, _)| !is_reserved_key(key))
        .map(|(key, value)| (key.clone(), property_json(value)))
        .collect();
    Ok(json!({
        "tileset": set.name,
        "tile": tile,
        "gid": gid,
        "rect": set.tile_rect(tile),
        "class": def.class,
        "collision": collision_name(def.collision),
        "shapes": shapes,
        "properties": properties,
        "animation": def.animation.iter().map(|f| json!({ "tile": f.tile, "duration_ms": f.duration_ms })).collect::<Vec<_>>(),
        "alternatives": alternatives,
        "scene": def.scene,
    }))
}

/// `editor.tileset_tile_get`.
fn tile_get(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (map, _) = loaded_map(world)?;
    let index = tileset_index(&map, params.get("tileset"))?;
    let set = &map.tilesets[index];
    let tiles: Vec<u32> = match u32_param(params, "tile")? {
        Some(tile) if tile < set.tile_count => vec![tile],
        Some(tile) => {
            return Err(bad(format!(
                "tile {tile} is past tileset {}'s {} tiles",
                set.name, set.tile_count
            )));
        }
        None => set.tiles.iter().map(|t| t.id).collect(),
    };
    let list = tiles
        .into_iter()
        .map(|tile| tile_json(set, tile))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(json!({
        "tileset": set.name,
        "tile_count": set.tile_count,
        "columns": set.columns,
        "margin": set.margin,
        "spacing": set.spacing,
        "tiles": list,
    }))
}

/// `editor.tileset_tile_edit`.
fn tile_edit(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (map, _) = loaded_map(world)?;
    let index = tileset_index(&map, params.get("tileset"))?;
    let tile = required_u32(params, "tile")?;
    let value = || params.get("value").ok_or_else(|| bad("`value` is required"));
    let key = || str_param(params, "key").ok_or_else(|| bad("`key` (the property name) is required"));
    let op = match str_param(params, "op").ok_or_else(|| bad("`op` is required"))? {
        "class" => TileOp::Class(
            value()?
                .as_str()
                .ok_or_else(|| bad("`value` is a string"))?
                .to_string(),
        ),
        "collision" => TileOp::Collision(parse_collision(value()?)?),
        "shape" => {
            let kind = str_param(params, "kind")
                .and_then(TileShapeKind::parse)
                .ok_or_else(|| bad("`kind` is collision, navigation or occlusion"))?;
            TileOp::Shapes(kind, parse_polygons(value()?)?)
        }
        "property" => TileOp::Property(key()?.to_string(), parse_property(value()?)?),
        "property_remove" => TileOp::RemoveProperty(key()?.to_string()),
        "animation" => TileOp::Animation(parse_frames(value()?)?),
        "animation_grid" => {
            let count = required_u32(params, "count")?;
            TileOp::AnimationGrid {
                count,
                duration_ms: required_u32(params, "duration_ms")?,
                // Absent: every frame in one row.
                columns: u32_param(params, "columns")?.unwrap_or(count.max(1)),
            }
        }
        "alternatives" => TileOp::Alternatives(parse_alternatives(value()?)?),
        "scene" => match value()? {
            Value::Null => TileOp::Scene(None),
            Value::String(s) => {
                let trimmed = s.trim();
                TileOp::Scene((!trimmed.is_empty()).then(|| trimmed.replace('\\', "/")))
            }
            _ => {
                return Err(bad(
                    "`value` is a relative scene or prefab path string, or null to clear",
                ));
            }
        },
        "clear" => TileOp::Clear,
        other => {
            return Err(bad(format!(
                "unknown op `{other}` (class, collision, shape, property, property_remove, animation, \
                 animation_grid, alternatives, scene, clear)"
            )));
        }
    };
    let what = edit_tile(world, index, tile, &op, false).map_err(|e| mode2d_error(&e))?;
    let (map, _) = loaded_map(world)?;
    let undo_depth = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
    Ok(json!({
        "done": what,
        // The edit is already applied and on the undo stack, so a tile whose stored reserved keys
        // do not decode answers `null` rather than an error.
        "tile": tile_json(&map.tilesets[index], tile).ok(),
        "undo_depth": undo_depth,
    }))
}

/// `editor.tileset_from_image`.
fn from_image(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let (map, map_path) = loaded_map(world)?;
    let image_param = str_param(params, "image").ok_or_else(|| bad("`image` is required"))?;
    let image_path = resolve_path(world, "image", image_param)?;
    let tile_size = match params.get("tile_size") {
        None => [map.tile_width, map.tile_height],
        Some(v) => v
            .as_array()
            .and_then(|a| match a.as_slice() {
                [w, h] => Some([u32::try_from(w.as_u64()?).ok()?, u32::try_from(h.as_u64()?).ok()?]),
                _ => None,
            })
            .ok_or_else(|| bad("`tile_size` is [width, height]"))?,
    };
    let alpha_threshold = match u32_param(params, "alpha_threshold")? {
        None => 0,
        Some(a) => u8::try_from(a).map_err(|_| bad("`alpha_threshold` is 0..=255"))?,
    };
    let slice = ImageSlice {
        tile_size,
        margin: u32_param(params, "margin")?,
        spacing: u32_param(params, "spacing")?,
        alpha_threshold,
        trim: params.get("trim").and_then(Value::as_bool).unwrap_or(false),
    };
    let replace = match params.get("replace") {
        None | Some(Value::Null) => None,
        Some(v) => Some(tileset_index(&map, Some(v))?),
    };
    let image = load_rgba(&image_path).map_err(|e| mode2d_error(&e))?;
    let cut = tileset_from_image(&map_path, &image_path, &image, str_param(params, "name"), &slice)
        .map_err(|e| mode2d_error(&e))?;
    let preview = params.get("preview").and_then(Value::as_bool).unwrap_or(false);
    let done = if preview {
        None
    } else {
        let op = match replace {
            Some(i) => BindingOp::ReplaceTileset(i, cut.tileset.clone()),
            None => BindingOp::AddTileset(cut.tileset.clone()),
        };
        Some(edit_binding(world, &op).map_err(|e| mode2d_error(&e))?)
    };
    let undo_depth = world.get_resource::<UndoStack>().map_or(0, UndoStack::undo_depth);
    let set = &cut.tileset;
    Ok(json!({
        "done": done,
        "tileset": {
            "name": set.name,
            "image": set.image,
            "tile_size": [set.tile_width, set.tile_height],
            "columns": set.columns,
            "tile_count": set.tile_count,
        },
        "margin": cut.grid.margin,
        "spacing": cut.grid.spacing,
        "cells": cut.cells,
        "empty": cut.empty,
        "undo_depth": undo_depth,
    }))
}

const GET_PARAMS: &[ParamSchema] = &[
    param("tileset", "string|integer", true, "The tileset's name or index."),
    param(
        "tile",
        "integer",
        false,
        "A local tile id; absent lists every tile that has data.",
    ),
];

const EDIT_PARAMS: &[ParamSchema] = &[
    param("tileset", "string|integer", true, "The tileset's name or index."),
    param("tile", "integer", true, "The local tile id."),
    param(
        "op",
        "string",
        true,
        "class, collision, shape, property, property_remove, animation, animation_grid, alternatives, scene or clear.",
    ),
    param(
        "value",
        "any",
        false,
        "class: a string; collision: empty, solid or one_way; shape: [[[x, y], ...], ...] in tile pixels \
         (an empty list clears); property: a boolean, number, string, {color}, {file} or {object}; \
         animation: [{tile, duration_ms}]; alternatives: flip tokens [x, y, d, xy, xd, yd, xyd]; \
         scene: relative prefab/scene path string or null to clear.",
    ),
    param(
        "kind",
        "string",
        false,
        "shape: collision, navigation or occlusion.",
    ),
    param(
        "key",
        "string",
        false,
        "property, property_remove: the property's name.",
    ),
    param(
        "count",
        "integer",
        false,
        "animation_grid: frames (0 clears the animation).",
    ),
    param(
        "duration_ms",
        "integer",
        false,
        "animation_grid: the duration of every frame.",
    ),
    param(
        "columns",
        "integer",
        false,
        "animation_grid: atlas cells per frame row (default: every frame in one row).",
    ),
];

const FROM_IMAGE_PARAMS: &[ParamSchema] = &[
    param("image", "string", true, "The image file, project-relative."),
    param(
        "tile_size",
        "array",
        false,
        "[width, height] of a cell in pixels (default the map's cell size).",
    ),
    param(
        "margin",
        "integer",
        false,
        "Pixels before the first cell (default: guessed from transparent gutters).",
    ),
    param(
        "spacing",
        "integer",
        false,
        "Pixels between cells (default: guessed from transparent gutters).",
    ),
    param(
        "alpha_threshold",
        "integer",
        false,
        "A cell is non-empty when a pixel's alpha is above this, 0..=255 (default 0).",
    ),
    param(
        "trim",
        "boolean",
        false,
        "End the tileset after its last non-empty cell.",
    ),
    param(
        "name",
        "string",
        false,
        "The tileset's name (default: the image's file stem).",
    ),
    param(
        "replace",
        "string|integer",
        false,
        "Replace this tileset (name or index) instead of adding one.",
    ),
    param(
        "preview",
        "boolean",
        false,
        "Report the cut without editing the map.",
    ),
];

/// The tileset editing agent methods.
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.tileset_tile_get",
                tool: "tileset_tile_get",
                description: "Reads the per-tile data of a tileset of the 2D mode map: class, collision kind, \
                    collision, navigation and occlusion polygons, custom properties, animation frames, \
                    alternative tiles (with their GIDs) and scene/prefab path. Errors in data.mode2d_error: \
                    mode2d_bad_params, mode2d_no_map.",
                params: GET_PARAMS,
                result: "{ tileset, tile_count, columns, margin, spacing, tiles: [{ tileset, tile, gid, rect, class, \
                    collision, shapes: { collision, navigation, occlusion }, properties, animation, alternatives, \
                    scene }] }",
                mutating: false,
                permission: Permission::Read,
            },
            tile_get as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tileset_tile_edit",
                tool: "tileset_tile_edit",
                description: "Edits one field of one tile of a tileset of the 2D mode map, as one undo entry: class, \
                    collision kind, a shape (collision, navigation or occlusion polygons), a custom property, \
                    the animation (a frame list or a grid of count frames across columns cells), the \
                    alternative tiles, the scene/prefab path, or clear. Saved with editor.tilemap_save. Errors in \
                    data.mode2d_error: mode2d_bad_params, mode2d_no_map.",
                params: EDIT_PARAMS,
                result: "{ done, tile, undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            tile_edit as Handler,
        ),
        (
            MethodSchema {
                name: "editor.tileset_from_image",
                tool: "tileset_from_image",
                description: "Cuts an image into a tileset of the 2D mode map: finds the cells with visible pixels, \
                    guesses the margin and spacing from transparent gutters unless given, and adds the tileset \
                    (or replaces one) as one undo entry; preview reports the cut without editing. Errors in \
                    data.mode2d_error: mode2d_bad_params, mode2d_no_map, mode2d_load_failed.",
                params: FROM_IMAGE_PARAMS,
                result: "{ done, tileset: { name, image, tile_size, columns, tile_count }, margin, spacing, cells, empty, \
                    undo_depth }",
                mutating: true,
                permission: Permission::EditScene,
            },
            from_image as Handler,
        ),
    ]
}

#[cfg(test)]
#[path = "tileset_edit_tests.rs"]
mod tests;
