// SPDX-License-Identifier: MPL-2.0
//! The adaptive viewport grid (VPD-01, ADR-13190).
//!
//! The grid is built from the translation snap step `s` and a major interval `N`: level `k` has
//! cells of `s·N^k`, so every line lies on a snap position at every zoom. The finest level drawn
//! is the first whose cell is at least [`FADE_GONE_PX`] pixels wide where the plane is closest to
//! the eye; [`LEVELS`] levels are drawn from there. Each pixel of a line gets an opacity from the
//! on-screen size of its cell at that pixel's depth (a level fades out as it shrinks toward
//! [`FADE_GONE_PX`]) and from its distance to the edge of the level's extent. The picture stamp
//! turns the opacity into an ordered-dither coverage, so every painted pixel keeps the exact
//! theme color the viewport measurement looks for; the egui shape path multiplies the color's
//! alpha instead.
//!
//! The perspective pane's grid lies on the [`GridPlane`] of [`GridDisplay`] through the world
//! origin; the orthographic panes keep the plane facing them, through the camera target.
//! [`GridDisplay`] is view state: it is not on the undo stack. The editor layout (version 5)
//! saves the plane and the major interval.

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::{Vec2, Vec3};
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::theme::OverlayTokens;
use crate::views::{ViewCamera, ViewKind};

/// On-screen cell size, pixels, at which a level is fully faded out.
pub const FADE_GONE_PX: f32 = 4.0;
/// On-screen cell size, pixels, from which a level is drawn at full strength.
pub const FADE_FULL_PX: f32 = 12.0;
/// Grid levels drawn at once: the finest visible one and the coarser ones above it.
pub const LEVELS: usize = 3;
/// Lines drawn on each side of a level's centre, per axis.
pub const LINES: i32 = 20;
/// Smallest major interval, cells.
pub const MAJOR_EVERY_MIN: u32 = 2;
/// Largest major interval, cells.
pub const MAJOR_EVERY_MAX: u32 = 64;
/// Fraction of a level's half extent after which its lines start fading toward the edge.
const EDGE_FADE_START: f32 = 0.7;

/// The plane the perspective grid lies on, through the world origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum GridPlane {
    /// The ground plane (normal +Y).
    #[default]
    Xz,
    /// The front plane (normal +Z).
    Xy,
    /// The side plane (normal +X).
    Yz,
}

impl GridPlane {
    /// Every plane, in menu order.
    pub const ALL: [Self; 3] = [Self::Xz, Self::Xy, Self::Yz];

    /// The protocol name: `xz`, `xy` or `yz`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Xz => "xz",
            Self::Xy => "xy",
            Self::Yz => "yz",
        }
    }

    /// Parses a protocol name (case-insensitive).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|plane| plane.name().eq_ignore_ascii_case(name.trim()))
    }

    /// The two in-plane axes `(u, v)`.
    #[must_use]
    pub const fn axes(self) -> (Vec3, Vec3) {
        match self {
            Self::Xz => (Vec3::X, Vec3::Z),
            Self::Xy => (Vec3::X, Vec3::Y),
            Self::Yz => (Vec3::Z, Vec3::Y),
        }
    }

    /// The plane's unit normal.
    #[must_use]
    pub const fn normal(self) -> Vec3 {
        match self {
            Self::Xz => Vec3::Y,
            Self::Xy => Vec3::Z,
            Self::Yz => Vec3::X,
        }
    }
}

/// Grid settings of the viewport: the perspective plane and the major interval. View state, saved
/// with the editor layout (version 5) and not undoable.
#[derive(Resource, Debug, Clone, Copy, PartialEq, Eq)]
pub struct GridDisplay {
    /// The plane of the perspective pane's grid.
    pub plane: GridPlane,
    /// Cells per major cell: each level is this many times coarser than the one below
    /// ([`MAJOR_EVERY_MIN`]..=[`MAJOR_EVERY_MAX`]).
    pub major_every: u32,
}

impl Default for GridDisplay {
    fn default() -> Self {
        Self {
            plane: GridPlane::Xz,
            major_every: 10,
        }
    }
}

/// Everything the grid needs from the world: the base step and the [`GridDisplay`] settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridSpec {
    /// The finest cell, world units: the translation snap step.
    pub step: f32,
    /// Cells per major cell.
    pub major_every: u32,
    /// The perspective pane's plane.
    pub plane: GridPlane,
}

impl Default for GridSpec {
    fn default() -> Self {
        let display = GridDisplay::default();
        Self {
            step: crate::viewport::GizmoState::default().snap_distance,
            major_every: display.major_every,
            plane: display.plane,
        }
    }
}

impl GridSpec {
    /// The world's grid: the gizmo's translation snap step and the [`GridDisplay`] resource
    /// (defaults where either is missing).
    #[must_use]
    pub fn of(world: &World) -> Self {
        let display = world.get_resource::<GridDisplay>().copied().unwrap_or_default();
        let step = world
            .get_resource::<crate::viewport::GizmoState>()
            .map_or_else(|| Self::default().step, |gizmo| gizmo.snap_distance);
        Self {
            step,
            major_every: display.major_every,
            plane: display.plane,
        }
    }

    /// The base step used for drawing: the snap step, or 1 when it is not a positive number.
    #[must_use]
    pub fn base_step(&self) -> f32 {
        if self.step.is_finite() && self.step > 1e-4 {
            self.step
        } else {
            1.0
        }
    }

    /// The major interval clamped to its range.
    #[must_use]
    pub fn interval(&self) -> u32 {
        self.major_every.clamp(MAJOR_EVERY_MIN, MAJOR_EVERY_MAX)
    }
}

/// One level of the grid.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridLevel {
    /// Cell size, world units (`step · major_every^power`).
    pub cell: f32,
    /// The power of the major interval this level's cell is.
    pub power: u32,
    /// Whether the level is drawn in the major color (every level above the finest).
    pub major: bool,
    /// The level's centre in plane coordinates, snapped to the cell.
    pub center: Vec2,
    /// Half extent of the level, world units.
    pub reach: f32,
}

/// The grid of one pane: the plane frame and its levels, finest first.
#[derive(Debug, Clone, PartialEq)]
pub struct GridLayout {
    /// First in-plane axis.
    pub u: Vec3,
    /// Second in-plane axis.
    pub v: Vec3,
    /// A point of the plane (its origin for plane coordinates).
    pub base: Vec3,
    /// Levels, finest first.
    pub levels: Vec<GridLevel>,
    /// Orthographic pane: one world-per-pixel size everywhere.
    pub ortho: bool,
    /// World units per pixel at unit distance (perspective) or everywhere (orthographic).
    pub unit: f32,
    /// Cells per major cell.
    pub major_every: u32,
}

/// A grid line: world end points, color and the index of its level in [`GridLayout::levels`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridLine {
    /// Start, world space.
    pub a: Vec3,
    /// End, world space.
    pub b: Vec3,
    /// Theme color (major or minor).
    pub color: egui::Color32,
    /// Index into [`GridLayout::levels`].
    pub level: usize,
}

impl GridLayout {
    /// The grid of a pane looking through `view` with `size` pixels.
    #[must_use]
    pub fn new(view: &ViewCamera, kind: ViewKind, size: Vec2, spec: &GridSpec) -> Self {
        let step = spec.base_step();
        let major_every = spec.interval();
        let (u, v) = match kind {
            ViewKind::Perspective => spec.plane.axes(),
            ViewKind::Top | ViewKind::Bottom => (Vec3::X, Vec3::Z),
            ViewKind::Front | ViewKind::Back => (Vec3::X, Vec3::Y),
            ViewKind::Side | ViewKind::OppositeSide => (Vec3::Z, Vec3::Y),
        };
        let base = if kind == ViewKind::Perspective {
            Vec3::ZERO
        } else {
            view.target - u * view.target.dot(u) - v * view.target.dot(v)
        };
        let height = size.y.max(1.0);
        let (ortho, unit, nearest) = if view.ortho {
            (true, view.units_per_pixel(height), 1.0)
        } else {
            let normal = u.cross(v).normalize_or_zero();
            let above = (view.eye - base).dot(normal).abs();
            (
                false,
                2.0 * (view.fov_y * 0.5).tan() / height,
                above.max(view.near).max(1e-3),
            )
        };
        let mut layout = Self {
            u,
            v,
            base,
            levels: Vec::with_capacity(LEVELS),
            ortho,
            unit,
            major_every,
        };
        // The finest level still wider than the fade-out size where the plane is closest.
        let near_px = layout.pixel_size(nearest).max(f32::MIN_POSITIVE);
        let ratio = f64::from(major_every);
        let cell_of = |power: u32| (f64::from(step) * ratio.powi(power as i32)) as f32;
        let mut power = 0_u32;
        while cell_of(power) / near_px < FADE_GONE_PX && power < 24 {
            power += 1;
        }
        let target = Vec2::new((view.target - base).dot(u), (view.target - base).dot(v));
        for level in 0..LEVELS as u32 {
            let p = power + level;
            let cell = cell_of(p);
            layout.levels.push(GridLevel {
                cell,
                power: p,
                major: level > 0,
                center: (target / cell).round() * cell,
                reach: LINES as f32 * cell,
            });
        }
        layout
    }

    /// World units covered by one pixel at `distance` from the eye.
    #[must_use]
    pub fn pixel_size(&self, distance: f32) -> f32 {
        if self.ortho {
            self.unit
        } else {
            self.unit * distance.max(1e-4)
        }
    }

    /// The finest level's cell, world units.
    #[must_use]
    pub fn minor_step(&self) -> f32 {
        self.levels.first().map_or(0.0, |level| level.cell)
    }

    /// The first major level's cell, world units.
    #[must_use]
    pub fn major_step(&self) -> f32 {
        self.levels.get(1).map_or(0.0, |level| level.cell)
    }

    /// The lines of every level. A level leaves out the lines a coarser level draws.
    #[must_use]
    pub fn lines(&self, colors: &OverlayTokens) -> Vec<GridLine> {
        let mut out = Vec::new();
        let interval = i64::from(self.major_every);
        for (index, level) in self.levels.iter().enumerate() {
            let coarser_above = index + 1 < self.levels.len();
            let color = if level.major {
                colors.grid_major
            } else {
                colors.grid_minor
            };
            for (axis, other, c_axis, c_other) in [
                (self.u, self.v, level.center.x, level.center.y),
                (self.v, self.u, level.center.y, level.center.x),
            ] {
                let first = (c_axis / level.cell).round() as i64;
                for i in -LINES..=LINES {
                    let m = first + i64::from(i);
                    if coarser_above && m.rem_euclid(interval) == 0 {
                        continue;
                    }
                    let along = (m as f64 * f64::from(level.cell)) as f32;
                    let point = self.base + axis * along;
                    out.push(GridLine {
                        a: point + other * (c_other - level.reach),
                        b: point + other * (c_other + level.reach),
                        color,
                        level: index,
                    });
                }
            }
        }
        out
    }

    /// Opacity of level `level`'s line at world point `point`, `distance` from the eye: the
    /// on-screen cell size fade times the fade toward the level's edge.
    #[must_use]
    pub fn alpha(&self, level: usize, point: Vec3, distance: f32) -> f32 {
        let Some(level) = self.levels.get(level) else {
            return 0.0;
        };
        let px = level.cell / self.pixel_size(distance).max(f32::MIN_POSITIVE);
        let size = smoothstep(FADE_GONE_PX, FADE_FULL_PX, px);
        let local = Vec2::new((point - self.base).dot(self.u), (point - self.base).dot(self.v));
        let off = (local - level.center).abs().max_element();
        let edge = 1.0 - smoothstep(EDGE_FADE_START * level.reach, level.reach, off);
        size * edge
    }
}

/// The Show ▸ Grid settings submenu: the perspective grid's plane and the major interval. Writes
/// [`GridDisplay`] directly (view state, no undo step).
pub fn grid_settings_menu(ui: &mut egui::Ui, world: &mut World) {
    let mut display = world.get_resource::<GridDisplay>().copied().unwrap_or_default();
    let before = display;
    ui.menu_button(tr!("ed-grid-display-grid-settings", "Grid settings"), |ui| {
        ui.label(tr!("ed-grid-display-plane", "Plane"));
        for (plane, label) in [
            (GridPlane::Xz, tr!("ed-grid-display-plane-xz", "XZ (ground)")),
            (GridPlane::Xy, tr!("ed-grid-display-plane-xy", "XY (front)")),
            (GridPlane::Yz, tr!("ed-grid-display-plane-yz", "YZ (side)")),
        ] {
            ui.radio_value(&mut display.plane, plane, label);
        }
        ui.separator();
        ui.horizontal(|ui| {
            ui.label(tr!("ed-grid-display-major-every", "Major line every"));
            let response = ui.add(
                egui::DragValue::new(&mut display.major_every)
                    .range(MAJOR_EVERY_MIN..=MAJOR_EVERY_MAX)
                    .suffix(tr!("ed-grid-display-cells-suffix", " cells")),
            );
            crate::a11y_bridge::name_node(
                &response,
                &tr!("ed-grid-display-major-every-name", "Grid major line interval"),
            );
        });
    });
    if display != before {
        world.insert_resource(display);
    }
}

/// `editor.viewport_grid`: reads and sets the grid plane, the major interval and the world-origin
/// marker, and reports the levels a pane draws at its current camera (`book/agents/viewport-grid.md`).
/// Every parameter is checked before anything changes.
///
/// # Errors
/// `invalid_params` for an unknown `plane`, a `major_every` outside
/// [`MAJOR_EVERY_MIN`]..=[`MAJOR_EVERY_MAX`] or not an integer, a non-boolean `origin`, or an
/// unknown `view`.
pub fn viewport_grid(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let plane =
        match params.get("plane") {
            None | Some(Value::Null) => None,
            Some(value) => Some(value.as_str().and_then(GridPlane::from_name).ok_or_else(|| {
                RpcError::invalid_params(format!("`plane` must be xz, xy or yz, got {value}"))
            })?),
        };
    let major_every = match params.get("major_every") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| (MAJOR_EVERY_MIN..=MAJOR_EVERY_MAX).contains(n))
                .ok_or_else(|| {
                    let range = format!("{MAJOR_EVERY_MIN}..={MAJOR_EVERY_MAX}");
                    RpcError::invalid_params(format!(
                        "`major_every` must be an integer in {range}, got {value}"
                    ))
                })?,
        ),
    };
    let origin = match params.get("origin") {
        None | Some(Value::Null) => None,
        Some(value) => Some(
            value
                .as_bool()
                .ok_or_else(|| RpcError::invalid_params("`origin` must be a boolean"))?,
        ),
    };
    // Validates `view`, `width` and `height` before anything changes.
    let request = crate::viewport_agent::pane_request(world, params)?;
    let mut display = world.get_resource::<GridDisplay>().copied().unwrap_or_default();
    if let Some(plane) = plane {
        display.plane = plane;
    }
    if let Some(major_every) = major_every {
        display.major_every = major_every;
    }
    world.insert_resource(display);
    let explicit_target =
        params.get("pane").is_some_and(|v| !v.is_null()) || params.get("view").is_some_and(|v| !v.is_null());
    let mut layout = world
        .get_resource_or_insert_with(crate::views::ViewportLayout::default)
        .clone();
    let origin_pane = if explicit_target {
        request.pane
    } else {
        layout.active_pane()
    };
    if let Some(origin) = origin {
        layout.display_mut(origin_pane).show.origin = origin;
        world.insert_resource(layout.clone());
    }
    let spec = GridSpec::of(world);
    let view = ViewCamera::of(request.kind, &request.camera);
    let size = Vec2::new(request.width as f32, request.height as f32);
    let grid = GridLayout::new(&view, request.kind, size, &spec);
    let pane_show = layout.display(origin_pane).show;
    let grid_on = world
        .get_resource::<crate::viewport::ViewportSettings>()
        .is_none_or(|settings| settings.grid);
    Ok(json!({
        "plane": display.plane.name(),
        "major_every": display.major_every,
        "origin": pane_show.origin,
        "grid": pane_show.grid && grid_on,
        "snap_step": spec.base_step(),
        "view": request.kind.name(),
        "minor_step": grid.minor_step(),
        "major_step": grid.major_step(),
        "levels": grid.levels.iter().map(|level| level.cell).collect::<Vec<_>>(),
    }))
}

/// The grid's agent method and its parameter contract.
pub fn methods() -> Vec<(MethodSchema, crate::viewport_agent::Handler)> {
    vec![(
        MethodSchema {
            name: "editor.viewport_grid",
            tool: "viewport_grid",
            description: "Read or set the adaptive viewport grid: the perspective grid's plane, the major \
                line interval and the world-origin marker. The grid's finest cell is the translation \
                snap step (`editor.set_snap`); coarser levels are `major_every` times larger each. \
                Returns the settings and the cell sizes a pane draws at its current camera. View state: \
                `plane` and `major_every` are session-only; `origin` persists per pane in \
                `.regia/editor_view.ron`, no undo step.",
            params: &[
                ParamSchema {
                    name: "plane",
                    kind: "string",
                    required: false,
                    description: "Perspective grid plane through the origin: xz (default), xy or yz.",
                },
                ParamSchema {
                    name: "major_every",
                    kind: "number",
                    required: false,
                    description: "Cells per major cell, integer 2..=64 (default 10).",
                },
                ParamSchema {
                    name: "origin",
                    kind: "boolean",
                    required: false,
                    description: "Show the world-origin marker (independent of the grid flag).",
                },
                ParamSchema {
                    name: "view",
                    kind: "string",
                    required: false,
                    description: "Pane whose grid levels are reported: perspective (default), top, front, side.",
                },
                ParamSchema {
                    name: "width",
                    kind: "number",
                    required: false,
                    description: "Pane width in pixels for the reported levels (default 320, clamped to at least 64).",
                },
                ParamSchema {
                    name: "height",
                    kind: "number",
                    required: false,
                    description: "Pane height in pixels for the reported levels (default 240, clamped to at least 64).",
                },
            ],
            result: "{ plane, major_every, origin, grid, snap_step, view, minor_step, major_step, levels }",
            mutating: false,
            permission: Permission::Read,
        },
        viewport_grid as crate::viewport_agent::Handler,
    )]
}

fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = ((x - edge0) / (edge1 - edge0).max(f32::MIN_POSITIVE)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// 4×4 ordered-dither ranks.
const BAYER4: [u8; 16] = [0, 8, 2, 10, 12, 4, 14, 6, 3, 11, 1, 9, 15, 7, 13, 5];

/// Whether pixel `(x, y)` is painted at opacity `alpha` under 4×4 ordered dithering: a share of
/// `alpha` of the pixels in every 4×4 block, full opacity painting all of them.
#[must_use]
pub fn dither_keep(x: usize, y: usize, alpha: f32) -> bool {
    let rank = f32::from(BAYER4[(y & 3) * 4 + (x & 3)]);
    alpha > (rank + 0.5) / 16.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::viewport::EditorCamera;

    fn spec(step: f32, major_every: u32, plane: GridPlane) -> GridSpec {
        GridSpec {
            step,
            major_every,
            plane,
        }
    }

    fn perspective_at(distance: f32) -> ViewCamera {
        let camera = EditorCamera {
            distance,
            ..EditorCamera::default()
        };
        ViewCamera::of(ViewKind::Perspective, &camera)
    }

    fn is_multiple(value: f32, step: f32) -> bool {
        let n = (f64::from(value) / f64::from(step)).round();
        (f64::from(value) - n * f64::from(step)).abs() <= 1e-3 * f64::from(step).max(f64::from(value).abs())
    }

    /// Every line sits on a multiple of the snap step at every camera distance, the finest level
    /// is the snap step itself when zoomed in, and the levels coarsen as the camera backs away.
    #[test]
    fn grid_step_follows_the_snap_step_at_every_distance() {
        let size = Vec2::new(320.0, 240.0);
        for step in [0.25_f32, 0.5, 1.0, 0.1] {
            let mut last_minor = 0.0;
            for distance in [0.5_f32, 2.0, 8.0, 40.0, 200.0, 1_000.0, 10_000.0] {
                let view = perspective_at(distance);
                let s = spec(step, 10, GridPlane::Xz);
                let layout = GridLayout::new(&view, ViewKind::Perspective, size, &s);
                let minor = layout.minor_step();
                assert!(is_multiple(minor, step), "{step} @ {distance}: minor {minor}");
                assert!(minor >= last_minor, "{step} @ {distance}: {minor} < {last_minor}");
                last_minor = minor;
                for line in layout.lines(&OverlayTokens::regia_default()) {
                    let p = line.a - layout.base;
                    let along = if line.a.x == line.b.x { p.x } else { p.z };
                    assert!(is_multiple(along, step), "{step} @ {distance}: line at {along}");
                }
            }
            let close = GridLayout::new(
                &perspective_at(0.5),
                ViewKind::Perspective,
                size,
                &spec(step, 10, GridPlane::Xz),
            );
            assert_eq!(
                close.minor_step(),
                step,
                "zoomed in, the finest line is the snap step"
            );
            let far = GridLayout::new(
                &perspective_at(10_000.0),
                ViewKind::Perspective,
                size,
                &spec(step, 10, GridPlane::Xz),
            );
            assert!(
                far.minor_step() >= step * 100.0,
                "zoomed out, the grid subdivides less"
            );
        }
        // Orthographic panes follow the snap step too.
        let mut camera = EditorCamera::default();
        for distance in [1.0_f32, 30.0, 3_000.0] {
            camera.distance = distance;
            let view = ViewCamera::of(ViewKind::Top, &camera);
            let layout = GridLayout::new(&view, ViewKind::Top, size, &spec(0.25, 4, GridPlane::Xz));
            assert!(is_multiple(layout.minor_step(), 0.25), "top @ {distance}");
            let px = layout.minor_step() / layout.pixel_size(1.0);
            assert!(px >= FADE_GONE_PX, "top @ {distance}: {px} px");
        }
    }

    /// Each level is `major_every` times its finer neighbour, finer levels skip the coarser
    /// level's lines, and only the finest level uses the minor color.
    #[test]
    fn grid_major_lines_every_n_cells() {
        let colors = OverlayTokens::regia_default();
        let view = perspective_at(10.0);
        let size = Vec2::new(320.0, 240.0);
        for n in [2_u32, 5, 10, 16] {
            let layout = GridLayout::new(&view, ViewKind::Perspective, size, &spec(0.5, n, GridPlane::Xz));
            for pair in layout.levels.windows(2) {
                assert!((pair[1].cell / pair[0].cell - n as f32).abs() < 1e-3, "n {n}");
            }
            let lines = layout.lines(&colors);
            let minor_cell = layout.minor_step();
            for line in &lines {
                let p = line.a - layout.base;
                let along = if line.a.x == line.b.x { p.x } else { p.z };
                let index = (along / minor_cell).round() as i64;
                if line.level == 0 {
                    assert_eq!(line.color, colors.grid_minor);
                    assert_ne!(
                        index.rem_euclid(i64::from(n)),
                        0,
                        "n {n}: minor line on a major position"
                    );
                } else {
                    assert_eq!(line.color, colors.grid_major);
                    assert_eq!(
                        index.rem_euclid(i64::from(n)),
                        0,
                        "n {n}: major line off the interval"
                    );
                }
            }
            assert!(lines.iter().any(|l| l.level == 0) && lines.iter().any(|l| l.level == 1));
        }
        // Out-of-range intervals are clamped.
        assert_eq!(spec(1.0, 0, GridPlane::Xz).interval(), MAJOR_EVERY_MIN);
        assert_eq!(spec(1.0, 1_000, GridPlane::Xz).interval(), MAJOR_EVERY_MAX);
    }

    /// The perspective grid lies on the chosen plane through the origin.
    #[test]
    fn grid_lies_on_each_plane() {
        let view = perspective_at(10.0);
        let size = Vec2::new(320.0, 240.0);
        for plane in GridPlane::ALL {
            let layout = GridLayout::new(&view, ViewKind::Perspective, size, &spec(0.5, 10, plane));
            let normal = plane.normal();
            let lines = layout.lines(&OverlayTokens::regia_default());
            assert!(!lines.is_empty());
            for line in lines {
                assert!(line.a.dot(normal).abs() < 1e-4, "{plane:?}: {:?}", line.a);
                assert!(line.b.dot(normal).abs() < 1e-4, "{plane:?}: {:?}", line.b);
            }
            assert_eq!(GridPlane::from_name(plane.name()), Some(plane));
        }
        assert_eq!(GridPlane::from_name("XY"), Some(GridPlane::Xy));
        assert_eq!(GridPlane::from_name("zz"), None);
    }

    /// `editor.viewport_grid` sets the plane, interval and origin flag, reports levels that follow
    /// the snap step, and refuses bad values without changing anything.
    #[test]
    fn viewport_grid_method_sets_and_reports() {
        let mut world = World::new();
        let read = viewport_grid(&mut world, &json!({})).expect("reads");
        assert_eq!(read["plane"], "xz");
        assert_eq!(read["major_every"], 10);
        assert_eq!(read["origin"], false);
        assert_eq!(read["snap_step"].as_f64(), Some(0.5));
        let set = viewport_grid(
            &mut world,
            &json!({"plane": "xy", "major_every": 5, "origin": true}),
        )
        .expect("sets");
        assert_eq!(set["plane"], "xy");
        assert_eq!(set["major_every"], 5);
        assert_eq!(set["origin"], true);
        let levels: Vec<f64> = set["levels"]
            .as_array()
            .expect("levels")
            .iter()
            .filter_map(Value::as_f64)
            .collect();
        assert_eq!(levels.len(), LEVELS);
        assert!((levels[1] / levels[0] - 5.0).abs() < 1e-4, "{levels:?}");
        assert!(is_multiple(levels[0] as f32, 0.5), "{levels:?}");
        assert_eq!(set["minor_step"].as_f64(), Some(levels[0]));
        assert!(
            world
                .get_resource::<crate::views::ViewportLayout>()
                .is_some_and(|layout| layout.active_display().show.origin)
        );
        // The snap step drives the levels.
        world.insert_resource(crate::viewport::GizmoState {
            snap_distance: 0.25,
            ..crate::viewport::GizmoState::default()
        });
        let snapped = viewport_grid(&mut world, &json!({})).expect("reads");
        assert_eq!(snapped["snap_step"].as_f64(), Some(0.25));
        assert!(is_multiple(
            snapped["minor_step"].as_f64().unwrap_or(0.0) as f32,
            0.25
        ));
        for bad in [
            json!({"plane": "xw"}),
            json!({"plane": 3}),
            json!({"major_every": 1}),
            json!({"major_every": 65}),
            json!({"major_every": 2.5}),
            json!({"origin": "yes"}),
            json!({"view": "sideways", "plane": "yz"}),
        ] {
            let error = viewport_grid(&mut world, &bad).expect_err("refused");
            assert_eq!(error.code, regia_agent::protocol::INVALID_PARAMS, "{bad}");
        }
        let after = viewport_grid(&mut world, &json!({})).expect("reads");
        assert_eq!(
            (after["plane"].clone(), after["major_every"].clone()),
            (json!("xy"), json!(5))
        );
        assert!(
            methods()
                .iter()
                .any(|(schema, _)| schema.name == "editor.viewport_grid")
        );
    }

    /// A level fades out as its cell shrinks on screen and toward its edge; the dither keeps a
    /// share of pixels that grows with the opacity.
    #[test]
    fn grid_fades_with_distance_and_dithers() {
        let view = perspective_at(10.0);
        let layout = GridLayout::new(
            &view,
            ViewKind::Perspective,
            Vec2::new(320.0, 240.0),
            &spec(0.5, 10, GridPlane::Xz),
        );
        let center =
            layout.base + layout.u * layout.levels[0].center.x + layout.v * layout.levels[0].center.y;
        let near = layout.alpha(0, center, 1.0);
        let mid = layout.alpha(0, center, 200.0);
        let far = layout.alpha(0, center, 10_000.0);
        assert!((near - 1.0).abs() < 1e-6, "{near}");
        assert!(far == 0.0, "{far}");
        assert!(mid <= near && mid >= far);
        let edge = center + layout.u * layout.levels[0].reach;
        assert_eq!(layout.alpha(0, edge, 1.0), 0.0, "the level ends faded out");
        let share = |alpha: f32| {
            (0..4)
                .flat_map(|y| (0..4).map(move |x| (x, y)))
                .filter(|&(x, y)| dither_keep(x, y, alpha))
                .count()
        };
        assert_eq!(share(1.0), 16);
        assert_eq!(share(0.0), 0);
        assert_eq!(share(0.5), 8);
    }
}
