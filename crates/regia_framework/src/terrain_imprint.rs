// SPDX-License-Identifier: MPL-2.0
//! Physics contact feed for terrain body imprints (ADR-16982).
//!
//! After each physics step this module turns the [`ContactForce`] messages between a terrain
//! collider chunk and a body carrying [`TerrainImprinter`] into one [`ImprintContact`] per body:
//! the body's plan-view outline, the summed and smoothed contact force, and its horizontal
//! velocity. `regia_terrain::step_terrain_imprint` consumes the queue later in the same fixed
//! step and writes the height edit.
//!
//! The feed does nothing while [`ImprintSettings::enabled`] is off.

use std::collections::BTreeMap;

use regia_app::prelude::*;
use regia_core::math::Vec3;
use regia_physics::{Collider, ColliderShape, ContactForce, PhysicsStep, ShapeAxis, Velocity};
use regia_scene::Transform;
use regia_scene::streaming::OriginOffset;
use regia_terrain::{ImprintContact, ImprintContacts, ImprintFootprint, ImprintSettings};

use crate::terrain_collider::TerrainColliderChunk;

/// Share of the new contact force taken into the smoothed load each fixed step. A landing lasts
/// one or two steps, so its force spike reaches the ground at about an eighth of its height while
/// a resting weight arrives in full within half a second.
pub const IMPRINT_LOAD_BLEND: f32 = 0.125;

/// Horizontal and vertical speed in m/s below which a body with no contact message this step
/// still counts as resting on the ground. A sleeping body raises no contact messages.
pub const IMPRINT_HOLD_SPEED_M_PER_S: f32 = 0.05;

/// Plan-view outline a body presses into the ground.
#[derive(Reflect, Clone, Copy, Debug, Default, PartialEq)]
#[reflect(Default)]
pub enum ImprintOutline {
    /// Derive the outline from the body's [`Collider`] shape: boxes give a box, spheres and
    /// upright capsules, cylinders and cones a disc, the same shapes lying on their side a box.
    /// Other shapes give no outline and the body leaves no mark.
    #[default]
    FromCollider,
    /// A box with these half sizes along the body's local X and Z axes, in meters.
    Box {
        /// Half sizes `[x, z]` in meters.
        half_extents: [f32; 2],
    },
    /// A disc of this radius in meters.
    Disc {
        /// Radius in meters.
        radius_m: f32,
    },
}

/// Marks a body whose contact with the terrain presses loose ground (ADR-16982).
///
/// The body needs a [`Collider`]; the feed turns on its contact-force messages when the component
/// is added (see [`enable_imprinter_contact_forces`]).
#[derive(Component, Reflect, Clone, Copy, Debug, Default, PartialEq)]
#[reflect(Component, Default)]
pub struct TerrainImprinter {
    /// Outline pressed into the ground.
    pub outline: ImprintOutline,
}

impl TerrainImprinter {
    /// An imprinter with a fixed box outline (half sizes along local X and Z, in meters).
    #[must_use]
    pub const fn boxed(half_extents: [f32; 2]) -> Self {
        Self {
            outline: ImprintOutline::Box { half_extents },
        }
    }

    /// An imprinter with a fixed disc outline.
    #[must_use]
    pub const fn disc(radius_m: f32) -> Self {
        Self {
            outline: ImprintOutline::Disc { radius_m },
        }
    }
}

/// What the feed did in its last fixed step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerrainImprintFeedStats {
    /// Contacts queued from contact-force messages of the step.
    pub fed: u32,
    /// Contacts repeated for bodies resting without a message.
    pub held: u32,
    /// Bodies in contact whose collider shape gives no outline.
    pub no_outline: u32,
}

/// State of the contact feed: the smoothed load of each body in contact.
#[derive(Resource, Debug, Default)]
pub struct TerrainImprintFeed {
    held: BTreeMap<u64, ImprintContact>,
    stats: TerrainImprintFeedStats,
}

impl TerrainImprintFeed {
    /// Counters of the last fixed step.
    #[must_use]
    pub fn stats(&self) -> TerrainImprintFeedStats {
        self.stats
    }

    /// Bodies the feed currently holds in contact with the terrain.
    #[must_use]
    pub fn bodies_in_contact(&self) -> usize {
        self.held.len()
    }
}

/// The plan-view outline of `shape`: footprint kind and half sizes `[x, z]` in meters (a disc
/// has its radius in both).
#[must_use]
pub fn collider_outline(shape: &ColliderShape) -> Option<(ImprintFootprint, [f32; 2])> {
    let lying = |axis: ShapeAxis, along: f32, radius: f32| match axis {
        ShapeAxis::Y => (ImprintFootprint::Disc, [radius, radius]),
        ShapeAxis::X => (ImprintFootprint::Box, [along, radius]),
        ShapeAxis::Z => (ImprintFootprint::Box, [radius, along]),
    };
    match shape {
        ColliderShape::Box { half_extents } => {
            Some((ImprintFootprint::Box, [half_extents.x, half_extents.z]))
        }
        ColliderShape::Sphere { radius } => Some((ImprintFootprint::Disc, [*radius, *radius])),
        ColliderShape::Capsule {
            half_height,
            radius,
            axis,
        } => Some(lying(*axis, half_height + radius, *radius)),
        ColliderShape::Cylinder {
            half_height,
            radius,
            axis,
        }
        | ColliderShape::Cone {
            half_height,
            radius,
            axis,
        } => Some(lying(*axis, *half_height, *radius)),
        _ => None,
    }
}

fn outline_of(imprinter: &TerrainImprinter, collider: &Collider) -> Option<(ImprintFootprint, [f32; 2])> {
    match imprinter.outline {
        ImprintOutline::FromCollider => collider_outline(&collider.shape),
        ImprintOutline::Box { half_extents } => Some((ImprintFootprint::Box, half_extents)),
        ImprintOutline::Disc { radius_m } => Some((ImprintFootprint::Disc, [radius_m, radius_m])),
    }
}

/// `FixedUpdate`, before the physics step: turns on contact-force messages for the collider of
/// every body that gained a [`TerrainImprinter`]. A collider that already raises them keeps its
/// threshold; one that did not gets a threshold of zero.
pub fn enable_imprinter_contact_forces(mut added: Query<&mut Collider, Added<TerrainImprinter>>) {
    for mut collider in &mut added {
        if !collider.active_events.contact_force {
            collider.active_events.contact_force = true;
            collider.contact_force_threshold = 0.0;
        }
    }
}

/// `FixedUpdate`, after the physics step and before `step_terrain_imprint`: queues one
/// [`ImprintContact`] per [`TerrainImprinter`] body touching a terrain collider chunk, in body
/// order.
///
/// The load is the sum of the body's contact forces against every chunk it touches, blended into
/// the load of the step before by [`IMPRINT_LOAD_BLEND`]. A body with no message this step that
/// has not moved (a sleeping body) repeats its last contact with no slip; one that moves without a
/// message has left the ground and is dropped.
#[tracing::instrument(skip_all, target = "regia_framework")]
pub fn feed_terrain_imprint_contacts(
    settings: Res<ImprintSettings>,
    mut feed: ResMut<TerrainImprintFeed>,
    mut contacts: ResMut<ImprintContacts>,
    mut forces: MessageReader<ContactForce>,
    origin: Option<Res<OriginOffset>>,
    chunks: Query<(), With<TerrainColliderChunk>>,
    bodies: Query<(&Transform, &Collider, Option<&Velocity>, &TerrainImprinter)>,
) {
    if !settings.enabled {
        forces.clear();
        if !feed.held.is_empty() {
            feed.held.clear();
        }
        feed.stats = TerrainImprintFeedStats::default();
        return;
    }

    // Sum the step's forces per body. The map orders bodies by entity bits whatever order the
    // messages arrived in.
    let mut loads: BTreeMap<u64, (Entity, f32)> = BTreeMap::new();
    for force in forces.read() {
        let body = if chunks.contains(force.entity_a) && bodies.contains(force.entity_b) {
            force.entity_b
        } else if chunks.contains(force.entity_b) && bodies.contains(force.entity_a) {
            force.entity_a
        } else {
            continue;
        };
        if force.total_force.is_finite() && force.total_force > 0.0 {
            loads.entry(body.to_bits()).or_insert((body, 0.0)).1 += force.total_force;
        }
    }
    if loads.is_empty() && feed.held.is_empty() {
        feed.stats = TerrainImprintFeedStats::default();
        return;
    }

    let offset = origin
        .as_deref()
        .map_or(Vec3::ZERO, |o| Vec3::from_array(o.0.map(|v| v as f32)));
    let mut stats = TerrainImprintFeedStats::default();
    let mut next: BTreeMap<u64, ImprintContact> = BTreeMap::new();

    for (&key, &(entity, raw_load)) in &loads {
        let Ok((transform, collider, velocity, imprinter)) = bodies.get(entity) else {
            continue;
        };
        let Some((footprint, half_extents)) = outline_of(imprinter, collider) else {
            stats.no_outline += 1;
            continue;
        };
        let before = feed.held.get(&key).map_or(0.0, |held| held.load_n);
        let load_n = before + (raw_load - before) * IMPRINT_LOAD_BLEND;
        let world = transform.translation + offset;
        let local_x = transform.rotation * Vec3::X;
        let slip = velocity.map_or(Vec3::ZERO, |v| v.linear);
        let contact = ImprintContact {
            body: key,
            center: [world.x, world.z],
            half_extents,
            axis: [local_x.x, local_x.z],
            footprint,
            load_n,
            slip_velocity: [slip.x, slip.z],
        };
        contacts.push(contact);
        next.insert(key, contact);
        stats.fed += 1;
    }

    // Bodies that touched the ground a step ago and sent nothing now: asleep, or gone.
    for (&key, held) in &feed.held {
        if next.contains_key(&key) {
            continue;
        }
        let Ok((transform, _, velocity, _)) = bodies.get(Entity::from_bits(key)) else {
            continue;
        };
        let speed = velocity.map_or(0.0, |v| v.linear.length());
        let world = transform.translation + offset;
        let moved = (world.x - held.center[0])
            .abs()
            .max((world.z - held.center[1]).abs());
        if speed >= IMPRINT_HOLD_SPEED_M_PER_S || moved > 1.0e-3 {
            continue;
        }
        let contact = ImprintContact {
            slip_velocity: [0.0, 0.0],
            ..*held
        };
        contacts.push(contact);
        next.insert(key, contact);
        stats.held += 1;
    }

    feed.held = next;
    feed.stats = stats;
}

/// Registers the imprint contact feed on `app`: the feed state, the terrain resources it reads
/// and writes, and the two `FixedUpdate` systems around the physics step.
pub(crate) fn add_terrain_imprint_feed(app: &mut App) {
    app.register_type::<TerrainImprinter>()
        .register_type::<ImprintOutline>()
        .init_resource::<TerrainImprintFeed>()
        .init_resource::<ImprintSettings>()
        .init_resource::<ImprintContacts>()
        .add_message::<ContactForce>()
        .add_systems(
            FixedUpdate,
            (
                enable_imprinter_contact_forces.before(PhysicsStep),
                feed_terrain_imprint_contacts
                    .after(PhysicsStep)
                    .before(regia_terrain::step_terrain_imprint),
            ),
        );
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use regia_app::{App, FixedTime, TimeUpdateStrategy};
    use regia_physics::{BodyKind, PhysicsPlugin, RigidBody};
    use regia_terrain::{
        CdlodConfig, DirtyRect, ImprintRuntime, Terrain, TerrainDeformation, TerrainLayers, TerrainPlugin,
    };

    use super::*;
    use crate::terrain_collider::{RuntimeTerrainCollider, RuntimeTerrainColliderPlugin};

    const SIDE: u32 = 129;

    fn app_with_flat_sand(enabled: bool) -> App {
        let mut app = App::new();
        app.insert_resource(TimeUpdateStrategy::ManualDuration(Duration::from_secs_f64(
            1.0 / 60.0,
        )));
        let mut fixed = FixedTime::default();
        fixed.hz = 60.0;
        app.insert_resource(fixed)
            .add_plugins((PhysicsPlugin, TerrainPlugin, RuntimeTerrainColliderPlugin));
        app.world_mut().resource_mut::<ImprintSettings>().enabled = enabled;
        let hf = regia_asset::Heightfield {
            width: SIDE,
            height: SIDE,
            samples: vec![32768; (SIDE * SIDE) as usize],
        };
        let terrain = Terrain::new(
            &hf,
            32.0,
            100.0,
            -50.0,
            CdlodConfig::default(),
            4,
            TerrainLayers::default(),
        )
        .expect("terrain");
        app.world_mut().spawn(terrain);
        app.update();
        assert!(app.world().resource::<RuntimeTerrainCollider>().is_synced());
        app
    }

    /// A 1 m box of 500 kg resting just above the ground at the world origin.
    fn spawn_crate(app: &mut App, ground_y: f32) -> Entity {
        app.world_mut()
            .spawn((
                Transform::from_translation(Vec3::new(0.0, ground_y + 0.52, 0.0)),
                RigidBody {
                    kind: BodyKind::Dynamic,
                    ..RigidBody::default()
                },
                Collider {
                    shape: ColliderShape::Box {
                        half_extents: Vec3::splat(0.5),
                    },
                    density: 500.0,
                    ..Collider::default()
                },
                Velocity::default(),
                TerrainImprinter::default(),
            ))
            .id()
    }

    fn ground_mm(app: &mut App) -> Vec<i32> {
        let mut q = app.world_mut().query::<&Terrain>();
        let map = q.single(app.world()).expect("terrain").map.clone();
        let rect = DirtyRect {
            col_start: 0,
            col_end: SIDE,
            row_start: 0,
            row_end: SIDE,
        };
        app.world()
            .resource::<TerrainDeformation>()
            .heights_mm_rect(&map, &rect)
    }

    #[test]
    fn outlines_follow_the_collider_shape() {
        let boxed = ColliderShape::Box {
            half_extents: Vec3::new(0.5, 0.2, 1.5),
        };
        assert_eq!(
            collider_outline(&boxed),
            Some((ImprintFootprint::Box, [0.5, 1.5]))
        );
        let ball = ColliderShape::Sphere { radius: 0.3 };
        assert_eq!(
            collider_outline(&ball),
            Some((ImprintFootprint::Disc, [0.3, 0.3]))
        );
        let log = ColliderShape::Cylinder {
            half_height: 2.0,
            radius: 0.25,
            axis: ShapeAxis::X,
        };
        assert_eq!(collider_outline(&log), Some((ImprintFootprint::Box, [2.0, 0.25])));
        let post = ColliderShape::Capsule {
            half_height: 1.0,
            radius: 0.2,
            axis: ShapeAxis::Y,
        };
        assert_eq!(
            collider_outline(&post),
            Some((ImprintFootprint::Disc, [0.2, 0.2]))
        );
    }

    #[test]
    fn dropped_crate_presses_sand_and_keeps_the_volume() {
        let mut app = app_with_flat_sand(true);
        let start = ground_mm(&mut app);
        let ground_y = start[0] as f32 / 1000.0;
        let crate_entity = spawn_crate(&mut app, ground_y);
        for _ in 0..240 {
            app.update();
        }
        let collider = app.world().get::<Collider>(crate_entity).expect("collider");
        assert!(
            collider.active_events.contact_force,
            "the feed did not turn on force messages"
        );

        let runtime = app.world().resource::<ImprintRuntime>();
        assert!(runtime.ops_total() > 0, "the crate made no imprint op");
        assert!(runtime.moved_volume_mm3() > 0);
        let sunk = runtime.sunk_depth_m(crate_entity.to_bits()).unwrap_or(0.0);
        assert!(sunk > 0.02, "the crate sank {sunk} m");

        let after = ground_mm(&mut app);
        let sum = |heights: &[i32]| heights.iter().map(|&h| i64::from(h)).sum::<i64>();
        assert_eq!(sum(&after), sum(&start), "the press changed the sum of heights");
        let mid = (SIDE / 2 * SIDE + SIDE / 2) as usize;
        assert!(
            after[mid] < start[mid],
            "the ground under the crate did not go down"
        );
        assert!(after.iter().zip(&start).any(|(a, b)| a > b), "no rim");
    }

    #[test]
    fn feed_is_idle_while_imprints_are_off() {
        let mut app = app_with_flat_sand(false);
        let start = ground_mm(&mut app);
        let ground_y = start[0] as f32 / 1000.0;
        spawn_crate(&mut app, ground_y);
        for _ in 0..120 {
            app.update();
        }
        assert!(app.world().resource::<ImprintContacts>().is_empty());
        assert_eq!(
            app.world().resource::<TerrainImprintFeed>().bodies_in_contact(),
            0
        );
        assert_eq!(app.world().resource::<ImprintRuntime>().ops_total(), 0);
        assert_eq!(app.world().resource::<TerrainDeformation>().journal_len(), 0);
        assert_eq!(ground_mm(&mut app), start);
    }
}
