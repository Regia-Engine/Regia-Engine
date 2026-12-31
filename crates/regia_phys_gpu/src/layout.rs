// SPDX-License-Identifier: MPL-2.0
//! Dense 16-byte-aligned SoA host/GPU record types, convex vertex heap, and `(BodyId, generation) ↔ gpu_slot`
//! side table (spec 146 § 3, ADR-15690).

use regia_phys_core::linalg::Vec3;
use regia_phys_core::narrow::hull::Hull;
use regia_phys_core::{BodyId, BodyType, Shape, World};

use crate::error::GpuPhysicsError;

/// Sentinel slot value indicating a body is not mapped onto the GPU tier.
pub const INVALID_GPU_SLOT: u32 = u32::MAX;

/// Maximum vertices accepted per convex hull on tier-1 GPU physics. A 65th vertex returns
/// [`GpuPhysicsError::ShapeUnsupported`] and allocates no slot.
pub const MAX_CONVEX_VERTICES: usize = 64;

/// Dynamic body type code stored in `flags.x`.
pub const BODY_TYPE_DYNAMIC: u32 = 0;
/// Kinematic body type code stored in `flags.x`.
pub const BODY_TYPE_KINEMATIC: u32 = 1;

/// Sphere shape kind code stored in `flags.y`.
pub const SHAPE_KIND_SPHERE: u32 = 0;
/// Capsule shape kind code stored in `flags.y`.
pub const SHAPE_KIND_CAPSULE: u32 = 1;
/// Box shape kind code stored in `flags.y`.
pub const SHAPE_KIND_BOX: u32 = 2;
/// Convex hull shape kind code stored in `flags.y`.
pub const SHAPE_KIND_CONVEX: u32 = 3;

/// Awake sleep state bit value in `flags.z`.
pub const SLEEP_STATE_AWAKE: u32 = 0;
/// Asleep sleep state bit value in `flags.z` (bit 0).
pub const SLEEP_STATE_ASLEEP: u32 = 1;
/// Transient wake-from-awake-neighbor bit in `flags.z` (bit 1), cleared by the sleep pass.
pub const SLEEP_FLAG_WAKE_NEIGHBOR: u32 = 1 << 1;
/// Transient wake-from-kinematic-pose-change bit in `flags.z` (bit 2), cleared by the sleep pass.
pub const SLEEP_FLAG_WAKE_KINEMATIC: u32 = 1 << 2;

/// Wake flag bit in `GpuSleep::wake_flags`: an awake neighbor touched this body.
pub const WAKE_FLAG_AWAKE_NEIGHBOR: u32 = 1 << 0;
/// Wake flag bit in `GpuSleep::wake_flags`: a kinematic pose changed near this body.
pub const WAKE_FLAG_KINEMATIC_MOVED: u32 = 1 << 1;

/// Extra integrate flag bit 0: body skips the per-substep angular speed cap (`allow_fast_rotation`).
pub const EXTRA_FLAG_ALLOW_FAST_ROTATION: u32 = 1 << 0;
/// Extra integrate flag bit 1: body is a continuous-collision bullet.
pub const EXTRA_FLAG_IS_BULLET: u32 = 1 << 1;
/// Bit shift in `GpuDynamics` extra flags where the 6-bit `MotionLocks` mask begins.
pub const EXTRA_FLAG_MOTION_LOCKS_SHIFT: u32 = 2;

/// Byte stride of the `position` buffer.
pub const POSITION_STRIDE: usize = 16;
/// Byte stride of the `orientation` buffer.
pub const ORIENTATION_STRIDE: usize = 16;
/// Byte stride of the `linear_velocity` buffer.
pub const LINEAR_VELOCITY_STRIDE: usize = 16;
/// Byte stride of the `angular_velocity` buffer.
pub const ANGULAR_VELOCITY_STRIDE: usize = 16;
/// Byte stride of the `inv_mass_inertia` buffer.
pub const INV_MASS_INERTIA_STRIDE: usize = 16;
/// Byte stride of the `flags` buffer.
pub const FLAGS_STRIDE: usize = 16;
/// Byte stride of the `shape` buffer.
pub const SHAPE_STRIDE: usize = 16;
/// Byte stride of the `aabb` buffer.
pub const AABB_STRIDE: usize = 32;
/// Byte stride of the convex vertex heap buffer.
pub const CONVEX_VERTEX_STRIDE: usize = 16;
/// Byte stride of the auxiliary per-slot `dynamics` buffer.
pub const DYNAMICS_STRIDE: usize = 48;
/// Byte stride of the per-slot `sleep` buffer.
pub const SLEEP_STRIDE: usize = 32;

/// 16-byte `vec4<f32>` element used by `position`, `linear_velocity`, `angular_velocity`,
/// and `convex_vertices`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuVec4 {
    /// Components `[x, y, z, w]`.
    pub data: [f32; 4],
}

impl GpuVec4 {
    /// Construct from `[x, y, z]` with `w = 0.0`.
    #[must_use]
    pub const fn from_xyz(v: [f32; 3]) -> Self {
        Self {
            data: [v[0], v[1], v[2], 0.0],
        }
    }
}

/// 16-byte unit quaternion `(x, y, z, w)` body-to-world element for `orientation`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuQuat {
    /// Quaternion components `[x, y, z, w]`.
    pub data: [f32; 4],
}

impl Default for GpuQuat {
    fn default() -> Self {
        Self {
            data: [0.0, 0.0, 0.0, 1.0],
        }
    }
}

/// 16-byte inverse mass and body-frame diagonal inverse inertia element for `inv_mass_inertia`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuInvMassInertia {
    /// `[inv_mass, inv_ixx, inv_iyy, inv_izz]`.
    pub data: [f32; 4],
}

/// 16-byte `vec4<u32>` body flags record for `flags`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuFlags {
    /// Body type: `0` dynamic, `1` kinematic.
    pub body_type: u32,
    /// Shape kind: `0` sphere, `1` capsule, `2` box, `3` convex hull.
    pub shape_kind: u32,
    /// Sleep state bitfield (`0` awake, bit 0 asleep, bits 1..2 pending wake flags).
    pub sleep_state: u32,
    /// Solver color hint (zero until contact coloring runs).
    pub color_hint: u32,
}

/// 16-byte shape parameter record for `shape`.
///
/// Stored as raw `u32` words so integer convex-heap `(first, count)` indices never suffer NaN
/// canonicalization while float shape dimensions store exact IEEE-754 bit patterns.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuShapeRecord {
    /// Raw 32-bit words (`[radius, cx, cy, cz]` bits for sphere, `[radius, half_height, 0, 0]`
    /// bits for capsule, `[hx, hy, hz, 0]` bits for box, `[first, count, 0, 0]` for convex hull).
    pub words: [u32; 4],
}

impl GpuShapeRecord {
    /// Encode a sphere shape record.
    #[must_use]
    pub fn sphere(radius: f32, local_center: [f32; 3]) -> Self {
        Self {
            words: [
                radius.to_bits(),
                local_center[0].to_bits(),
                local_center[1].to_bits(),
                local_center[2].to_bits(),
            ],
        }
    }

    /// Encode a capsule shape record (`radius`, `half_height` along body Y).
    #[must_use]
    pub fn capsule(radius: f32, half_height: f32) -> Self {
        Self {
            words: [radius.to_bits(), half_height.to_bits(), 0, 0],
        }
    }

    /// Encode a box shape record (three half-extents).
    #[must_use]
    pub fn box_extents(hx: f32, hy: f32, hz: f32) -> Self {
        Self {
            words: [hx.to_bits(), hy.to_bits(), hz.to_bits(), 0],
        }
    }

    /// Encode a convex-hull vertex heap span `(first, count)`.
    #[must_use]
    pub const fn convex(first: u32, count: u32) -> Self {
        Self {
            words: [first, count, 0, 0],
        }
    }

    /// Decode `(first, count)` for a convex-hull record.
    #[must_use]
    pub const fn convex_span(self) -> (u32, u32) {
        (self.words[0], self.words[1])
    }

    /// Decode the four words as `f32` values.
    #[must_use]
    pub fn as_f32s(self) -> [f32; 4] {
        self.words.map(f32::from_bits)
    }
}

/// 32-byte world AABB element (`min.xyz`, `max.xyz`) for `aabb`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuAabb {
    /// Lower corner `[min_x, min_y, min_z, 0.0]`.
    pub min: [f32; 4],
    /// Upper corner `[max_x, max_y, max_z, 0.0]`.
    pub max: [f32; 4],
}

/// 48-byte per-slot force, torque, damping, gravity scale, and motion flags buffer record.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuDynamics {
    /// `[force.x, force.y, force.z, gravity_scale]`.
    pub force_gravity_scale: [f32; 4],
    /// `[torque.x, torque.y, torque.z, linear_damping]`.
    pub torque_linear_damping: [f32; 4],
    /// `[angular_damping, f32::from_bits(extra_flags), 0.0, 0.0]`.
    pub angular_damping_extra: [f32; 4],
}

/// 32-byte per-slot sleep state record (never written into core snapshots or `StateHash`).
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, bytemuck::Pod, bytemuck::Zeroable)]
pub struct GpuSleep {
    /// Linear/arc speed threshold below which the body accumulates sleep time.
    pub threshold: f32,
    /// Accumulated rest duration in seconds.
    pub time: f32,
    /// CPU-uploaded wake flags (`WAKE_FLAG_AWAKE_NEIGHBOR`, `WAKE_FLAG_KINEMATIC_MOVED`).
    pub wake_flags: u32,
    /// `1` when sleep is enabled for this body, `0` otherwise.
    pub enable_sleep: u32,
    /// Per-axis shape reach `[max_extent.x, max_extent.y, max_extent.z, 0.0]` for rotational speed.
    pub max_extent: [f32; 4],
}

const _: () = {
    assert!(core::mem::size_of::<GpuVec4>() == POSITION_STRIDE);
    assert!(core::mem::size_of::<GpuQuat>() == ORIENTATION_STRIDE);
    assert!(core::mem::size_of::<GpuInvMassInertia>() == INV_MASS_INERTIA_STRIDE);
    assert!(core::mem::size_of::<GpuFlags>() == FLAGS_STRIDE);
    assert!(core::mem::size_of::<GpuShapeRecord>() == SHAPE_STRIDE);
    assert!(core::mem::size_of::<GpuAabb>() == AABB_STRIDE);
    assert!(core::mem::size_of::<GpuDynamics>() == DYNAMICS_STRIDE);
    assert!(core::mem::size_of::<GpuSleep>() == SLEEP_STRIDE);
};

/// Generational body identity pairing a `regia_phys_core::BodyId` with its generation counter.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BodyKey {
    /// Core body slot handle.
    pub id: BodyId,
    /// Generation counter at the time the body was tagged.
    pub generation: u32,
}

/// Summary returned by [`SoaHostBuffers::sync_from_world`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SyncReport {
    /// Number of live matching slots refreshed from the core world.
    pub updated: u32,
    /// Number of stale slots skipped because the core body was destroyed or recycled.
    pub dropped_stale: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SideTableEntry {
    slot: u32,
    generation: u32,
}

impl Default for SideTableEntry {
    fn default() -> Self {
        Self {
            slot: INVALID_GPU_SLOT,
            generation: 0,
        }
    }
}

/// Bidirectional `(BodyId, generation) ↔ gpu_slot` side table.
///
/// Slot [`INVALID_GPU_SLOT`] (`u32::MAX`) means a body is not mapped onto the GPU.
#[derive(Clone, Debug, Default)]
pub struct BodySlotTable {
    body_to_slot: Vec<SideTableEntry>,
    slot_to_body: Vec<BodyKey>,
}

impl BodySlotTable {
    /// Returns the dense `gpu_slot` for `(id, generation)`, or [`INVALID_GPU_SLOT`] if absent or
    /// mismatched in generation.
    #[must_use]
    pub fn slot_of(&self, id: BodyId, generation: u32) -> u32 {
        let Some(entry) = self.body_to_slot.get(id.index()) else {
            return INVALID_GPU_SLOT;
        };
        if entry.slot != INVALID_GPU_SLOT && entry.generation == generation {
            entry.slot
        } else {
            INVALID_GPU_SLOT
        }
    }

    /// Returns the raw slot stored in the side table for `id`, or [`INVALID_GPU_SLOT`] when untagged.
    #[must_use]
    pub fn raw_slot(&self, id: BodyId) -> u32 {
        self.body_to_slot
            .get(id.index())
            .map_or(INVALID_GPU_SLOT, |entry| entry.slot)
    }

    /// Returns the `(BodyId, generation)` owning `slot`, if occupied.
    #[must_use]
    pub fn body_at_slot(&self, slot: u32) -> Option<BodyKey> {
        self.slot_to_body.get(slot as usize).copied()
    }

    /// Number of occupied GPU slots.
    #[must_use]
    pub fn len(&self) -> usize {
        self.slot_to_body.len()
    }

    /// Returns `true` when no bodies are tagged.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.slot_to_body.is_empty()
    }

    /// Dense slice of tagged body keys in `gpu_slot` order.
    #[must_use]
    pub fn slots(&self) -> &[BodyKey] {
        &self.slot_to_body
    }

    fn insert(&mut self, key: BodyKey) -> Result<u32, GpuPhysicsError> {
        let slot = u32::try_from(self.slot_to_body.len()).map_err(|_| GpuPhysicsError::BodyCap)?;
        let idx = key.id.index();
        if self.body_to_slot.len() <= idx {
            self.body_to_slot.resize(idx + 1, SideTableEntry::default());
        }
        self.body_to_slot[idx] = SideTableEntry {
            slot,
            generation: key.generation,
        };
        self.slot_to_body.push(key);
        Ok(slot)
    }

    fn swap_remove(&mut self, id: BodyId, generation: u32) -> Result<usize, GpuPhysicsError> {
        let slot = self.slot_of(id, generation);
        if slot == INVALID_GPU_SLOT {
            return Err(GpuPhysicsError::UnknownBody);
        }
        let slot_idx = slot as usize;
        self.slot_to_body.swap_remove(slot_idx);
        if let Some(moved) = self.slot_to_body.get(slot_idx).copied() {
            self.body_to_slot[moved.id.index()] = SideTableEntry {
                slot,
                generation: moved.generation,
            };
        }
        self.body_to_slot[id.index()] = SideTableEntry::default();
        Ok(slot_idx)
    }
}

/// Whether a dense GPU slot is simulated by the GPU tier or mirrored from a CPU sim body as a
/// kinematic obstacle (spec 146 § 5).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum SlotOwnership {
    /// Body is simulated by the GPU tier (disabled in CPU `World` while GPU mode is active).
    #[default]
    GpuTier,
    /// Body stays simulated on `regia_phys_core::World` and is mirrored into the GPU tier as a
    /// kinematic obstacle (`flags.body_type = BODY_TYPE_KINEMATIC`, `inv_mass_inertia = 0`).
    CpuObstacle,
}

/// Outcome of registering or syncing a CPU body as a kinematic obstacle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObstacleSlotOutcome {
    /// Body was newly inserted or updated as a kinematic obstacle at `slot`.
    Uploaded {
        /// Dense GPU slot holding the kinematic obstacle.
        slot: u32,
        /// True when a brand-new slot was allocated (requires full shape/SoA upload).
        newly_allocated: bool,
    },
    /// Body is already simulated by the GPU tier at `slot` and was not double-uploaded.
    AlreadyGpuSimulated(u32),
}

/// CPU-side dense SoA mirror of all GPU body buffers, convex vertex heap, and side table.
#[derive(Clone, Debug, Default)]
pub struct SoaHostBuffers {
    /// Dense world center-of-mass positions (16-byte stride).
    pub position: Vec<GpuVec4>,
    /// Dense body-to-world unit quaternions (16-byte stride).
    pub orientation: Vec<GpuQuat>,
    /// Dense world linear velocities (16-byte stride).
    pub linear_velocity: Vec<GpuVec4>,
    /// Dense body-frame angular velocities (16-byte stride).
    pub angular_velocity: Vec<GpuVec4>,
    /// Dense inverse mass and body-frame diagonal inverse inertia (16-byte stride).
    pub inv_mass_inertia: Vec<GpuInvMassInertia>,
    /// Dense body/shape/sleep/color flags (16-byte stride).
    pub flags: Vec<GpuFlags>,
    /// Dense shape parameter records (16-byte stride).
    pub shape: Vec<GpuShapeRecord>,
    /// Dense world AABBs (32-byte stride).
    pub aabb: Vec<GpuAabb>,
    /// Separate convex hull vertex heap (16-byte stride, max 64 vertices per hull).
    pub convex_vertices: Vec<GpuVec4>,
    /// Auxiliary per-slot force, torque, damping, gravity scale, and motion flags (48-byte stride).
    pub dynamics: Vec<GpuDynamics>,
    /// Per-slot sleep threshold, accumulated time, wake flags, and extents (32-byte stride).
    pub sleep: Vec<GpuSleep>,
    /// Per-slot 32-bit query category mask (low 32 bits of `Filter::category_bits`, default `1`).
    pub query_masks: Vec<u32>,
    /// Per-slot ownership (`GpuTier` vs `CpuObstacle`).
    pub slot_ownership: Vec<SlotOwnership>,
    /// Side table mapping `(BodyId, generation) ↔ gpu_slot`.
    pub side_table: BodySlotTable,
    /// Counter of upload or impulse records dropped due to generation mismatch.
    pub dropped_stale_records: u64,
}

impl SoaHostBuffers {
    /// Number of tagged GPU slots.
    #[must_use]
    pub fn len(&self) -> usize {
        self.position.len()
    }

    /// Returns `true` when no bodies are tagged.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.position.is_empty()
    }

    /// Number of vertices stored in the convex vertex heap.
    #[must_use]
    pub fn convex_vertex_count(&self) -> usize {
        self.convex_vertices.len()
    }

    /// Returns the ownership classification for `slot`, defaulting to [`SlotOwnership::GpuTier`]
    /// for directly constructed test buffers.
    #[must_use]
    pub fn slot_ownership(&self, slot: u32) -> Option<SlotOwnership> {
        let idx = slot as usize;
        if idx >= self.position.len() {
            return None;
        }
        Some(
            self.slot_ownership
                .get(idx)
                .copied()
                .unwrap_or(SlotOwnership::GpuTier),
        )
    }

    /// Returns `true` when `slot` holds a CPU-coupled kinematic obstacle.
    #[must_use]
    pub fn is_cpu_obstacle(&self, slot: u32) -> bool {
        self.slot_ownership(slot) == Some(SlotOwnership::CpuObstacle)
    }

    /// Number of dense slots currently occupied by CPU-coupled kinematic obstacles.
    #[must_use]
    pub fn cpu_obstacle_count(&self) -> usize {
        self.slot_ownership
            .iter()
            .take(self.position.len())
            .filter(|&&own| own == SlotOwnership::CpuObstacle)
            .count()
    }

    /// Number of dense slots owned and simulated by the GPU tier (excluding CPU obstacles).
    #[must_use]
    pub fn gpu_simulated_count(&self) -> usize {
        self.position.len().saturating_sub(self.cpu_obstacle_count())
    }

    /// Returns the 32-bit query category mask for `slot` (defaults to `1`, matching `Filter::DEFAULT`).
    #[must_use]
    pub fn query_mask(&self, slot: u32) -> u32 {
        self.query_masks.get(slot as usize).copied().unwrap_or(1)
    }

    /// Tag a live body from `world` into the dense SoA layout.
    ///
    /// # Errors
    ///
    /// Returns `UnknownBody` if `(id, generation)` is not live in `world`, `ShapeUnsupported` if
    /// the shape is not a sphere, a capsule whose segment lies on body Y and whose midpoint is the
    /// local center of mass, a box, or a convex hull with at most 64 vertices, `BadParams` if the
    /// body is static, or `BodyCap` if adding the body or its convex vertices would exceed the
    /// configured capacity.
    pub fn tag_body(
        &mut self,
        world: &World,
        id: BodyId,
        generation: u32,
        max_bodies: u32,
        max_convex_vertices: u32,
    ) -> Result<u32, GpuPhysicsError> {
        if world.body_generation(id) != Some(generation) {
            return Err(GpuPhysicsError::UnknownBody);
        }
        let existing = self.side_table.slot_of(id, generation);
        if existing != INVALID_GPU_SLOT {
            let idx = existing as usize;
            if self.slot_ownership.len() <= idx {
                self.slot_ownership
                    .resize(self.position.len(), SlotOwnership::GpuTier);
            }
            self.slot_ownership[idx] = SlotOwnership::GpuTier;
            self.write_slot_from_world(idx, world, id, true);
            return Ok(existing);
        }

        let body_type = match world.body_type(id) {
            BodyType::Dynamic => BODY_TYPE_DYNAMIC,
            BodyType::Kinematic => BODY_TYPE_KINEMATIC,
            BodyType::Static => {
                // Report unsupported static geometry as ShapeUnsupported; static supported bodies as BadParams.
                validate_supported_shape_kind(world.body_shape(id), world.local_center(id))?;
                return Err(GpuPhysicsError::BadParams);
            }
        };

        // Validate shape and capacity before mutating any SoA buffer or the convex heap.
        let local_center = world.local_center(id);
        let prepared = prepare_shape(
            world.body_shape(id),
            local_center,
            self.convex_vertices.len(),
            max_convex_vertices,
        )?;
        if self.len() >= max_bodies as usize {
            return Err(GpuPhysicsError::BodyCap);
        }

        // If an older stale generation still occupied `id`'s side-table index, keep its old slot
        // untouched unless explicitly untagged, or refuse duplicate slot overwrite on the same index.
        if self.side_table.raw_slot(id) != INVALID_GPU_SLOT {
            // Untagging a stale generation is explicit; avoid silently clobbering the old slot.
            self.dropped_stale_records += 1;
            return Err(GpuPhysicsError::UnknownBody);
        }

        let (shape_kind, shape_record, extra_verts) = prepared;
        let slot = self.side_table.insert(BodyKey { id, generation })?;
        if !extra_verts.is_empty() {
            self.convex_vertices.extend_from_slice(&extra_verts);
        }

        if self.slot_ownership.len() < self.position.len() {
            self.slot_ownership
                .resize(self.position.len(), SlotOwnership::GpuTier);
        }
        if self.query_masks.len() < self.position.len() {
            self.query_masks.resize(self.position.len(), 1);
        }

        self.position.push(GpuVec4::default());
        self.orientation.push(GpuQuat::default());
        self.linear_velocity.push(GpuVec4::default());
        self.angular_velocity.push(GpuVec4::default());
        self.inv_mass_inertia.push(GpuInvMassInertia::default());
        self.flags.push(GpuFlags {
            body_type,
            shape_kind,
            sleep_state: SLEEP_STATE_AWAKE,
            color_hint: 0,
        });
        self.shape.push(shape_record);
        self.aabb.push(GpuAabb::default());
        self.dynamics.push(GpuDynamics::default());
        self.sleep.push(GpuSleep::default());
        self.query_masks.push(world.body_filter(id).category_bits as u32);
        self.slot_ownership.push(SlotOwnership::GpuTier);

        self.write_slot_from_world(slot as usize, world, id, false);
        Ok(slot)
    }

    /// Register or refresh a CPU sim body as a kinematic obstacle in the dense GPU SoA layout
    /// (`flags.body_type = BODY_TYPE_KINEMATIC`, `inv_mass_inertia = 0`, never integrated on GPU;
    /// spec 146 § 5).
    ///
    /// If `(id, generation)` is already simulated by the GPU tier (`SlotOwnership::GpuTier`), it is
    /// NOT uploaded a second time and [`ObstacleSlotOutcome::AlreadyGpuSimulated`] is returned.
    ///
    /// # Errors
    ///
    /// Returns `UnknownBody` if `(id, generation)` is not live in `world`, `ShapeUnsupported` if
    /// the shape is not a sphere, capsule, box, or convex hull with at most 64 vertices,
    /// `BadParams` if the body is static, or `BodyCap` if adding the obstacle exceeds capacity.
    pub fn register_cpu_obstacle(
        &mut self,
        world: &World,
        id: BodyId,
        generation: u32,
        max_bodies: u32,
        max_convex_vertices: u32,
    ) -> Result<ObstacleSlotOutcome, GpuPhysicsError> {
        let Some(pose) = world.body_obstacle_pose(id, generation) else {
            return Err(GpuPhysicsError::UnknownBody);
        };

        let existing = self.side_table.slot_of(id, generation);
        if existing != INVALID_GPU_SLOT {
            if self.slot_ownership(existing) == Some(SlotOwnership::GpuTier) {
                return Ok(ObstacleSlotOutcome::AlreadyGpuSimulated(existing));
            }
            self.write_obstacle_pose_to_slot(existing as usize, pose);
            return Ok(ObstacleSlotOutcome::Uploaded {
                slot: existing,
                newly_allocated: false,
            });
        }

        if pose.body_type == BodyType::Static {
            validate_supported_shape_kind(world.body_shape(id), world.local_center(id))?;
            return Err(GpuPhysicsError::BadParams);
        }

        let local_center = world.local_center(id);
        validate_supported_shape_kind(world.body_shape(id), local_center)?;

        // If an older recycled CPU obstacle occupied this BodyId index, retire the stale obstacle slot
        // before preparing the convex span so heap offsets reflect the compacted convex heap.
        let raw = self.side_table.raw_slot(id);
        if raw != INVALID_GPU_SLOT {
            if let Some(old_key) = self.side_table.body_at_slot(raw)
                && self.slot_ownership(raw) == Some(SlotOwnership::CpuObstacle)
                && world.body_generation(old_key.id) != Some(old_key.generation)
            {
                self.dropped_stale_records += 1;
                let _ = self.untag_body(old_key.id, old_key.generation);
            } else {
                self.dropped_stale_records += 1;
                return Err(GpuPhysicsError::UnknownBody);
            }
        }

        let prepared = prepare_shape(
            world.body_shape(id),
            local_center,
            self.convex_vertices.len(),
            max_convex_vertices,
        )?;

        if self.len() >= max_bodies as usize {
            return Err(GpuPhysicsError::BodyCap);
        }

        let (shape_kind, shape_record, extra_verts) = prepared;
        let slot = self.side_table.insert(BodyKey { id, generation })?;
        if !extra_verts.is_empty() {
            self.convex_vertices.extend_from_slice(&extra_verts);
        }
        if self.slot_ownership.len() < self.position.len() {
            self.slot_ownership
                .resize(self.position.len(), SlotOwnership::GpuTier);
        }
        if self.query_masks.len() < self.position.len() {
            self.query_masks.resize(self.position.len(), 1);
        }

        self.position.push(GpuVec4::default());
        self.orientation.push(GpuQuat::default());
        self.linear_velocity.push(GpuVec4::default());
        self.angular_velocity.push(GpuVec4::default());
        self.inv_mass_inertia.push(GpuInvMassInertia { data: [0.0; 4] });
        self.flags.push(GpuFlags {
            body_type: BODY_TYPE_KINEMATIC,
            shape_kind,
            sleep_state: SLEEP_STATE_AWAKE,
            color_hint: 0,
        });
        self.shape.push(shape_record);
        self.aabb.push(GpuAabb::default());
        self.dynamics.push(GpuDynamics::default());
        self.sleep.push(GpuSleep::default());
        self.query_masks.push(pose.category_mask);
        self.slot_ownership.push(SlotOwnership::CpuObstacle);

        self.write_obstacle_pose_to_slot(slot as usize, pose);
        Ok(ObstacleSlotOutcome::Uploaded {
            slot,
            newly_allocated: true,
        })
    }

    /// Remove a registered CPU kinematic obstacle from the dense SoA layout.
    ///
    /// Refuses with [`GpuPhysicsError::UnknownBody`] if `(id, generation)` is absent or owned by
    /// the GPU simulation tier rather than registered as a CPU obstacle.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::UnknownBody`] when no matching CPU obstacle is registered.
    pub fn unregister_cpu_obstacle(&mut self, id: BodyId, generation: u32) -> Result<(), GpuPhysicsError> {
        let slot = self.side_table.slot_of(id, generation);
        if slot == INVALID_GPU_SLOT || !self.is_cpu_obstacle(slot) {
            return Err(GpuPhysicsError::UnknownBody);
        }
        self.untag_body(id, generation)
    }

    /// Remove a tagged body from the dense SoA layout, leaving [`INVALID_GPU_SLOT`] in the side table.
    ///
    /// A convex hull's vertices are cut out of the heap and every later hull span is shifted down
    /// by that count, so a tag/untag stream does not keep dead vertices against
    /// `max_convex_vertices`. The heap is cleared when the last body leaves.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::UnknownBody`] if `(id, generation)` is not tagged.
    pub fn untag_body(&mut self, id: BodyId, generation: u32) -> Result<(), GpuPhysicsError> {
        let slot_idx = self.side_table.swap_remove(id, generation)?;
        let removed_convex = if self
            .flags
            .get(slot_idx)
            .is_some_and(|flags| flags.shape_kind == SHAPE_KIND_CONVEX)
        {
            self.shape.get(slot_idx).map(|record| record.convex_span())
        } else {
            None
        };
        self.position.swap_remove(slot_idx);
        self.orientation.swap_remove(slot_idx);
        self.linear_velocity.swap_remove(slot_idx);
        self.angular_velocity.swap_remove(slot_idx);
        self.inv_mass_inertia.swap_remove(slot_idx);
        self.flags.swap_remove(slot_idx);
        self.shape.swap_remove(slot_idx);
        self.aabb.swap_remove(slot_idx);
        self.dynamics.swap_remove(slot_idx);
        self.sleep.swap_remove(slot_idx);
        if slot_idx < self.query_masks.len() {
            self.query_masks.swap_remove(slot_idx);
        }
        if slot_idx < self.slot_ownership.len() {
            self.slot_ownership.swap_remove(slot_idx);
        }
        if self.position.is_empty() {
            self.convex_vertices.clear();
        } else if let Some((first, count)) = removed_convex {
            self.reclaim_convex_span(first, count);
        }
        Ok(())
    }

    /// Drop `[first, first + count)` from the convex heap and shift later convex spans down.
    ///
    /// Spans that do not start at or after the removed range are left alone. A count of zero, an
    /// overflowing range, or a range past the heap is a no-op so a corrupt record cannot panic a
    /// streaming untag.
    fn reclaim_convex_span(&mut self, first: u32, count: u32) {
        if count == 0 {
            return;
        }
        let Some(end) = first.checked_add(count) else {
            return;
        };
        let start = first as usize;
        let end_us = end as usize;
        if end_us > self.convex_vertices.len() {
            return;
        }
        self.convex_vertices.drain(start..end_us);
        for (flags, record) in self.flags.iter().zip(self.shape.iter_mut()) {
            if flags.shape_kind != SHAPE_KIND_CONVEX {
                continue;
            }
            let (span_first, span_count) = record.convex_span();
            if span_first >= end {
                *record = GpuShapeRecord::convex(span_first - count, span_count);
            }
        }
    }

    /// Copy accumulated force and torque from `world` into each live GPU-owned slot.
    ///
    /// Poses, velocities, gravity scale, and damping stay as they are, so a GPU-owned body can
    /// take a new external load without copying the frozen core pose back over the integrated
    /// one. CPU obstacle slots and stale generations are left untouched. Returns true when any
    /// force or torque word changed.
    pub fn pull_external_loads(&mut self, world: &World) -> bool {
        let mut changed = false;
        let count = self.side_table.len();
        for slot in 0..count {
            if self.is_cpu_obstacle(slot as u32) {
                continue;
            }
            let Some(key) = self.side_table.body_at_slot(slot as u32) else {
                continue;
            };
            if world.body_generation(key.id) != Some(key.generation) {
                continue;
            }
            let force = world.accumulated_force(key.id);
            let torque = world.accumulated_torque(key.id);
            let Some(record) = self.dynamics.get_mut(slot) else {
                continue;
            };
            let force_words = &mut record.force_gravity_scale;
            let torque_words = &mut record.torque_linear_damping;
            if force_words[0] != force.x
                || force_words[1] != force.y
                || force_words[2] != force.z
                || torque_words[0] != torque.x
                || torque_words[1] != torque.y
                || torque_words[2] != torque.z
            {
                force_words[0] = force.x;
                force_words[1] = force.y;
                force_words[2] = force.z;
                torque_words[0] = torque.x;
                torque_words[1] = torque.y;
                torque_words[2] = torque.z;
                changed = true;
            }
        }
        changed
    }

    /// Zero accumulated force and torque on GPU-owned tagged bodies whose generation still matches
    /// `world`.
    ///
    /// `BodyId` is only a slot index. A destroyed body can be replaced in that slot with a new
    /// generation, and the stale GPU key must not clear the replacement's loads. CPU obstacle
    /// slots keep their CPU forces untouched. A dead id is ignored by
    /// [`World::clear_accumulated_loads`].
    pub fn clear_matching_accumulated_loads(&self, world: &mut World) {
        let count = self.side_table.len();
        for slot in 0..count {
            if self.is_cpu_obstacle(slot as u32) {
                continue;
            }
            let Some(key) = self.side_table.body_at_slot(slot as u32) else {
                continue;
            };
            if world.body_generation(key.id) == Some(key.generation) {
                world.clear_accumulated_loads(key.id);
            }
        }
    }

    /// Upload latest poses, velocities, forces, torques, and AABBs from `world` for all tagged
    /// slots whose generation still matches `world`. Stale slots are dropped and left untouched.
    pub fn sync_from_world(&mut self, world: &World) -> SyncReport {
        let mut report = SyncReport::default();
        let count = self.side_table.len();
        for slot in 0..count {
            let Some(key) = self.side_table.body_at_slot(slot as u32) else {
                continue;
            };
            if world.body_generation(key.id) != Some(key.generation) {
                self.dropped_stale_records += 1;
                report.dropped_stale += 1;
                continue;
            }
            self.write_slot_from_world(slot, world, key.id, true);
            report.updated += 1;
        }
        report
    }

    /// Upload one body's state from `world` if its generation still matches the tagged slot.
    ///
    /// Returns `Ok(true)` when updated, `Ok(false)` when dropped for generation mismatch, or
    /// `Err(UnknownBody)` when `id` is not tagged at all.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::UnknownBody`] when `id` is not in the side table.
    pub fn upload_body_from_world(
        &mut self,
        world: &World,
        id: BodyId,
        generation: u32,
    ) -> Result<bool, GpuPhysicsError> {
        let raw = self.side_table.raw_slot(id);
        if raw == INVALID_GPU_SLOT {
            return Err(GpuPhysicsError::UnknownBody);
        }
        let slot = self.side_table.slot_of(id, generation);
        if slot == INVALID_GPU_SLOT || world.body_generation(id) != Some(generation) {
            self.dropped_stale_records += 1;
            return Ok(false);
        }
        self.write_slot_from_world(slot as usize, world, id, true);
        Ok(true)
    }

    /// Returns `true` if an impulse record targeting `(id, generation)` matches the live body in
    /// `world`; increments `dropped_stale_records` and returns `false` on mismatch.
    pub fn validate_impulse_record(&mut self, world: &World, id: BodyId, generation: u32) -> bool {
        if world.body_generation(id) == Some(generation) {
            true
        } else {
            self.dropped_stale_records += 1;
            false
        }
    }

    /// Stage CPU-uploaded wake flags (`WAKE_FLAG_AWAKE_NEIGHBOR`, `WAKE_FLAG_KINEMATIC_MOVED`)
    /// for `slot`.
    ///
    /// # Errors
    ///
    /// Returns [`GpuPhysicsError::UnknownBody`] when `slot` is out of bounds.
    pub fn set_wake_flags(&mut self, slot: u32, wake_flags: u32) -> Result<(), GpuPhysicsError> {
        let idx = slot as usize;
        let (Some(sleep), Some(flags)) = (self.sleep.get_mut(idx), self.flags.get_mut(idx)) else {
            return Err(GpuPhysicsError::UnknownBody);
        };
        sleep.wake_flags |= wake_flags;
        if (wake_flags & WAKE_FLAG_AWAKE_NEIGHBOR) != 0 {
            flags.sleep_state |= SLEEP_FLAG_WAKE_NEIGHBOR;
        }
        if (wake_flags & WAKE_FLAG_KINEMATIC_MOVED) != 0 {
            flags.sleep_state |= SLEEP_FLAG_WAKE_KINEMATIC;
        }
        Ok(())
    }

    pub(crate) fn write_obstacle_pose_to_slot(
        &mut self,
        slot: usize,
        pose: regia_phys_core::world::BodyObstaclePose,
    ) {
        let q = pose.rotation;
        let w_body = q.inv_rotate(pose.angular_velocity);
        self.position[slot] = GpuVec4::from_xyz(pose.center_of_mass.to_array());
        self.orientation[slot] = GpuQuat {
            data: [q.v.x, q.v.y, q.v.z, q.s],
        };
        self.linear_velocity[slot] = GpuVec4::from_xyz(pose.linear_velocity.to_array());
        self.angular_velocity[slot] = GpuVec4::from_xyz(w_body.to_array());
        self.inv_mass_inertia[slot] = GpuInvMassInertia { data: [0.0; 4] };
        self.flags[slot].body_type = BODY_TYPE_KINEMATIC;
        self.flags[slot].sleep_state = SLEEP_STATE_AWAKE;
        self.aabb[slot] = GpuAabb {
            min: [pose.aabb.lower.x, pose.aabb.lower.y, pose.aabb.lower.z, 0.0],
            max: [pose.aabb.upper.x, pose.aabb.upper.y, pose.aabb.upper.z, 0.0],
        };
        if slot < self.query_masks.len() {
            self.query_masks[slot] = pose.category_mask;
        }
    }

    fn write_slot_from_world(&mut self, slot: usize, world: &World, id: BodyId, preserve_sleep_state: bool) {
        let is_obstacle = self
            .slot_ownership
            .get(slot)
            .copied()
            .is_some_and(|own| own == SlotOwnership::CpuObstacle);
        let body_type = if is_obstacle {
            BODY_TYPE_KINEMATIC
        } else {
            match world.body_type(id) {
                BodyType::Dynamic => BODY_TYPE_DYNAMIC,
                BodyType::Kinematic | BodyType::Static => BODY_TYPE_KINEMATIC,
            }
        };
        let q = world.rotation(id);
        let center = world.center_of_mass(id);
        let v = world.linear_velocity(id);
        // Spec 146 § 3 stores angular velocity in the body frame.
        let w_body = q.inv_rotate(world.angular_velocity(id));

        self.position[slot] = GpuVec4::from_xyz(center.to_array());
        self.orientation[slot] = GpuQuat {
            data: [q.v.x, q.v.y, q.v.z, q.s],
        };
        self.linear_velocity[slot] = GpuVec4::from_xyz(v.to_array());
        self.angular_velocity[slot] = GpuVec4::from_xyz(w_body.to_array());

        if body_type == BODY_TYPE_DYNAMIC {
            let inv_i = world.inv_inertia_local(id);
            self.inv_mass_inertia[slot] = GpuInvMassInertia {
                data: [world.inv_mass(id), inv_i.cx.x, inv_i.cy.y, inv_i.cz.z],
            };
        } else {
            self.inv_mass_inertia[slot] = GpuInvMassInertia { data: [0.0; 4] };
        }

        self.flags[slot].body_type = body_type;
        if !preserve_sleep_state {
            self.flags[slot].sleep_state = SLEEP_STATE_AWAKE;
            self.flags[slot].color_hint = 0;
        }
        if slot < self.query_masks.len() {
            self.query_masks[slot] = world.body_filter(id).category_bits as u32;
        }

        let aabb = world.body_shape(id).compute_aabb(world.transform(id));
        self.aabb[slot] = GpuAabb {
            min: [aabb.lower.x, aabb.lower.y, aabb.lower.z, 0.0],
            max: [aabb.upper.x, aabb.upper.y, aabb.upper.z, 0.0],
        };

        let force = world.accumulated_force(id);
        let torque = world.accumulated_torque(id);
        let mut extra_flags = 0u32;
        if world.allow_fast_rotation(id) {
            extra_flags |= EXTRA_FLAG_ALLOW_FAST_ROTATION;
        }
        if world.is_bullet(id) {
            extra_flags |= EXTRA_FLAG_IS_BULLET;
        }
        extra_flags |= u32::from(world.motion_locks(id).to_bits()) << EXTRA_FLAG_MOTION_LOCKS_SHIFT;

        self.dynamics[slot] = GpuDynamics {
            force_gravity_scale: [force.x, force.y, force.z, world.gravity_scale(id)],
            torque_linear_damping: [torque.x, torque.y, torque.z, world.linear_damping(id)],
            angular_damping_extra: [world.angular_damping(id), f32::from_bits(extra_flags), 0.0, 0.0],
        };

        let max_extent = world.max_extent(id);
        let prev_time = if preserve_sleep_state {
            self.sleep[slot].time
        } else {
            0.0
        };
        let prev_wake = if preserve_sleep_state {
            self.sleep[slot].wake_flags
        } else {
            0
        };
        self.sleep[slot] = GpuSleep {
            threshold: world.sleep_threshold(id),
            time: prev_time,
            wake_flags: prev_wake,
            enable_sleep: u32::from(world.is_sleep_enabled(id)),
            max_extent: [max_extent.x, max_extent.y, max_extent.z, 0.0],
        };
    }
}

/// The GPU capsule record is radius plus half-height along body Y, centered on the local COM.
///
/// A zero-length segment has no axis and is accepted when its point is the local center. Any
/// other segment must be parallel to body Y (`|axis · Y| >= 0.9999`) and its midpoint must sit
/// on `local_center` (squared distance at most `1e-10`). A tilted or offset segment cannot be
/// stored without dropping the axis, so it is refused.
fn capsule_along_body_y(center1: Vec3, center2: Vec3, local_center: Vec3) -> bool {
    let delta = center2 - center1;
    let midpoint = Vec3::new(
        center1.x + 0.5 * delta.x,
        center1.y + 0.5 * delta.y,
        center1.z + 0.5 * delta.z,
    );
    if (midpoint - local_center).length_squared() > 1.0e-10 {
        return false;
    }
    let len = delta.length();
    if len > 1.0e-8 {
        let along_y = delta.y.abs() / len;
        if along_y < 0.9999 {
            return false;
        }
    }
    true
}

fn validate_supported_shape_kind(shape: &Shape, local_center: Vec3) -> Result<(), GpuPhysicsError> {
    match shape {
        Shape::Sphere(_) => Ok(()),
        Shape::Capsule(c) => {
            if capsule_along_body_y(c.center1, c.center2, local_center) {
                Ok(())
            } else {
                Err(GpuPhysicsError::ShapeUnsupported)
            }
        }
        Shape::Hull(hull) if hull.points.len() <= MAX_CONVEX_VERTICES => Ok(()),
        Shape::Hull(_)
        | Shape::HalfSpace(_)
        | Shape::Mesh(_)
        | Shape::HeightField(_)
        | Shape::Compound(_) => Err(GpuPhysicsError::ShapeUnsupported),
    }
}

fn prepare_shape(
    shape: &Shape,
    local_center: Vec3,
    current_heap_len: usize,
    max_convex_vertices: u32,
) -> Result<(u32, GpuShapeRecord, Vec<GpuVec4>), GpuPhysicsError> {
    match shape {
        Shape::Sphere(s) => {
            let offset = s.center - local_center;
            Ok((
                SHAPE_KIND_SPHERE,
                GpuShapeRecord::sphere(s.radius, offset.to_array()),
                Vec::new(),
            ))
        }
        Shape::Capsule(c) => {
            if !capsule_along_body_y(c.center1, c.center2, local_center) {
                return Err(GpuPhysicsError::ShapeUnsupported);
            }
            let half_height = 0.5 * c.center2.distance(c.center1);
            Ok((
                SHAPE_KIND_CAPSULE,
                GpuShapeRecord::capsule(c.radius, half_height),
                Vec::new(),
            ))
        }
        Shape::Hull(hull) => {
            if let Some([hx, hy, hz]) = try_box_half_extents(hull, local_center) {
                return Ok((
                    SHAPE_KIND_BOX,
                    GpuShapeRecord::box_extents(hx, hy, hz),
                    Vec::new(),
                ));
            }
            let count = hull.points.len();
            if count == 0 || count > MAX_CONVEX_VERTICES {
                return Err(GpuPhysicsError::ShapeUnsupported);
            }
            let new_len = current_heap_len
                .checked_add(count)
                .ok_or(GpuPhysicsError::BodyCap)?;
            if new_len > max_convex_vertices as usize {
                return Err(GpuPhysicsError::BodyCap);
            }
            let first = u32::try_from(current_heap_len).map_err(|_| GpuPhysicsError::BodyCap)?;
            let count_u32 = u32::try_from(count).map_err(|_| GpuPhysicsError::ShapeUnsupported)?;
            let verts = hull
                .points
                .iter()
                .map(|&p| GpuVec4::from_xyz((p - local_center).to_array()))
                .collect();
            Ok((SHAPE_KIND_CONVEX, GpuShapeRecord::convex(first, count_u32), verts))
        }
        Shape::HalfSpace(_) | Shape::Mesh(_) | Shape::HeightField(_) | Shape::Compound(_) => {
            Err(GpuPhysicsError::ShapeUnsupported)
        }
    }
}

/// Detects an axis-aligned box hull centered on `local_center` and returns its half-extents.
fn try_box_half_extents(hull: &Hull, local_center: Vec3) -> Option<[f32; 3]> {
    if hull.points.len() != 8 || hull.faces.len() != 6 || hull.edges.len() != 24 {
        return None;
    }
    let mid = (hull.aabb.lower + hull.aabb.upper).scale(0.5);
    if (mid - local_center).length_squared() > 1e-10 {
        return None;
    }
    let hx = 0.5 * (hull.aabb.upper.x - hull.aabb.lower.x);
    let hy = 0.5 * (hull.aabb.upper.y - hull.aabb.lower.y);
    let hz = 0.5 * (hull.aabb.upper.z - hull.aabb.lower.z);
    if !(hx > 0.0 && hy > 0.0 && hz > 0.0) {
        return None;
    }
    let tol = 1e-5 * hx.max(hy).max(hz).max(1.0);
    let mut octant_mask = 0u8;
    for &p in &hull.points {
        let d = p - mid;
        if (d.x.abs() - hx).abs() > tol || (d.y.abs() - hy).abs() > tol || (d.z.abs() - hz).abs() > tol {
            return None;
        }
        let oct = u8::from(d.x >= 0.0) | (u8::from(d.y >= 0.0) << 1) | (u8::from(d.z >= 0.0) << 2);
        octant_mask |= 1u8 << oct;
    }
    if octant_mask == 0xff {
        Some([hx, hy, hz])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use regia_phys_core::{BodyDef, Mode, ShapeDef, WorldDef};

    use super::*;

    fn fast_world() -> World {
        World::new(WorldDef {
            mode: Mode::Fast,
            ..WorldDef::default()
        })
    }

    #[test]
    fn static_and_half_space_bodies_are_refused() {
        let mut world = fast_world();
        let plane = match world.create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::ZERO,
            ShapeDef::new(Shape::half_space(Vec3::Y, 0.0)),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create half-space: {err:?}"),
        };
        let static_sphere = match world.create_body(&BodyDef::new(
            BodyType::Static,
            Vec3::new(0.0, 2.0, 0.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create static sphere: {err:?}"),
        };

        let mut host = SoaHostBuffers::default();
        assert_eq!(
            host.tag_body(&world, plane, 0, 16, 1024).err(),
            Some(GpuPhysicsError::ShapeUnsupported)
        );
        assert_eq!(
            host.tag_body(&world, static_sphere, 0, 16, 1024).err(),
            Some(GpuPhysicsError::BadParams)
        );
        assert!(host.is_empty());
    }

    #[test]
    fn swap_remove_keeps_side_table_dense_and_valid() {
        let mut world = fast_world();
        let mut ids = Vec::new();
        for i in 0..3 {
            let id = match world.create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(i as f32, 0.0, 0.0),
                ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
            )) {
                Ok(id) => id,
                Err(err) => panic!("create {i}: {err:?}"),
            };
            ids.push(id);
        }

        let mut host = SoaHostBuffers::default();
        for (expected_slot, &id) in ids.iter().enumerate() {
            let slot = match host.tag_body(&world, id, 0, 16, 1024) {
                Ok(slot) => slot,
                Err(err) => panic!("tag {expected_slot}: {err}"),
            };
            assert_eq!(slot as usize, expected_slot);
        }

        if let Err(err) = host.untag_body(ids[0], 0) {
            panic!("untag slot 0: {err}");
        }
        assert_eq!(host.side_table.raw_slot(ids[0]), INVALID_GPU_SLOT);
        assert_eq!(host.len(), 2);
        // Body 2 swapped into slot 0, body 1 remained at slot 1.
        assert_eq!(host.side_table.slot_of(ids[2], 0), 0);
        assert_eq!(host.side_table.slot_of(ids[1], 0), 1);
        assert_eq!(host.position[0].data[0], 2.0);
        assert_eq!(host.position[1].data[0], 1.0);
    }

    fn tetrahedron() -> Shape {
        let points = [Vec3::ZERO, Vec3::X, Vec3::Y, Vec3::Z];
        let triangles = [[0, 2, 1], [0, 1, 3], [0, 3, 2], [1, 2, 3]];
        let hull = match Hull::from_triangles(&points, &triangles) {
            Ok(hull) => hull,
            Err(err) => panic!("tetrahedron: {err:?}"),
        };
        Shape::Hull(hull)
    }

    #[test]
    fn capsule_off_body_y_is_shape_unsupported() {
        let mut world = fast_world();
        let y_id = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::ZERO,
            ShapeDef::new(Shape::capsule(
                Vec3::new(0.0, -0.5, 0.0),
                Vec3::new(0.0, 0.5, 0.0),
                0.2,
            )),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create Y capsule: {err:?}"),
        };
        let flipped_id = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(2.0, 0.0, 0.0),
            ShapeDef::new(Shape::capsule(
                Vec3::new(0.0, 0.5, 0.0),
                Vec3::new(0.0, -0.5, 0.0),
                0.2,
            )),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create flipped capsule: {err:?}"),
        };
        let x_id = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(4.0, 0.0, 0.0),
            ShapeDef::new(Shape::capsule(
                Vec3::new(-0.5, 0.0, 0.0),
                Vec3::new(0.5, 0.0, 0.0),
                0.2,
            )),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create X capsule: {err:?}"),
        };

        let mut host = SoaHostBuffers::default();
        let y_slot = match host.tag_body(&world, y_id, 0, 16, 1024) {
            Ok(slot) => slot,
            Err(err) => panic!("tag Y capsule: {err}"),
        };
        assert_eq!(y_slot, 0);
        assert_eq!(host.flags[0].shape_kind, SHAPE_KIND_CAPSULE);
        assert_eq!(host.shape[0].as_f32s()[1].to_bits(), 0.5f32.to_bits());
        if let Err(err) = host.tag_body(&world, flipped_id, 0, 16, 1024) {
            panic!("tag flipped Y capsule: {err}");
        }
        assert_eq!(
            host.tag_body(&world, x_id, 0, 16, 1024).err(),
            Some(GpuPhysicsError::ShapeUnsupported)
        );
        assert_eq!(host.len(), 2);
    }

    #[test]
    fn untag_compacts_convex_vertex_heap() {
        let mut world = fast_world();
        let shape = tetrahedron();
        let mut ids = Vec::new();
        for i in 0..2 {
            let id = match world.create_body(&BodyDef::new(
                BodyType::Dynamic,
                Vec3::new(i as f32 * 3.0, 0.0, 0.0),
                ShapeDef::new(shape.clone()),
            )) {
                Ok(id) => id,
                Err(err) => panic!("create tetra {i}: {err:?}"),
            };
            ids.push(id);
        }

        let mut host = SoaHostBuffers::default();
        for (i, &id) in ids.iter().enumerate() {
            if let Err(err) = host.tag_body(&world, id, 0, 16, 8) {
                panic!("tag tetra {i}: {err}");
            }
        }
        assert_eq!(host.convex_vertex_count(), 8);
        assert_eq!(host.flags[0].shape_kind, SHAPE_KIND_CONVEX);
        assert_eq!(host.shape[0].convex_span(), (0, 4));
        assert_eq!(host.shape[1].convex_span(), (4, 4));

        if let Err(err) = host.untag_body(ids[0], 0) {
            panic!("untag first tetra: {err}");
        }
        assert_eq!(host.convex_vertex_count(), 4);
        assert_eq!(host.side_table.slot_of(ids[1], 0), 0);
        assert_eq!(host.shape[0].convex_span(), (0, 4));
        assert_eq!(host.flags[0].shape_kind, SHAPE_KIND_CONVEX);

        // The removed hull's 4 vertices must be free so a retag fits in the same cap of 8.
        if let Err(err) = host.tag_body(&world, ids[0], 0, 16, 8) {
            panic!("retag first tetra into cap 8: {err}");
        }
        assert_eq!(host.convex_vertex_count(), 8);
        assert_eq!(host.shape[1].convex_span(), (4, 4));
    }

    #[test]
    fn pull_external_loads_updates_force_without_rewriting_pose() {
        let mut world = fast_world();
        let id = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(1.0, 2.0, 3.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create sphere: {err:?}"),
        };
        let mut host = SoaHostBuffers::default();
        if let Err(err) = host.tag_body(&world, id, 0, 16, 1024) {
            panic!("tag sphere: {err}");
        }
        let pose_x = host.position[0].data[0].to_bits();
        let gravity_scale = host.dynamics[0].force_gravity_scale[3].to_bits();
        let damping = host.dynamics[0].torque_linear_damping[3].to_bits();
        let com = world.center_of_mass(id);
        // Offset along Y so the force also produces torque: Y × (12, 0, 0) = (0, 0, -12).
        world.apply_force(id, Vec3::new(12.0, 0.0, 0.0), com + Vec3::Y, true);
        assert!(
            host.pull_external_loads(&world),
            "a force applied after tag must change the dynamics words"
        );
        assert_eq!(
            host.dynamics[0].force_gravity_scale[0].to_bits(),
            12.0f32.to_bits()
        );
        assert_eq!(
            host.dynamics[0].force_gravity_scale[1].to_bits(),
            0.0f32.to_bits()
        );
        assert_eq!(
            host.dynamics[0].force_gravity_scale[2].to_bits(),
            0.0f32.to_bits()
        );
        assert_eq!(host.dynamics[0].force_gravity_scale[3].to_bits(), gravity_scale);
        assert_eq!(
            host.dynamics[0].torque_linear_damping[0].to_bits(),
            0.0f32.to_bits()
        );
        assert_eq!(
            host.dynamics[0].torque_linear_damping[1].to_bits(),
            0.0f32.to_bits()
        );
        assert_eq!(
            host.dynamics[0].torque_linear_damping[2].to_bits(),
            (-12.0f32).to_bits()
        );
        assert_eq!(host.dynamics[0].torque_linear_damping[3].to_bits(), damping);
        assert_eq!(host.position[0].data[0].to_bits(), pose_x);
        assert!(
            !host.pull_external_loads(&world),
            "a second pull of the same load must not report a change"
        );
    }

    #[test]
    fn clear_matching_loads_skips_a_recycled_slot() {
        let mut world = fast_world();
        let id = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(1.0, 2.0, 3.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        )) {
            Ok(id) => id,
            Err(err) => panic!("create sphere: {err:?}"),
        };
        let generation = match world.body_generation(id) {
            Some(generation) => generation,
            None => panic!("live body has no generation"),
        };
        let mut host = SoaHostBuffers::default();
        if let Err(err) = host.tag_body(&world, id, generation, 16, 1024) {
            panic!("tag sphere: {err}");
        }
        let com = world.center_of_mass(id);
        world.apply_force(id, Vec3::new(4.0, 0.0, 0.0), com, true);
        host.clear_matching_accumulated_loads(&mut world);
        assert_eq!(
            world.accumulated_force(id),
            Vec3::ZERO,
            "a live tagged body must lose the load the GPU frame applied"
        );

        assert!(
            world.destroy_body(id),
            "destroy the tagged body so its slot can be recycled"
        );
        let recycled = match world.create_body(&BodyDef::new(
            BodyType::Dynamic,
            Vec3::new(1.0, 2.0, 3.0),
            ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
        )) {
            Ok(id) => id,
            Err(err) => panic!("recreate sphere: {err:?}"),
        };
        assert_eq!(recycled, id, "the core reuses the destroyed body slot");
        let new_generation = match world.body_generation(recycled) {
            Some(generation) => generation,
            None => panic!("recycled body has no generation"),
        };
        assert_ne!(
            new_generation, generation,
            "a recycled slot must bump the generation"
        );
        let recycled_com = world.center_of_mass(recycled);
        world.apply_force(recycled, Vec3::new(7.0, 0.0, 0.0), recycled_com, true);
        host.clear_matching_accumulated_loads(&mut world);
        assert_eq!(
            world.accumulated_force(recycled),
            Vec3::new(7.0, 0.0, 0.0),
            "a stale GPU key must not clear the replacement body's force"
        );
        assert_eq!(world.accumulated_torque(recycled), Vec3::ZERO);
    }
}
