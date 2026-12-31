// SPDX-License-Identifier: MPL-2.0
//! Grow-region selection (ADR-16820): one seed (a terrain cell, a scatter instance, a voxel or a
//! splat) grows breadth-first over connected neighbors until a stopping rule hits, and the grown
//! group is then moved, copied, turned or scaled as one.
//!
//! - [`region`]: the graph walk, the rules and the group transform.
//! - [`sources`]: what a seed grows over, per kind.
//! - [`gesture`]: the live edit of a grown group, one undo step per gesture. `terrain_edit` plans
//!   the strokes of the two kinds that live in a terrain.
//! - [`agent`]: `editor.select_grow` and `editor.grow_transform`.
//! - [`ui`]: the viewport tool and its window.

use std::sync::Arc;

use regia_core::math::{Quat, Vec3};
use regia_ecs::prelude::*;

pub mod agent;
pub mod gesture;
pub mod region;
pub mod sources;
mod terrain_edit;
pub mod ui;

pub use gesture::{GroupGesture, LiveGesture, cancel_live, transform_group};
pub use region::{GroupTransform, GrowAxis, GrowError, GrowRules};
pub use sources::{grow_from, pivot_of};

/// What a region grows over.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum GrowKind {
    /// Height samples of a terrain.
    #[default]
    Terrain,
    /// Mesh instances: level entities, or the painted scatter of one class.
    Scatter,
    /// Grid blocks: cube blockout brushes on one lattice.
    Voxel,
    /// Points of the loaded splat set.
    Splat,
}

impl GrowKind {
    /// Every kind, in panel order.
    pub const ALL: [Self; 4] = [Self::Terrain, Self::Scatter, Self::Voxel, Self::Splat];

    /// The protocol name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Terrain => "terrain",
            Self::Scatter => "scatter",
            Self::Voxel => "voxel",
            Self::Splat => "splat",
        }
    }

    /// The kind called `name`.
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// The rules a panel starts with and an agent call falls back to.
    #[must_use]
    pub fn default_rules(self) -> GrowRules {
        let surface = GrowRules {
            label: true,
            height_step: Some(1.0),
            normal_angle: Some(30.0),
            max_distance: Some(50.0),
            link_distance: 4.0,
        };
        match self {
            Self::Terrain | Self::Scatter => surface,
            // Every step of a block wall is one block high and its corners turn 90 degrees.
            Self::Voxel => GrowRules {
                height_step: None,
                normal_angle: None,
                ..surface
            },
            Self::Splat => GrowRules {
                link_distance: 0.25,
                ..surface
            },
        }
    }
}

/// Where a region starts.
#[derive(Debug, Clone, PartialEq)]
pub enum GrowSeed {
    /// One height sample.
    Terrain {
        /// The terrain entity.
        terrain: Entity,
        /// Column and row of the sample.
        cell: [u32; 2],
    },
    /// One mesh instance placed as a level entity.
    Instance {
        /// The instance.
        entity: Entity,
    },
    /// One painted scatter instance.
    Painted {
        /// The terrain entity that holds the painted store.
        terrain: Entity,
        /// The scatter class.
        class: String,
        /// The instance's id in the class.
        id: u64,
    },
    /// One grid block.
    Voxel {
        /// The block's brush entity.
        entity: Entity,
    },
    /// One point of [`GrowPoints`].
    Splat {
        /// Index into the set.
        index: u32,
    },
}

impl GrowSeed {
    /// The kind it grows over.
    #[must_use]
    pub fn kind(&self) -> GrowKind {
        match self {
            Self::Terrain { .. } => GrowKind::Terrain,
            Self::Instance { .. } | Self::Painted { .. } => GrowKind::Scatter,
            Self::Voxel { .. } => GrowKind::Voxel,
            Self::Splat { .. } => GrowKind::Splat,
        }
    }
}

/// The members of a grown group, sorted ascending. Entities are kept as id bits and resolved
/// through [`crate::command::resolve_entity`], so a group survives an undone delete.
#[derive(Debug, Clone, PartialEq)]
pub enum GrownGroup {
    /// Height samples, `row * width + column`.
    Terrain {
        /// The terrain entity.
        terrain: u64,
        /// The samples.
        cells: Arc<Vec<u32>>,
    },
    /// Mesh instances placed as level entities.
    Instances(Arc<Vec<u64>>),
    /// Painted scatter instances of one class.
    Painted {
        /// The terrain entity that holds the painted store.
        terrain: u64,
        /// The scatter class.
        class: String,
        /// Instance ids.
        ids: Arc<Vec<u64>>,
    },
    /// Grid blocks.
    Voxels(Arc<Vec<u64>>),
    /// Indices into [`GrowPoints`].
    Splats(Arc<Vec<u32>>),
}

impl GrownGroup {
    /// The kind of its members.
    #[must_use]
    pub fn kind(&self) -> GrowKind {
        match self {
            Self::Terrain { .. } => GrowKind::Terrain,
            Self::Instances(_) | Self::Painted { .. } => GrowKind::Scatter,
            Self::Voxels(_) => GrowKind::Voxel,
            Self::Splats(_) => GrowKind::Splat,
        }
    }

    /// How many members it has.
    #[must_use]
    pub fn len(&self) -> usize {
        match self {
            Self::Terrain { cells, .. } => cells.len(),
            Self::Painted { ids, .. } => ids.len(),
            Self::Instances(bits) | Self::Voxels(bits) => bits.len(),
            Self::Splats(indices) => indices.len(),
        }
    }

    /// Whether it has none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The first `limit` member ids, ascending.
    #[must_use]
    pub fn member_ids(&self, limit: usize) -> Vec<u64> {
        match self {
            Self::Terrain { cells: ids, .. } | Self::Splats(ids) => {
                ids.iter().take(limit).copied().map(u64::from).collect()
            }
            Self::Painted { ids, .. } | Self::Instances(ids) | Self::Voxels(ids) => {
                ids.iter().take(limit).copied().collect()
            }
        }
    }
}

/// The current grown group, `None` before the first grow. Changed by a grow and by a group edit;
/// undoing the edit brings back the group it started from.
#[derive(Resource, Debug, Clone, Default, PartialEq)]
pub struct GrownSelection(pub Option<GrownGroup>);

/// Splat points a region can grow over, one entry per splat in every array.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PointSet {
    positions: Vec<Vec3>,
    rotations: Vec<Quat>,
    scales: Vec<Vec3>,
    labels: Option<Vec<u32>>,
    sources: Vec<u32>,
}

impl PointSet {
    /// A set of splats: centers, orientations, per-axis standard deviations (linear, meters) and
    /// optional semantic labels.
    ///
    /// # Errors
    /// [`GrowError::Seed`] when the arrays differ in length, hold more than `u32::MAX` splats or
    /// hold a value that is not finite.
    pub fn new(
        positions: Vec<Vec3>,
        rotations: Vec<Quat>,
        scales: Vec<Vec3>,
        labels: Option<Vec<u32>>,
    ) -> Result<Self, GrowError> {
        let n = positions.len();
        let count = u32::try_from(n)
            .map_err(|_| GrowError::Seed("a splat set holds at most 2^32 - 1 points".into()))?;
        if rotations.len() != n || scales.len() != n || labels.as_ref().is_some_and(|l| l.len() != n) {
            return Err(GrowError::Seed(
                "a splat set needs one rotation, scale and label per position".into(),
            ));
        }
        let finite = positions.iter().chain(&scales).all(|v| v.is_finite())
            && rotations
                .iter()
                .all(|q| q.is_finite() && q.length_squared() > 0.0);
        if !finite {
            return Err(GrowError::Seed("splat values must be finite".into()));
        }
        Ok(Self {
            positions,
            rotations: rotations.into_iter().map(Quat::normalize).collect(),
            scales,
            labels,
            sources: (0..count).collect(),
        })
    }

    /// Splats in the set.
    #[must_use]
    pub fn len(&self) -> usize {
        self.positions.len()
    }

    /// Whether it holds none.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.positions.is_empty()
    }

    /// Centers.
    #[must_use]
    pub fn positions(&self) -> &[Vec3] {
        &self.positions
    }

    /// Unit orientations.
    #[must_use]
    pub fn rotations(&self) -> &[Quat] {
        &self.rotations
    }

    /// Per-axis standard deviations, meters.
    #[must_use]
    pub fn scales(&self) -> &[Vec3] {
        &self.scales
    }

    /// For each splat, the splat of the set as it was loaded that it is or was copied from: where
    /// a renderer finds the color and opacity.
    #[must_use]
    pub fn sources(&self) -> &[u32] {
        &self.sources
    }

    /// Semantic label of splat `index`.
    #[must_use]
    pub fn label(&self, index: usize) -> Option<u32> {
        self.labels.as_ref().and_then(|l| l.get(index)).copied()
    }

    /// The axis a flat splat faces along: its thinnest one. A splat has no front, so the sign is
    /// arbitrary.
    #[must_use]
    pub fn axis(&self, index: usize) -> Vec3 {
        let s = self.scales[index].abs();
        let thinnest = if s.x <= s.y && s.x <= s.z {
            Vec3::X
        } else if s.y <= s.z {
            Vec3::Y
        } else {
            Vec3::Z
        };
        self.rotations[index] * thinnest
    }
}

/// The splat set the editor edits. Without this resource splats cannot be seeded.
#[derive(Resource, Debug, Clone)]
pub struct GrowPoints(pub Arc<PointSet>);

/// Makes `group` the current group and, for groups of entities, the editor selection.
pub fn set_group(world: &mut World, group: Option<GrownGroup>) {
    if let Some(GrownGroup::Instances(bits) | GrownGroup::Voxels(bits)) = &group {
        let entities: Vec<Entity> = bits
            .iter()
            .filter_map(|bits| crate::command::resolve_entity(world, *bits))
            .collect();
        world
            .get_resource_or_insert_with(crate::selection::Selection::default)
            .select_only(&entities);
    }
    world.insert_resource(GrownSelection(group));
}

/// The current group.
#[must_use]
pub fn current_group(world: &World) -> Option<GrownGroup> {
    world.get_resource::<GrownSelection>().and_then(|g| g.0.clone())
}

/// The floating-origin offset: a terrain's map coordinates minus this are scene coordinates.
pub(crate) fn origin_offset(world: &World) -> Vec3 {
    world
        .get_resource::<regia_scene::streaming::OriginOffset>()
        .map_or(Vec3::ZERO, |o| Vec3::from_array(o.0.map(|axis| axis as f32)))
}
