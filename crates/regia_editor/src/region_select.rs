// SPDX-License-Identifier: MPL-2.0
//! Box and lasso selection rules, the keyboard box select, and the viewport's invert and
//! descendants selection (`docs/specs/19-editor.md` § 3; book page
//! `book/agents/box-select-modes.md`).
//!
//! **Box select modes.** A box or lasso selects what it *touches* (any visible pixel inside,
//! the default), what it fully *encloses* (the object's projected bounds inside the outline), or
//! decides *by direction* (a drag to the right encloses, a drag to the left touches). The
//! *include occluded* option also counts objects hidden behind others: their projected bounds
//! stand in for the visible pixels of the id buffer. Both are Preferences ▸ Viewport settings
//! ([`PREF_MODE`], [`PREF_OCCLUDED`]), read when the selection is made.
//!
//! An object's footprint is the convex hull of its eight projected bounding-box corners
//! ([`crate::overlays::world_bounds_corners`]), rasterized at pixel centers like the lasso
//! ([`crate::selection::lasso_spans`]). An object with a corner behind the eye has no enclosed
//! footprint and touches only through its visible pixels.
//!
//! **Keyboard box select.** The `selection.keyboard_box` command ([`start_keyboard_box`]) arms a
//! box in the active pane: the arrow keys move a cursor, Space drops the anchor, the arrows then
//! extend the box from it, and Enter selects with the usual modifiers (Shift adds, Ctrl+Shift
//! removes, Ctrl toggles). Escape cancels.
//!
//! **Invert and descendants.** [`invert_selection`] selects every selectable entity of the open
//! level that is not selected, leaving out hidden, locked, editor-internal and part entities;
//! [`select_descendants`] adds every selectable descendant of the selection.

use std::collections::{BTreeMap, BTreeSet};

use regia_agent::protocol::RpcError;
use regia_agent::schema::{MethodSchema, ParamSchema, Permission};
use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use serde_json::{Value, json};

use crate::picking::IdBuffer;
use crate::selection::{RegionMode, SelectMode, Selection, lasso_spans};
use crate::viewport_agent::{Handler, entity_json};
use crate::views::ViewCamera;

/// The preference naming the box select mode ([`MODE_CHOICES`]).
pub const PREF_MODE: &str = "viewport.box_select_mode";
/// The preference that makes box and lasso selection include objects hidden behind others.
pub const PREF_OCCLUDED: &str = "viewport.box_select_occluded";
/// The [`PREF_MODE`] choices, in [`BoxSelectMode`] order.
pub const MODE_CHOICES: &[&str] = &["touching", "enclosed", "direction"];
/// How far (pixels) a lasso outline must move left or right before its direction counts
/// ([`outline_dx`]).
pub const DIRECTION_SLOP_PX: f32 = 4.0;

/// Which objects a box or lasso selects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BoxSelectMode {
    /// Every object with a visible pixel inside the outline.
    #[default]
    Touching,
    /// Every object whose projected bounds lie wholly inside the outline.
    Enclosed,
    /// A drag to the right encloses, a drag to the left touches.
    ByDirection,
}

impl BoxSelectMode {
    /// Every mode, in [`MODE_CHOICES`] order.
    pub const ALL: [Self; 3] = [Self::Touching, Self::Enclosed, Self::ByDirection];

    /// The preference and protocol name (`touching`, `enclosed`, `direction`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Touching => "touching",
            Self::Enclosed => "enclosed",
            Self::ByDirection => "direction",
        }
    }

    /// Parses [`Self::name`].
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|mode| mode.name() == name)
    }

    /// Whether a drag whose end lies `dx` pixels right of its start (negative: left) encloses.
    #[must_use]
    pub fn encloses(self, dx: f32) -> bool {
        match self {
            Self::Touching => false,
            Self::Enclosed => true,
            Self::ByDirection => dx >= 0.0,
        }
    }
}

/// The rule one box or lasso selection applies.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RegionRule {
    /// Only objects whose footprint lies wholly inside count.
    pub enclose: bool,
    /// Objects hidden behind others count too.
    pub occluded: bool,
}

/// The box select mode and include-occluded settings of `world` (the defaults when unset).
#[must_use]
pub fn rule_prefs(world: &World) -> (BoxSelectMode, bool) {
    let Some(prefs) = world.get_resource::<crate::editor_prefs::EditorPreferences>() else {
        return (BoxSelectMode::default(), false);
    };
    (
        BoxSelectMode::parse(&prefs.text(PREF_MODE)).unwrap_or_default(),
        prefs.bool(PREF_OCCLUDED),
    )
}

/// The horizontal direction of a drawn outline: the x offset from its first point of the first
/// point at least [`DIRECTION_SLOP_PX`] left or right of it (0 when none moves that far).
#[must_use]
pub fn outline_dx(points: &[[f32; 2]]) -> f32 {
    let Some(first) = points.first() else {
        return 0.0;
    };
    points
        .iter()
        .map(|p| p[0] - first[0])
        .find(|dx| dx.abs() >= DIRECTION_SLOP_PX)
        .unwrap_or(0.0)
}

/// The pixels of a selection outline, row by row: per row, sorted, disjoint half-open column
/// spans `[x0, x1)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PixelRegion {
    row0: u32,
    rows: Vec<Vec<(u32, u32)>>,
}

impl PixelRegion {
    /// A rectangle with inclusive pixel corners `a` and `b` (any order), clipped to
    /// `width` x `height` (the box select's pixels).
    #[must_use]
    pub fn rect(a: (u32, u32), b: (u32, u32), width: u32, height: u32) -> Self {
        if width == 0 || height == 0 {
            return Self::default();
        }
        let x0 = a.0.min(b.0).min(width - 1);
        let x1 = a.0.max(b.0).min(width - 1);
        let y0 = a.1.min(b.1).min(height - 1);
        let y1 = a.1.max(b.1).min(height - 1);
        Self {
            row0: y0,
            rows: (y0..=y1).map(|_| vec![(x0, x1 + 1)]).collect(),
        }
    }

    /// The pixels whose centers lie inside `polygon` (even-odd rule, [`lasso_spans`]).
    #[must_use]
    pub fn lasso(polygon: &[[f32; 2]], width: u32, height: u32) -> Self {
        Self::from_spans(&lasso_spans(polygon, width, height))
    }

    /// Builds a region from `(row, x0, x1)` spans in ascending row order.
    fn from_spans(spans: &[(u32, u32, u32)]) -> Self {
        let Some(&(row0, ..)) = spans.first() else {
            return Self::default();
        };
        let mut rows: Vec<Vec<(u32, u32)>> = Vec::new();
        for &(row, x0, x1) in spans {
            let index = (row - row0) as usize;
            if rows.len() <= index {
                rows.resize_with(index + 1, Vec::new);
            }
            rows[index].push((x0, x1));
        }
        for row in &mut rows {
            row.sort_unstable();
            let mut merged: Vec<(u32, u32)> = Vec::with_capacity(row.len());
            for &(x0, x1) in row.iter() {
                match merged.last_mut() {
                    Some(last) if x0 <= last.1 => last.1 = last.1.max(x1),
                    _ => merged.push((x0, x1)),
                }
            }
            *row = merged;
        }
        Self { row0, rows }
    }

    /// Whether the region covers no pixel.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rows.iter().all(Vec::is_empty)
    }

    fn row(&self, y: u32) -> &[(u32, u32)] {
        y.checked_sub(self.row0)
            .and_then(|i| self.rows.get(i as usize))
            .map_or(&[], Vec::as_slice)
    }

    /// Whether pixel `(x, y)` is inside.
    #[must_use]
    pub fn contains(&self, x: u32, y: u32) -> bool {
        self.row(y).iter().any(|&(a, b)| a <= x && x < b)
    }

    /// Whether any pixel of `[x0, x1)` on row `y` is inside.
    fn overlaps(&self, y: u32, x0: u32, x1: u32) -> bool {
        self.row(y).iter().any(|&(a, b)| a < x1 && x0 < b)
    }

    /// Whether every pixel of `[x0, x1)` on row `y` is inside (spans are merged, so a covered
    /// run lies in one span).
    fn covers(&self, y: u32, x0: u32, x1: u32) -> bool {
        x0 >= x1 || self.row(y).iter().any(|&(a, b)| a <= x0 && x1 <= b)
    }

    /// Every `(row, x0, x1)` span.
    pub fn spans(&self) -> impl Iterator<Item = (u32, u32, u32)> + '_ {
        self.rows
            .iter()
            .enumerate()
            .flat_map(move |(i, row)| row.iter().map(move |&(a, b)| (self.row0 + i as u32, a, b)))
    }
}

/// An object's projected bounds in a pane.
#[derive(Debug, Clone, PartialEq)]
pub struct Footprint {
    /// The entity a selection of it selects.
    pub entity: Entity,
    /// The projected bounding-box corners in pane pixels; `None` when a corner lies behind the
    /// eye (it never counts as enclosed).
    pub corners: Option<Vec<[f32; 2]>>,
}

/// The convex hull of `points`, counter-clockwise in a y-down frame, collinear points dropped
/// (monotone chain).
#[must_use]
pub fn convex_hull(points: &[[f32; 2]]) -> Vec<[f32; 2]> {
    let mut sorted: Vec<[f32; 2]> = points
        .iter()
        .copied()
        .filter(|p| p[0].is_finite() && p[1].is_finite())
        .collect();
    sorted.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    sorted.dedup();
    if sorted.len() < 3 {
        return sorted;
    }
    let cross =
        |o: [f32; 2], a: [f32; 2], b: [f32; 2]| (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0]);
    let mut hull: Vec<[f32; 2]> = Vec::with_capacity(sorted.len() * 2);
    for pass in [sorted.clone(), sorted.iter().rev().copied().collect()] {
        let start = hull.len();
        for p in pass {
            while hull.len() >= start + 2 && cross(hull[hull.len() - 2], hull[hull.len() - 1], p) <= 0.0 {
                hull.pop();
            }
            hull.push(p);
        }
        hull.pop();
    }
    hull
}

/// The pixel containing `p`, when it lies on a `width` x `height` pane.
fn pixel_of(p: [f32; 2], width: u32, height: u32) -> Option<(u32, u32)> {
    (p[0] >= 0.0 && p[1] >= 0.0 && p[0] < width as f32 && p[1] < height as f32)
        .then(|| (p[0] as u32, p[1] as u32))
}

impl Footprint {
    /// Whether any pixel of the footprint lies inside `region`.
    fn touches(&self, region: &PixelRegion, width: u32, height: u32) -> bool {
        let Some(corners) = self.corners.as_deref() else {
            return false;
        };
        corners
            .iter()
            .filter_map(|p| pixel_of(*p, width, height))
            .any(|(x, y)| region.contains(x, y))
            || lasso_spans(&convex_hull(corners), width, height)
                .into_iter()
                .any(|(row, x0, x1)| region.overlaps(row, x0, x1))
    }

    /// Whether the whole footprint lies inside `region`: every corner on the pane and inside,
    /// and every pixel of the hull inside.
    fn inside(&self, region: &PixelRegion, width: u32, height: u32) -> bool {
        let Some(corners) = self.corners.as_deref() else {
            return false;
        };
        !corners.is_empty()
            && corners
                .iter()
                .all(|p| pixel_of(*p, width, height).is_some_and(|(x, y)| region.contains(x, y)))
            && lasso_spans(&convex_hull(corners), width, height)
                .into_iter()
                .all(|(row, x0, x1)| region.covers(row, x0, x1))
    }
}

/// The entities a box or lasso `region` of a `size` pane selects under `rule`, sorted by entity
/// bits. `ids` is the pane's id buffer (`None`: no visible pixels are known, so without
/// `rule.occluded` nothing is selected); `footprints` are the candidates' projected bounds
/// ([`footprints`]), read for enclosing and for occluded objects.
///
/// - Touching: every entity with a visible pixel inside, plus, with `occluded`, every footprint
///   with a pixel inside.
/// - Enclosed: every footprint wholly inside that has a visible pixel inside (any footprint with
///   `occluded`); an entity of the id buffer without a footprint counts when all its visible
///   pixels are inside.
#[must_use]
pub fn region_select(
    ids: Option<&IdBuffer>,
    region: &PixelRegion,
    size: [u32; 2],
    footprints: &[Footprint],
    rule: RegionRule,
) -> Vec<Entity> {
    let _span = tracing::info_span!(target: "regia_editor", "region_select").entered();
    let [width, height] = size;
    let mut visible: BTreeSet<Entity> = BTreeSet::new();
    if let Some(ids) = ids {
        for (row, x0, x1) in region.spans() {
            let start = (row * ids.width) as usize;
            let end = start + x1.min(ids.width) as usize;
            for id in ids.ids.get(start + x0 as usize..end).unwrap_or_default() {
                if let Some(entity) = id.checked_sub(1).and_then(|i| ids.entities.get(i as usize)) {
                    visible.insert(*entity);
                }
            }
        }
    }
    let mut out: BTreeSet<Entity> = BTreeSet::new();
    if rule.enclose {
        for footprint in footprints {
            if (rule.occluded || visible.contains(&footprint.entity))
                && footprint.inside(region, width, height)
            {
                out.insert(footprint.entity);
            }
        }
        if let Some(ids) = ids {
            let known: BTreeSet<Entity> = footprints.iter().map(|f| f.entity).collect();
            out.extend(all_pixels_inside(ids, region, &visible, &known));
        }
    } else {
        out.extend(visible.iter().copied());
        if rule.occluded {
            for footprint in footprints {
                if footprint.touches(region, width, height) {
                    out.insert(footprint.entity);
                }
            }
        }
    }
    let mut out: Vec<Entity> = out.into_iter().collect();
    out.sort_by_key(|e| e.to_bits());
    out
}

/// The entities of `visible` that have no footprint in `known` and no visible pixel outside
/// `region`.
fn all_pixels_inside(
    ids: &IdBuffer,
    region: &PixelRegion,
    visible: &BTreeSet<Entity>,
    known: &BTreeSet<Entity>,
) -> Vec<Entity> {
    let mut pending: BTreeMap<u32, Entity> = BTreeMap::new();
    for (index, entity) in ids.entities.iter().enumerate() {
        if visible.contains(entity) && !known.contains(entity) {
            pending.insert(index as u32 + 1, *entity);
        }
    }
    if pending.is_empty() {
        return Vec::new();
    }
    let mut outside: BTreeSet<Entity> = BTreeSet::new();
    for (i, id) in ids.ids.iter().enumerate() {
        if let Some(entity) = pending.get(id) {
            let (x, y) = (i as u32 % ids.width.max(1), i as u32 / ids.width.max(1));
            if !region.contains(x, y) {
                outside.insert(*entity);
            }
        }
    }
    pending.into_values().filter(|e| !outside.contains(e)).collect()
}

/// Whether a box or lasso may select `entity`: a level entity a click could pick (drawn, not
/// locked, not editor-internal), the owner of its parts, not the terrain (which the id buffer
/// leaves out too).
#[must_use]
pub fn region_candidate(world: &World, entity: Entity) -> bool {
    selectable(world, entity) && world.get::<regia_terrain::Terrain>(entity).is_none()
}

/// Whether `entity` is a selectable level entity: a user entity (not a level resource or an
/// editor-internal one), the owner of its parts, not hidden (outliner eye, layer parking, the
/// editor-only hide) and not locked.
#[must_use]
pub fn selectable(world: &World, entity: Entity) -> bool {
    world
        .get_entity(entity)
        .is_ok_and(|e| !e.contains::<regia_ecs::ecs::resource::IsResource>())
        && crate::visibility::is_user_entity(world, entity)
        && crate::mesh_source::pick_owner(world, entity) == entity
        && crate::viewport_ops::pickable(world, entity)
}

/// The footprints of every [`region_candidate`] seen through `view` on a `size` pane.
#[must_use]
pub fn footprints(world: &World, view: &ViewCamera, size: [u32; 2]) -> Vec<Footprint> {
    let _span = tracing::info_span!(target: "regia_editor", "region_footprints").entered();
    let pane = Vec2::new(size[0] as f32, size[1] as f32);
    world
        .iter_entities()
        .map(|e| e.id())
        .filter(|e| region_candidate(world, *e))
        .filter_map(|entity| {
            let corners = crate::overlays::world_bounds_corners(world, entity)?;
            let projected: Option<Vec<[f32; 2]>> = corners
                .iter()
                .map(|c| view.project(*c, pane).map(|p| p.to_array()))
                .collect();
            Some(Footprint {
                entity,
                corners: projected,
            })
        })
        .collect()
}

/// The pixels of a box or lasso: a rectangle between two corners or a closed outline.
#[derive(Debug, Clone, PartialEq)]
pub enum RegionShape {
    /// Two opposite corners, pixels (the first is where the drag started).
    Rect([f32; 2], [f32; 2]),
    /// A closed outline, pixels, in drawing order.
    Lasso(Vec<[f32; 2]>),
}

impl RegionShape {
    /// The drag direction ([`BoxSelectMode::encloses`]).
    #[must_use]
    pub fn dx(&self) -> f32 {
        match self {
            Self::Rect(a, b) => b[0] - a[0],
            Self::Lasso(points) => outline_dx(points),
        }
    }

    /// The pixels on a `size` pane.
    #[must_use]
    pub fn region(&self, size: [u32; 2]) -> PixelRegion {
        match self {
            Self::Rect(a, b) => {
                let px = |p: [f32; 2]| (p[0].max(0.0) as u32, p[1].max(0.0) as u32);
                PixelRegion::rect(px(*a), px(*b), size[0], size[1])
            }
            Self::Lasso(points) => PixelRegion::lasso(points, size[0], size[1]),
        }
    }
}

/// What a box or lasso `shape` of a pane selects in `world` under the box select preferences
/// (or the `mode` and `occluded` overrides), locked entities left out. `ids` is the pane's id
/// buffer; `view` and `size` place the footprints.
#[must_use]
pub fn select_in_shape(
    world: &World,
    ids: Option<&IdBuffer>,
    view: &ViewCamera,
    size: [u32; 2],
    shape: &RegionShape,
    overrides: (Option<BoxSelectMode>, Option<bool>),
) -> (Vec<Entity>, RegionRule) {
    let (mode, occluded) = rule_prefs(world);
    let mode = overrides.0.unwrap_or(mode);
    let rule = RegionRule {
        enclose: mode.encloses(shape.dx()),
        occluded: overrides.1.unwrap_or(occluded),
    };
    let size = ids.map_or(size, |ids| [ids.width, ids.height]);
    let region = shape.region(size);
    let candidates = if rule.enclose || rule.occluded {
        footprints(world, view, size)
    } else {
        Vec::new()
    };
    let mut found = region_select(ids, &region, size, &candidates, rule);
    found.retain(|e| !crate::viewport_ops::is_locked(world, *e));
    (found, rule)
}

// ---------------------------------------------------------------------------------------------
// Keyboard box select

/// A keyboard box select in progress (a world resource; absent when none runs).
#[derive(Resource, Debug, Clone, Copy, Default, PartialEq)]
pub struct KeyboardBox {
    /// The pane widget that runs it (`None` until the active pane takes it).
    pub owner: Option<u64>,
    /// The anchor corner, pane-local points (`None` until Space drops it).
    pub anchor: Option<[f32; 2]>,
    /// The moving corner, pane-local points.
    pub cursor: [f32; 2],
}

/// Arms a keyboard box select (the `selection.keyboard_box` command): the active viewport pane
/// takes it on its next frame.
pub fn start_keyboard_box(world: &mut World) {
    world.insert_resource(KeyboardBox::default());
}

/// What a keyboard box select did this frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyboardBoxStep {
    /// Nothing (none runs in this pane, or no key was pressed).
    Idle,
    /// The box is confirmed: its corners in pane-local points and the selection mode.
    Confirm {
        /// The anchor corner.
        anchor: [f32; 2],
        /// The moving corner.
        cursor: [f32; 2],
        /// The modifiers held with Enter.
        mode: RegionMode,
    },
    /// The box was canceled.
    Cancel,
}

/// Whether a keyboard box select runs in (or waits for) the pane widget `owner`.
#[must_use]
pub fn keyboard_box_in(world: &World, owner: egui::Id) -> bool {
    world
        .get_resource::<KeyboardBox>()
        .is_some_and(|b| b.owner.is_none_or(|o| o == owner.value()))
}

/// Runs the keyboard box select's keys for the pane `response` (a pane widget; `active` when it
/// is the active pane with the keys). Only the pane that owns the box (or the first active pane
/// to see an unclaimed one, which takes the focus) reads keys; it consumes the arrows, Space,
/// Enter and Escape so no other viewport key sees them. Draw the box with
/// [`paint_keyboard_box`].
pub fn keyboard_box_keys(
    ui: &mut egui::Ui,
    world: &mut World,
    response: &egui::Response,
    active: bool,
) -> KeyboardBoxStep {
    let Some(mut state) = world.get_resource::<KeyboardBox>().copied() else {
        return KeyboardBoxStep::Idle;
    };
    if !active {
        return KeyboardBoxStep::Idle;
    }
    let id = response.id.value();
    let size = response.rect.size();
    match state.owner {
        None => {
            state.owner = Some(id);
            state.cursor = [size.x * 0.5, size.y * 0.5];
            response.request_focus();
        }
        Some(owner) if owner == id => {}
        _ => return KeyboardBoxStep::Idle,
    }
    // The arrows and Escape stay with the pane while the box runs.
    ui.memory_mut(|m| {
        m.set_focus_lock_filter(
            response.id,
            egui::EventFilter {
                tab: false,
                horizontal_arrows: true,
                vertical_arrows: true,
                escape: true,
            },
        );
    });
    let step = ui.style().spacing.interact_size.y * 0.5;
    let mut moved = [0.0_f32; 2];
    let mut anchor_pressed = false;
    let mut result = KeyboardBoxStep::Idle;
    ui.input_mut(|input| {
        for (key, delta) in [
            (egui::Key::ArrowLeft, [-step, 0.0]),
            (egui::Key::ArrowRight, [step, 0.0]),
            (egui::Key::ArrowUp, [0.0, -step]),
            (egui::Key::ArrowDown, [0.0, step]),
        ] {
            while consume_any(input, key).is_some() {
                moved[0] += delta[0];
                moved[1] += delta[1];
            }
        }
        if consume_any(input, egui::Key::Space).is_some() {
            anchor_pressed = true;
        }
        if consume_any(input, egui::Key::Escape).is_some() {
            result = KeyboardBoxStep::Cancel;
        } else if let Some(modifiers) = consume_any(input, egui::Key::Enter) {
            let ctrl = crate::os_input::primary_held(modifiers, crate::os_input::KeyOs::host());
            result = KeyboardBoxStep::Confirm {
                anchor: [0.0; 2],
                cursor: [0.0; 2],
                mode: RegionMode::from_modifiers(ctrl, modifiers.shift),
            };
        }
    });
    state.cursor = [
        (state.cursor[0] + moved[0]).clamp(0.0, size.x.max(0.0)),
        (state.cursor[1] + moved[1]).clamp(0.0, size.y.max(0.0)),
    ];
    if anchor_pressed {
        state.anchor = Some(state.cursor);
    }
    match &mut result {
        KeyboardBoxStep::Idle => {
            world.insert_resource(state);
        }
        KeyboardBoxStep::Confirm { anchor, cursor, .. } => {
            *anchor = state.anchor.unwrap_or(state.cursor);
            *cursor = state.cursor;
            world.remove_resource::<KeyboardBox>();
        }
        KeyboardBoxStep::Cancel => {
            world.remove_resource::<KeyboardBox>();
        }
    }
    result
}

/// Drops this frame's Enter for the pane that runs the keyboard box select, so the box is not
/// confirmed on a pane that shows no picture yet. It stays up, and its other keys work.
pub(crate) fn hold_keyboard_box_confirm(ui: &mut egui::Ui) {
    ui.input_mut(|input| while consume_any(input, egui::Key::Enter).is_some() {});
}

/// Consumes one press of `key` with any modifiers; the modifiers held when there was one.
fn consume_any(input: &mut egui::InputState, key: egui::Key) -> Option<egui::Modifiers> {
    let mut hit = None;
    input.events.retain(|event| match event {
        egui::Event::Key {
            key: k,
            pressed: true,
            modifiers,
            ..
        } if *k == key && hit.is_none() => {
            hit = Some(*modifiers);
            false
        }
        _ => true,
    });
    hit
}

/// Draws the keyboard box of the pane `response` when it owns one: the box from the anchor to
/// the cursor and a cross at the cursor, in the selection outline color.
pub fn paint_keyboard_box(ui: &egui::Ui, world: &World, response: &egui::Response) {
    let Some(state) = world
        .get_resource::<KeyboardBox>()
        .filter(|b| b.owner == Some(response.id.value()))
    else {
        return;
    };
    let rect = response.rect;
    let color = crate::theme::tokens(world).overlay.selection_outline;
    let stroke = egui::Stroke::new(ui.visuals().selection.stroke.width.max(1.0), color);
    let at = |p: [f32; 2]| rect.left_top() + egui::vec2(p[0], p[1]);
    let cursor = at(state.cursor);
    let arm = ui.style().spacing.interact_size.y * 0.5;
    let painter = ui.painter_at(rect);
    painter.line_segment(
        [cursor - egui::vec2(arm, 0.0), cursor + egui::vec2(arm, 0.0)],
        stroke,
    );
    painter.line_segment(
        [cursor - egui::vec2(0.0, arm), cursor + egui::vec2(0.0, arm)],
        stroke,
    );
    if let Some(anchor) = state.anchor {
        painter.rect_stroke(
            egui::Rect::from_two_pos(at(anchor), cursor),
            0.0,
            stroke,
            egui::StrokeKind::Inside,
        );
    }
}

/// The spoken name of a pane that runs a keyboard box select.
#[must_use]
pub fn keyboard_box_name(pane_name: &str, anchored: bool) -> String {
    if anchored {
        crate::tr!(
            "ed-region-select-pane-box-anchored",
            "{ $pane }, box select: arrows extend the box, Enter selects, Escape cancels",
            pane = pane_name
        )
    } else {
        crate::tr!(
            "ed-region-select-pane-box",
            "{ $pane }, box select: arrows move, Space anchors, Enter selects, Escape cancels",
            pane = pane_name
        )
    }
}

// ---------------------------------------------------------------------------------------------
// Invert and descendants

/// **Invert selection**: selects every [`selectable`] entity of the open level that is not
/// selected now; hidden, locked, editor-internal and part entities stay out. Returns the new
/// selection.
pub fn invert_selection(world: &mut World) -> Vec<Entity> {
    let _span = tracing::info_span!(target: "regia_editor", "invert_selection").entered();
    let current = world.get_resource::<Selection>().cloned().unwrap_or_default();
    let mut found: Vec<Entity> = world
        .iter_entities()
        .map(|e| e.id())
        .filter(|e| !current.contains(*e) && selectable(world, *e))
        .collect();
    found.sort_by_key(|e| e.to_bits());
    let mut next = Selection::default();
    next.apply_region(&found, RegionMode::Replace);
    world.insert_resource(next);
    found
}

/// **Select descendants**: adds every [`selectable`] descendant of the selected entities (the
/// primary stays primary). Returns the added entities; `None` when nothing is selected.
pub fn select_descendants(world: &mut World) -> Option<Vec<Entity>> {
    let current = world.get_resource::<Selection>().cloned().unwrap_or_default();
    if current.is_empty() {
        return None;
    }
    let subtree = crate::hierarchy_ops::scope_entities(
        world,
        current.entities(),
        crate::hierarchy_ops::SelectScope::Subtree,
    );
    let added: Vec<Entity> = subtree
        .into_iter()
        .filter(|e| !current.contains(*e) && selectable(world, *e))
        .collect();
    let mut next = current.clone();
    for entity in &added {
        next.select(*entity, SelectMode::Add);
    }
    if let Some(primary) = current.primary() {
        next.select(primary, SelectMode::Add);
    }
    world.insert_resource(next);
    Some(added)
}

/// The Edit ▸ Select items of this module (invert, descendants, keyboard box select). Returns a
/// status line when one ran.
pub fn select_menu_items(ui: &mut egui::Ui, world: &mut World) -> Option<String> {
    let any = world.get_resource::<Selection>().is_some_and(|s| !s.is_empty());
    let mut status = None;
    for (action, enabled) in [
        (&crate::agent_parity::EDIT_SELECT_INVERT, true),
        (&crate::agent_parity::EDIT_SELECT_DESCENDANTS, any),
        (&crate::agent_parity::EDIT_SELECT_KEYBOARD_BOX, true),
    ] {
        if crate::agent_parity::action_enabled(ui, enabled, action, None).clicked() {
            if let Some(command) = action.path.via() {
                status = crate::command_palette::run(world, command);
            }
            ui.close();
        }
    }
    status
}

// ---------------------------------------------------------------------------------------------
// Agent methods

fn refused(message: impl Into<String>, reason: &str) -> RpcError {
    let mut err = RpcError::invalid_params(message);
    if let Some(Value::Object(data)) = err.data.as_mut() {
        data.insert("reason".into(), Value::String(reason.into()));
    }
    err
}

fn selection_bits(world: &World) -> Vec<u64> {
    world
        .get_resource::<Selection>()
        .map(|s| s.entities().iter().map(|e| e.to_bits()).collect())
        .unwrap_or_default()
}

/// The `select_mode` and `occluded` overrides of `editor.box_select` and `editor.lasso_select`.
pub(crate) fn rule_overrides(params: &Value) -> Result<(Option<BoxSelectMode>, Option<bool>), RpcError> {
    let mode = match params.get("select_mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(name)) => Some(BoxSelectMode::parse(name).ok_or_else(|| {
            RpcError::invalid_params(format!(
                "unknown select_mode `{name}` (touching, enclosed, direction)"
            ))
        })?),
        Some(_) => return Err(RpcError::invalid_params("`select_mode` must be a string")),
    };
    let occluded = match params.get("occluded") {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(*b),
        Some(_) => return Err(RpcError::invalid_params("`occluded` must be a boolean")),
    };
    Ok((mode, occluded))
}

/// `editor.select_invert`.
fn select_invert_method(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let found = invert_selection(world);
    let rows: Vec<Value> = found.iter().map(|e| entity_json(world, *e)).collect();
    Ok(json!({ "entities": rows, "selection": selection_bits(world) }))
}

/// `editor.select_descendants`.
fn select_descendants_method(world: &mut World, _params: &Value) -> Result<Value, RpcError> {
    let added = select_descendants(world).ok_or_else(|| {
        refused(
            "nothing is selected: select the entities whose descendants to add",
            "nothing_selected",
        )
    })?;
    let rows: Vec<Value> = added.iter().map(|e| entity_json(world, *e)).collect();
    Ok(json!({ "added": rows, "selection": selection_bits(world) }))
}

fn keyboard_box_json(world: &World) -> Value {
    match world.get_resource::<KeyboardBox>() {
        Some(b) => json!({
            "active": true,
            "claimed": b.owner.is_some(),
            "anchor": b.anchor,
            "cursor": b.cursor,
        }),
        None => json!({ "active": false, "claimed": false, "anchor": null, "cursor": null }),
    }
}

/// `editor.keyboard_box`.
fn keyboard_box_method(world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let action = match params.get("action") {
        None | Some(Value::Null) => "state",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => return Err(RpcError::invalid_params("`action` must be a string")),
    };
    match action {
        "start" => {
            start_keyboard_box(world);
        }
        "cancel" => {
            world.remove_resource::<KeyboardBox>();
        }
        "state" => {}
        other => {
            return Err(RpcError::invalid_params(format!(
                "unknown action `{other}` (start, cancel, state)"
            )));
        }
    }
    let (mode, occluded) = rule_prefs(world);
    let mut out = keyboard_box_json(world);
    out["select_mode"] = json!(mode.name());
    out["occluded"] = json!(occluded);
    Ok(out)
}

/// The agent methods of this module.
#[must_use]
pub fn methods() -> Vec<(MethodSchema, Handler)> {
    vec![
        (
            MethodSchema {
                name: "editor.select_invert",
                tool: "select_invert",
                description: "Invert the selection (Edit > Select > Invert selection): select every entity of the \
                    open level that is not selected, leaving out hidden, locked, editor-internal and part entities.",
                params: &[],
                result: "{ entities: [{entity, name}], selection: [bits] }",
                mutating: true,
                permission: Permission::EditScene,
            },
            select_invert_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.select_descendants",
                tool: "select_descendants",
                description: "Add every descendant of the selected entities to the selection (Edit > Select > \
                    Select descendants), leaving out hidden, locked and part entities.",
                params: &[],
                result: "{ added: [{entity, name}], selection: [bits] }; error code nothing_selected",
                mutating: true,
                permission: Permission::EditScene,
            },
            select_descendants_method as Handler,
        ),
        (
            MethodSchema {
                name: "editor.keyboard_box",
                tool: "keyboard_box",
                description: "Start, cancel or read the viewport's keyboard box select (the selection.keyboard_box \
                    command): the active pane takes it, the arrows move a cursor, Space anchors, Enter selects \
                    with the box select modifiers. editor.box_select makes the same selection by pixels.",
                params: &[ParamSchema {
                    name: "action",
                    kind: "string",
                    required: false,
                    description: "start, cancel or state (default).",
                }],
                result: "{ active, claimed, anchor: [x, y] | null, cursor: [x, y] | null, select_mode, occluded }",
                mutating: true,
                permission: Permission::EditScene,
            },
            keyboard_box_method as Handler,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 12x8 id buffer with three 2x2 blocks: `a` at (1,1), `b` at (5,1), `c` at (9,5).
    fn three_blocks(world: &mut World) -> (IdBuffer, [Entity; 3]) {
        let a = world.spawn_empty().id();
        let b = world.spawn_empty().id();
        let c = world.spawn_empty().id();
        let (w, h) = (12u32, 8u32);
        let mut ids = vec![0u32; (w * h) as usize];
        for (id, (x0, y0)) in [(1u32, (1u32, 1u32)), (2, (5, 1)), (3, (9, 5))] {
            for y in y0..y0 + 2 {
                for x in x0..x0 + 2 {
                    ids[(y * w + x) as usize] = id;
                }
            }
        }
        let buffer = IdBuffer {
            width: w,
            height: h,
            ids,
            distance: vec![1.0; (w * h) as usize],
            entities: vec![a, b, c],
        };
        (buffer, [a, b, c])
    }

    /// The footprint of a pixel block `[x0, x1) x [y0, y1)` (its four corners, twice: the
    /// near and far faces of a box seen head on).
    fn block(entity: Entity, x0: f32, y0: f32, x1: f32, y1: f32) -> Footprint {
        let quad = [[x0, y0], [x1, y0], [x0, y1], [x1, y1]];
        Footprint {
            entity,
            corners: Some(quad.iter().chain(quad.iter()).copied().collect()),
        }
    }

    /// `entities` in the order [`region_select`] returns them (sorted by entity bits, which is
    /// not spawn order).
    fn by_bits<const N: usize>(entities: [Entity; N]) -> Vec<Entity> {
        let mut out = entities.to_vec();
        out.sort_by_key(|e| e.to_bits());
        out
    }

    #[test]
    fn modes_parse_and_the_drag_direction_decides() {
        for mode in BoxSelectMode::ALL {
            assert_eq!(BoxSelectMode::parse(mode.name()), Some(mode));
        }
        assert_eq!(
            MODE_CHOICES,
            BoxSelectMode::ALL.map(BoxSelectMode::name).as_slice()
        );
        assert!(
            BoxSelectMode::ByDirection.encloses(12.0),
            "a drag to the right encloses"
        );
        assert!(
            !BoxSelectMode::ByDirection.encloses(-12.0),
            "a drag to the left touches"
        );
        assert!(BoxSelectMode::Enclosed.encloses(-12.0));
        assert!(!BoxSelectMode::Touching.encloses(12.0));
        assert!(outline_dx(&[[10.0, 0.0], [11.0, 5.0], [4.0, 6.0], [20.0, 0.0]]) < 0.0);
        assert!(outline_dx(&[[10.0, 0.0], [16.0, 5.0], [4.0, 6.0]]) > 0.0);
        assert!(outline_dx(&[[10.0, 0.0]]).abs() < f32::EPSILON);
    }

    #[test]
    fn convex_hull_drops_inner_and_collinear_points() {
        let hull = convex_hull(&[
            [0.0, 0.0],
            [4.0, 0.0],
            [2.0, 0.0],
            [4.0, 4.0],
            [0.0, 4.0],
            [2.0, 2.0],
        ]);
        assert_eq!(hull.len(), 4, "{hull:?}");
        for corner in [[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]] {
            assert!(hull.contains(&corner), "{hull:?}");
        }
        assert_eq!(convex_hull(&[[1.0, 1.0], [1.0, 1.0]]).len(), 1);
    }

    #[test]
    fn pixel_regions_contain_cover_and_merge() {
        let rect = PixelRegion::rect((4, 0), (1, 2), 12, 8);
        assert!(rect.contains(1, 0) && rect.contains(4, 2));
        assert!(!rect.contains(5, 1) && !rect.contains(2, 3));
        assert!(rect.covers(1, 1, 5) && !rect.covers(1, 0, 5));
        let split = PixelRegion::from_spans(&[(2, 0, 3), (2, 3, 6), (4, 1, 2)]);
        assert!(split.covers(2, 0, 6), "adjacent spans merge");
        assert!(!split.contains(0, 3), "a gap row is empty");
        assert_eq!(split.spans().count(), 2);
        assert!(PixelRegion::rect((0, 0), (1, 1), 0, 8).is_empty());
    }

    /// GIZ-04: touching keeps today's rule; enclosing needs the whole footprint inside; include
    /// occluded counts objects with no visible pixel inside; the lasso follows the same rules.
    #[test]
    fn region_select_touches_encloses_and_includes_occluded() {
        let mut world = World::new();
        let (ids, [a, b, c]) = three_blocks(&mut world);
        // `d` is drawn nowhere (hidden behind `a`), with the footprint of a's block.
        let d = world.spawn_empty().id();
        let size = [12, 8];
        let prints = [
            block(a, 1.0, 1.0, 3.0, 3.0),
            block(b, 5.0, 1.0, 7.0, 3.0),
            block(c, 9.0, 5.0, 11.0, 7.0),
            block(d, 1.2, 1.2, 2.8, 2.8),
        ];
        // A box over all of a and the left half of b.
        let region = PixelRegion::rect((0, 0), (5, 3), 12, 8);
        let touch = RegionRule::default();
        assert_eq!(
            region_select(Some(&ids), &region, size, &prints, touch),
            by_bits([a, b])
        );
        assert_eq!(
            region_select(Some(&ids), &region, size, &prints, touch),
            ids.entities_in_rect((0, 0), (5, 3)),
            "touching is the id buffer's rule"
        );
        let enclose = RegionRule {
            enclose: true,
            occluded: false,
        };
        assert_eq!(
            region_select(Some(&ids), &region, size, &prints, enclose),
            [a],
            "b sticks out"
        );
        let enclose_all = RegionRule {
            enclose: true,
            occluded: true,
        };
        assert_eq!(
            region_select(Some(&ids), &region, size, &prints, enclose_all),
            by_bits([a, d])
        );
        let touch_all = RegionRule {
            enclose: false,
            occluded: true,
        };
        assert_eq!(
            region_select(Some(&ids), &region, size, &prints, touch_all),
            by_bits([a, b, d])
        );
        // Without an id buffer nothing is visible: only include occluded selects.
        assert!(region_select(None, &region, size, &prints, touch).is_empty());
        assert_eq!(
            region_select(None, &region, size, &prints, enclose_all),
            by_bits([a, d])
        );
        // A lasso triangle around a and the corner of b.
        let lasso = PixelRegion::lasso(&[[0.0, 0.0], [8.0, 0.0], [0.0, 8.0]], 12, 8);
        assert_eq!(
            region_select(Some(&ids), &lasso, size, &prints, touch),
            by_bits([a, b])
        );
        assert_eq!(region_select(Some(&ids), &lasso, size, &prints, enclose), [a]);
        assert_eq!(
            region_select(Some(&ids), &lasso, size, &prints, enclose_all),
            by_bits([a, d])
        );
    }

    #[test]
    fn enclosing_needs_every_corner_in_front_and_on_the_pane() {
        let mut world = World::new();
        let (ids, [a, b, c]) = three_blocks(&mut world);
        let size = [12, 8];
        let everything = PixelRegion::rect((0, 0), (11, 7), 12, 8);
        let prints = [
            Footprint {
                entity: a,
                corners: None,
            },
            block(b, 5.0, 1.0, 14.0, 3.0),
            block(c, 9.0, 5.0, 11.0, 7.0),
        ];
        let enclose = RegionRule {
            enclose: true,
            occluded: false,
        };
        assert_eq!(
            region_select(Some(&ids), &everything, size, &prints, enclose),
            [c],
            "a crosses the eye plane, b leaves the pane"
        );
        // An id-buffer entity with no footprint counts when all its pixels are inside.
        let no_prints = [block(c, 9.0, 5.0, 11.0, 7.0)];
        let left = PixelRegion::rect((0, 0), (7, 7), 12, 8);
        assert_eq!(
            region_select(Some(&ids), &left, size, &no_prints, enclose),
            by_bits([a, b])
        );
        let half_b = PixelRegion::rect((0, 0), (5, 7), 12, 8);
        assert_eq!(region_select(Some(&ids), &half_b, size, &no_prints, enclose), [a]);
    }
}
