// SPDX-License-Identifier: MPL-2.0
//! The `[game2d]` table of `Regia.toml` (`docs/specs/86-2d-toolkit.md` § 15.1,
//! `docs/formats/regia-toml-game2d.md`): a project is a 2D project when the table is present.
//!
//! [`Game2dConfig`] holds every key. Keys whose default derives from another key (`pixel_art`,
//! `filter`, `snap_sprites`, `grid`, `gravity`, `audio_range`) are stored as written (`None` when
//! absent) and resolved by accessors, so a later change of `virtual_resolution` or
//! `pixels_per_unit` moves the derived values with it. Unknown keys are ignored; a key of the wrong
//! type or out of range logs `game2d_settings_invalid` with the key and keeps that key's default.
//!
//! [`crate::Sprite2dPlugin`] reads the table once at build time ([`read_project_game2d`]) into the
//! resource and seeds [`crate::View2d`] from it ([`Game2dConfig::seed_view`]); code may replace the
//! resource afterwards (the table is only the start value).

use std::path::{Path, PathBuf};

use regia_app::prelude::*;
use serde::Serialize;

use crate::camera::PixelPerfect;
use crate::sprite::View2d;

/// The log and error code of a `[game2d]` key with the wrong type or an out-of-range value.
pub const SETTINGS_INVALID: &str = "game2d_settings_invalid";

/// The key names of the `[game2d]` table, in the order the format document lists them.
pub const GAME2D_KEYS: [&str; 15] = [
    "virtual_resolution",
    "pixels_per_unit",
    "pixel_art",
    "filter",
    "scale_mode",
    "smooth_scroll",
    "snap_sprites",
    "clear_color",
    "sort_layers",
    "grid",
    "gravity",
    "audio_range",
    "lighting",
    "light_bands",
    "ui_resolution",
];

/// The default grid step in world units when neither `grid` nor an active tile map gives one.
pub const DEFAULT_GRID: [f32; 2] = [16.0, 16.0];

/// Standard gravity in m/s², scaled by `pixels_per_unit` for the default `gravity`.
pub const STANDARD_GRAVITY: f32 = 9.81;

/// Default texture filter of sprites and tiles (`filter`, spec 86 § 19.3).
#[derive(Reflect, Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Filter2d {
    /// Nearest-neighbor sampling: crisp pixel art.
    #[default]
    Nearest,
    /// Bilinear sampling.
    Linear,
}

impl Filter2d {
    /// The key's text value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nearest => "nearest",
            Self::Linear => "linear",
        }
    }
}

impl From<crate::sprite::SpriteFilterMode> for Filter2d {
    fn from(mode: crate::sprite::SpriteFilterMode) -> Self {
        match mode {
            crate::sprite::SpriteFilterMode::Nearest => Self::Nearest,
            crate::sprite::SpriteFilterMode::Linear => Self::Linear,
        }
    }
}

/// How the virtual target is scaled to the window (`scale_mode`, spec 86 § 19.1).
#[derive(Reflect, Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ScaleMode2d {
    /// The largest whole scale that fits, the rest letterboxed.
    #[default]
    Integer,
    /// Fill the limiting axis (uneven pixels accepted).
    Fractional,
}

impl ScaleMode2d {
    /// The key's text value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Integer => "integer",
            Self::Fractional => "fractional",
        }
    }
}

/// Where UI draws in a pixel-perfect project (`ui_resolution`, spec 86 § 19.1).
#[derive(Reflect, Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UiResolution2d {
    /// At window resolution (crisp text at any scale).
    #[default]
    Window,
    /// Into the virtual target, for an all-pixel look.
    Virtual,
}

impl UiResolution2d {
    /// The key's text value.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Window => "window",
            Self::Virtual => "virtual",
        }
    }
}

/// Where the current [`Game2dConfig`] came from (`game2d.get`'s `source`).
#[derive(Reflect, Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Game2dSource {
    /// No `[game2d]` table was found: every key is its default.
    #[default]
    Default,
    /// Read from the project's `Regia.toml`.
    RegiaToml,
    /// Set by game code (or a tool) after start.
    Code,
}

impl Game2dSource {
    /// The protocol text (`"default"`, `"regia_toml"`, `"code"`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::RegiaToml => "regia_toml",
            Self::Code => "code",
        }
    }
}

/// The `[game2d]` table (spec 86 § 15.1). Fields with a derived default are `None` when the key is
/// absent; read the effective value through the accessor of the same name.
#[derive(Resource, Reflect, Debug, Clone, PartialEq)]
#[reflect(Resource, Default, Debug)]
pub struct Game2dConfig {
    /// Whether the project has a `[game2d]` table (a 2D project). The default config has none.
    pub present: bool,
    /// Where this value came from.
    pub source: Game2dSource,
    /// The pixel-perfect target size in pixels (`None`: draw at window resolution).
    pub virtual_resolution: Option<[u32; 2]>,
    /// Source pixels per world unit (> 0).
    pub pixels_per_unit: f32,
    /// `pixel_art` as written; see [`Self::pixel_art`].
    pub pixel_art: Option<bool>,
    /// `filter` as written; see [`Self::filter`].
    pub filter: Option<Filter2d>,
    /// Integer or fractional scaling of the virtual target.
    pub scale_mode: ScaleMode2d,
    /// Sub-pixel camera offset at blit time.
    pub smooth_scroll: bool,
    /// `snap_sprites` as written; see [`Self::snap_sprites`].
    pub snap_sprites: Option<bool>,
    /// Clear color of the 2D target (sRGB-encoded RGBA).
    pub clear_color: [f32; 4],
    /// Named sort layers, back to front (never empty; names unique and non-empty).
    pub sort_layers: Vec<String>,
    /// `grid` as written; see [`Self::grid`].
    pub grid: Option<[f32; 2]>,
    /// `gravity` as written; see [`Self::gravity`].
    pub gravity: Option<[f32; 2]>,
    /// `audio_range` as written; see [`Self::audio_range`].
    pub audio_range: Option<f32>,
    /// Turns on the 2D light pass.
    pub lighting: bool,
    /// Light posterization steps (`0`: smooth).
    pub light_bands: u32,
    /// Where UI draws.
    pub ui_resolution: UiResolution2d,
}

impl Default for Game2dConfig {
    fn default() -> Self {
        Self {
            present: false,
            source: Game2dSource::Default,
            virtual_resolution: None,
            pixels_per_unit: 1.0,
            pixel_art: None,
            filter: None,
            scale_mode: ScaleMode2d::Integer,
            smooth_scroll: false,
            snap_sprites: None,
            clear_color: [0.0, 0.0, 0.0, 1.0],
            sort_layers: vec!["default".to_owned()],
            grid: None,
            gravity: None,
            audio_range: None,
            lighting: false,
            light_bands: 0,
            ui_resolution: UiResolution2d::Window,
        }
    }
}

/// A `[game2d]` key whose value was refused: the wrong type or out of range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Game2dKeyError {
    /// The key.
    pub key: String,
    /// What was wrong, and what the key takes.
    pub message: String,
}

impl std::fmt::Display for Game2dKeyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.key, self.message)
    }
}

impl std::error::Error for Game2dKeyError {}

fn key_error(key: &str, message: impl Into<String>) -> Game2dKeyError {
    Game2dKeyError {
        key: key.to_owned(),
        message: message.into(),
    }
}

/// A TOML number (integer or float) as `f32`.
fn number(value: &toml::Value) -> Option<f32> {
    match value {
        toml::Value::Integer(n) => Some(*n as f32),
        toml::Value::Float(x) => Some(*x as f32),
        _ => None,
    }
}

fn numbers<const N: usize>(value: &toml::Value) -> Option<[f32; N]> {
    let array = value.as_array()?;
    if array.len() != N {
        return None;
    }
    let mut out = [0.0; N];
    for (slot, item) in out.iter_mut().zip(array) {
        *slot = number(item).filter(|x| x.is_finite())?;
    }
    Some(out)
}

impl Game2dConfig {
    /// The table read from `table` (the `[game2d]` value): every key that parses is applied, and
    /// each refused key is returned with its default kept.
    #[must_use]
    pub fn from_table(table: &toml::Table) -> (Self, Vec<Game2dKeyError>) {
        let mut config = Self {
            present: true,
            source: Game2dSource::RegiaToml,
            ..Self::default()
        };
        let mut errors = Vec::new();
        // Keys in the documented order, so the logged order does not depend on the file's.
        for key in GAME2D_KEYS {
            if let Some(value) = table.get(key)
                && let Err(error) = config.set_key(key, value)
            {
                errors.push(error);
            }
        }
        (config, errors)
    }

    /// The `[game2d]` table of a manifest's text: `Ok(None)` when the manifest has no such table.
    ///
    /// # Errors
    ///
    /// When the text is not TOML, or `game2d` is not a table.
    pub fn from_manifest(text: &str) -> Result<Option<(Self, Vec<Game2dKeyError>)>, String> {
        let root: toml::Table = toml::from_str(text).map_err(|e| e.to_string())?;
        match root.get("game2d") {
            None => Ok(None),
            Some(toml::Value::Table(table)) => Ok(Some(Self::from_table(table))),
            Some(_) => Err("`game2d` must be a table".to_owned()),
        }
    }

    /// Sets one key from a TOML value. `Ok(false)` for a key this table does not have (ignored).
    ///
    /// # Errors
    ///
    /// The wrong type, or a value out of range: a zero `virtual_resolution` axis, a
    /// `pixels_per_unit` or `audio_range` ≤ 0, a `grid` axis ≤ 0, an empty or duplicate sort layer
    /// name, an unknown `filter` / `scale_mode` / `ui_resolution` word. The config is unchanged.
    pub fn set_key(&mut self, key: &str, value: &toml::Value) -> Result<bool, Game2dKeyError> {
        let bool_of = |value: &toml::Value| {
            value
                .as_bool()
                .ok_or_else(|| key_error(key, "must be true or false"))
        };
        match key {
            "virtual_resolution" => {
                let array = value.as_array().filter(|a| a.len() == 2);
                let parsed = array.and_then(|a| {
                    let w = u32::try_from(a[0].as_integer()?).ok()?;
                    let h = u32::try_from(a[1].as_integer()?).ok()?;
                    Some([w, h])
                });
                let size = parsed.ok_or_else(|| key_error(key, "must be [width, height] in whole pixels"))?;
                if size[0] == 0 || size[1] == 0 {
                    return Err(key_error(key, "width and height must be at least 1"));
                }
                self.virtual_resolution = Some(size);
            }
            "pixels_per_unit" => {
                let ppu = number(value).ok_or_else(|| key_error(key, "must be a number"))?;
                if !(ppu.is_finite() && ppu > 0.0) {
                    return Err(key_error(key, "must be greater than 0"));
                }
                self.pixels_per_unit = ppu;
            }
            "pixel_art" => self.pixel_art = Some(bool_of(value)?),
            "filter" => {
                self.filter = Some(match value.as_str() {
                    Some("nearest") => Filter2d::Nearest,
                    Some("linear") => Filter2d::Linear,
                    _ => return Err(key_error(key, "must be \"nearest\" or \"linear\"")),
                });
            }
            "scale_mode" => {
                self.scale_mode = match value.as_str() {
                    Some("integer") => ScaleMode2d::Integer,
                    Some("fractional") => ScaleMode2d::Fractional,
                    _ => return Err(key_error(key, "must be \"integer\" or \"fractional\"")),
                };
            }
            "smooth_scroll" => self.smooth_scroll = bool_of(value)?,
            "snap_sprites" => self.snap_sprites = Some(bool_of(value)?),
            "clear_color" => {
                let color =
                    numbers::<4>(value).ok_or_else(|| key_error(key, "must be [r, g, b, a] numbers"))?;
                self.clear_color = color;
            }
            "sort_layers" => {
                let array = value
                    .as_array()
                    .ok_or_else(|| key_error(key, "must be an array of names"))?;
                let mut names = Vec::with_capacity(array.len());
                for item in array {
                    let name = item
                        .as_str()
                        .ok_or_else(|| key_error(key, "every layer name must be a string"))?;
                    if name.trim().is_empty() {
                        return Err(key_error(key, "a layer name must not be empty"));
                    }
                    if names.iter().any(|n: &String| n == name) {
                        return Err(key_error(key, format!("layer {name:?} is listed twice")));
                    }
                    names.push(name.to_owned());
                }
                if names.is_empty() {
                    return Err(key_error(key, "must name at least one layer"));
                }
                self.sort_layers = names;
            }
            "grid" => {
                let grid = numbers::<2>(value).ok_or_else(|| key_error(key, "must be [x, y] numbers"))?;
                if grid[0] <= 0.0 || grid[1] <= 0.0 {
                    return Err(key_error(key, "both steps must be greater than 0"));
                }
                self.grid = Some(grid);
            }
            "gravity" => {
                self.gravity =
                    Some(numbers::<2>(value).ok_or_else(|| key_error(key, "must be [x, y] numbers"))?);
            }
            "audio_range" => {
                let range = number(value).ok_or_else(|| key_error(key, "must be a number"))?;
                if !(range.is_finite() && range > 0.0) {
                    return Err(key_error(key, "must be greater than 0"));
                }
                self.audio_range = Some(range);
            }
            "lighting" => self.lighting = bool_of(value)?,
            "light_bands" => {
                let bands = value
                    .as_integer()
                    .and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| key_error(key, "must be a whole number ≥ 0"))?;
                self.light_bands = bands;
            }
            "ui_resolution" => {
                self.ui_resolution = match value.as_str() {
                    Some("window") => UiResolution2d::Window,
                    Some("virtual") => UiResolution2d::Virtual,
                    _ => return Err(key_error(key, "must be \"window\" or \"virtual\"")),
                };
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The value `key` would be written with, the inverse of [`Self::set_key`]: `None` for a key
    /// with a derived default that is not set (absent from the table), or a key this table does
    /// not have.
    #[must_use]
    pub fn key_value(&self, key: &str) -> Option<toml::Value> {
        use toml::Value as V;
        // Through the shortest `f32` decimal, so 0.1 writes as `0.1` rather than the widened
        // `0.10000000149011612`.
        let float = |x: f32| V::Float(x.to_string().parse().unwrap_or(f64::from(x)));
        let floats = |xs: &[f32]| V::Array(xs.iter().map(|x| float(*x)).collect());
        Some(match key {
            "virtual_resolution" => {
                let [w, h] = self.virtual_resolution?;
                V::Array(vec![V::Integer(i64::from(w)), V::Integer(i64::from(h))])
            }
            "pixels_per_unit" => float(self.pixels_per_unit),
            "pixel_art" => V::Boolean(self.pixel_art?),
            "filter" => V::String(self.filter?.as_str().to_owned()),
            "scale_mode" => V::String(self.scale_mode.as_str().to_owned()),
            "smooth_scroll" => V::Boolean(self.smooth_scroll),
            "snap_sprites" => V::Boolean(self.snap_sprites?),
            "clear_color" => floats(&self.clear_color),
            "sort_layers" => V::Array(
                self.sort_layers
                    .iter()
                    .map(|name| V::String(name.clone()))
                    .collect(),
            ),
            "grid" => floats(&self.grid?),
            "gravity" => floats(&self.gravity?),
            "audio_range" => float(self.audio_range?),
            "lighting" => V::Boolean(self.lighting),
            "light_bands" => V::Integer(i64::from(self.light_bands)),
            "ui_resolution" => V::String(self.ui_resolution.as_str().to_owned()),
            _ => return None,
        })
    }

    /// `pixel_art`: as written, else `true` when `virtual_resolution` is set.
    #[must_use]
    pub fn pixel_art(&self) -> bool {
        self.pixel_art.unwrap_or(self.virtual_resolution.is_some())
    }

    /// `filter`: as written, else nearest for pixel art and linear otherwise.
    #[must_use]
    pub fn filter(&self) -> Filter2d {
        self.filter.unwrap_or(if self.pixel_art() {
            Filter2d::Nearest
        } else {
            Filter2d::Linear
        })
    }

    /// `snap_sprites`: as written, else [`Self::pixel_art`].
    #[must_use]
    pub fn snap_sprites(&self) -> bool {
        self.snap_sprites.unwrap_or_else(|| self.pixel_art())
    }

    /// `smooth_scroll`.
    #[must_use]
    pub fn smooth_scroll(&self) -> bool {
        self.smooth_scroll
    }

    /// `scale_mode`.
    #[must_use]
    pub fn scale_mode(&self) -> ScaleMode2d {
        self.scale_mode
    }

    /// `sort_layers`, back to front.
    #[must_use]
    pub fn sort_layers(&self) -> &[String] {
        &self.sort_layers
    }

    /// `pixels_per_unit`, never below `f32::MIN_POSITIVE` (a hand-built config may hold 0).
    #[must_use]
    pub fn pixels_per_unit(&self) -> f32 {
        if self.pixels_per_unit.is_finite() && self.pixels_per_unit > 0.0 {
            self.pixels_per_unit
        } else {
            f32::MIN_POSITIVE
        }
    }

    /// `grid`: as written, else `active_tile_size` (the active tile map's tile size), else
    /// [`DEFAULT_GRID`].
    #[must_use]
    pub fn grid(&self, active_tile_size: Option<[f32; 2]>) -> [f32; 2] {
        self.grid.or(active_tile_size).unwrap_or(DEFAULT_GRID)
    }

    /// `gravity` in world units per s²: as written, else `[0, −9.81 × pixels_per_unit]`.
    #[must_use]
    pub fn gravity(&self) -> [f32; 2] {
        self.gravity
            .unwrap_or([0.0, -STANDARD_GRAVITY * self.pixels_per_unit()])
    }

    /// Half the view's width in world units for an output `view_width_px` pixels wide: half the
    /// virtual width over `pixels_per_unit` when `virtual_resolution` is set (the argument is then
    /// unused), else half of `view_width_px` over `pixels_per_unit`.
    #[must_use]
    pub fn view_half_width(&self, view_width_px: f32) -> f32 {
        let width = self.virtual_resolution.map_or(view_width_px, |[w, _]| w as f32);
        (width.max(1.0) * 0.5) / self.pixels_per_unit()
    }

    /// `audio_range` in world units: as written, else [`Self::view_half_width`] (half the virtual
    /// width in world units; without a virtual resolution, half of `view_width_px`).
    #[must_use]
    pub fn audio_range(&self, view_width_px: f32) -> f32 {
        self.audio_range
            .unwrap_or_else(|| self.view_half_width(view_width_px))
    }

    /// `lighting`.
    #[must_use]
    pub fn lighting(&self) -> bool {
        self.lighting
    }

    /// `light_bands` (`0`: smooth).
    #[must_use]
    pub fn light_bands(&self) -> u32 {
        self.light_bands
    }

    /// `ui_resolution`.
    #[must_use]
    pub fn ui_resolution(&self) -> UiResolution2d {
        self.ui_resolution
    }

    /// The pixel-perfect mode of `virtual_resolution` (`None` without one).
    #[must_use]
    pub fn pixel_perfect(&self) -> Option<PixelPerfect> {
        self.virtual_resolution.map(|[w, h]| PixelPerfect::new(w, h))
    }

    /// Seeds the 2D view from a present table: the pixel-perfect target, the camera's
    /// whole-pixel snap (on for pixel art unless `smooth_scroll`), the clear color and the camera
    /// zoom (`pixels_per_unit`). A config without a table leaves `view` untouched.
    pub fn seed_view(&self, view: &mut View2d) {
        if !self.present {
            return;
        }
        view.pixel_perfect = self.pixel_perfect();
        view.snap = self.pixel_art() && !self.smooth_scroll;
        view.clear = Some(self.clear_color);
        view.camera.pixels_per_unit = self.pixels_per_unit();
    }

    /// Every key with its effective value (derived defaults resolved) for the agent protocol and
    /// the editor. `active_tile_size` and `view_width_px` feed [`Self::grid`] and
    /// [`Self::audio_range`].
    #[must_use]
    pub fn resolved(&self, active_tile_size: Option<[f32; 2]>, view_width_px: f32) -> Game2dResolved {
        Game2dResolved {
            virtual_resolution: self.virtual_resolution,
            pixels_per_unit: self.pixels_per_unit(),
            pixel_art: self.pixel_art(),
            filter: self.filter(),
            scale_mode: self.scale_mode,
            smooth_scroll: self.smooth_scroll,
            snap_sprites: self.snap_sprites(),
            clear_color: self.clear_color,
            sort_layers: self.sort_layers.clone(),
            grid: self.grid(active_tile_size),
            gravity: self.gravity(),
            audio_range: self.audio_range(view_width_px),
            lighting: self.lighting,
            light_bands: self.light_bands,
            ui_resolution: self.ui_resolution,
        }
    }
}

/// Every `[game2d]` key with its effective value ([`Game2dConfig::resolved`]); serializes with
/// the table's key names.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Game2dResolved {
    /// `virtual_resolution` (`None`: window resolution).
    pub virtual_resolution: Option<[u32; 2]>,
    /// `pixels_per_unit`.
    pub pixels_per_unit: f32,
    /// `pixel_art`.
    pub pixel_art: bool,
    /// `filter`.
    pub filter: Filter2d,
    /// `scale_mode`.
    pub scale_mode: ScaleMode2d,
    /// `smooth_scroll`.
    pub smooth_scroll: bool,
    /// `snap_sprites`.
    pub snap_sprites: bool,
    /// `clear_color`.
    pub clear_color: [f32; 4],
    /// `sort_layers`.
    pub sort_layers: Vec<String>,
    /// `grid`.
    pub grid: [f32; 2],
    /// `gravity`.
    pub gravity: [f32; 2],
    /// `audio_range`.
    pub audio_range: f32,
    /// `lighting`.
    pub lighting: bool,
    /// `light_bands`.
    pub light_bands: u32,
    /// `ui_resolution`.
    pub ui_resolution: UiResolution2d,
}

/// Where [`crate::Sprite2dPlugin`] reads the table from, when inserted before the plugin is added
/// (tools and tests). Without it the project root is `$REGIA_PROJECT`, else the nearest
/// `Regia.toml` above the working directory or the executable.
#[derive(Resource, Debug, Clone, PartialEq, Eq)]
pub struct Game2dProjectRoot(pub PathBuf);

/// The view width, in output pixels, that a project without a virtual resolution measures its
/// view in when there is no window to ask (headless runs and tools).
pub const DEFAULT_VIEW_WIDTH_PX: f32 = 1280.0;

/// The tile size of the active tile map, in its pixels: the first visible [`TileMap`](crate::TileMap)
/// (lowest entity) whose map is loaded in [`SpriteAssets`](crate::sprite::SpriteAssets). It is
/// what an unset `grid` resolves to ([`Game2dConfig::grid`]); `None` when no map is loaded.
pub fn active_tile_size(world: &mut World) -> Option<[f32; 2]> {
    let mut query = world.query::<(Entity, &crate::TileMap)>();
    let mut maps: Vec<(Entity, String)> = query
        .iter(world)
        .filter(|(_, map)| map.visible)
        .map(|(entity, map)| (entity, map.map.clone()))
        .collect();
    maps.sort_by_key(|(entity, _)| *entity);
    let assets = world.get_resource::<crate::sprite::SpriteAssets>()?;
    maps.iter().find_map(|(_, path)| {
        assets
            .tilemap(path)
            .map(|loaded| [loaded.map.tile_width as f32, loaded.map.tile_height as f32])
    })
}

/// Reads the `[game2d]` table of the project at `root`. A missing manifest or table gives the
/// default config; a manifest that does not parse, or a `game2d` that is not a table, logs
/// `game2d_settings_invalid` and gives the default; each refused key logs
/// `game2d_settings_invalid` with the key and keeps that key's default.
#[must_use]
pub fn read_project_game2d(root: &Path) -> Game2dConfig {
    let Some(path) = regia_core::brand::project_manifest(root) else {
        return Game2dConfig::default();
    };
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) => {
            tracing::warn!(target: "regia_2d", code = SETTINGS_INVALID, path = %path.display(), "cannot read the manifest: {e}");
            return Game2dConfig::default();
        }
    };
    match Game2dConfig::from_manifest(&text) {
        Ok(None) => Game2dConfig::default(),
        Ok(Some((config, errors))) => {
            for error in errors {
                tracing::warn!(
                    target: "regia_2d",
                    code = SETTINGS_INVALID,
                    key = %error.key,
                    "[game2d] {}: {}; the default is kept",
                    error.key,
                    error.message
                );
            }
            config
        }
        Err(e) => {
            tracing::warn!(target: "regia_2d", code = SETTINGS_INVALID, path = %path.display(), "[game2d] not read: {e}");
            Game2dConfig::default()
        }
    }
}

/// `Update`: marks the config as set by code when something replaced it after start (the
/// `game2d.get` `source`).
pub(crate) fn mark_code_source(mut config: ResMut<Game2dConfig>, mut seen: Local<bool>) {
    if !*seen {
        // The insertion at build time counts as a change on the first run.
        *seen = true;
        return;
    }
    if config.is_changed() && config.source != Game2dSource::Code {
        config.bypass_change_detection().source = Game2dSource::Code;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> (Game2dConfig, Vec<Game2dKeyError>) {
        Game2dConfig::from_manifest(text)
            .expect("manifest parses")
            .expect("has a [game2d] table")
    }

    #[test]
    fn game2d_derived_defaults_follow_virtual_resolution_and_ppu() {
        let (pixel, errors) = parse("[game2d]\nvirtual_resolution = [480, 270]\npixels_per_unit = 16\n");
        assert!(errors.is_empty(), "{errors:?}");
        assert!(pixel.pixel_art());
        assert_eq!(pixel.filter(), Filter2d::Nearest);
        assert!(pixel.snap_sprites());
        assert_eq!(pixel.gravity(), [0.0, -9.81 * 16.0]);
        assert_eq!(
            pixel.audio_range(1920.0),
            240.0 / 16.0,
            "half the virtual width in world units"
        );
        assert_eq!(pixel.grid(None), DEFAULT_GRID);
        assert_eq!(
            pixel.grid(Some([8.0, 8.0])),
            [8.0, 8.0],
            "the active tile map's tile size"
        );

        let (smooth, _) = parse("[game2d]\n");
        assert!(smooth.present);
        assert!(!smooth.pixel_art());
        assert_eq!(smooth.filter(), Filter2d::Linear);
        assert!(!smooth.snap_sprites());
        assert_eq!(smooth.gravity(), [0.0, -9.81]);
        assert_eq!(smooth.scale_mode(), ScaleMode2d::Integer);
        assert!(!smooth.smooth_scroll());
        assert_eq!(smooth.clear_color, [0.0, 0.0, 0.0, 1.0]);
        assert_eq!(smooth.sort_layers(), ["default".to_owned()]);
        assert!(!smooth.lighting());
        assert_eq!(smooth.light_bands(), 0);
        assert_eq!(smooth.ui_resolution(), UiResolution2d::Window);
        assert_eq!(smooth.pixels_per_unit(), 1.0);
        assert_eq!(
            smooth.audio_range(1280.0),
            640.0,
            "half the window width without a virtual size"
        );

        let (explicit, _) = parse(
            "[game2d]\nvirtual_resolution = [320, 180]\npixel_art = false\nsnap_sprites = true\n\
             grid = [32, 32]\ngravity = [0.0, -980.0]\naudio_range = 640.0\nfilter = \"nearest\"\n",
        );
        assert!(
            !explicit.pixel_art(),
            "an explicit pixel_art wins over the derived one"
        );
        assert!(explicit.snap_sprites());
        assert_eq!(explicit.filter(), Filter2d::Nearest);
        assert_eq!(explicit.grid(Some([8.0, 8.0])), [32.0, 32.0]);
        assert_eq!(explicit.gravity(), [0.0, -980.0]);
        assert_eq!(explicit.audio_range(1920.0), 640.0);
    }

    #[test]
    fn game2d_every_key_parses_and_unknown_keys_are_ignored() {
        let (config, errors) = parse(
            "[game2d]\nvirtual_resolution = [480, 270]\npixels_per_unit = 16\npixel_art = true\n\
             filter = \"linear\"\nscale_mode = \"fractional\"\nsmooth_scroll = true\nsnap_sprites = false\n\
             clear_color = [0.08, 0.08, 0.10, 1.0]\nsort_layers = [\"bg\", \"world\", \"fx\"]\n\
             grid = [16, 8]\ngravity = [0.0, -980.0]\naudio_range = 640.0\nlighting = true\n\
             light_bands = 4\nui_resolution = \"virtual\"\nfuture_key = 3\n",
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(config.virtual_resolution, Some([480, 270]));
        assert_eq!(config.filter(), Filter2d::Linear);
        assert_eq!(config.scale_mode(), ScaleMode2d::Fractional);
        assert!(config.smooth_scroll());
        assert!(!config.snap_sprites());
        assert_eq!(config.clear_color, [0.08, 0.08, 0.10, 1.0]);
        assert_eq!(config.sort_layers(), ["bg", "world", "fx"]);
        assert_eq!(config.grid(None), [16.0, 8.0]);
        assert!(config.lighting());
        assert_eq!(config.light_bands(), 4);
        assert_eq!(config.ui_resolution(), UiResolution2d::Virtual);
    }

    /// A project file is user data: any text gives a config or an error, and every value read can
    /// be written back.
    #[test]
    fn game2d_mutated_manifests_never_panic() {
        let bytes = b"[game2d]\nvirtual_resolution = [480, 270]\npixels_per_unit = 16\npixel_art = true\n\
            filter = \"linear\"\nscale_mode = \"fractional\"\nsmooth_scroll = true\nsnap_sprites = false\n\
            clear_color = [0.08, 0.08, 0.10, 1.0]\nsort_layers = [\"bg\", \"world\", \"fx\"]\n\
            grid = [16, 8]\ngravity = [0.0, -980.0]\naudio_range = 640.0\nlighting = true\n\
            light_bands = 4\nui_resolution = \"virtual\"\n";
        let read = |text: &str| {
            if let Ok(Some((config, _))) = Game2dConfig::from_manifest(text) {
                for key in [
                    "virtual_resolution",
                    "pixels_per_unit",
                    "sort_layers",
                    "grid",
                    "gravity",
                ] {
                    let _ = config.key_value(key);
                }
                let _ = (
                    config.grid(None),
                    config.gravity(),
                    config.view_half_width(1920.0),
                );
                let _ = config.audio_range(1920.0);
            }
        };
        for cut in 0..bytes.len() {
            if let Ok(text) = std::str::from_utf8(&bytes[..cut]) {
                read(text);
            }
        }
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        for _ in 0..2000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut copy = bytes.to_vec();
            let at = (state % copy.len() as u64) as usize;
            let pool = b"[]{}\"=,.-+0129einaf \n";
            copy[at] = pool[(state >> 32) as usize % pool.len()];
            if let Ok(text) = std::str::from_utf8(&copy) {
                read(text);
            }
        }
    }

    #[test]
    fn game2d_a_bad_key_keeps_its_default_and_the_rest_apply() {
        let (config, errors) = parse(
            "[game2d]\npixels_per_unit = \"sixteen\"\nvirtual_resolution = [0, 270]\n\
             sort_layers = [\"a\", \"a\"]\nlighting = true\n",
        );
        let keys: Vec<&str> = errors.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["virtual_resolution", "pixels_per_unit", "sort_layers"]);
        assert_eq!(config.pixels_per_unit(), 1.0);
        assert_eq!(config.virtual_resolution, None);
        assert_eq!(config.sort_layers(), ["default".to_owned()]);
        assert!(config.lighting());
    }

    #[test]
    fn no_table_is_none_and_seeds_nothing() {
        assert!(
            Game2dConfig::from_manifest("[project]\nname = 'x'\n")
                .expect("parses")
                .is_none()
        );
        let mut view = View2d::default();
        Game2dConfig::default().seed_view(&mut view);
        assert_eq!(view, View2d::default());
    }

    #[test]
    fn key_value_is_the_inverse_of_set_key() {
        let (full, errors) = parse(
            "[game2d]\nvirtual_resolution = [480, 270]\npixels_per_unit = 16\npixel_art = true\n\
             filter = \"linear\"\nscale_mode = \"fractional\"\nsmooth_scroll = true\n\
             snap_sprites = false\nclear_color = [0.25, 0.5, 0.75, 1.0]\nsort_layers = [\"bg\", \"fx\"]\n\
             grid = [8, 4]\ngravity = [0, -100]\naudio_range = 12.5\nlighting = true\nlight_bands = 4\n\
             ui_resolution = \"virtual\"\n",
        );
        assert!(errors.is_empty(), "{errors:?}");
        let mut copy = Game2dConfig {
            present: true,
            source: Game2dSource::RegiaToml,
            ..Game2dConfig::default()
        };
        for key in GAME2D_KEYS {
            let value = full.key_value(key).expect("every key is set");
            assert_eq!(copy.set_key(key, &value), Ok(true), "{key}");
        }
        assert_eq!(copy, full);
        assert_eq!(
            Game2dConfig::default().key_value("grid"),
            None,
            "a derived default is not written"
        );
        assert_eq!(Game2dConfig::default().key_value("nope"), None);
    }
}
