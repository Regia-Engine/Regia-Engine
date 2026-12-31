// SPDX-License-Identifier: MPL-2.0
//! Deterministic 2D kinematic character controller on `regia_phys_core` queries (ADR-15739).
//!
//! Sweeps a vertical capsule (or circle when `half_height == 0`) through [`PhysicsWorld2d`] with
//! collide-and-slide, slope limits, autostep, snap-to-ground, ceiling detection, moving-platform
//! carry, and dynamic-body pushing. Every arithmetic operation uses deterministic scalar float
//! operations (`det_min`, `det_max`, `det_clamp`, `regia_phys_core::linalg::sqrt`, `det_sin_cos`).

use regia_core::math::Vec2;
use regia_ecs::prelude::*;
use regia_phys_core::BodyType;
use regia_phys_core::float::{det_clamp, det_max, det_min};
use regia_phys_core::linalg::{Vec3 as CoreVec3, sqrt as core_sqrt};

use super::queries::QueryFilter2d;
use super::shapes::ColliderShape2d;
use super::world::PhysicsWorld2d;

/// Minimum squared displacement worth sweeping.
const MOVE_EPS_SQ: f32 = 1.0e-10;

/// Settings for the 2D kinematic character controller ([`move_character_2d`]).
#[derive(Component, Reflect, Clone, Copy, Debug, PartialEq)]
#[reflect(Component, Default)]
pub struct CharacterBody2d {
    /// Capsule (or circle) radius.
    pub radius: f32,
    /// Half the distance between capsule cap centres (`0.0` for a circle).
    pub half_height: f32,
    /// Skin offset kept between the character and blocking geometry.
    pub skin_width: f32,
    /// Maximum walkable slope angle from horizontal, in radians (default ~45 degrees).
    pub max_slope_climb_angle: f32,
    /// Minimum slope angle that causes downhill sliding when standing on it, in radians.
    pub min_slope_slide_angle: f32,
    /// Maximum vertical step height the character can automatically climb while grounded (`0.0` off).
    pub step_height: f32,
    /// Maximum downward distance to snap onto ground when moving horizontally/downhill (`0.0` off).
    pub snap_to_ground: f32,
    /// World up direction (normalized internally; defaults to `+Y`).
    pub up: Vec2,
    /// Whether the character applies deterministic push impulses to dynamic bodies it hits.
    pub push_dynamic_bodies: bool,
    /// Character mass (kg) used to scale push impulses against dynamic bodies.
    pub mass: f32,
    /// Maximum collide-and-slide iterations per move.
    pub max_slide_iterations: u8,
}

impl Default for CharacterBody2d {
    fn default() -> Self {
        Self {
            radius: 0.3,
            half_height: 0.4,
            skin_width: 0.02,
            max_slope_climb_angle: core::f32::consts::FRAC_PI_4,
            min_slope_slide_angle: core::f32::consts::FRAC_PI_4,
            step_height: 0.3,
            snap_to_ground: 0.2,
            up: Vec2::Y,
            push_dynamic_bodies: true,
            mass: 70.0,
            max_slide_iterations: 4,
        }
    }
}

/// Result of one [`move_character_2d`] call.
#[derive(Clone, Debug, PartialEq)]
pub struct CharacterMove2d {
    /// Effective world-space XY displacement to add to the character's position (includes moving
    /// platform carry when standing on a moving body).
    pub translation: Vec2,
    /// True when the character rests on walkable ground after the move.
    pub grounded: bool,
    /// Walkable ground normal (or `Vec2::ZERO` when airborne).
    pub ground_normal: Vec2,
    /// Entity owning the ground collider, if grounded.
    pub ground_entity: Option<Entity>,
    /// Ground body velocity at the character's feet (already applied in `translation`).
    pub ground_velocity: Vec2,
    /// True when upward motion struck an overhead ceiling.
    pub ceiling_hit: bool,
    /// True when horizontal motion struck a wall or unwalkable steep obstacle.
    pub wall_hit: bool,
    /// True when resting on a slope steeper than `min_slope_slide_angle`.
    pub sliding: bool,
    /// Entities whose colliders were touched during this move, in deterministic encounter order.
    pub hits: Vec<Entity>,
}

#[inline]
fn normalize_2d(v: Vec2, fallback: Vec2) -> Vec2 {
    if !v.is_finite() {
        return fallback;
    }
    let l2 = v.x * v.x + v.y * v.y;
    if l2 > 1.0e-12 {
        let inv = 1.0 / core_sqrt(l2);
        Vec2::new(v.x * inv, v.y * inv)
    } else {
        fallback
    }
}

#[inline]
fn len_2d(v: Vec2) -> f32 {
    core_sqrt(det_max(v.x * v.x + v.y * v.y, 0.0))
}

#[inline]
fn cos_det(angle: f32) -> f32 {
    let a = if angle.is_finite() {
        det_clamp(angle, 0.0, core::f32::consts::FRAC_PI_2)
    } else {
        core::f32::consts::FRAC_PI_4
    };
    regia_core::math::det_sin_cos(a).1
}

#[inline]
fn character_shape(radius: f32, half_height: f32) -> ColliderShape2d {
    let r = if radius.is_finite() {
        det_max(radius, 1.0e-3)
    } else {
        0.3
    };
    let hh = if half_height.is_finite() {
        det_max(half_height, 0.0)
    } else {
        0.0
    };
    if hh <= 1.0e-5 {
        ColliderShape2d::Ball { radius: r }
    } else {
        ColliderShape2d::Capsule {
            half_height: hh,
            radius: r,
        }
    }
}

fn record_hit(hits: &mut Vec<Entity>, entity: Entity) {
    if !hits.contains(&entity) {
        hits.push(entity);
    }
}

/// Computes a body's linear velocity at `world_point` in 2D (`v + omega x r`).
fn body_velocity_at_2d(world: &PhysicsWorld2d, entity: Entity, world_point: Vec2) -> Vec2 {
    let Some(handle) = world.body_handle_of(entity) else {
        return Vec2::ZERO;
    };
    let Some(core_id) = world.core_body_of_handle(handle) else {
        return Vec2::ZERO;
    };
    let core = world.core_world();
    if !core.is_alive(core_id) || core.body_type(core_id) == BodyType::Static {
        return Vec2::ZERO;
    }
    let v = core.linear_velocity(core_id);
    let w = core.angular_velocity(core_id).z;
    let c = core.center_of_mass(core_id);
    let rx = world_point.x - c.x;
    let ry = world_point.y - c.y;
    Vec2::new(v.x - w * ry, v.y + w * rx)
}

/// The effective mass `a b / (a + b)` of two positive finite masses. The product overflows for a
/// very heavy pair whose effective mass is still in range; the reciprocal form covers those.
fn effective_mass(a: f32, b: f32) -> f32 {
    let product = a * b;
    if product.is_finite() {
        product / (a + b)
    } else {
        1.0 / (1.0 / a + 1.0 / b)
    }
}

/// Applies a bounded deterministic push impulse to a dynamic body hit by the character.
fn push_dynamic_body(
    world: &mut PhysicsWorld2d,
    entity: Entity,
    normal: Vec2,
    remaining_disp: Vec2,
    char_mass: f32,
    dt: f32,
) {
    if !(dt.is_finite() && dt > 0.0 && char_mass.is_finite() && char_mass > 0.0) {
        return;
    }
    let Some(handle) = world.body_handle_of(entity) else {
        return;
    };
    let Some(core_id) = world.core_body_of_handle(handle) else {
        return;
    };
    let core = world.core_world_mut();
    if !core.is_alive(core_id) || core.body_type(core_id) != BodyType::Dynamic {
        return;
    }
    let push_dir = Vec2::new(-normal.x, -normal.y);
    let approach = remaining_disp.dot(push_dir);
    if approach <= 0.0 {
        return;
    }
    let desired_speed = det_min(approach / dt, 10.0);
    let body_v = core.linear_velocity(core_id);
    let current_along = body_v.x * push_dir.x + body_v.y * push_dir.y;
    let delta_v = desired_speed - current_along;
    if delta_v <= 0.0 {
        return;
    }
    let body_mass = core.mass(core_id);
    if !(body_mass.is_finite() && body_mass > 0.0) {
        return;
    }
    let eff_mass = effective_mass(char_mass, body_mass);
    let impulse_mag = eff_mass * delta_v;
    core.wake_body(core_id);
    core.apply_linear_impulse(
        core_id,
        CoreVec3::new(push_dir.x * impulse_mag, push_dir.y * impulse_mag, 0.0),
    );
}

/// Probes downward from `pos` to find ground within `probe_dist`.
fn probe_ground(
    world: &PhysicsWorld2d,
    shape: &ColliderShape2d,
    pos: Vec2,
    up: Vec2,
    probe_dist: f32,
    filter: QueryFilter2d,
) -> Option<(Entity, Vec2, f32)> {
    let down = Vec2::new(-up.x, -up.y);
    let hit = world.shape_cast(shape, pos, 0.0, down, probe_dist, filter)?;
    let n = if hit.normal == Vec2::ZERO { up } else { hit.normal };
    Some((hit.entity, n, hit.toi))
}

struct SweepCtx<'a> {
    shape: &'a ColliderShape2d,
    skin: f32,
    up: Vec2,
    climb_cos: f32,
    slide_cos: f32,
    max_iters: u8,
    push_dynamic: bool,
    char_mass: f32,
    dt: f32,
    filter: QueryFilter2d,
}

/// Runs iterative collide-and-slide along `disp` starting from `start`, returning the final
/// position and hit flags.
fn sweep_and_slide(
    world: &mut PhysicsWorld2d,
    ctx: &SweepCtx<'_>,
    start: Vec2,
    disp: Vec2,
    max_iters: u8,
    push_dynamic: bool,
    hits: &mut Vec<Entity>,
) -> (Vec2, bool, Vec2, Option<Entity>, bool, bool, bool) {
    let mut pos = start;
    let mut remaining = disp;
    let mut grounded = false;
    let mut ground_normal = Vec2::ZERO;
    let mut ground_entity = None;
    let mut ceiling_hit = false;
    let mut wall_hit = false;
    let mut sliding = false;
    let iters = max_iters.max(1);

    for _ in 0..iters {
        let len_sq = remaining.x * remaining.x + remaining.y * remaining.y;
        if len_sq <= MOVE_EPS_SQ {
            break;
        }
        let dist = core_sqrt(len_sq);
        let dir = Vec2::new(remaining.x / dist, remaining.y / dist);
        let Some(hit) = world.shape_cast(ctx.shape, pos, 0.0, dir, dist + ctx.skin, ctx.filter) else {
            pos += remaining;
            break;
        };

        record_hit(hits, hit.entity);
        let n = if hit.normal == Vec2::ZERO {
            Vec2::new(-dir.x, -dir.y)
        } else {
            hit.normal
        };

        // Advance up to skin clearance before the surface.
        let safe_travel = det_max(hit.toi - ctx.skin, 0.0);
        let clamped_travel = det_min(safe_travel, dist);
        pos += Vec2::new(dir.x * clamped_travel, dir.y * clamped_travel);

        let leftover_dist = det_max(dist - clamped_travel, 0.0);
        let leftover = Vec2::new(dir.x * leftover_dist, dir.y * leftover_dist);

        if push_dynamic {
            push_dynamic_body(world, hit.entity, n, leftover, ctx.char_mass, ctx.dt);
        }

        let up_dot = n.dot(ctx.up);
        if up_dot >= ctx.climb_cos {
            grounded = true;
            ground_normal = n;
            ground_entity = Some(hit.entity);
        } else if up_dot > 0.1 {
            wall_hit = true;
            if up_dot < ctx.slide_cos {
                sliding = true;
            }
        } else if up_dot <= -0.5 {
            ceiling_hit = true;
        } else {
            wall_hit = true;
        }

        // Remove velocity component going into the blocking plane.
        let into = leftover.dot(n);
        if into < 0.0 {
            remaining = Vec2::new(leftover.x - n.x * into, leftover.y - n.y * into);
        } else {
            remaining = leftover;
        }
    }

    (
        pos,
        grounded,
        ground_normal,
        ground_entity,
        ceiling_hit,
        wall_hit,
        sliding,
    )
}

/// Attempts an up-forward-down autostep from `base_pos` over a blocking horizontal move `horiz`.
fn try_autostep(
    world: &PhysicsWorld2d,
    ctx: &SweepCtx<'_>,
    base_pos: Vec2,
    horiz: Vec2,
    step_height: f32,
) -> Option<(Vec2, Entity, Vec2)> {
    let h_len = len_2d(horiz);
    if step_height <= ctx.skin || h_len <= 1.0e-5 {
        return None;
    }
    // 1. Sweep up by `step_height`.
    let up_travel = match world.shape_cast(
        ctx.shape,
        base_pos,
        0.0,
        ctx.up,
        step_height + ctx.skin,
        ctx.filter,
    ) {
        Some(hit) => det_max(hit.toi - ctx.skin, 0.0),
        None => step_height,
    };
    if up_travel <= ctx.skin {
        return None;
    }
    let lifted = base_pos + Vec2::new(ctx.up.x * up_travel, ctx.up.y * up_travel);

    // 2. Sweep forward by `horiz`.
    let h_dir = Vec2::new(horiz.x / h_len, horiz.y / h_len);
    let fwd_travel = match world.shape_cast(ctx.shape, lifted, 0.0, h_dir, h_len + ctx.skin, ctx.filter) {
        Some(hit) => det_max(hit.toi - ctx.skin, 0.0),
        None => h_len,
    };
    if fwd_travel <= 1.0e-4 {
        return None;
    }
    let advanced = lifted + Vec2::new(h_dir.x * fwd_travel, h_dir.y * fwd_travel);

    // 3. Sweep down to land on the step surface.
    let down = Vec2::new(-ctx.up.x, -ctx.up.y);
    let down_hit = world.shape_cast(ctx.shape, advanced, 0.0, down, up_travel + ctx.skin, ctx.filter)?;
    let n = if down_hit.normal == Vec2::ZERO {
        ctx.up
    } else {
        down_hit.normal
    };
    if n.dot(ctx.up) < ctx.climb_cos {
        return None;
    }
    let drop_dist = det_max(down_hit.toi - ctx.skin, 0.0);
    let landed = advanced + Vec2::new(down.x * drop_dist, down.y * drop_dist);
    Some((landed, down_hit.entity, n))
}

/// Moves a 2D capsule (or circle) character through `world`, resolving collisions with slide,
/// slope checks, autostep, ground snap, moving-platform carry, and dynamic-body pushing.
#[tracing::instrument(skip_all, target = "regia_physics")]
pub fn move_character_2d(
    world: &mut PhysicsWorld2d,
    settings: &CharacterBody2d,
    position: Vec2,
    desired_translation: Vec2,
    exclude_entity: Option<Entity>,
    dt: f32,
) -> CharacterMove2d {
    if !position.is_finite() || !desired_translation.is_finite() {
        return CharacterMove2d {
            translation: Vec2::ZERO,
            grounded: false,
            ground_normal: Vec2::ZERO,
            ground_entity: None,
            ground_velocity: Vec2::ZERO,
            ceiling_hit: false,
            wall_hit: false,
            sliding: false,
            hits: Vec::new(),
        };
    }

    let up = normalize_2d(settings.up, Vec2::Y);
    let skin = if settings.skin_width.is_finite() {
        det_clamp(settings.skin_width, 1.0e-4, 0.25)
    } else {
        0.02
    };
    let climb_cos = cos_det(settings.max_slope_climb_angle);
    let slide_cos = cos_det(settings.min_slope_slide_angle);
    let shape = character_shape(settings.radius, settings.half_height);
    let filter = QueryFilter2d {
        exclude_sensors: true,
        exclude_entity,
        ..QueryFilter2d::default()
    };

    let ctx = SweepCtx {
        shape: &shape,
        skin,
        up,
        climb_cos,
        slide_cos,
        max_iters: settings.max_slide_iterations,
        push_dynamic: settings.push_dynamic_bodies,
        char_mass: settings.mass,
        dt,
        filter,
    };

    let mut hits: Vec<Entity> = Vec::new();
    let mut pos = position;

    // 1. Pre-move ground probe for moving-platform carry and initial grounded state.
    let foot_offset = det_max(settings.half_height, 0.0) + det_max(settings.radius, 1.0e-3);
    let pre_probe = probe_ground(world, &shape, pos, up, skin * 2.5, filter);
    let was_grounded = pre_probe.is_some_and(|(_, n, _)| n.dot(up) >= climb_cos);
    if let Some((g_ent, g_norm, _)) = pre_probe
        && g_norm.dot(up) >= climb_cos
    {
        let foot_pt = pos - Vec2::new(up.x * foot_offset, up.y * foot_offset);
        let gv = body_velocity_at_2d(world, g_ent, foot_pt);
        if dt.is_finite() && dt > 0.0 {
            let carry = Vec2::new(gv.x * dt, gv.y * dt);
            if carry.x * carry.x + carry.y * carry.y > MOVE_EPS_SQ {
                let (carried_pos, ..) = sweep_and_slide(world, &ctx, pos, carry, 2, false, &mut hits);
                pos = carried_pos;
            }
        }
    }

    let pre_move_pos = pos;
    let up_component = desired_translation.dot(up);
    let horiz_desired = Vec2::new(
        desired_translation.x - up.x * up_component,
        desired_translation.y - up.y * up_component,
    );

    // 2. Main collide-and-slide sweep.
    let (mut new_pos, mut grounded, mut ground_normal, mut ground_entity, ceiling_hit, mut wall_hit, sliding) =
        sweep_and_slide(
            world,
            &ctx,
            pos,
            desired_translation,
            ctx.max_iters,
            ctx.push_dynamic,
            &mut hits,
        );

    // 3. Autostep if horizontally impeded while grounded and step_height > 0.
    let step_h = if settings.step_height.is_finite() {
        det_max(settings.step_height, 0.0)
    } else {
        0.0
    };
    if wall_hit && (was_grounded || grounded) && step_h > skin && up_component <= 0.01 {
        let moved_h = Vec2::new(
            (new_pos.x - pre_move_pos.x) - up.x * ((new_pos - pre_move_pos).dot(up)),
            (new_pos.y - pre_move_pos.y) - up.y * ((new_pos - pre_move_pos).dot(up)),
        );
        if len_2d(moved_h) + 1.0e-3 < len_2d(horiz_desired)
            && let Some((stepped_pos, step_ent, step_norm)) =
                try_autostep(world, &ctx, pre_move_pos, horiz_desired, step_h)
        {
            let stepped_h = Vec2::new(
                (stepped_pos.x - pre_move_pos.x) - up.x * ((stepped_pos - pre_move_pos).dot(up)),
                (stepped_pos.y - pre_move_pos.y) - up.y * ((stepped_pos - pre_move_pos).dot(up)),
            );
            if len_2d(stepped_h) > len_2d(moved_h) + 1.0e-4 {
                new_pos = stepped_pos;
                grounded = true;
                ground_entity = Some(step_ent);
                ground_normal = step_norm;
                wall_hit = false;
                record_hit(&mut hits, step_ent);
            }
        }
    }

    // 4. Snap to ground when moving downhill/horizontally off walkable ground.
    let snap_dist = if settings.snap_to_ground.is_finite() {
        det_max(settings.snap_to_ground, 0.0)
    } else {
        0.0
    };
    if !grounded
        && was_grounded
        && up_component <= 0.0
        && snap_dist > 0.0
        && let Some((ent, norm, toi)) = probe_ground(world, &shape, new_pos, up, snap_dist + skin, filter)
        && norm.dot(up) >= climb_cos
    {
        let drop = det_max(toi - skin, 0.0);
        new_pos -= Vec2::new(up.x * drop, up.y * drop);
        grounded = true;
        ground_entity = Some(ent);
        ground_normal = norm;
        record_hit(&mut hits, ent);
    }

    // 5. Final resting ground check when motion was tiny or purely horizontal.
    if !grounded
        && up_component <= 0.0
        && let Some((ent, norm, _)) = probe_ground(world, &shape, new_pos, up, skin * 2.0, filter)
        && norm.dot(up) >= climb_cos
    {
        grounded = true;
        ground_entity = Some(ent);
        ground_normal = norm;
        record_hit(&mut hits, ent);
    }

    let ground_velocity = if let Some(ent) = ground_entity {
        let foot_pt = new_pos - Vec2::new(up.x * foot_offset, up.y * foot_offset);
        body_velocity_at_2d(world, ent, foot_pt)
    } else {
        Vec2::ZERO
    };

    CharacterMove2d {
        translation: new_pos - position,
        grounded,
        ground_normal,
        ground_entity,
        ground_velocity,
        ceiling_hit,
        wall_hit,
        sliding,
        hits,
    }
}

/// Returns `true` when a vertical 2D capsule of `(radius, half_height)` centered at `center` can
/// rise vertically by `rise` (plus `skin`) without hitting non-sensor geometry.
#[must_use]
pub fn capsule_has_headroom_2d(
    world: &PhysicsWorld2d,
    radius: f32,
    half_height: f32,
    center: Vec2,
    rise: f32,
    skin: f32,
    exclude_entity: Option<Entity>,
) -> bool {
    if !center.is_finite() || !rise.is_finite() || rise <= 0.0 {
        return true;
    }
    let skin = if skin.is_finite() { det_max(skin, 0.0) } else { 0.0 };
    let shape = character_shape(radius, half_height);
    let filter = QueryFilter2d {
        exclude_sensors: true,
        exclude_entity,
        ..QueryFilter2d::default()
    };
    let Some(hit) = world.shape_cast(&shape, center, 0.0, Vec2::Y, rise + skin, filter) else {
        return true;
    };
    // Ignore a floor contact below the capsule (normal pointing up).
    if hit.started_overlapping && hit.normal.y > 0.5 {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The effective mass of two finite masses is at most the lighter one, so a heavy pair still
    /// pushes where the product of the masses leaves the `f32` range. An infinite impulse would be
    /// refused by the solver and the push lost.
    #[test]
    fn a_very_heavy_pair_still_pushes() {
        let mut world = PhysicsWorld2d::default();
        world.set_gravity(Vec2::ZERO);
        let entity = Entity::from_raw_u32(3).expect("an index");
        let at = regia_scene::Transform::default();
        world.add_body(
            entity,
            &super::super::RigidBody2d::default(),
            &at,
            super::super::Velocity2d::default(),
        );
        let heavy = super::super::Collider2d {
            density: 1.0e20,
            ..super::super::Collider2d::ball(1.0)
        };
        world.add_collider(entity, &heavy, &at).expect("collider");
        push_dynamic_body(&mut world, entity, Vec2::NEG_X, Vec2::X, 1.0e20, 1.0 / 60.0);
        let handle = world.body_handle_of(entity).expect("handle");
        let core_id = world.core_body_of_handle(handle).expect("core body");
        let v = world.core_world_mut().linear_velocity(core_id);
        assert!(v.x.is_finite(), "pushed velocity {}", v.x);
        assert!(v.x > 0.0 && v.x <= 10.0, "pushed velocity {}", v.x);
    }
}
