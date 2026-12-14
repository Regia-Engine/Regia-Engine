// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2021 Jorrit Rouwe
// SPDX-FileCopyrightText: 2023 Jorrit Rouwe
// Portions ported from Jolt Physics (https://github.com/jrouwe/JoltPhysics, commit 879106b09be5a88bc68a6316ee5acabd5d28934b),
// Jolt/Physics/Constraints/CalculateSolverSteps.h and Constraint.h, MIT license.
//! Opt-in constraint priority classes and per-island substep requests.
//!
//! A joint or dynamic body requests a multiplier of 1, 2 or 4. Every awake island uses its
//! largest request, including contacts. Static ground does not join islands; a touching stack
//! and ragdoll do share an island. Kinematic bodies link islands as in the sleeping graph.
//! Removed constraints leave a conservative island until the persistent island splits.
//!
//! Four priority classes (`0..=3`, ascending solve order) share each island's color budget.
//! Single-class islands retain their original color layout and joint/contact stage order.
//! Multi-class islands solve each band's overflow serially, then its colors in ascending order.
//! Higher classes run after lower classes globally, including across the joint/contact boundary;
//! disconnected islands may reuse color numbers because they share no writable body.

use std::collections::BTreeMap;
use std::fmt;

use crate::body::NULL;
use crate::constants::{DYNAMIC_COLOR_COUNT, OVERFLOW_INDEX};
use crate::hash::{Mix, StateHash};
use crate::island::AWAKE_SET;
use crate::joint::{JointId, JointKind};
use crate::state::{DetReader, DetStateError, DetWriter};
use crate::world::{BodyId, World};

/// Multiplies the world's base number of substeps for one connected island.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum SubstepMultiplier {
    /// Keep the world's base substep count.
    #[default]
    One = 1,
    /// Twice the world's base substep count.
    Two = 2,
    /// Four times the world's base substep count.
    Four = 4,
}

impl SubstepMultiplier {
    /// The integer multiplier.
    pub const fn factor(self) -> usize {
        self as usize
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        match r.u8()? {
            1 => Ok(Self::One),
            2 => Ok(Self::Two),
            4 => Ok(Self::Four),
            n => Err(DetStateError::bad_value(format_args!("substep multiplier {n}"))),
        }
    }
}

/// Scheduling requested by one joint. Defaults preserve the existing solver path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct JointSchedule {
    /// Priority class in `0..=3`; larger classes solve later.
    pub priority: u8,
    /// Substep multiplier requested for the joint's island while the joint is active.
    pub multiplier: SubstepMultiplier,
}

/// Invalid scheduling input; a rejected setter leaves the world unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleError {
    /// The body is absent or is not dynamic where a dynamic body is required.
    InvalidBody,
    /// The joint is absent or is a collision filter, which has no solver rows.
    InvalidJoint,
    /// Priority classes must be in `0..=3`.
    InvalidPriority,
}

impl fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::InvalidBody => "invalid body for solver scheduling",
            Self::InvalidJoint => "invalid joint for solver scheduling",
            Self::InvalidPriority => "priority must be in 0..=3",
        })
    }
}
impl std::error::Error for ScheduleError {}

/// Current awake graph occupancy, counting constraint records rather than manifold points.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScheduleStats {
    /// Number of priority classes with active constraints.
    pub priority_classes: usize,
    /// Contact and joint records in each priority class.
    pub constraints_by_priority: [usize; 4],
    /// Records in each class that did not fit a regular color.
    pub overflow_by_priority: [usize; 4],
}

const PRIORITY_BITS: u8 = 0x0f;
const REPACK_SINGLE: u8 = 0x80;

/// Derived buffers rebuilt from the saved graph and island links.
#[derive(Clone, Debug, Default)]
pub(crate) struct ScheduleScratch {
    /// Active priority bits by island id; the high bit requests a full-palette rebuild.
    pub island_priorities: Vec<u8>,
    /// Previous solve order for contacts whose single-class layout is retained.
    pub contact_order: Vec<i32>,
    /// Effective substep multiplier by island id for the current solve.
    pub island_multipliers: Vec<SubstepMultiplier>,
    /// Awake-set indices of the bodies in the current substep batch.
    pub batch_bodies: Vec<usize>,
    /// Prepared contact constraints by solve band; inner capacity carries across steps.
    pub contacts_by_band: Vec<Vec<super::contact::ContactConstraint>>,
    /// Joint ids by solve band; inner capacity carries across steps.
    pub joints_by_band: Vec<Vec<i32>>,
}

fn keep_single(mask: u8) -> bool {
    (mask & PRIORITY_BITS).is_power_of_two() && mask & REPACK_SINGLE == 0
}

fn palette(mask: u8, priority: u8) -> (usize, usize, usize) {
    let bits = mask & PRIORITY_BITS;
    let count = (bits.count_ones() as usize).max(1);
    let rank = (bits & ((1 << priority) - 1)).count_ones() as usize;
    (
        rank * OVERFLOW_INDEX / count,
        (rank + 1) * OVERFLOW_INDEX / count,
        if count == 1 {
            OVERFLOW_INDEX - DYNAMIC_COLOR_COUNT
        } else {
            1
        },
    )
}

fn mark_repack(masks: &mut [u8], island: i32, color: i32, both_dynamic: bool) {
    if both_dynamic
        && color != NULL
        && color as usize != OVERFLOW_INDEX
        && color as usize >= DYNAMIC_COLOR_COUNT
        && let Some(mask) = masks.get_mut(island as usize)
        && (*mask & PRIORITY_BITS).is_power_of_two()
    {
        *mask |= REPACK_SINGLE;
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ScheduleState {
    pub joints: BTreeMap<i32, JointSchedule>,
    pub bodies: BTreeMap<i32, SubstepMultiplier>,
    pub contacts: BTreeMap<(i32, i32), u8>,
    // Retain global priority stages until a rebuild handles removal of the last extra class.
    pub banded: bool,
}

impl ScheduleState {
    pub fn joint(&self, id: i32) -> JointSchedule {
        self.joints.get(&id).copied().unwrap_or_default()
    }
    pub fn contact(&self, a: i32, b: i32) -> u8 {
        self.contacts.get(&(a.min(b), a.max(b))).copied().unwrap_or(0)
    }
    /// Whether no request differs from the default, so the state is neither saved nor hashed.
    pub fn is_default(&self) -> bool {
        self.joints.is_empty() && self.bodies.is_empty() && self.contacts.is_empty() && !self.banded
    }
    pub fn save(&self, w: &mut DetWriter) {
        w.length(self.joints.len());
        for (&id, s) in &self.joints {
            w.i32(id);
            w.u8(s.priority);
            w.u8(s.multiplier as u8);
        }
        w.length(self.bodies.len());
        for (&id, &m) in &self.bodies {
            w.i32(id);
            w.u8(m as u8);
        }
        w.length(self.contacts.len());
        for (&(a, b), &p) in &self.contacts {
            w.i32(a);
            w.i32(b);
            w.u8(p);
        }
        w.bool(self.banded);
    }
    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let joints = r.seq(|r| {
            Ok((
                r.i32()?,
                JointSchedule {
                    priority: r.u8()?,
                    multiplier: SubstepMultiplier::load(r)?,
                },
            ))
        })?;
        let bodies = r.seq(|r| Ok((r.i32()?, SubstepMultiplier::load(r)?)))?;
        let contacts = r.seq(|r| Ok(((r.i32()?, r.i32()?), r.u8()?)))?;
        if !joints.windows(2).all(|p| p[0].0 < p[1].0)
            || !bodies.windows(2).all(|p| p[0].0 < p[1].0)
            || !contacts.windows(2).all(|p| p[0].0 < p[1].0)
            || joints
                .iter()
                .any(|(id, s)| *id < 0 || s.priority > 3 || *s == JointSchedule::default())
            || bodies
                .iter()
                .any(|(id, m)| *id < 0 || *m == SubstepMultiplier::One)
            || contacts
                .iter()
                .any(|((a, b), p)| *a < 0 || a >= b || !(1..=3).contains(p))
        {
            return Err(DetStateError::bad_value("noncanonical solver schedule"));
        }
        Ok(Self {
            joints: joints.into_iter().collect(),
            bodies: bodies.into_iter().collect(),
            contacts: contacts.into_iter().collect(),
            banded: r.bool()?,
        })
    }
}

impl StateHash for ScheduleState {
    fn hash_into(&self, m: &mut Mix) {
        if self.is_default() {
            return;
        }
        m.u64(0x7363_6865_6475_6c65);
        m.u64(self.joints.len() as u64);
        for (&id, s) in &self.joints {
            m.u64(id as u64);
            m.u64(s.priority as u64);
            m.u64(s.multiplier as u64);
        }
        m.u64(self.bodies.len() as u64);
        for (&id, &factor) in &self.bodies {
            m.u64(id as u64);
            m.u64(factor as u64);
        }
        m.u64(self.contacts.len() as u64);
        for (&(a, b), &p) in &self.contacts {
            m.u64(a as u64);
            m.u64(b as u64);
            m.u64(p as u64);
        }
        m.u64(self.banded as u64);
    }
}

impl World {
    /// Set a joint's scheduling request, waking its endpoints. A filter joint has no solver rows.
    pub fn set_joint_schedule(&mut self, id: JointId, settings: JointSchedule) -> Result<(), ScheduleError> {
        if settings.priority > 3 {
            return Err(ScheduleError::InvalidPriority);
        }
        let j = self.joints.get(id).map_err(|_| ScheduleError::InvalidJoint)?;
        if matches!(j.kind, JointKind::Filter) {
            return Err(ScheduleError::InvalidJoint);
        }
        let (a, b) = (j.body_a, j.body_b);
        let previous = self.schedule.joint(id.0);
        if previous == settings {
            return Ok(());
        }
        let island = self
            .joint_islands
            .get(id.0 as usize)
            .map_or(NULL, |&(island, _)| island);
        let previous_classes = if self.schedule.banded && previous.priority != settings.priority {
            self.island_priority_mask(island)
        } else {
            0
        };
        if settings == JointSchedule::default() {
            self.schedule.joints.remove(&id.0);
        } else {
            self.schedule.joints.insert(id.0, settings);
        }
        self.wake_body(BodyId::from_index(a as u32));
        self.wake_body(BodyId::from_index(b as u32));
        // Look the island up through the joint: a world-anchored joint's static body has none.
        let island = self
            .joint_islands
            .get(id.0 as usize)
            .map_or(NULL, |&(island, _)| island);
        self.repack_collapsed_priority_island(island, previous_classes);
        Ok(())
    }

    /// Read the request stored on a joint, including while it is disabled or asleep.
    pub fn joint_schedule(&self, id: JointId) -> Result<JointSchedule, ScheduleError> {
        let joint = self.joints.get(id).map_err(|_| ScheduleError::InvalidJoint)?;
        if matches!(joint.kind, JointKind::Filter) {
            return Err(ScheduleError::InvalidJoint);
        }
        Ok(self.schedule.joint(id.0))
    }

    /// Request extra substeps through a dynamic body and wake its island.
    pub fn set_body_substep_multiplier(
        &mut self,
        id: BodyId,
        multiplier: SubstepMultiplier,
    ) -> Result<(), ScheduleError> {
        if !self.bodies.get(id.index()).is_some_and(|b| b.is_dynamic()) {
            return Err(ScheduleError::InvalidBody);
        }
        if self.body_substep_multiplier(id)? == multiplier {
            return Ok(());
        }
        if multiplier == SubstepMultiplier::One {
            self.schedule.bodies.remove(&(id.index() as i32));
        } else {
            self.schedule.bodies.insert(id.index() as i32, multiplier);
        }
        self.wake_body(id);
        Ok(())
    }

    /// Read a body's own request, before combining requests in its island.
    pub fn body_substep_multiplier(&self, id: BodyId) -> Result<SubstepMultiplier, ScheduleError> {
        if !self.bodies.get(id.index()).is_some_and(|b| b.is_dynamic()) {
            return Err(ScheduleError::InvalidBody);
        }
        Ok(self
            .schedule
            .bodies
            .get(&(id.index() as i32))
            .copied()
            .unwrap_or_default())
    }

    /// Set the priority of every contact between two bodies, including future child-shape contacts.
    /// At least one endpoint must be dynamic. Setting zero removes the override.
    pub fn set_contact_priority(&mut self, a: BodyId, b: BodyId, priority: u8) -> Result<(), ScheduleError> {
        if priority > 3 {
            return Err(ScheduleError::InvalidPriority);
        }
        let (Some(ba), Some(bb)) = (self.bodies.get(a.index()), self.bodies.get(b.index())) else {
            return Err(ScheduleError::InvalidBody);
        };
        if a == b || !(ba.is_dynamic() || bb.is_dynamic()) {
            return Err(ScheduleError::InvalidBody);
        }
        let pair = (a.index().min(b.index()) as i32, a.index().max(b.index()) as i32);
        if self.schedule.contact(pair.0, pair.1) == priority {
            return Ok(());
        }
        let island = if ba.is_dynamic() {
            ba.island_id
        } else {
            bb.island_id
        };
        let previous_classes = if self.schedule.banded {
            self.island_priority_mask(island)
        } else {
            0
        };
        if priority == 0 {
            self.schedule.contacts.remove(&pair);
        } else {
            self.schedule.contacts.insert(pair, priority);
        }
        self.wake_body(a);
        self.wake_body(b);
        let island = if self.bodies[a.index()].is_dynamic() {
            self.bodies[a.index()].island_id
        } else {
            self.bodies[b.index()].island_id
        };
        self.repack_collapsed_priority_island(island, previous_classes);
        Ok(())
    }

    /// Effective request on the body's persistent island. Contacts merge islands before the solve.
    pub fn island_substep_multiplier(&self, id: BodyId) -> Result<SubstepMultiplier, ScheduleError> {
        let b = self.bodies.get(id.index()).ok_or(ScheduleError::InvalidBody)?;
        if b.island_id == NULL {
            return Ok(SubstepMultiplier::One);
        }
        let island = &self.islands[b.island_id as usize];
        let mut multiplier = SubstepMultiplier::One;
        for body in &island.bodies {
            multiplier = multiplier.max(self.schedule.bodies.get(body).copied().unwrap_or_default());
        }
        for link in &island.joints {
            if let Some(Some(joint)) = self.joints.joints.get(link.joint_id as usize)
                && joint.enabled
                && !matches!(joint.kind, JointKind::Filter)
            {
                multiplier = multiplier.max(self.schedule.joint(link.joint_id).multiplier);
            }
        }
        Ok(multiplier)
    }

    /// Fill `result` with each island's effective multiplier, reusing its capacity.
    pub(crate) fn fill_island_multipliers(&self, result: &mut Vec<SubstepMultiplier>) {
        result.clear();
        result.resize(self.islands.len(), SubstepMultiplier::One);
        for (&id, &m) in &self.schedule.bodies {
            let island = self.bodies[id as usize].island_id;
            if island != NULL {
                result[island as usize] = result[island as usize].max(m);
            }
        }
        for (&id, s) in &self.schedule.joints {
            if let Some(Some(j)) = self.joints.joints.get(id as usize)
                && j.enabled
                && !matches!(j.kind, JointKind::Filter)
            {
                let island = self.joint_islands[id as usize].0;
                if island != NULL {
                    result[island as usize] = result[island as usize].max(s.multiplier);
                }
            }
        }
    }

    /// Colors of awake contacts between a body pair, in contact-id order.
    pub fn contact_colors(&self, a: BodyId, b: BodyId) -> Vec<usize> {
        let (a, b) = (a.index() as i32, b.index() as i32);
        self.contacts
            .iter()
            .filter(|c| {
                c.alive
                    && c.color_index != NULL
                    && ((c.body_a() == a && c.body_b() == b) || (c.body_a() == b && c.body_b() == a))
            })
            .map(|c| c.color_index as usize)
            .collect()
    }

    /// Current joint color, or `None` when the joint is disabled or asleep.
    pub fn joint_color(&self, id: JointId) -> Result<Option<usize>, ScheduleError> {
        let j = self.joints.get(id).map_err(|_| ScheduleError::InvalidJoint)?;
        Ok((j.color != NULL).then_some(j.color as usize))
    }

    /// Inspect the current graph's color-band occupancy and serial overflow.
    pub fn solver_schedule_stats(&self) -> ScheduleStats {
        let mut stats = ScheduleStats::default();
        for c in &self.contacts {
            if c.alive && c.color_index != NULL {
                let p = self.schedule.contact(c.body_a(), c.body_b()) as usize;
                stats.constraints_by_priority[p] += 1;
                stats.overflow_by_priority[p] += usize::from(c.color_index as usize == OVERFLOW_INDEX);
            }
        }
        for (id, j) in self.joints.joints.iter().enumerate() {
            if let Some(j) = j
                && j.enabled
                && j.color != NULL
            {
                let p = self.schedule.joint(id as i32).priority as usize;
                stats.constraints_by_priority[p] += 1;
                stats.overflow_by_priority[p] += usize::from(j.color as usize == OVERFLOW_INDEX);
            }
        }
        stats.priority_classes = stats.constraints_by_priority.iter().filter(|&&n| n > 0).count();
        stats
    }

    fn island_priority_mask(&self, island: i32) -> u8 {
        let _span = tracing::trace_span!("phys_core.island_priority_mask").entered();
        let Some(island) = self.islands.get(island as usize) else {
            return 0;
        };
        let mut mask = 0;
        for link in &island.joints {
            if let Some(Some(joint)) = self.joints.joints.get(link.joint_id as usize)
                && joint.enabled
                && joint.color != NULL
            {
                mask |= 1 << self.schedule.joint(link.joint_id).priority;
            }
        }
        for link in &island.contacts {
            let contact = &self.contacts[link.contact_id as usize];
            if contact.alive && contact.color_index != NULL {
                mask |= 1 << self.schedule.contact(contact.body_a(), contact.body_b());
            }
        }
        mask
    }

    fn repack_collapsed_priority_island(&mut self, island: i32, previous_classes: u8) {
        if previous_classes.count_ones() > 1 && self.island_priority_mask(island).is_power_of_two() {
            // Save the rebuilt graph itself so snapshots taken before the next step replay it.
            self.recolor_priorities_for(Some(island));
        }
    }

    /// Rebuild active class masks from current links, including after an island split.
    pub(crate) fn fill_island_priorities(&self, masks: &mut Vec<u8>) {
        masks.resize(self.islands.len(), 0);
        masks.fill(0);
        for (id, joint) in self.joints.joints.iter().enumerate() {
            if let Some(joint) = joint
                && joint.enabled
                && joint.color != NULL
                && let Some(&(island, _)) = self.joint_islands.get(id)
                && island != NULL
            {
                masks[island as usize] |= 1 << self.schedule.joint(id as i32).priority;
            }
        }
        for contact in &self.contacts {
            if contact.alive && contact.color_index != NULL {
                masks[contact.island_id as usize] |=
                    1 << self.schedule.contact(contact.body_a(), contact.body_b());
            }
        }
    }

    pub(crate) fn recolor_priorities(&mut self) {
        self.recolor_priorities_for(None);
    }

    fn recolor_priorities_for(&mut self, repack_island: Option<i32>) {
        let reset =
            self.schedule.contacts.is_empty() && self.schedule.joints.values().all(|s| s.priority == 0);
        if !self.schedule.banded && reset {
            return;
        }
        let stats = self.solver_schedule_stats();
        let banded = stats.priority_classes > 1;
        if !banded && !self.schedule.banded {
            return;
        }
        let _span = tracing::trace_span!("phys_core.priority_colors").entered();
        let mut scratch = std::mem::take(&mut self.schedule_scratch);
        self.fill_island_priorities(&mut scratch.island_priorities);
        if let Some(island) = repack_island
            && let Some(mask) = scratch.island_priorities.get_mut(island as usize)
            && mask.is_power_of_two()
        {
            *mask |= REPACK_SINGLE;
        }
        for (id, joint) in self.joints.joints.iter().enumerate() {
            if let Some(joint) = joint {
                mark_repack(
                    &mut scratch.island_priorities,
                    self.joint_islands.get(id).map_or(NULL, |&(island, _)| island),
                    joint.color,
                    self.bodies[joint.body_a as usize].is_dynamic()
                        && self.bodies[joint.body_b as usize].is_dynamic(),
                );
            }
        }
        for contact in &self.contacts {
            if contact.alive {
                mark_repack(
                    &mut scratch.island_priorities,
                    contact.island_id,
                    contact.color_index,
                    self.bodies[contact.body_a() as usize].is_dynamic()
                        && self.bodies[contact.body_b() as usize].is_dynamic(),
                );
            }
        }
        scratch.contact_order.clear();
        for color in std::iter::once(OVERFLOW_INDEX).chain(0..OVERFLOW_INDEX) {
            for &id in &self.graph.colors[color].contacts {
                let island = self.contacts[id as usize].island_id as usize;
                if keep_single(scratch.island_priorities[island]) {
                    scratch.contact_order.push(id);
                }
            }
        }
        // Rebuild the masks and lists while retaining their storage and singleton solve order.
        for color in &mut self.graph.colors {
            color.body_set.clear_all();
            color.contacts.clear();
        }
        for (id, joint) in self.joints.joints.iter_mut().enumerate() {
            if let Some(joint) = joint
                && joint.enabled
                && joint.color != NULL
            {
                let mask = self
                    .joint_islands
                    .get(id)
                    .and_then(|&(island, _)| scratch.island_priorities.get(island as usize))
                    .copied()
                    .unwrap_or(0);
                let pair = (joint.body_a, joint.body_b);
                let dynamic = (
                    self.bodies[joint.body_a as usize].is_dynamic(),
                    self.bodies[joint.body_b as usize].is_dynamic(),
                );
                joint.color = if keep_single(mask) {
                    self.graph.retain_color(joint.color as usize, pair, dynamic)
                } else {
                    let (start, end, reserved) = palette(mask, self.schedule.joint(id as i32).priority);
                    self.graph
                        .assign_color_range(pair, dynamic, (start, end), reserved)
                } as i32;
            }
        }
        for (id, contact) in self.contacts.iter_mut().enumerate() {
            if contact.alive && contact.touching && contact.set_index == AWAKE_SET {
                let mask = scratch.island_priorities[contact.island_id as usize];
                if keep_single(mask) {
                    continue;
                }
                let (a, b) = (contact.body_a(), contact.body_b());
                let (start, end, reserved) = palette(mask, self.schedule.contact(a, b));
                let color = self.graph.assign_color_range(
                    (a, b),
                    (
                        self.bodies[a as usize].is_dynamic(),
                        self.bodies[b as usize].is_dynamic(),
                    ),
                    (start, end),
                    reserved,
                );
                contact.color_index = color as i32;
                contact.local_index = self.graph.colors[color].contacts.len() as i32;
                self.graph.colors[color].contacts.push(id as i32);
            }
        }
        for &id in &scratch.contact_order {
            let contact = &mut self.contacts[id as usize];
            let (a, b) = (contact.body_a(), contact.body_b());
            let color = self.graph.retain_color(
                contact.color_index as usize,
                (a, b),
                (
                    self.bodies[a as usize].is_dynamic(),
                    self.bodies[b as usize].is_dynamic(),
                ),
            );
            contact.local_index = self.graph.colors[color].contacts.len() as i32;
            self.graph.colors[color].contacts.push(id);
        }
        self.schedule_scratch = scratch;
        self.schedule.banded = banded;
    }

    pub(crate) fn validate_schedule(&self) -> Result<(), DetStateError> {
        for &id in self.schedule.joints.keys() {
            let j = self
                .joints
                .get(JointId(id))
                .map_err(|_| DetStateError::bad_value("schedule joint id"))?;
            if matches!(j.kind, JointKind::Filter) {
                return Err(DetStateError::bad_value("schedule filter joint"));
            }
        }
        for &id in self.schedule.bodies.keys() {
            if !self.bodies.get(id as usize).is_some_and(|b| b.is_dynamic()) {
                return Err(DetStateError::bad_value("schedule body id"));
            }
        }
        for &(a, b) in self.schedule.contacts.keys() {
            let (Some(a), Some(b)) = (self.bodies.get(a as usize), self.bodies.get(b as usize)) else {
                return Err(DetStateError::bad_value("schedule contact ids"));
            };
            if !(a.is_dynamic() || b.is_dynamic()) {
                return Err(DetStateError::bad_value("schedule contact types"));
            }
        }
        Ok(())
    }
}
