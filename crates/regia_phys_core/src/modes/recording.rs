// SPDX-License-Identifier: MPL-2.0
//! [`RecordingBody`]: a [`ModeBody`] that keeps every call, for tests, goldens and agent checks.

use super::def::{ColliderSetId, Filter, MassProps, MotionType, MovementModelId};
use super::machine::{ModeBody, Separation};
use crate::hash::{Mix, StateHash};

/// One call a machine made on a [`RecordingBody`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum BodyCall {
    /// [`ModeBody::set_colliders`].
    Colliders(ColliderSetId, Separation),
    /// [`ModeBody::set_mass`].
    Mass(MassProps),
    /// [`ModeBody::set_motion`].
    Motion(MotionType),
    /// [`ModeBody::set_filter`].
    Filter(Filter),
    /// [`ModeBody::set_movement`].
    Movement(MovementModelId),
}

/// A body with no world: it records every call and answers [`ModeBody::overlap_depth`] from a table
/// the test sets (0 for a set not in it).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecordingBody {
    /// Every call, oldest first.
    pub calls: Vec<BodyCall>,
    /// `(set, depth)` answers for [`ModeBody::overlap_depth`]; the first match wins.
    pub depths: Vec<(ColliderSetId, f32)>,
}

impl RecordingBody {
    /// Answer `depth` for `set` from now on.
    pub fn set_depth(&mut self, set: ColliderSetId, depth: f32) {
        match self.depths.iter_mut().find(|(s, _)| *s == set) {
            Some(entry) => entry.1 = depth,
            None => self.depths.push((set, depth)),
        }
    }

    /// The last collider set handed over, if any.
    pub fn colliders(&self) -> Option<ColliderSetId> {
        self.calls.iter().rev().find_map(|c| match c {
            BodyCall::Colliders(s, _) => Some(*s),
            _ => None,
        })
    }

    /// The last mass properties handed over, if any.
    pub fn mass(&self) -> Option<MassProps> {
        self.calls.iter().rev().find_map(|c| match c {
            BodyCall::Mass(m) => Some(*m),
            _ => None,
        })
    }
}

impl ModeBody for RecordingBody {
    fn overlap_depth(&self, set: ColliderSetId) -> f32 {
        self.depths
            .iter()
            .find(|(s, _)| *s == set)
            .map_or(0.0, |(_, d)| *d)
    }

    fn set_colliders(&mut self, set: ColliderSetId, separation: Separation) {
        self.calls.push(BodyCall::Colliders(set, separation));
    }

    fn set_mass(&mut self, mass: &MassProps) {
        self.calls.push(BodyCall::Mass(*mass));
    }

    fn set_motion(&mut self, motion: MotionType) {
        self.calls.push(BodyCall::Motion(motion));
    }

    fn set_filter(&mut self, filter: Filter) {
        self.calls.push(BodyCall::Filter(filter));
    }

    fn set_movement(&mut self, model: MovementModelId) {
        self.calls.push(BodyCall::Movement(model));
    }
}

impl StateHash for Separation {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::None => mix.u64(0),
            Self::PushOut { max_speed } => (1u8, *max_speed).hash_into(mix),
        }
    }
}

impl StateHash for BodyCall {
    fn hash_into(&self, mix: &mut Mix) {
        match self {
            Self::Colliders(s, sep) => (0u8, *s, *sep).hash_into(mix),
            Self::Mass(m) => (1u8, *m).hash_into(mix),
            Self::Motion(m) => (2u8, *m).hash_into(mix),
            Self::Filter(f) => (3u8, *f).hash_into(mix),
            Self::Movement(m) => (4u8, *m).hash_into(mix),
        }
    }
}

impl StateHash for RecordingBody {
    fn hash_into(&self, mix: &mut Mix) {
        self.calls.hash_into(mix);
    }
}
