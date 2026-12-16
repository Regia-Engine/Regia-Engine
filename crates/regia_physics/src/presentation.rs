// SPDX-License-Identifier: MPL-2.0
//! Local debris and articulated ragdolls driven by copies of simulation poses (ADR-15598).
//!
//! Each [`PresentationWorld::step`] advances the visual scene's private Fast solver once.
//! The host can skip a visual step or refuse an effect without changing an authoritative tick.

use regia_ecs::prelude::{Resource, bevy_ecs};
use regia_phys_core::debris::{
    ChunkId, ChunkKindSpec, ChunkPoseView, ChunkState, DebrisConfig, DebrisSystem, FlatFloor,
    SpawnChunkRequest, SpawnOutcome,
};
use regia_phys_core::linalg::Transform;
use regia_phys_core::ragdoll::{Ragdoll, RagdollError, RagdollSettings};
use regia_phys_core::{
    BodyDef, BodyError, BodyId, BodyType, Mode, PinnedLibm, Shape, ShapeDef, Vec3, World, WorldDef,
};

const DT: f32 = 1.0 / 60.0;

/// Limits for one visual scene. Zero disables the corresponding work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationBudget {
    /// Maximum live chunks plus ragdoll parts. The static floor occupies one additional slot.
    pub max_bodies: u16,
    /// Maximum live constraints, including collision filters and secondary ragdoll joints.
    pub max_joints: u16,
    /// Maximum spawn requests processed between steps, including malformed or oversized requests.
    pub max_spawn_attempts: u16,
}

impl Default for PresentationBudget {
    fn default() -> Self {
        Self {
            max_bodies: 128,
            max_joints: 128,
            max_spawn_attempts: 32,
        }
    }
}

/// A handle to a chunk in the visual scene that issued it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualChunkId(ChunkId);

/// A handle to a ragdoll in the visual scene that issued it. Reusing its slot invalidates the old handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualRagdollId {
    slot: usize,
    serial: u64,
}

/// Why a visual effect could not be admitted.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PresentationError {
    /// The per-step admission, body or joint budget is full.
    #[error("presentation budget is full")]
    BudgetFull,
    /// A lifetime, pose or pose count is invalid.
    #[error("invalid presentation effect input")]
    InvalidInput,
    /// The rigid chunk could not be separated from static geometry at spawn.
    #[error("debris overlaps static presentation geometry")]
    Overlap,
    /// The core refused a body definition.
    #[error(transparent)]
    Body(#[from] BodyError),
    /// The core refused an articulated ragdoll definition.
    #[error(transparent)]
    Ragdoll(#[from] RagdollError),
}

/// Read-only counters for the current visual scene.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationStats {
    /// Completed visual steps.
    pub steps: u64,
    /// Live debris chunks, including ballistic chunks.
    pub chunks: usize,
    /// Live articulated ragdolls.
    pub ragdolls: usize,
    /// Live ragdoll body count.
    pub parts: usize,
    /// Live constraints in the Fast solver.
    pub joints: usize,
    /// Body slots in the core pool including the floor and reusable empty slots.
    pub body_slots: usize,
    /// Spawn attempts declined due to a budget since scene creation.
    pub budget_drops: u64,
}

struct LiveRagdoll {
    serial: u64,
    doll: Ragdoll,
    remaining: f64,
}

/// Owns the visual solver, its static floor and effect pools. Inputs are copied poses and
/// local impulses. Renderers read the resulting poses using the handles returned at spawn.
#[derive(Resource)]
pub struct PresentationWorld {
    system: DebrisSystem,
    floor: FlatFloor,
    budget: PresentationBudget,
    dolls: Vec<Option<LiveRagdoll>>,
    next_serial: u64,
    parts: usize,
    attempts: u16,
    budget_drops: u64,
}

impl PresentationWorld {
    /// Create a Fast visual scene with a horizontal floor at `floor_y` meters.
    pub fn new(budget: PresentationBudget, floor_y: f32) -> Result<Self, PresentationError> {
        let mut system = DebrisSystem::new(
            WorldDef {
                mode: Mode::Fast,
                substeps: RagdollSettings::RAGDOLL_PROFILE.substeps as usize,
                ..WorldDef::default()
            },
            DebrisConfig {
                max_chunks: usize::from(budget.max_bodies),
                ..DebrisConfig::default()
            },
        );
        add_floor(system.world_mut(), floor_y)?;
        Ok(Self {
            system,
            floor: FlatFloor::at(floor_y),
            budget,
            dolls: Vec::new(),
            next_serial: 0,
            parts: 0,
            attempts: 0,
            budget_drops: 0,
        })
    }

    /// Immutable limits for this scene.
    pub fn budget(&self) -> PresentationBudget {
        self.budget
    }

    /// Current live counts and the size of the solver body pool.
    pub fn stats(&self) -> PresentationStats {
        PresentationStats {
            steps: self.system.tick(),
            chunks: self.system.active_count(),
            ragdolls: self.dolls.iter().flatten().count(),
            parts: self.parts,
            joints: self.system.world().joint_count(),
            body_slots: self.system.world().body_count(),
            budget_drops: self.budget_drops,
        }
    }

    fn budget_full(&mut self) -> PresentationError {
        self.budget_drops = self.budget_drops.saturating_add(1);
        PresentationError::BudgetFull
    }

    fn admit(&mut self, bodies: usize) -> Result<(), PresentationError> {
        if self.attempts == self.budget.max_spawn_attempts {
            return Err(self.budget_full());
        }
        self.attempts += 1;
        let live = self.parts + self.system.active_count();
        if bodies > usize::from(self.budget.max_bodies) - live {
            return Err(self.budget_full());
        }
        Ok(())
    }

    // A core body id can be reused only until its shape generation is exhausted. Keep the
    // storage cap even in that case. Once the floor is alone, its private solver can be
    // replaced without invalidating any visual handles (ballistic records live outside it).
    fn reserve_solver_slots(&mut self, needed: usize) -> Result<(), PresentationError> {
        let world = self.system.world();
        let unallocated = usize::from(self.budget.max_bodies) + 1 - world.body_count();
        if needed <= unallocated + world.reusable_body_slots() {
            return Ok(());
        }
        if world.live_body_count() != 1 {
            return Err(self.budget_full());
        }
        let mut fresh = World::new(*world.def());
        add_floor(&mut fresh, self.floor.height)?;
        *self.system.world_mut() = fresh;
        Ok(())
    }

    /// Spawn one ADR-14320 ballistic or rigid chunk from a snapshot. An omitted lifetime uses
    /// the core debris default. An explicit lifetime must be positive and finite (seconds).
    #[tracing::instrument(skip_all)]
    pub fn spawn_debris(&mut self, request: SpawnChunkRequest) -> Result<VisualChunkId, PresentationError> {
        self.admit(1)?;
        if request.lifetime.is_some_and(|t| !t.is_finite() || t <= 0.0) {
            return Err(PresentationError::InvalidInput);
        }
        if let ChunkKindSpec::Rigid { shape, .. } = &request.kind {
            self.reserve_solver_slots(1)?;
            if !shape.is_valid() {
                return Err(PresentationError::Body(BodyError::InvalidDefinition));
            }
        }
        match self.system.spawn_chunk(request, &PinnedLibm) {
            SpawnOutcome::Spawned(id) => Ok(VisualChunkId(id)),
            SpawnOutcome::InvalidBody(e) => Err(e.into()),
            SpawnOutcome::DroppedOverlap => Err(PresentationError::Overlap),
        }
    }

    /// Start a ragdoll at one world-space pose per part in skeleton order. Admission of all
    /// bodies and constraints is atomic. `lifetime` is measured in visual seconds.
    #[tracing::instrument(skip_all)]
    pub fn spawn_ragdoll(
        &mut self,
        settings: &RagdollSettings,
        poses: &[Transform],
        lifetime: f32,
    ) -> Result<VisualRagdollId, PresentationError> {
        self.admit(settings.parts.len())?;
        let remaining_joints = usize::from(self.budget.max_joints) - self.system.world().joint_count();
        let additional = settings.additional_constraints.len();
        if additional > remaining_joints
            || settings.parts.iter().filter(|p| p.to_parent.is_some()).count() > remaining_joints - additional
        {
            return Err(self.budget_full());
        }
        if !lifetime.is_finite()
            || lifetime <= 0.0
            || poses.len() != settings.parts.len()
            || !poses.iter().all(|p| {
                let norm = p.q.v.length_squared() + p.q.s * p.q.s;
                p.p.is_finite() && norm.is_finite() && norm > regia_phys_core::linalg::TINY_SQ
            })
        {
            return Err(PresentationError::InvalidInput);
        }
        self.reserve_solver_slots(settings.parts.len())?;
        let slot = self
            .dolls
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.dolls.len());
        let serial = self
            .next_serial
            .checked_add(1)
            .ok_or(PresentationError::BudgetFull)?;
        let world = self.system.world_mut();
        let doll = settings.create_ragdoll(world, slot as u32)?;
        doll.set_pose(world, Vec3::ZERO, poses);
        self.parts += doll.body_count();
        let live = Some(LiveRagdoll {
            serial,
            doll,
            remaining: f64::from(lifetime),
        });
        if slot == self.dolls.len() {
            self.dolls.push(live);
        } else {
            self.dolls[slot] = live;
        }
        self.next_serial = serial;
        Ok(VisualRagdollId { slot, serial })
    }

    /// Read a live chunk's draw pose and velocity. Ballistic rotations are in `orientation_rad`.
    pub fn debris_pose(&self, id: VisualChunkId) -> Option<ChunkPoseView> {
        self.system.query_chunk_pose(id.0, &self.floor, &PinnedLibm)
    }

    fn part(&self, id: VisualRagdollId, part: usize) -> Option<BodyId> {
        let live = self.dolls.get(id.slot)?.as_ref()?;
        (live.serial == id.serial).then_some(())?;
        live.doll.body_ids().get(part).copied()
    }

    /// Read one live ragdoll part's world-space draw pose.
    pub fn ragdoll_pose(&self, id: VisualRagdollId, part: usize) -> Option<Transform> {
        self.part(id, part).map(|b| self.system.world().transform(b))
    }

    /// Apply an impulse in N·s at a rigid chunk's center of mass. Returns false for expired
    /// handles, ballistic chunks (which take velocity at spawn), and impulses outside the finite solver range.
    pub fn impulse_debris(&mut self, id: VisualChunkId, impulse: Vec3) -> bool {
        let chunks = self.system.chunks();
        let Ok(i) = chunks.binary_search_by_key(&id.0, |c| c.id) else {
            return false;
        };
        let ChunkState::Rigid { body_id, .. } = chunks[i].state else {
            return false;
        };
        self.apply_impulse(body_id, impulse)
    }

    /// Apply an impulse in N·s at one dynamic part's center of mass. Returns false for a stale
    /// handle, unknown part, non-dynamic part or impulse outside the finite solver range.
    pub fn impulse_ragdoll(&mut self, id: VisualRagdollId, part: usize, impulse: Vec3) -> bool {
        self.part(id, part)
            .is_some_and(|b| self.apply_impulse(b, impulse))
    }

    fn apply_impulse(&mut self, body: BodyId, impulse: Vec3) -> bool {
        let world = self.system.world_mut();
        if !impulse.is_finite() || world.body_type(body) != BodyType::Dynamic {
            return false;
        }
        let delta_v = world
            .motion_locks(body)
            .mask_linear(impulse)
            .scale(world.mass(body).recip());
        if !(world.linear_velocity(body) + delta_v)
            .length_squared()
            .is_finite()
        {
            return false;
        }
        world.apply_linear_impulse(body, impulse);
        true
    }

    /// Advance the visual clock by 1/60 second, expire effects and replenish the spawn budget.
    /// Calling once performs one solver step, including for scenes containing only ragdolls.
    #[tracing::instrument(skip_all)]
    pub fn step(&mut self) {
        self.system.step(DT, &self.floor, &PinnedLibm);
        let world = self.system.world_mut();
        for slot in &mut self.dolls {
            let Some(live) = slot else {
                continue;
            };
            live.remaining -= f64::from(DT);
            if live.remaining <= 0.0 {
                remove_ragdoll(world, &live.doll);
                self.parts -= live.doll.body_count();
                *slot = None;
            }
        }
        self.attempts = 0;
    }
}

fn add_floor(world: &mut World, floor_y: f32) -> Result<BodyId, BodyError> {
    world.create_body(&BodyDef::new(
        BodyType::Static,
        Vec3::ZERO,
        ShapeDef::new(Shape::half_space(Vec3::Y, floor_y)),
    ))
}

fn remove_ragdoll(world: &mut World, doll: &Ragdoll) {
    for &joint in doll
        .joint_ids()
        .iter()
        .flatten()
        .chain(doll.additional_joint_ids())
    {
        let _ = world.destroy_joint(joint);
    }
    for &body in doll.body_ids() {
        world.destroy_body(body);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_phys_core::{Material, Quaternion};

    #[test]
    fn retired_slots_do_not_grow_the_pool_or_invalidate_ballistic_handles() {
        let mut fx = PresentationWorld::new(
            PresentationBudget {
                max_bodies: 2,
                max_joints: 0,
                max_spawn_attempts: 8,
            },
            0.0,
        )
        .expect("valid floor");
        assert_eq!(fx.system.world().def().mode, Mode::Fast);
        let mut request = SpawnChunkRequest {
            position: Vec3::Y,
            rotation: Quaternion::IDENTITY,
            orientation_rad: [0.0; 3],
            linear_velocity: Vec3::ZERO,
            angular_velocity: Vec3::ZERO,
            lifetime: Some(DT),
            kind: ChunkKindSpec::rigid(Shape::sphere(Vec3::ZERO, 0.2), 1.0, Material::default()),
        };
        let rigid = fx.spawn_debris(request.clone()).expect("first body");
        let def = BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.2)),
        );
        let retire_free_slot = |world: &mut World| {
            loop {
                let body = world.create_body(&def).expect("body");
                let generation = world.shape_id(body).expect("shape").generation;
                assert!(world.destroy_body(body));
                if generation == u16::MAX {
                    break;
                }
            }
            assert_eq!(world.reusable_body_slots(), 0);
        };
        retire_free_slot(fx.system.world_mut());
        assert_eq!(
            fx.spawn_debris(request.clone()),
            Err(PresentationError::BudgetFull)
        );
        assert!(fx.debris_pose(rigid).is_some());
        fx.step();
        assert!(fx.debris_pose(rigid).is_none());
        retire_free_slot(fx.system.world_mut());
        let mut ballistic = request.clone();
        ballistic.kind = ChunkKindSpec::BallisticClosedForm {
            half_height: 0.1,
            seed: 1,
        };
        let ballistic = fx.spawn_debris(ballistic).expect("ballistic has no solver slot");
        assert_eq!(fx.stats().body_slots, 3);
        request.position = Vec3::Y.scale(2.0);
        let new = fx.spawn_debris(request).expect("floor-only solver recycled");
        assert_eq!(fx.system.world().def().mode, Mode::Fast);
        assert!(fx.debris_pose(ballistic).is_some());
        assert!(fx.debris_pose(rigid).is_none());
        assert_eq!(fx.debris_pose(new).expect("new pose").position.y, 2.0);
        assert_eq!(fx.stats().body_slots, 2);
    }
}
