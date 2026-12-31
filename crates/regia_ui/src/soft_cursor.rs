// SPDX-License-Identifier: MPL-2.0
//! Software cursor for gamepads over pointer-only UI (ADR-273 I10, ADR-1842).
//!
//! When enabled, a stick moves a cursor over the window and the right trigger acts as the primary
//! button, so menus built for a mouse work with a pad. [`step_cursor`] is the pure movement rule
//! (dead zone, a squared response curve for fine control near the center, clamping to the window);
//! [`drive_soft_cursor`] feeds the result into [`UiPointer`] so hover, press, drag and click run
//! through the normal pointer path. The cursor is drawn by the layout-overlay pass as a small
//! cross on top of the sorted draw list, and a move, an activate or a mouse takeover refreshes
//! that tail without rebuilding widget quads. A real mouse movement hides it again.
//!
//! An easing cursor snaps (`docs/specs/ui-default-design.md` § 5): once the stick is let go or held
//! below [`SoftCursor::snap_release`], the cursor moves just inside the nearest focusable node
//! within [`SoftCursor::snap_radius`] and that node holds it. Inside the node a light push still
//! moves it; a push past the release threshold frees it, and the node it left takes it again only
//! after the cursor has been out of its radius or back on it. Nodes a click could not reach
//! (disabled, hidden, clipped away, covered or outside the top input layer) never take it, and
//! nothing does while the trigger is held, so a drag ends where the player put it.
//!
//! The agent surface is `ui.soft_cursor` (`book/agents/ui-soft-cursor.md`).

use regia_app::prelude::*;
use regia_ecs::ecs::system::{SystemParam, SystemState};
use regia_platform::{ButtonState, GamepadAxis, GamepadAxisChanged, GamepadButton, GamepadButtonChanged};

use crate::color::UiColor;
use crate::draw::UiQuad;
use crate::focus::{FocusMode, Focusable, in_scope};
use crate::interaction::{HitNodes, UiPointer, pointer_hit, window_rects};
use crate::node::{ComputedNode, Disabled, DisabledSubtree, NodeStyle};
use crate::scale::UiScales;

/// Half the length of the drawn cross, in physical px.
const CROSS_HALF: f32 = 9.0;
/// Thickness of the drawn cross, in physical px.
const CROSS_THICK: f32 = 3.0;
/// Draw depth: above the debug overlay.
const CURSOR_Z: f32 = 2.0e6;
/// How far inside a node's edge a snap lands, in physical px (at most half the node).
const SNAP_INSET: f32 = 8.0;

/// Which stick moves the cursor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorStick {
    /// The left stick.
    Left,
    /// The right stick.
    #[default]
    Right,
}

/// The software cursor's settings and state.
#[derive(Resource, Debug, Clone, PartialEq)]
pub struct SoftCursor {
    /// Master switch.
    pub enabled: bool,
    /// Position in physical px.
    pub pos: [f32; 2],
    /// Full-deflection speed in physical px per second.
    pub speed: f32,
    /// Stick dead zone, `0..1`.
    pub dead_zone: f32,
    /// Which stick drives it.
    pub stick: CursorStick,
    /// Whether the cursor is shown and driving the pointer (set by stick movement, cleared by a
    /// real mouse move).
    pub active: bool,
    /// Whether an easing cursor snaps onto a nearby focusable node.
    pub snap: bool,
    /// How far from a node's visible rect the cursor still snaps to it, in physical px.
    pub snap_radius: f32,
    /// Stick deflection, `0..1`, from which the cursor is free of every node (never below
    /// [`Self::dead_zone`]).
    pub snap_release: f32,
    snap_target: Option<Entity>,
    /// The node the player pushed away from: no snap target while the cursor stays near it.
    released: Option<Entity>,
    /// The cursor moved and has not been checked at rest since.
    settle: bool,
    stick_value: [f32; 2],
    trigger_down: bool,
}

impl SoftCursor {
    /// The focusable node that holds the cursor, if any. `None` while the cursor is not shown.
    pub fn snap_target(&self) -> Option<Entity> {
        self.snap_target.filter(|_| self.active)
    }

    /// Puts the cursor at `pos` (physical px), free of any node, and shows it when it is enabled.
    /// It stays exactly there until the stick moves it.
    pub fn place(&mut self, pos: [f32; 2]) {
        self.pos = pos;
        self.active = self.enabled;
        self.let_go();
    }

    fn let_go(&mut self) {
        self.snap_target = None;
        self.released = None;
        self.settle = false;
    }

    /// One step: moves the cursor for `stick` over `dt` seconds, then snaps it. `held` is whether
    /// the trigger is down or changed this step, which keeps the cursor off any new node.
    fn advance(&mut self, stick: [f32; 2], dt: f32, bounds: [f32; 2], held: bool, nodes: &SnapWorld) {
        self.pos = step_cursor(self.pos, stick, dt, self.speed, self.dead_zone, bounds);
        if !self.snap || nodes.game_only() {
            if self.snap_target.is_some() || self.released.is_some() || self.settle {
                self.let_go();
            }
            return;
        }
        let push = (finite(stick[0]).powi(2) + finite(stick[1]).powi(2)).sqrt();
        let dead_zone = finite(self.dead_zone).clamp(0.0, 0.95);
        let radius = finite(self.snap_radius).max(0.0);
        let moving = push > dead_zone;
        if moving
            && let Some(node) = self.released
            && nodes
                .visible(node, bounds)
                .is_none_or(|rect| distance_sq(self.pos, rect) > radius * radius)
        {
            self.released = None;
        }
        if moving && push >= finite(self.snap_release) {
            if let Some(node) = self.snap_target.take() {
                self.released = Some(node);
            }
            self.settle = !held;
        } else if held || !(moving || self.settle) {
            // At rest or dragging: the node keeps the cursor only while it is there to hold it.
            if let Some(node) = self.snap_target
                && nodes
                    .visible(node, bounds)
                    .is_none_or(|rect| distance_sq(self.pos, rect) > 0.0)
            {
                self.snap_target = None;
            }
            self.settle = false;
        } else {
            self.settle = moving;
            let found = nodes.nearest(self.pos, radius, bounds, self.snap_target, self.released);
            self.snap_target = found.map(|f| f.entity);
            if let Some(found) = found {
                self.pos = found.point;
                self.released = None;
            }
        }
    }
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

/// The point of `rect` nearest to `p`, at least `inset` px inside it.
fn nearest_point(p: [f32; 2], rect: [f32; 4], inset: f32) -> [f32; 2] {
    let axis = |i: usize| {
        let inset = inset.min(rect[i + 2] * 0.5);
        let (min, max) = (rect[i] + inset, rect[i] + rect[i + 2] - inset);
        p[i].min(max).max(min)
    };
    [axis(0), axis(1)]
}

fn distance_sq(p: [f32; 2], rect: [f32; 4]) -> f32 {
    let q = nearest_point(p, rect, 0.0);
    (p[0] - q[0]).powi(2) + (p[1] - q[1]).powi(2)
}

fn intersection(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    let (x, y) = (a[0].max(b[0]), a[1].max(b[1]));
    let (w, h) = (
        (a[0] + a[2]).min(b[0] + b[2]) - x,
        (a[1] + a[3]).min(b[1] + b[3]) - y,
    );
    (w > 0.0 && h > 0.0).then_some([x, y, w, h])
}

type SnapNode = (
    Entity,
    &'static ComputedNode,
    Option<&'static crate::tween::UiLayoutBox>,
    Option<&'static crate::world_target::UiTargetNode>,
    Option<&'static FocusMode>,
    Option<&'static NodeStyle>,
);

/// The ECS view snapping reads: the focusable nodes and what decides whether a click reaches them.
#[derive(SystemParam)]
pub struct SnapWorld<'w, 's> {
    focusables: Query<'w, 's, SnapNode, (With<Focusable>, Without<Disabled>)>,
    hit_nodes: HitNodes<'w, 's>,
    parents: Query<'w, 's, &'static ChildOf>,
    disabled_subtrees: Query<'w, 's, (), With<DisabledSubtree>>,
    layers: Option<Res<'w, crate::layers::InputLayers>>,
    renderer: Option<Res<'w, crate::render::SharedUiRenderer>>,
}

/// A node the cursor can snap to, and where it would land.
#[derive(Debug, Clone, Copy)]
struct Snap {
    entity: Entity,
    point: [f32; 2],
    rect: [f32; 4],
    distance_sq: f32,
    center_sq: f32,
    z: f32,
    paint_order: u32,
}

impl Snap {
    /// The order of preference, best first: distance to the visible rect; under the cursor, the
    /// topmost node; then distance to the center, reading order and the topmost node. Entity ids
    /// take no part, so the choice does not depend on spawn order.
    fn order(&self, other: &Self) -> std::cmp::Ordering {
        let topmost = || {
            other
                .z
                .total_cmp(&self.z)
                .then(other.paint_order.cmp(&self.paint_order))
        };
        self.distance_sq
            .total_cmp(&other.distance_sq)
            .then_with(|| {
                if self.distance_sq == 0.0 {
                    topmost()
                } else {
                    std::cmp::Ordering::Equal
                }
            })
            .then_with(|| self.center_sq.total_cmp(&other.center_sq))
            .then_with(|| self.rect[1].total_cmp(&other.rect[1]))
            .then_with(|| self.rect[0].total_cmp(&other.rect[0]))
            .then_with(topmost)
    }
}

impl SnapWorld<'_, '_> {
    /// Whether the top input layer leaves input to the game.
    fn game_only(&self) -> bool {
        self.layers
            .as_ref()
            .is_some_and(|l| l.mode() == crate::layers::LayerInputMode::GameOnly)
    }

    fn top_root(&self) -> Option<Entity> {
        self.layers.as_ref().and_then(|l| l.top_root())
    }

    /// The part of `entity` the cursor can be on inside a window of `bounds`, if it takes a snap.
    fn visible(&self, entity: Entity, bounds: [f32; 2]) -> Option<[f32; 4]> {
        self.visible_part(self.focusables.get(entity).ok()?, bounds)
    }

    fn visible_part(
        &self,
        (entity, node, layout, tag, mode, style): (
            Entity,
            &ComputedNode,
            Option<&crate::tween::UiLayoutBox>,
            Option<&crate::world_target::UiTargetNode>,
            Option<&FocusMode>,
            Option<&NodeStyle>,
        ),
        bounds: [f32; 2],
    ) -> Option<[f32; 4]> {
        if mode == Some(&FocusMode::None) || style.is_some_and(|s| s.0.display == crate::style::Display::None)
        {
            return None;
        }
        let (rect, clip) = crate::tween::hit_rects(node, layout);
        let (rect, clip) = window_rects(rect, clip, tag)?;
        let rect = intersection(intersection(rect, clip)?, [0.0, 0.0, bounds[0], bounds[1]])?;
        let open = self
            .top_root()
            .is_none_or(|root| in_scope(&self.parents, root, entity))
            && !crate::node::subtree_disabled(entity, &self.parents, &self.disabled_subtrees);
        open.then_some(rect)
    }

    /// Whether a click at `point` lands on `entity`, something inside it or something it is in.
    fn reaches(&self, entity: Entity, point: [f32; 2]) -> bool {
        pointer_hit(
            &self.hit_nodes,
            &self.parents,
            &self.disabled_subtrees,
            self.top_root(),
            self.renderer.as_deref(),
            point,
        )
        .is_none_or(|hit| in_scope(&self.parents, entity, hit) || in_scope(&self.parents, hit, entity))
    }

    /// The best node within `radius` of `pos`. `held` keeps the cursor at its edge instead of
    /// being entered again; `released` counts only with the cursor on it.
    fn nearest(
        &self,
        pos: [f32; 2],
        radius: f32,
        bounds: [f32; 2],
        held: Option<Entity>,
        released: Option<Entity>,
    ) -> Option<Snap> {
        let mut best: Option<Snap> = None;
        for item in &self.focusables {
            let (entity, node) = (item.0, item.1);
            let Some(rect) = self.visible_part(item, bounds) else {
                continue;
            };
            let distance_sq = distance_sq(pos, rect);
            if distance_sq > radius * radius || (distance_sq > 0.0 && released == Some(entity)) {
                continue;
            }
            let point = if distance_sq == 0.0 {
                pos
            } else {
                nearest_point(pos, rect, if held == Some(entity) { 0.0 } else { SNAP_INSET })
            };
            let center = [rect[0] + rect[2] * 0.5, rect[1] + rect[3] * 0.5];
            let found = Snap {
                entity,
                point,
                rect,
                distance_sq,
                center_sq: (center[0] - pos[0]).powi(2) + (center[1] - pos[1]).powi(2),
                z: node.z,
                paint_order: node.paint_order,
            };
            if best.is_none_or(|b| found.order(&b).is_lt()) && self.reaches(entity, point) {
                best = Some(found);
            }
        }
        best
    }
}

/// Moves the cursor of `world` as a stick held at `stick` for `dt` seconds and then let go would,
/// snap included, and shows it (the agent path, `ui.soft_cursor { nudge }`). A cursor that is not
/// enabled only moves.
pub fn nudge_cursor(world: &mut World, stick: [f32; 2], dt: f32, bounds: [f32; 2]) {
    let Some(mut cursor) = world.get_resource::<SoftCursor>().cloned() else {
        return;
    };
    if !cursor.enabled {
        cursor.pos = step_cursor(cursor.pos, stick, dt, cursor.speed, cursor.dead_zone, bounds);
        world.insert_resource(cursor);
        return;
    }
    if !cursor.active {
        cursor.let_go();
    }
    let mut state = SystemState::<SnapWorld>::new(world);
    if let Ok(nodes) = state.get(world) {
        let held = cursor.trigger_down;
        cursor.advance(stick, dt, bounds, held, &nodes);
        cursor.advance([0.0; 2], 0.0, bounds, held, &nodes);
    }
    cursor.active = true;
    world.insert_resource(cursor);
}

impl Default for SoftCursor {
    fn default() -> Self {
        Self {
            enabled: false,
            pos: [0.0; 2],
            speed: 900.0,
            dead_zone: 0.15,
            stick: CursorStick::Right,
            active: false,
            snap: true,
            snap_radius: 40.0,
            snap_release: 0.5,
            snap_target: None,
            released: None,
            settle: false,
            stick_value: [0.0; 2],
            trigger_down: false,
        }
    }
}

/// Moves `pos` for a stick deflection (`x` right, `y` up, each `-1..1`) over `dt` seconds. The
/// radial dead zone is rescaled so movement starts smoothly at the edge of the dead zone, the
/// magnitude is squared for fine control, and the result is clamped to `0..=bounds`.
pub fn step_cursor(
    pos: [f32; 2],
    stick: [f32; 2],
    dt: f32,
    speed: f32,
    dead_zone: f32,
    bounds: [f32; 2],
) -> [f32; 2] {
    let (sx, sy) = (
        finite(stick[0]).clamp(-1.0, 1.0),
        finite(stick[1]).clamp(-1.0, 1.0),
    );
    let dz = finite(dead_zone).clamp(0.0, 0.95);
    let len = (sx * sx + sy * sy).sqrt();
    let mag = len.min(1.0);
    let dt = finite(dt).max(0.0);
    let mut out = pos;
    if mag > dz {
        let scaled = (mag - dz) / (1.0 - dz);
        let response = scaled * scaled;
        // Direction from the stick; stick y is up, screen y is down.
        let (dx, dy) = (sx / len, -sy / len);
        out[0] += dx * response * finite(speed).max(0.0) * dt;
        out[1] += dy * response * finite(speed).max(0.0) * dt;
    }
    [
        finite(out[0]).clamp(0.0, finite(bounds[0]).max(0.0)),
        finite(out[1]).clamp(0.0, finite(bounds[1]).max(0.0)),
    ]
}

/// `PreUpdate`, after the platform pointer: moves the cursor and presses the primary button.
pub fn drive_soft_cursor(
    mut cursor: ResMut<SoftCursor>,
    mut pointer: ResMut<UiPointer>,
    mut axes: MessageReader<GamepadAxisChanged>,
    mut buttons: MessageReader<GamepadButtonChanged>,
    mut mouse: MessageReader<regia_platform::CursorMoved>,
    scales: Res<UiScales>,
    real: Res<regia_app::RealTime>,
    nodes: SnapWorld,
) {
    let _span = tracing::trace_span!("ui_soft_cursor").entered();
    if !cursor.enabled {
        axes.clear();
        buttons.clear();
        mouse.clear();
        if cursor.active {
            cursor.active = false;
            cursor.let_go();
        }
        // Its events are dropped while it is off, so a release would never be seen.
        if cursor.stick_value != [0.0; 2] {
            cursor.stick_value = [0.0; 2];
        }
        if cursor.trigger_down {
            cursor.trigger_down = false;
            pointer.primary_down = false;
        }
        return;
    }
    let (xa, ya) = match cursor.stick {
        CursorStick::Left => (GamepadAxis::LeftStickX, GamepadAxis::LeftStickY),
        CursorStick::Right => (GamepadAxis::RightStickX, GamepadAxis::RightStickY),
    };
    for e in axes.read() {
        if e.axis == xa {
            cursor.stick_value[0] = e.value;
        } else if e.axis == ya {
            cursor.stick_value[1] = e.value;
        }
    }
    let mut trigger_changed = false;
    for e in buttons.read() {
        if e.button == GamepadButton::RightTrigger {
            let down = e.state == ButtonState::Pressed;
            if down != cursor.trigger_down {
                cursor.trigger_down = down;
                trigger_changed = true;
            }
        }
    }
    if mouse.read().count() > 0 && cursor.active {
        cursor.active = false;
        cursor.let_go();
        if cursor.trigger_down {
            cursor.trigger_down = false;
            pointer.primary_down = false;
        }
        return;
    }
    let moving = cursor.stick_value[0].abs().max(cursor.stick_value[1].abs()) > cursor.dead_zone;
    if !cursor.active && !moving && !trigger_changed {
        return;
    }
    if !cursor.active {
        cursor.active = true;
        cursor.let_go();
        // Start where the real pointer was, so the cursor does not jump.
        if let Some(p) = pointer.cursor {
            cursor.pos = p;
        } else {
            cursor.pos = [scales.window_size[0] * 0.5, scales.window_size[1] * 0.5];
        }
    }
    let dt = real.delta().as_secs_f32();
    let (stick, held) = (cursor.stick_value, cursor.trigger_down || trigger_changed);
    cursor.advance(stick, dt, scales.window_size, held, &nodes);
    pointer.cursor = Some(cursor.pos);
    pointer.cursor_from_touch = false;
    if trigger_changed {
        pointer.primary_down = cursor.trigger_down;
    }
}

/// The two bars of the drawn cross, or nothing while the cursor is inactive. Called by the
/// overlay pass of the extractor.
pub fn cursor_quads(world: &World) -> Vec<UiQuad> {
    let Some(c) = world.get_resource::<SoftCursor>() else {
        return Vec::new();
    };
    if !c.enabled || !c.active {
        return Vec::new();
    }
    let [x, y] = c.pos;
    let color = UiColor([1.0, 1.0, 1.0, 0.95]);
    let outline = UiColor([0.0, 0.0, 0.0, 0.8]);
    let mut out = Vec::new();
    for (pad, col) in [(1.5, outline), (0.0, color)] {
        let half = CROSS_HALF + pad;
        let thick = CROSS_THICK + 2.0 * pad;
        for (pos, size) in [
            ([x - half, y - thick * 0.5], [half * 2.0, thick]),
            ([x - thick * 0.5, y - half], [thick, half * 2.0]),
        ] {
            out.push(UiQuad {
                z: CURSOR_Z,
                ..UiQuad::fill(pos, size, col)
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::node::Interactable;

    const WIN: [f32; 2] = [1920.0, 1080.0];

    #[test]
    fn dead_zone_holds_still() {
        let p = [100.0, 100.0];
        assert_eq!(step_cursor(p, [0.1, 0.1], 1.0, 900.0, 0.15, WIN), p);
        assert_eq!(step_cursor(p, [0.0, 0.0], 1.0, 900.0, 0.15, WIN), p);
    }

    #[test]
    fn full_deflection_moves_at_full_speed_and_y_is_up() {
        let p = step_cursor([100.0, 100.0], [1.0, 0.0], 0.5, 800.0, 0.0, WIN);
        assert!((p[0] - 500.0).abs() < 1e-3 && p[1] == 100.0, "{p:?}");
        let p = step_cursor([100.0, 100.0], [0.0, 1.0], 0.5, 800.0, 0.0, WIN);
        assert_eq!(p[1], 0.0, "up clamps at the top: {p:?}");
        let p = step_cursor([100.0, 100.0], [0.0, -1.0], 0.5, 800.0, 0.0, WIN);
        assert!((p[1] - 500.0).abs() < 1e-3, "{p:?}");
    }

    #[test]
    fn response_is_squared_past_the_dead_zone() {
        let half = step_cursor([0.0, 500.0], [0.575, 0.0], 1.0, 1000.0, 0.15, WIN)[0];
        // (0.575 - 0.15) / 0.85 = 0.5, squared 0.25.
        assert!((half - 250.0).abs() < 0.5, "{half}");
    }

    #[test]
    fn clamps_to_the_window_and_ignores_garbage() {
        let p = step_cursor([1900.0, 1070.0], [1.0, -1.0], 10.0, 1000.0, 0.0, WIN);
        assert_eq!(p, [1920.0, 1080.0]);
        let p = step_cursor(
            [5.0, 5.0],
            [f32::NAN, f32::INFINITY],
            f32::NAN,
            f32::NAN,
            f32::NAN,
            WIN,
        );
        assert_eq!(p, [5.0, 5.0]);
        assert_eq!(
            step_cursor([5.0, 5.0], [1.0, 0.0], 1.0, 100.0, 0.0, [0.0, 0.0]),
            [0.0, 0.0]
        );
    }

    #[test]
    fn diagonal_is_not_faster_than_straight() {
        let straight = step_cursor([500.0, 500.0], [1.0, 0.0], 1.0, 100.0, 0.0, WIN);
        let diag = step_cursor([500.0, 500.0], [1.0, 1.0], 1.0, 100.0, 0.0, WIN);
        let d = ((diag[0] - 500.0).powi(2) + (diag[1] - 500.0).powi(2)).sqrt();
        assert!((d - (straight[0] - 500.0)).abs() < 1e-3);
    }

    #[test]
    fn drawn_only_while_active() {
        let mut world = World::new();
        assert!(cursor_quads(&world).is_empty());
        world.insert_resource(SoftCursor {
            enabled: true,
            ..SoftCursor::default()
        });
        assert!(cursor_quads(&world).is_empty(), "inactive");
        world.resource_mut::<SoftCursor>().active = true;
        assert_eq!(cursor_quads(&world).len(), 4);
    }

    fn platform_messages(app: &mut App) {
        app.add_message::<regia_platform::WindowResized>()
            .add_message::<regia_platform::WindowScaleFactorChanged>()
            .add_message::<regia_platform::CursorMoved>()
            .add_message::<regia_platform::MouseButtonInput>()
            .add_message::<regia_platform::TouchInput>()
            .add_message::<regia_platform::MouseWheel>()
            .add_message::<regia_platform::KeyboardInput>()
            .add_message::<regia_platform::ImeEvent>();
    }

    /// A stick move refreshes the cursor tail and leaves the widget draw list's generation alone.
    #[test]
    fn stick_move_does_not_rebuild_widget_quads() {
        use std::time::Duration;

        use regia_platform::{GamepadAxis, GamepadAxisChanged};

        use crate::prelude::*;
        use crate::render::SharedUiRenderer;

        let mut app = App::new();
        app.add_plugins(UiPlugin::code_only());
        platform_messages(&mut app);
        let world = app.world_mut();
        world.resource_mut::<UiScales>().window_size = [1280.0, 720.0];
        let root = world
            .spawn((
                UiRoot::default(),
                NodeStyle::new(Style {
                    size: [Dimension::Percent(100.0), Dimension::Percent(100.0)],
                    ..Default::default()
                }),
            ))
            .id();
        let panel = world
            .spawn((
                UiNode,
                NodeStyle::new(Style {
                    size: [Dimension::Points(80.0), Dimension::Points(24.0)],
                    ..Default::default()
                }),
            ))
            .id();
        world.entity_mut(root).add_child(panel);
        for _ in 0..4 {
            app.update();
        }
        {
            let world = app.world_mut();
            {
                let mut cursor = world.resource_mut::<SoftCursor>();
                cursor.enabled = true;
                cursor.dead_zone = 0.0;
                cursor.speed = 800.0;
            }
            world.resource_mut::<UiPointer>().cursor = Some([100.0, 100.0]);
            world.resource_mut::<UiScales>().window_size = [1280.0, 720.0];
            world.write_message(GamepadAxisChanged {
                device: 1,
                axis: GamepadAxis::RightStickX,
                value: 1.0,
            });
        }
        // A fresh detect sees every settled widget as changed. One scheduled frame at 500 ms
        // is the measurement: full stick, no dead zone, 800 px/s moves x by 400.
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
            Duration::from_millis(500),
        ));
        let snap = |app: &App| {
            let renderer = app.world().resource::<SharedUiRenderer>().lock();
            (renderer.quads_generation(), renderer.subtree_walks())
        };
        let (generation, walks) = snap(&app);
        app.update();
        let pos = app.world().resource::<SoftCursor>().pos;
        assert!(
            (pos[0] - 500.0).abs() < 1e-2 && (pos[1] - 100.0).abs() < 1e-2,
            "stick steps the cursor from the pointer: {pos:?}"
        );
        assert!(!app.world().resource::<crate::extract::UiDamage>().0);
        let (generation2, walks2) = snap(&app);
        assert_eq!(
            (generation2, walks2),
            (generation, walks),
            "cursor move must not rebuild widgets: generation {generation}->{generation2}, walks {walks}->{walks2}"
        );
        let followed = app
            .world()
            .resource::<SharedUiRenderer>()
            .lock()
            .quads()
            .iter()
            .any(|quad| quad.z > 1.0e6 && (quad.pos[0] - 500.0).abs() < 20.0);
        assert!(followed, "the cross follows the cursor without a widget rebuild");
    }

    /// An app whose cursor is enabled over a 1280x720 window, stepping 16 ms a frame.
    /// The pad cursor takes the pointer over from a finger, so hover works again.
    #[test]
    fn the_pad_cursor_is_no_touch_position() {
        let mut app = snap_app();
        app.world_mut().resource_mut::<UiPointer>().cursor_from_touch = true;
        let _ = hold(&mut app, [0.3, 0.0]);
        assert!(!app.world().resource::<UiPointer>().cursor_from_touch);
    }

    fn snap_app() -> App {
        use crate::prelude::*;

        let mut app = App::new();
        app.add_plugins(UiPlugin::code_only());
        platform_messages(&mut app);
        app.insert_resource(regia_app::TimeUpdateStrategy::ManualDuration(
            std::time::Duration::from_millis(16),
        ));
        app.update();
        app.world_mut().resource_mut::<UiScales>().window_size = [1280.0, 720.0];
        app.world_mut().resource_mut::<SoftCursor>().enabled = true;
        app
    }

    fn at(rect: [f32; 4]) -> ComputedNode {
        ComputedNode {
            rect,
            clip_rect: rect,
            scale: 1.0,
            ..Default::default()
        }
    }

    fn button(app: &mut App, rect: [f32; 4]) -> Entity {
        app.world_mut()
            .spawn((Focusable::default(), Interactable::default(), at(rect)))
            .id()
    }

    /// Puts the free cursor at `pos`.
    fn put(app: &mut App, pos: [f32; 2]) {
        app.world_mut().resource_mut::<SoftCursor>().place(pos);
    }

    /// Holds the right stick at `stick` (y up) for one frame.
    fn hold(app: &mut App, stick: [f32; 2]) -> (Option<Entity>, [f32; 2]) {
        for (axis, value) in [
            (GamepadAxis::RightStickX, stick[0]),
            (GamepadAxis::RightStickY, stick[1]),
        ] {
            app.world_mut().write_message(GamepadAxisChanged {
                device: 1,
                axis,
                value,
            });
        }
        app.update();
        let cursor = app.world().resource::<SoftCursor>();
        assert_eq!(app.world().resource::<UiPointer>().cursor, Some(cursor.pos));
        (cursor.snap_target(), cursor.pos)
    }

    /// A slight push to the right, then the stick let go.
    fn ease(app: &mut App) -> (Option<Entity>, [f32; 2]) {
        hold(app, [0.3, 0.0]);
        hold(app, [0.0, 0.0])
    }

    #[test]
    fn soft_cursor_snaps_inside_the_radius() {
        let mut app = snap_app();
        let b = button(&mut app, [200.0, 100.0, 80.0, 30.0]);
        put(&mut app, [150.0, 115.0]);
        let (target, pos) = ease(&mut app);
        assert_eq!(target, None, "50 px away is outside the default radius of 40");
        assert!(pos[0] > 150.0 && pos[0] < 151.0, "{pos:?}");

        put(&mut app, [170.0, 115.0]);
        let (target, pos) = ease(&mut app);
        assert_eq!(target, Some(b));
        assert_eq!(
            pos,
            [208.0, 115.0],
            "just inside the near edge, not at the center"
        );
        assert_eq!(hold(&mut app, [0.0, 0.0]), (Some(b), pos), "and rests there");
        let (target, moved) = hold(&mut app, [0.3, 0.0]);
        assert_eq!(target, Some(b));
        assert!(
            moved[0] > pos[0] && moved[0] < pos[0] + 1.0,
            "fine moves work on the node"
        );

        // A full push goes by: only an easing cursor is taken.
        put(&mut app, [170.0, 95.0]);
        for _ in 0..3 {
            assert_eq!(hold(&mut app, [1.0, 0.0]).0, None);
        }
        // The radius is a setting.
        app.world_mut().resource_mut::<SoftCursor>().snap_radius = 10.0;
        put(&mut app, [170.0, 115.0]);
        assert_eq!(ease(&mut app).0, None);
    }

    #[test]
    fn soft_cursor_releases_on_push_away() {
        let mut app = snap_app();
        let b = button(&mut app, [200.0, 100.0, 80.0, 30.0]);
        put(&mut app, [190.0, 115.0]);
        assert_eq!(ease(&mut app), (Some(b), [208.0, 115.0]));
        // A slight push cannot leave: the edge holds.
        for _ in 0..60 {
            assert_eq!(hold(&mut app, [-0.3, 0.0]).0, Some(b));
        }
        // A clear one does, from its first frame.
        let start = app.world().resource::<SoftCursor>().pos;
        let (target, pos) = hold(&mut app, [-1.0, 0.0]);
        assert_eq!(target, None);
        assert!(
            (start[0] - pos[0] - 14.4).abs() < 1e-3,
            "at full speed: {start:?} {pos:?}"
        );
        let (_, pos) = hold(&mut app, [-1.0, 0.0]);
        assert!(pos[0] < 200.0, "off the button: {pos:?}");
        // Let go within the radius, it stays where the player left it.
        assert_eq!(hold(&mut app, [0.0, 0.0]), (None, pos));
        assert_eq!(hold(&mut app, [-0.3, 0.0]).0, None);
        // Out of the radius and back, the button takes it again.
        for _ in 0..4 {
            hold(&mut app, [-1.0, 0.0]);
        }
        let (target, pos) = hold(&mut app, [0.0, 0.0]);
        assert!(target.is_none() && pos[0] < 160.0, "{pos:?}");
        for _ in 0..4 {
            hold(&mut app, [1.0, 0.0]);
        }
        assert_eq!(ease(&mut app).0, Some(b));
    }

    #[test]
    fn soft_cursor_ignores_disabled_and_hidden() {
        use crate::style::{Display, Style};

        let rect = [200.0, 100.0, 80.0, 30.0];
        let taken = |app: &mut App| {
            put(app, [180.0, 115.0]);
            ease(app).0
        };
        let mut app = snap_app();
        let b = button(&mut app, rect);
        app.world_mut().entity_mut(b).insert(Disabled);
        assert_eq!(taken(&mut app), None, "disabled");
        app.world_mut().entity_mut(b).remove::<Disabled>();
        assert_eq!(taken(&mut app), Some(b), "enabled");

        let panel = app.world_mut().spawn(DisabledSubtree).id();
        app.world_mut().entity_mut(b).insert(ChildOf(panel));
        assert_eq!(taken(&mut app), None, "inside a disabled panel");
        app.world_mut().entity_mut(b).remove::<ChildOf>();

        app.world_mut().entity_mut(b).insert(NodeStyle::new(Style {
            display: Display::None,
            ..Default::default()
        }));
        assert_eq!(taken(&mut app), None, "display: none");
        app.world_mut().entity_mut(b).remove::<NodeStyle>();

        app.world_mut().entity_mut(b).insert(ComputedNode {
            clip_rect: [0.0, 0.0, 100.0, 100.0],
            ..at(rect)
        });
        assert_eq!(taken(&mut app), None, "scrolled out of view");
        app.world_mut().entity_mut(b).insert(at([200.0, 100.0, 0.0, 0.0]));
        assert_eq!(taken(&mut app), None, "no area");
        app.world_mut().entity_mut(b).insert(at(rect));

        app.world_mut().entity_mut(b).insert(FocusMode::None);
        assert_eq!(taken(&mut app), None, "not focusable by a pointer");
        app.world_mut().entity_mut(b).remove::<FocusMode>();

        let cover = app
            .world_mut()
            .spawn((
                Interactable::default(),
                ComputedNode {
                    z: 5.0,
                    ..at([190.0, 90.0, 100.0, 50.0])
                },
            ))
            .id();
        assert_eq!(taken(&mut app), None, "hidden behind another node");
        app.world_mut().entity_mut(cover).despawn();

        // A node that goes away under a resting cursor lets it go without moving it.
        assert_eq!(taken(&mut app), Some(b));
        let pos = app.world().resource::<SoftCursor>().pos;
        app.world_mut().entity_mut(b).insert(Disabled);
        assert_eq!(hold(&mut app, [0.0, 0.0]), (None, pos));
    }

    #[test]
    fn soft_cursor_snap_off_keeps_the_old_path() {
        let script: Vec<[f32; 2]> = [
            ([1.0, 0.0], 4),
            ([0.4, 0.1], 10),
            ([0.0, 0.0], 3),
            ([-0.2, -0.3], 12),
            ([0.0, 0.0], 3),
        ]
        .into_iter()
        .flat_map(|(stick, frames)| std::iter::repeat_n(stick, frames))
        .collect();
        let run = |snap: bool| {
            let mut app = snap_app();
            let b = button(&mut app, [200.0, 100.0, 80.0, 30.0]);
            app.world_mut().resource_mut::<SoftCursor>().snap = snap;
            put(&mut app, [120.0, 90.0]);
            let path: Vec<_> = script.iter().map(|stick| hold(&mut app, *stick)).collect();
            (b, path)
        };
        let mut pos = [120.0, 90.0];
        let (_, off) = run(false);
        for (stick, (target, at)) in script.iter().zip(&off) {
            pos = step_cursor(pos, *stick, 0.016, 900.0, 0.15, [1280.0, 720.0]);
            assert_eq!((*target, *at), (None, pos), "exactly the movement rule");
        }
        let (b, on) = run(true);
        assert_eq!(on.last().and_then(|(target, _)| *target), Some(b));
        assert_ne!(
            on.last().map(|l| l.1),
            off.last().map(|l| l.1),
            "the switch matters"
        );
    }

    #[test]
    fn two_equal_targets_snap_deterministically() {
        // Above and below, then left and right of the cursor, at exactly the same distance.
        let cases = [
            (
                [180.0, 145.0],
                [[200.0, 100.0, 60.0, 30.0], [200.0, 160.0, 60.0, 30.0]],
            ),
            (
                [215.0, 80.0],
                [[140.0, 100.0, 60.0, 30.0], [230.0, 100.0, 60.0, 30.0]],
            ),
        ];
        for (from, [first, second]) in cases {
            for swapped in [false, true] {
                let mut app = snap_app();
                let expected = if swapped {
                    button(&mut app, second);
                    button(&mut app, first)
                } else {
                    let expected = button(&mut app, first);
                    button(&mut app, second);
                    expected
                };
                app.world_mut().resource_mut::<SoftCursor>().snap_radius = 60.0;
                put(&mut app, from);
                // Straight up or right on the line of symmetry keeps the distances equal.
                let along = if from[0] < 200.0 { [0.2, 0.0] } else { [0.0, 0.2] };
                let (target, _) = hold(&mut app, along);
                assert_eq!(target, Some(expected), "spawn order swapped: {swapped}");
            }
        }
    }

    /// Turning the cursor off with the trigger and the stick held: the press ends, and the stick
    /// value read before does not move the cursor when it comes back.
    #[test]
    fn disabling_releases_the_press_and_the_stick() {
        let mut world = World::new();
        world.insert_resource(SoftCursor {
            enabled: true,
            ..SoftCursor::default()
        });
        world.init_resource::<UiPointer>();
        world.insert_resource(UiScales {
            window_size: [1280.0, 720.0],
            ..Default::default()
        });
        world.init_resource::<regia_app::RealTime>();
        world.init_resource::<Messages<GamepadAxisChanged>>();
        world.init_resource::<Messages<GamepadButtonChanged>>();
        world.init_resource::<Messages<regia_platform::CursorMoved>>();
        let mut schedule = Schedule::default();
        schedule.add_systems(drive_soft_cursor);
        let axis = match world.resource::<SoftCursor>().stick {
            CursorStick::Left => GamepadAxis::LeftStickX,
            CursorStick::Right => GamepadAxis::RightStickX,
        };
        world.write_message(GamepadAxisChanged {
            device: 1,
            axis,
            value: 1.0,
        });
        world.write_message(GamepadButtonChanged {
            device: 1,
            button: GamepadButton::RightTrigger,
            state: ButtonState::Pressed,
            value: 1.0,
        });
        schedule.run(&mut world);
        assert!(world.resource::<UiPointer>().primary_down, "the trigger presses");
        world.resource_mut::<SoftCursor>().enabled = false;
        schedule.run(&mut world);
        assert!(!world.resource::<UiPointer>().primary_down, "the press ends");
        world.clear_trackers();
        schedule.run(&mut world);
        assert!(
            !world.is_resource_changed::<SoftCursor>(),
            "an idle disabled cursor"
        );
        world.resource_mut::<SoftCursor>().enabled = true;
        schedule.run(&mut world);
        assert!(!world.resource::<SoftCursor>().active, "no stick moved since");
    }
}
