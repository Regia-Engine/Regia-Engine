// SPDX-License-Identifier: MIT-0
//! The battlefield: a 2 km heightfield, static props and two armies of multi-part units.

use regia_core::math::{Quat, Vec3};
use regia_detsim::math;
use regia_ecs::prelude::*;
use regia_net::replication::NetVelocity;
use regia_net::{Replicate, Replicated};
use regia_physics::{
    Collider, ColliderShape, CollisionLayer, LayerEntry, LayerFile, PhysicsLayers, RigidBody, Velocity,
};
use regia_scene::Transform;
use regia_scene::components::Name;
use regia_terrain::TerrainMap;

use crate::config::ArmyConfig;
use crate::render::ArmyMeshes;

/// Side of the square terrain in metres.
pub const TERRAIN_SIZE: f32 = 2048.0;
/// Heightmap samples along one side (8 m apart).
pub const TERRAIN_SAMPLES: u32 = 257;
/// Waypoints lie within this distance of the map center, so the armies meet and collide.
pub const BATTLE_RADIUS: f32 = 200.0;
/// Static props around the battle.
pub const PROPS: usize = 300;
/// Chassis types. Each has its own collider and mesh; units of a type share both.
pub const UNIT_TYPES: usize = 5;
/// Full health of a unit.
pub const UNIT_HP: u32 = 100;

/// Ownership groups of the contract shape.
pub const CONTRACT_GROUPS: usize = 8;
/// Stationary defensive units per group in the contract shape.
pub const DEFENDERS_PER_GROUP: usize = 4;
/// Distance of each contract group's base from the map center.
pub const BASE_RADIUS: f32 = 260.0;

/// Ownership groups of a run: two teams by default, eight in the contract shape.
#[must_use]
pub fn groups(config: &ArmyConfig) -> usize {
    if config.contract { CONTRACT_GROUPS } else { 2 }
}

/// Collision bodies the contract counts in its second window at 200 and 400 craft (mean).
pub const CONTRACT_BODIES: (f32, f32) = (347.0, 594.0);

/// Static props of a run: [`PROPS`], or in the contract shape as many as bring the collision
/// bodies (craft, defenders, ground and props) to [`CONTRACT_BODIES`].
#[must_use]
pub fn props(config: &ArmyConfig) -> usize {
    if config.contract {
        let bodies = crate::config::contract_rate(config.units, CONTRACT_BODIES.0, CONTRACT_BODIES.1);
        (bodies.round() as usize).saturating_sub(config.units + defenders(config) + 1)
    } else {
        PROPS
    }
}

/// Stationary defenders of a run (none outside the contract shape).
#[must_use]
pub fn defenders(config: &ArmyConfig) -> usize {
    if config.contract {
        CONTRACT_GROUPS * DEFENDERS_PER_GROUP
    } else {
        0
    }
}

/// The collision layer of units.
pub const UNIT_LAYER: u16 = 1;
/// The collision layer of terrain and props.
pub const WORLD_LAYER: u16 = 2;

/// A `SplitMix64` step: the value for `seed` and up to two indices. Stateless, so a value does
/// not depend on how many were drawn before it.
#[must_use]
pub fn mix(seed: u64, a: u64, b: u64) -> u64 {
    let mut z = seed
        .wrapping_add(a.wrapping_mul(0x9E37_79B9_7F4A_7C15))
        .wrapping_add(b.wrapping_mul(0xD1B5_4A32_D192_ED03))
        .wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// [`mix`] as a number in `[0, 1)`.
#[must_use]
pub fn unit_random(seed: u64, a: u64, b: u64) -> f32 {
    // 24 bits: every value is exact in f32 and below 1.
    (mix(seed, a, b) >> 40) as f32 / (1u32 << 24) as f32
}

/// A point of the battle disc for `seed` and two indices (height 0).
#[must_use]
pub fn battle_point(seed: u64, a: u64, b: u64) -> Vec3 {
    let angle = unit_random(seed, a, b.wrapping_mul(2)) * std::f32::consts::TAU;
    let radius = BATTLE_RADIUS * math::sqrt(unit_random(seed, a, b.wrapping_mul(2) + 1));
    Vec3::new(math::cos(angle) * radius, 0.0, math::sin(angle) * radius)
}

/// A rotation of `angle` radians about +Y, built with the pinned [`math`] functions.
///
/// `Quat::from_rotation_y` takes its sine and cosine from the platform's libm, which rounds some
/// inputs differently on macOS than on Linux or Windows; a lockstep scene must not depend on it.
#[must_use]
pub fn yaw(angle: f32) -> Quat {
    let (s, c) = math::sin_cos(angle * 0.5);
    Quat::from_xyzw(0.0, s, 0.0, c)
}

/// A rotation of `angle` radians about +X, built with the pinned [`math`] functions (see [`yaw`]).
#[must_use]
pub fn pitch(angle: f32) -> Quat {
    let (s, c) = math::sin_cos(angle * 0.5);
    Quat::from_xyzw(s, 0.0, 0.0, c)
}

/// Dimensions of one chassis type (half extents in metres).
#[must_use]
pub fn chassis_half(kind: usize) -> Vec3 {
    const HALF: [Vec3; UNIT_TYPES] = [
        Vec3::new(1.5, 0.55, 2.4),
        Vec3::new(1.2, 0.5, 1.9),
        Vec3::new(1.8, 0.7, 2.9),
        Vec3::new(1.4, 0.8, 2.2),
        Vec3::new(1.0, 0.45, 1.6),
    ];
    HALF[kind % UNIT_TYPES]
}

/// The collider of one chassis type: a wedge-shaped convex hull (types 0-2) or a compound of hull
/// and cabin boxes (types 3 and 4).
#[must_use]
pub fn chassis_shape(kind: usize) -> ColliderShape {
    let half = chassis_half(kind);
    if kind % UNIT_TYPES < 3 {
        // The upper deck is shorter and narrower than the floor.
        let deck = Vec3::new(half.x * 0.8, half.y, half.z * 0.7);
        let points = [(half, -half.y), (deck, half.y)]
            .into_iter()
            .flat_map(|(ring, y)| {
                [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)]
                    .map(|(x, z)| Vec3::new(ring.x * x, y, ring.z * z))
            })
            .collect();
        return ColliderShape::ConvexHull { points };
    }
    let cabin = Vec3::new(half.x * 0.7, half.y * 0.5, half.z * 0.5);
    ColliderShape::Compound {
        shapes: vec![
            (Transform::default(), ColliderShape::Box { half_extents: half }),
            (
                Transform::from_translation(Vec3::new(0.0, half.y + cabin.y, 0.0)),
                ColliderShape::Box { half_extents: cabin },
            ),
        ],
    }
}

/// The terrain heights.
#[derive(Resource)]
pub struct Battlefield(pub TerrainMap);

impl Battlefield {
    /// Rolling hills (about 14 m of relief) with a phase from `seed`.
    ///
    /// # Errors
    /// The message of the terrain map's own check.
    pub fn new(seed: u64) -> Result<Self, String> {
        let n = TERRAIN_SAMPLES;
        let step = TERRAIN_SIZE / (n - 1) as f32;
        let phase = |i: u64| unit_random(seed, 7, i) * std::f32::consts::TAU;
        let (p0, p1, p2) = (phase(0), phase(1), phase(2));
        let heights = (0..n * n)
            .map(|i| {
                let (x, z) = ((i % n) as f32 * step, (i / n) as f32 * step);
                4.0 * math::sin(x * 0.021 + p0) * math::cos(z * 0.017 + p1)
                    + 2.2 * math::sin(x * 0.047 + z * 0.039 + p2)
            })
            .collect();
        TerrainMap::from_heights(n, n, heights, TERRAIN_SIZE, 1.0, 0.0)
            .map(Self)
            .map_err(|e| e.to_string())
    }

    /// `point` moved onto the ground, `above` metres higher.
    #[must_use]
    pub fn on_ground(&self, point: Vec3, above: f32) -> Vec3 {
        Vec3::new(point.x, self.0.sample_bilinear(point.x, point.z) + above, point.z)
    }
}

/// Every unit, in index order: the moving craft first, then the stationary defenders. Systems walk
/// this list, so their order never depends on storage.
#[derive(Resource, Debug, Clone)]
pub struct Army(pub Vec<Entity>);

/// A unit's fixed facts and battle state.
#[derive(Component, Debug, Clone)]
pub struct Unit {
    /// Position in the army list, 0-based; also the order every system works in.
    pub index: usize,
    /// Ownership group; every other group is an enemy.
    pub group: u8,
    /// Mesh color: the group's parity.
    pub team: u8,
    /// A defender: a static body that aims and fires but never drives.
    pub stationary: bool,
    /// Ticks until a destroyed unit returns at full health; 0 while it is in the battle. Outside
    /// the contract shape a destroyed unit returns at once.
    pub down: u32,
    /// Chassis type.
    pub kind: usize,
    /// Where the unit drives to.
    pub waypoint: Vec3,
    /// Waypoints taken so far (the Rust patrol's index).
    pub leg: u32,
    /// Cruise speed in m/s.
    pub speed: f32,
    /// Ticks until the weapon may fire again.
    pub cooldown: u32,
    /// Health left; a unit at 0 returns at full health.
    pub hp: u32,
    /// World heading of the turret in radians.
    pub aim: f32,
}

/// The parts of a unit that turn every tick.
#[derive(Component, Debug, Clone, Copy)]
pub struct UnitParts {
    /// The turret, child of the chassis.
    pub turret: Entity,
    /// The barrel, child of the turret.
    pub barrel: Entity,
    /// The wheels, children of the chassis.
    pub wheels: [Entity; 4],
}

/// The replicated battle state of a unit.
#[derive(Component, Clone, Debug, PartialEq, Default, Replicate)]
pub struct UnitNet {
    /// Health left.
    pub hp: u32,
    /// World heading of the turret in radians.
    pub aim: f32,
}

/// Units and world collide with each other and units with units; queries of either layer see both.
///
/// # Errors
/// The message of the layer table's own check.
pub fn layers() -> Result<PhysicsLayers, String> {
    let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
    let file = LayerFile {
        layers: LayerEntry::from_names(["default", "units", "world"]),
        collides: vec![
            pair("units", "units"),
            pair("units", "world"),
            pair("default", "default"),
        ],
        queries: vec![
            pair("units", "units"),
            pair("units", "world"),
            pair("default", "default"),
        ],
    };
    PhysicsLayers::from_file(&file).map_err(|e| e.to_string())
}

/// Spawns terrain, props and units. With [`ArmyMeshes`] present every part gets its mesh.
pub fn spawn_battle(world: &mut World) {
    let _span = tracing::info_span!("army_spawn").entered();
    let config = world.resource::<ArmyConfigRes>().0.clone();
    let meshes = world.get_resource::<ArmyMeshes>().cloned();
    world.resource_scope(|world, field: Mut<Battlefield>| {
        spawn_ground(world, &field, config.seed, props(&config), meshes.as_ref());
        let units = (0..config.units + defenders(&config))
            .map(|index| spawn_unit(world, &field, &config, index, meshes.as_ref()))
            .collect();
        world.insert_resource(Army(units));
    });
}

/// The run's settings as a resource.
#[derive(Resource, Debug, Clone)]
pub struct ArmyConfigRes(pub ArmyConfig);

fn spawn_ground(
    world: &mut World,
    field: &Battlefield,
    seed: u64,
    props: usize,
    meshes: Option<&ArmyMeshes>,
) {
    let ground = field.0.collision_heightfield(None);
    world.spawn((
        Name::new("terrain"),
        Transform::from_translation(Vec3::from_array(ground.center)),
        RigidBody::static_body(),
        Collider {
            shape: ColliderShape::HeightField {
                nx: ground.nx,
                nz: ground.nz,
                heights: ground.heights,
                scale: Vec3::from_array(ground.scale),
            },
            friction: 0.4,
            layer: CollisionLayer::new(WORLD_LAYER),
            ..Collider::default()
        },
    ));
    if let Some(meshes) = meshes {
        for chunk in &meshes.terrain {
            world.spawn((Transform::default(), chunk.clone()));
        }
    }
    for i in 0..props as u64 {
        let half = Vec3::new(
            1.0 + 2.5 * unit_random(seed, 11, i),
            1.0 + 2.0 * unit_random(seed, 12, i),
            1.0 + 2.5 * unit_random(seed, 13, i),
        );
        let at = battle_point(seed, 14, i) * 1.3;
        let pose = Transform {
            translation: field.on_ground(at, half.y * 0.7),
            rotation: yaw(unit_random(seed, 15, i) * std::f32::consts::TAU),
            ..Transform::default()
        };
        let mut prop = world.spawn((
            Name::new(format!("prop_{i}")),
            pose,
            RigidBody::static_body(),
            Collider {
                shape: ColliderShape::Box { half_extents: half },
                friction: 0.4,
                layer: CollisionLayer::new(WORLD_LAYER),
                ..Collider::default()
            },
        ));
        if let Some(meshes) = meshes {
            // One shared unit cube: the size is the entity's scale on the render side only, so
            // the prop mesh is a child and the body keeps scale 1.
            let cube = meshes.prop.clone();
            prop.with_child((
                Transform {
                    scale: half,
                    ..Transform::default()
                },
                cube,
            ));
        }
    }
}

fn spawn_unit(
    world: &mut World,
    field: &Battlefield,
    config: &ArmyConfig,
    index: usize,
    meshes: Option<&ArmyMeshes>,
) -> Entity {
    let (seed, i) = (config.seed, index as u64);
    let stationary = index >= config.units;
    let group_count = groups(config);
    let group = if stationary {
        (index - config.units) / DEFENDERS_PER_GROUP
    } else {
        index % group_count
    };
    let team = (group % 2) as u8;
    let kind = if stationary { 3 } else { index % UNIT_TYPES };
    let half = chassis_half(kind);
    let (start, heading) = if config.contract {
        contract_start(config, index, group, stationary)
    } else {
        // Each team starts in rows on its own side, 9 m apart, 10 units deep, facing the other.
        let side = if team == 0 { -1.0 } else { 1.0 };
        let slot = index / 2;
        let columns = (config.units / 2).div_ceil(10).max(1);
        let start = Vec3::new(
            side * (90.0 + 9.0 * (slot % 10) as f32),
            0.0,
            9.0 * ((slot / 10) as f32 - (columns - 1) as f32 / 2.0),
        );
        (start, -side * std::f32::consts::FRAC_PI_2)
    };
    let body = if stationary {
        RigidBody::static_body()
    } else {
        RigidBody::dynamic()
    };
    let mut unit = world.spawn((
        Name::new(format!("unit_{index}")),
        Transform {
            translation: field.on_ground(start, half.y + if stationary { 0.0 } else { 0.5 }),
            rotation: yaw(heading),
            ..Transform::default()
        },
        body,
        Collider {
            shape: chassis_shape(kind),
            friction: 0.2,
            layer: CollisionLayer::new(UNIT_LAYER),
            ..Collider::default()
        },
        Unit {
            index,
            group: group as u8,
            team,
            stationary,
            down: 0,
            kind,
            waypoint: if stationary {
                start
            } else {
                battle_point(seed, 100 + i, 0)
            },
            leg: 0,
            speed: if stationary {
                0.0
            } else {
                8.0 + 6.0 * unit_random(seed, 16, i)
            },
            cooldown: (mix(seed, 17, i) % 120) as u32,
            hp: UNIT_HP,
            aim: heading,
        },
    ));
    if !stationary {
        unit.insert(Velocity::default());
    }
    let own = |mesh: &regia_render::MeshRenderer| {
        if config.unique_meshes {
            crate::render::unshared(mesh)
        } else {
            mesh.clone()
        }
    };
    if let Some(meshes) = meshes {
        unit.insert(own(&meshes.chassis[kind][usize::from(team)]));
    }
    if config.clients > 0 && !stationary {
        unit.insert((Replicated::default(), NetVelocity(Vec3::ZERO), UnitNet::default()));
    }
    let root = unit.id();
    let part = |world: &mut World, parent: Entity, at: Vec3, mesh: Option<&regia_render::MeshRenderer>| {
        let mut part = world.spawn((Transform::from_translation(at), ChildOf(parent)));
        if let Some(mesh) = mesh {
            part.insert(own(mesh));
        }
        part.id()
    };
    let t = usize::from(team);
    let turret = part(
        world,
        root,
        Vec3::new(0.0, half.y + 0.3, 0.0),
        meshes.map(|m| &m.turret[t]),
    );
    let barrel = part(world, turret, Vec3::new(0.0, 0.1, 1.3), meshes.map(|m| &m.barrel));
    let wheels = [(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)].map(|(x, z)| {
        let at = Vec3::new(half.x * x, -half.y * 0.6, half.z * 0.7 * z);
        part(world, root, at, meshes.map(|m| &m.wheel))
    });
    world.entity_mut(root).insert(UnitParts {
        turret,
        barrel,
        wheels,
    });
    root
}

/// Start and heading in the contract shape. Group `g`'s base lies at angle `g / 8` of a turn,
/// [`BASE_RADIUS`] from the center: its craft stand behind it in rows of five, 9 m apart, its
/// defenders in a line in front of it, every unit facing the center.
fn contract_start(config: &ArmyConfig, index: usize, group: usize, stationary: bool) -> (Vec3, f32) {
    let angle = group as f32 / CONTRACT_GROUPS as f32 * std::f32::consts::TAU;
    let out = Vec3::new(math::cos(angle), 0.0, math::sin(angle));
    let across = Vec3::new(-out.z, 0.0, out.x);
    let start = if stationary {
        let slot = (index - config.units) % DEFENDERS_PER_GROUP;
        out * (BASE_RADIUS - 40.0) + across * (12.0 * (slot as f32 - 1.5))
    } else {
        let slot = index / CONTRACT_GROUPS;
        out * (BASE_RADIUS + 9.0 * (slot / 5) as f32) + across * (9.0 * ((slot % 5) as f32 - 2.0))
    };
    // Heading 0 faces +Z; a unit faces `-out`.
    (start, math::atan2(-out.x, -out.z))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn random_values_depend_only_on_their_indices() {
        assert_eq!(mix(1, 2, 3), mix(1, 2, 3));
        assert_ne!(mix(1, 2, 3), mix(1, 3, 2));
        for i in 0..1000 {
            assert!((0.0..1.0).contains(&unit_random(5, 1, i)));
            assert!(battle_point(5, 1, i).length() <= BATTLE_RADIUS + 0.01);
        }
    }

    #[test]
    fn the_terrain_is_two_kilometres_wide_with_gentle_relief() {
        let field = Battlefield::new(1).expect("terrain builds");
        let edge = TERRAIN_SIZE / 2.0 - 1.0;
        for (x, z) in [(0.0, 0.0), (edge, edge), (-edge, edge), (-edge, -edge)] {
            assert!(field.0.sample_bilinear(x, z).abs() < 10.0);
        }
        assert!(field.0.collision_heightfield(None).nx > 100);
    }
}
