// SPDX-License-Identifier: MPL-2.0
//! A destroyed vehicle in the shared physics world (ADR-15599).
//!
//! At a fixed tick boundary, replace the vehicle with a static wreck and dynamic pieces. Feed
//! its disc to the usual sorted disc pass. The world's existing contacts, materials, gravity
//! and substeps drive the pieces. The host selects when the wreck becomes collectible, how
//! much it pays, and when pieces expire. Save the wreck record alongside the same world's snapshot.

use crate::arena::EntityId;
use crate::body::ShapeRole;
use crate::collide::response::{BodyLayers, DiscBody, DiscRole};
use crate::debris::replay::DebrisPiece;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Transform};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};
use crate::{BodyDef, BodyError, BodyId, BodyType, Mode, ShapeDef, ShapeId, Vec3, World};

/// The solid body, the collectible at its last position, or an already claimed pickup.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum WreckPhase {
    /// The static wreck's generation-checked handle.
    Solid(ShapeId),
    /// World-space position in meters. The solid body has been removed.
    Pickup(Vec3),
    /// Collection already awarded this wreck's entity.
    Collected,
}

/// The host's persistent record for one destroyed vehicle. All handles belong to the originating world.
#[derive(Debug, PartialEq)]
pub struct VehicleWreck {
    entity: EntityId,
    radius: f32,
    layer: u32,
    layers: BodyLayers,
    tall: bool,
    phase: WreckPhase,
    chunks: Vec<ShapeId>,
}

impl VehicleWreck {
    /// Replace a live dynamic or kinematic solid vehicle, including its attached joints, with a
    /// stationary copy of its collision shape at the current world transform. The disc supplies
    /// the entity id, radius, height band and layers. Stop ticking the original vehicle controller
    /// and use [`Self::disc`] in its place. A stale handle or repeated destruction is refused.
    ///
    /// Supply [`BodyDef`]s in deterministic piece order, with world-space spawn poses and
    /// velocities. Use dynamic solids for rigid pieces, or kinematic query-only bodies for
    /// externally stepped ballistic pieces (see [`Self::sync_replay_chunk`]). The rigid pieces
    /// bounce according to their material and the world's restitution threshold. All definitions are checked before any slot changes. A rejected batch can be
    /// retried with the same handle. The empty batch creates only the wreck.
    pub fn destroy(
        world: &mut World,
        vehicle: ShapeId,
        disc: &DiscBody,
        chunks: &[BodyDef],
    ) -> Result<Self, BodyError> {
        Self::destroy_at(world, vehicle, disc, chunks, None)
    }

    pub(crate) fn destroy_at(
        world: &mut World,
        vehicle: ShapeId,
        disc: &DiscBody,
        chunks: &[BodyDef],
        controller_pose: Option<Transform>,
    ) -> Result<Self, BodyError> {
        let _span = tracing::trace_span!("destroy_vehicle", chunks = chunks.len()).entered();
        let _fp = world.def().mode.enter_step();
        let source = BodyId::from_index(vehicle.index);
        if !world.is_shape_alive(vehicle)
            || world.body_type(source) == BodyType::Static
            || world.shape_role(source) != ShapeRole::Solid
            || disc.role != DiscRole::Hull
            || !disc.radius.is_finite()
            || disc.radius <= 0.0
        {
            return Err(BodyError::InvalidDefinition);
        }
        for chunk in chunks {
            if !matches!(
                (chunk.body_type, chunk.shape.effective_role()),
                (BodyType::Dynamic, ShapeRole::Solid) | (BodyType::Kinematic, ShapeRole::QueryOnly)
            ) {
                return Err(BodyError::InvalidDefinition);
            }
            World::validate_body_def(chunk)?;
        }
        let live = &world.bodies[source.index()];
        let shape = &live.shape;
        let wreck_shape = ShapeDef {
            material: shape.material,
            filter: shape.filter,
            enable_sensor_events: shape.enable_sensor_events,
            enable_pre_solve_events: shape.enable_pre_solve_events,
            enable_custom_filtering: shape.enable_custom_filtering,
            enable_contact_events: shape.enable_contact_events,
            enable_hit_events: shape.enable_hit_events,
            user_data: Some(shape.user_data),
            query_geometry: shape.query_geometry.as_deref().cloned(),
            ..ShapeDef::new((*shape.geometry).clone())
        };
        let pose = controller_pose.unwrap_or(live.transform);
        let mut wreck = BodyDef::new(BodyType::Static, pose.p, wreck_shape);
        wreck.rotation = pose.q;
        wreck.user_data = live.user_data;
        World::validate_body_def(&wreck)?;

        world.destroy_body(source);
        let solid = world.create_validated_shape(&wreck);
        let pieces = chunks
            .iter()
            .map(|def| world.create_validated_shape(def))
            .collect();
        Ok(Self {
            entity: disc.id,
            radius: disc.radius,
            layer: disc.layer,
            layers: disc.layers,
            tall: disc.tall,
            phase: WreckPhase::Solid(solid),
            chunks: pieces,
        })
    }

    /// The entity retained through destruction and awarded on collection.
    pub fn entity(&self) -> EntityId {
        self.entity
    }

    /// Current lifecycle state.
    pub fn phase(&self) -> WreckPhase {
        self.phase
    }

    /// Per-piece handles in spawn order. Check [`World::is_shape_alive`] after external removal.
    pub fn chunks(&self) -> &[ShapeId] {
        &self.chunks
    }

    /// Publish a ballistic sample to its kinematic query-only body after the fixed world step.
    /// Pass the result of [`crate::debris::replay::DebrisState::piece_at`] and the host's rotation
    /// for its tumble angle. The original bounce, rest and floor rules run in the replay sampler.
    /// A missing sample retires the body. The stored generation protects a subsequent occupant.
    /// A missing, stale or rigid piece, or a non-finite pose or velocity, returns false.
    pub fn sync_replay_chunk(
        &self,
        world: &mut World,
        index: usize,
        sample: Option<DebrisPiece>,
        rotation: Quaternion,
    ) -> bool {
        let Some(&shape) = self.chunks.get(index) else {
            return false;
        };
        let id = BodyId::from_index(shape.index);
        if !world.is_shape_alive(shape)
            || world.body_type(id) != BodyType::Kinematic
            || world.shape_role(id) != ShapeRole::QueryOnly
        {
            return false;
        }
        let Some(piece) = sample else {
            return world.destroy_body(id);
        };
        if !piece.position.is_finite()
            || !piece.velocity.is_finite()
            || !rotation.v.is_finite()
            || !rotation.s.is_finite()
        {
            return false;
        }
        let _fp = world.def().mode.enter_step();
        world.set_body_transform(id, Transform::new(piece.position, rotation), true);
        world.set_linear_velocity(id, piece.velocity);
        true
    }

    /// The stationary [`DiscRole::Wreck`] at the body's current position, for the disc solver's
    /// entity-ordered slice. The returned disc has mature age. A host using spawn grace sets its
    /// `age_ticks` for the tick. Collected, converted or externally removed bodies yield `None`.
    pub fn disc(&self, world: &World) -> Option<DiscBody> {
        let WreckPhase::Solid(shape) = self.phase else {
            return None;
        };
        if !world.is_shape_alive(shape) {
            return None;
        }
        let pos = world.position(BodyId::from_index(shape.index));
        Some(DiscBody {
            role: DiscRole::Wreck,
            tall: self.tall,
            layer: self.layer,
            layers: self.layers,
            ..DiscBody::new(self.entity, pos.to_array(), [0.0; 3], self.radius)
        })
    }

    /// Remove the solid body and expose one collectible at its current position. Returns true
    /// once. Pieces continue simulating independently. A reused slot is never touched.
    pub fn make_pickup(&mut self, world: &mut World) -> bool {
        let WreckPhase::Solid(shape) = self.phase else {
            return false;
        };
        if !world.is_shape_alive(shape) {
            return false;
        }
        let body = BodyId::from_index(shape.index);
        let pos = world.position(body);
        world.destroy_body(body);
        self.phase = WreckPhase::Pickup(pos);
        true
    }
}

/// Claim one converted wreck within an inclusive 3D radius, choosing the nearest and breaking
/// equal-distance ties by entity id (index, then generation). The host awards its own scrap value
/// for the returned id. Apply collectors in stable host order if they compete in the same tick.
///
/// In Strict `f32`, subtract each axis of `at` from the pickup position, then compare
/// `(dx*dx + dy*dy) + dz*dz <= radius_m*radius_m`, rounding each operation. A non-finite
/// position, negative radius or non-finite squared radius returns `None` without claiming.
pub fn collect_nearest(wrecks: &mut [VehicleWreck], at: Vec3, radius_m: f32) -> Option<EntityId> {
    let _span = tracing::trace_span!("collect_wreck_pickup", wrecks = wrecks.len()).entered();
    let _fp = Mode::Strict.enter_step();
    let limit = radius_m * radius_m;
    if !at.is_finite() || radius_m < 0.0 || !limit.is_finite() {
        return None;
    }
    let mut nearest = None;
    for (index, wreck) in wrecks.iter().enumerate() {
        let WreckPhase::Pickup(point) = wreck.phase else {
            continue;
        };
        let distance = (point - at).length_squared();
        if distance <= limit && nearest.is_none_or(|(d, id, _)| (distance, wreck.entity) < (d, id)) {
            nearest = Some((distance, wreck.entity, index));
        }
    }
    let (_, entity, index) = nearest?;
    wrecks[index].phase = WreckPhase::Collected;
    Some(entity)
}

impl StateHash for VehicleWreck {
    fn hash_into(&self, mix: &mut Mix) {
        self.entity.index.hash_into(mix);
        self.entity.generation.hash_into(mix);
        self.radius.hash_into(mix);
        self.layer.hash_into(mix);
        self.layers.member.hash_into(mix);
        self.layers.collides.hash_into(mix);
        self.tall.hash_into(mix);
        match self.phase {
            WreckPhase::Solid(shape) => {
                mix.u64(0);
                shape.hash_into(mix);
            }
            WreckPhase::Pickup(point) => {
                mix.u64(1);
                point.hash_into(mix);
            }
            WreckPhase::Collected => mix.u64(2),
        }
        self.chunks.hash_into(mix);
    }
}

impl DetState for VehicleWreck {
    const STATE_TAG: [u8; 8] = *b"vehwreck";
    const STATE_VERSION: u32 = 1;

    fn save(&self, w: &mut DetWriter) {
        w.u32(self.entity.index);
        w.u32(self.entity.generation);
        w.f32(self.radius);
        w.u32(self.layer);
        w.u32(self.layers.member);
        w.u32(self.layers.collides);
        w.bool(self.tall);
        match self.phase {
            WreckPhase::Solid(shape) => {
                w.u8(0);
                shape.save(w);
            }
            WreckPhase::Pickup(point) => {
                w.u8(1);
                point.save(w);
            }
            WreckPhase::Collected => w.u8(2),
        }
        w.seq(&self.chunks, |w, shape| shape.save(w));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let entity = EntityId {
            index: r.u32()?,
            generation: r.u32()?,
        };
        let radius = r.f32()?;
        if !radius.is_finite() || radius <= 0.0 {
            return Err(DetStateError::bad_value("invalid wreck disc radius"));
        }
        let layer = r.u32()?;
        let layers = BodyLayers {
            member: r.u32()?,
            collides: r.u32()?,
        };
        let tall = r.bool()?;
        let phase = match r.u8()? {
            0 => WreckPhase::Solid(ShapeId::load(r)?),
            1 => {
                let point = Vec3::load(r)?;
                if !point.is_finite() {
                    return Err(DetStateError::bad_value("invalid pickup position"));
                }
                WreckPhase::Pickup(point)
            }
            2 => WreckPhase::Collected,
            _ => return Err(DetStateError::bad_value("invalid wreck phase")),
        };
        let chunks = r.seq(ShapeId::load)?;
        // Every piece was created in the same batch; their slots were distinct from each other
        // and from the wreck even when some of the handles have since become stale.
        let mut slots: Vec<_> = chunks.iter().map(|shape| shape.index).collect();
        if let WreckPhase::Solid(shape) = phase {
            slots.push(shape.index);
        }
        slots.sort_unstable();
        if slots.last().is_some_and(|&slot| slot > i32::MAX as u32)
            || slots.windows(2).any(|pair| pair[0] == pair[1])
        {
            return Err(DetStateError::bad_value("invalid or shared wreck body slot"));
        }
        Ok(Self {
            entity,
            radius,
            layer,
            layers,
            tall,
            phase,
            chunks,
        })
    }
}
