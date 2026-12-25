// SPDX-License-Identifier: MPL-2.0
//! The nine services. Each module builds one seeded workload and steps it in serial or parallel.

use crate::{Kernel, Shape};

pub mod audio;
pub mod collision;
pub mod draw;
pub mod lua;
pub mod scheduler;
pub mod snapshot;
pub mod spatial;
pub mod transforms;
pub mod vfx;

/// One of the nine services, in contract order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Service {
    /// 1. Ordered parallel map over units with a serial commit.
    Scheduler,
    /// 2. Batched nearest, radius, cone and segment queries on `DetSpatial`.
    Spatial,
    /// 3. Hull pair tests through `collide_hulls`, one `SatCache` per pair.
    Collision,
    /// 4. Script VMs ticked one per task.
    Lua,
    /// 5. Draw-list sort keys, per-chunk sort and an ordered merge into batches.
    DrawList,
    /// 6. Parent-before-child transform composition per root subtree.
    Transforms,
    /// 7. Voice scoring in parallel, stable selection in serial.
    Audio,
    /// 8. Seeded effect emitters: births, motion and expiry.
    Vfx,
    /// 9. One `SnapshotEncoder` per recipient over one shared state.
    Snapshot,
}

impl Service {
    /// Every service, in contract order.
    pub const ALL: [Service; 9] = [
        Service::Scheduler,
        Service::Spatial,
        Service::Collision,
        Service::Lua,
        Service::DrawList,
        Service::Transforms,
        Service::Audio,
        Service::Vfx,
        Service::Snapshot,
    ];

    /// The id used on the command line and in result rows.
    pub fn id(self) -> &'static str {
        match self {
            Service::Scheduler => "scheduler",
            Service::Spatial => "spatial",
            Service::Collision => "collision",
            Service::Lua => "lua",
            Service::DrawList => "draw-list",
            Service::Transforms => "transforms",
            Service::Audio => "audio",
            Service::Vfx => "vfx",
            Service::Snapshot => "snapshot",
        }
    }

    /// The service with this id.
    pub fn from_id(id: &str) -> Option<Service> {
        Service::ALL.into_iter().find(|s| s.id() == id)
    }

    /// Builds the service's workload at `shape` from `seed`.
    ///
    /// # Errors
    ///
    /// A message when the engine setup fails (a hull that does not build, a script that does not
    /// load, a schema the encoder rejects).
    pub fn build(self, shape: &Shape, seed: u64) -> Result<Box<dyn Kernel>, String> {
        Ok(match self {
            Service::Scheduler => Box::new(scheduler::Scheduler::new(shape, seed)),
            Service::Spatial => Box::new(spatial::Spatial::new(shape, seed)?),
            Service::Collision => Box::new(collision::Collision::new(shape, seed)?),
            Service::Lua => Box::new(lua::Lua::new(shape, seed)?),
            Service::DrawList => Box::new(draw::DrawList::new(shape, seed)),
            Service::Transforms => Box::new(transforms::Transforms::new(shape, seed)),
            Service::Audio => Box::new(audio::Audio::new(shape, seed)),
            Service::Vfx => Box::new(vfx::Vfx::new(shape, seed)),
            Service::Snapshot => Box::new(snapshot::Snapshot::new(shape, seed)?),
        })
    }
}
