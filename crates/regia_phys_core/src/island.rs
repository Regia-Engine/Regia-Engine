// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/island.c, src/island.h, src/solver_set.c and src/solver_set.h, MIT licence.
//
// MIT License
//
// Copyright (c) 2026 Erin Catto
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//! Islands and solver sets: which bodies are connected by touching contacts, and which of them are
//! awake.
//!
//! An island is a set of dynamic bodies joined by touching contacts (static bodies never belong to one).
//! Linking a contact merges two islands at once; removing one only counts the removal, and the sleepiest
//! island with removals is split later, one per step. Sleep works on whole islands: an island whose
//! bodies have all rested long enough moves, with its touching contacts, into a new sleeping solver set,
//! and a touch from an awake body wakes the whole set.
//!
//! Solver sets: [`STATIC_SET`] holds the static bodies, [`DISABLED_SET`] the non-touching contacts of
//! sleeping bodies, [`AWAKE_SET`] the awake bodies, their non-touching contacts and the awake islands
//! (their touching contacts live in the constraint graph), and every set from [`FIRST_SLEEPING_SET`] up
//! is one sleeping island group with its touching contacts.

use crate::body::NULL;
use crate::hash::{Mix, StateHash};
use crate::linalg::{Quaternion, Vec3};
use crate::state::{DetReader, DetStateError, DetWriter};
use crate::world::World;

/// The static bodies' set.
pub const STATIC_SET: i32 = 0;
/// Non-touching contacts whose bodies all sleep (or are static).
pub const DISABLED_SET: i32 = 1;
/// The awake bodies, their non-touching contacts and the awake islands.
pub const AWAKE_SET: i32 = 2;
/// The first sleeping set id.
pub const FIRST_SLEEPING_SET: i32 = 3;

/// A free-list id pool: freed ids are reused last-in first-out (Box3D's `b3IdPool`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct IdPool {
    pub free: Vec<i32>,
    pub next: i32,
}

impl IdPool {
    pub fn alloc(&mut self) -> i32 {
        if let Some(id) = self.free.pop() {
            return id;
        }
        let id = self.next;
        self.next += 1;
        id
    }

    pub fn free(&mut self, id: i32) {
        self.free.push(id);
    }

    /// Reserve a specific slot id (used by `World::create_body_with_id`).
    pub fn claim(&mut self, id: i32) {
        if id >= self.next {
            for gap in self.next..id {
                self.free.push(gap);
            }
            self.next = id + 1;
        } else if let Some(pos) = self.free.iter().rposition(|&x| x == id) {
            self.free.remove(pos);
        }
    }

    pub fn save(&self, w: &mut DetWriter) {
        let Self { free, next } = self;
        w.seq(free, |w, v| w.i32(*v));
        w.i32(*next);
    }

    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            free: r.seq(|r| r.i32())?,
            next: r.i32()?,
        })
    }
}

impl StateHash for IdPool {
    fn hash_into(&self, mix: &mut Mix) {
        let Self { free, next } = self;
        hash_ids(mix, free);
        mix.u64(i64::from(*next) as u64);
    }
}

pub(crate) fn hash_ids(mix: &mut Mix, ids: &[i32]) {
    mix.u64(ids.len() as u64);
    for id in ids {
        mix.u64(i64::from(*id) as u64);
    }
}

/// A touching contact in an island's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContactLink {
    pub contact_id: i32,
    pub body_a: i32,
    pub body_b: i32,
}

/// Ceiling retaining merge headroom for restored removal counts.
pub(crate) const MAX_REMOVE_COUNT: i32 = i32::MAX / 2;

/// An enabled joint in an island's list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JointLink {
    pub joint_id: i32,
    pub body_a: i32,
    pub body_b: i32,
}

/// An island (Box3D's `b3Island`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Island {
    pub alive: bool,
    pub set_index: i32,
    /// Position in its set's island list.
    pub local_index: i32,
    pub bodies: Vec<i32>,
    pub contacts: Vec<ContactLink>,
    pub joints: Vec<JointLink>,
    /// Touching contacts or joints removed since the last split; a positive count blocks sleep until a split.
    pub constraint_remove_count: i32,
}

impl Island {
    fn dead() -> Self {
        Self {
            alive: false,
            set_index: NULL,
            local_index: NULL,
            bodies: Vec::new(),
            contacts: Vec::new(),
            joints: Vec::new(),
            constraint_remove_count: 0,
        }
    }

    pub fn save(&self, w: &mut DetWriter) {
        let Self {
            alive,
            set_index,
            local_index,
            bodies,
            contacts,
            // Written by the world's optional joint section so a joint-free island keeps its bytes.
            joints: _,
            constraint_remove_count,
        } = self;
        w.bool(*alive);
        w.i32(*set_index);
        w.i32(*local_index);
        w.seq(bodies, |w, v| w.i32(*v));
        w.seq(
            contacts,
            |w,
             &ContactLink {
                 contact_id,
                 body_a,
                 body_b,
             }| {
                w.i32(contact_id);
                w.i32(body_a);
                w.i32(body_b);
            },
        );
        w.i32(*constraint_remove_count);
    }

    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            alive: r.bool()?,
            set_index: r.i32()?,
            local_index: r.i32()?,
            bodies: r.seq(|r| r.i32())?,
            contacts: r.seq(|r| {
                Ok(ContactLink {
                    contact_id: r.i32()?,
                    body_a: r.i32()?,
                    body_b: r.i32()?,
                })
            })?,
            // Filled from the world's optional joint section.
            joints: Vec::new(),
            constraint_remove_count: r.i32()?,
        })
    }
}

impl StateHash for Island {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            alive,
            set_index,
            local_index,
            bodies,
            contacts,
            joints,
            constraint_remove_count,
        } = self;
        mix.u64(u64::from(*alive));
        mix.u64(i64::from(*set_index) as u64);
        mix.u64(i64::from(*local_index) as u64);
        hash_ids(mix, bodies);
        mix.u64(contacts.len() as u64);
        for &ContactLink {
            contact_id,
            body_a,
            body_b,
        } in contacts
        {
            for v in [contact_id, body_a, body_b] {
                mix.u64(i64::from(v) as u64);
            }
        }
        // Folded only when present, so a joint-free island hashes as before joints existed.
        if !joints.is_empty() {
            mix.u64(joints.len() as u64);
            for &JointLink {
                joint_id,
                body_a,
                body_b,
            } in joints
            {
                for v in [joint_id, body_a, body_b] {
                    mix.u64(i64::from(v) as u64);
                }
            }
        }
        mix.u64(i64::from(*constraint_remove_count) as u64);
    }
}

/// A solver set (Box3D's `b3SolverSet`): ordered id lists with swap-remove and local-index fix-ups.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SolverSet {
    pub alive: bool,
    pub bodies: Vec<i32>,
    pub contacts: Vec<i32>,
    pub joints: Vec<i32>,
    pub islands: Vec<i32>,
}

impl SolverSet {
    pub fn save(&self, w: &mut DetWriter) {
        let Self {
            alive,
            bodies,
            contacts,
            // Written by the world's optional joint section.
            joints: _,
            islands,
        } = self;
        w.bool(*alive);
        w.seq(bodies, |w, v| w.i32(*v));
        w.seq(contacts, |w, v| w.i32(*v));
        w.seq(islands, |w, v| w.i32(*v));
    }

    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        Ok(Self {
            alive: r.bool()?,
            bodies: r.seq(|r| r.i32())?,
            contacts: r.seq(|r| r.i32())?,
            // Filled from the world's optional joint section.
            joints: Vec::new(),
            islands: r.seq(|r| r.i32())?,
        })
    }
}

impl StateHash for SolverSet {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            alive,
            bodies,
            contacts,
            joints,
            islands,
        } = self;
        mix.u64(u64::from(*alive));
        hash_ids(mix, bodies);
        hash_ids(mix, contacts);
        if !joints.is_empty() {
            hash_ids(mix, joints);
        }
        hash_ids(mix, islands);
    }
}

/// Find with path halving.
fn find(parents: &mut [usize], mut x: usize) -> usize {
    while parents[x] != x {
        parents[x] = parents[parents[x]];
        x = parents[x];
    }
    x
}

impl World {
    // ----- solver-set list helpers -----

    /// Swap-remove the body at `local` from set `set` and fix the moved body's local index.
    pub(crate) fn remove_body_from_set(&mut self, set: i32, local: i32) {
        let list = &mut self.sets[set as usize].bodies;
        list.swap_remove(local as usize);
        if let Some(&moved) = list.get(local as usize) {
            self.bodies[moved as usize].local_index = local;
        }
    }

    /// Swap-remove the non-touching contact at `local` from set `set`, fixing the moved contact.
    pub(crate) fn remove_contact_from_set(&mut self, set: i32, local: i32) {
        let list = &mut self.sets[set as usize].contacts;
        list.swap_remove(local as usize);
        if let Some(&moved) = list.get(local as usize) {
            self.contacts[moved as usize].local_index = local;
        }
    }

    /// Append contact `id` to set `set`'s contact list.
    pub(crate) fn push_contact_to_set(&mut self, set: i32, id: i32) {
        let list = &mut self.sets[set as usize].contacts;
        let c = &mut self.contacts[id as usize];
        c.set_index = set;
        c.local_index = list.len() as i32;
        list.push(id);
    }

    fn remove_island_from_set(&mut self, set: i32, local: i32) {
        let list = &mut self.sets[set as usize].islands;
        list.swap_remove(local as usize);
        if let Some(&moved) = list.get(local as usize) {
            self.islands[moved as usize].local_index = local;
        }
    }

    // ----- islands -----

    /// Box3D's `b3CreateIsland`: an empty island appended to set `set`.
    pub(crate) fn create_island(&mut self, set: i32) -> i32 {
        let id = self.island_ids.alloc();
        let local_index = self.sets[set as usize].islands.len() as i32;
        self.sets[set as usize].islands.push(id);
        let island = Island {
            alive: true,
            set_index: set,
            local_index,
            bodies: Vec::new(),
            contacts: Vec::new(),
            joints: Vec::new(),
            constraint_remove_count: 0,
        };
        if id as usize == self.islands.len() {
            self.islands.push(island);
        } else {
            self.islands[id as usize] = island;
        }
        id
    }

    /// Box3D's `b3DestroyIsland`.
    pub(crate) fn destroy_island(&mut self, id: i32) {
        if self.split_island_id == id {
            self.split_island_id = NULL;
        }
        let island = &self.islands[id as usize];
        let (set, local) = (island.set_index, island.local_index);
        self.remove_island_from_set(set, local);
        self.islands[id as usize] = Island::dead();
        self.island_ids.free(id);
    }

    /// Box3D's `b3CreateIslandForBody`.
    pub(crate) fn create_island_for_body(&mut self, set: i32, body_id: i32) {
        let island_id = self.create_island(set);
        self.islands[island_id as usize].bodies.push(body_id);
        let body = &mut self.bodies[body_id as usize];
        body.island_id = island_id;
        body.island_index = 0;
    }

    /// Box3D's `b3RemoveBodyFromIsland`: remove a body (with no live contacts) from its island,
    /// destroying the island if it becomes empty.
    pub(crate) fn remove_body_from_island(&mut self, body_id: i32) {
        let island_id = self.bodies[body_id as usize].island_id;
        if island_id == NULL {
            return;
        }
        let local_index = self.bodies[body_id as usize].island_index as usize;
        let island = &mut self.islands[island_id as usize];
        island.bodies.swap_remove(local_index);
        if let Some(&moved) = island.bodies.get(local_index) {
            self.bodies[moved as usize].island_index = local_index as i32;
        }
        let empty = island.bodies.is_empty();
        self.bodies[body_id as usize].island_id = NULL;
        self.bodies[body_id as usize].island_index = NULL;
        if empty {
            self.destroy_island(island_id);
        }
    }

    /// Destroy a sleeping solver set once its last body has left (via destroy or disable).
    pub(crate) fn destroy_empty_sleeping_set(&mut self, set_id: i32) {
        if set_id >= FIRST_SLEEPING_SET && self.sets[set_id as usize].bodies.is_empty() {
            debug_assert!(self.sets[set_id as usize].contacts.is_empty());
            debug_assert!(self.sets[set_id as usize].islands.is_empty());
            self.sets[set_id as usize] = SolverSet::default();
            self.set_ids.free(set_id);
        }
    }

    pub(crate) fn add_contact_to_island(&mut self, island_id: i32, contact_id: i32) {
        let island = &mut self.islands[island_id as usize];
        let c = &mut self.contacts[contact_id as usize];
        c.island_id = island_id;
        c.island_index = island.contacts.len() as i32;
        island.contacts.push(ContactLink {
            contact_id,
            body_a: c.body_a(),
            body_b: c.body_b(),
        });
    }

    /// Box3D's `b3MergeIslands`: move the smaller island into the larger and destroy the smaller.
    pub(crate) fn merge_islands(&mut self, id_a: i32, id_b: i32) -> i32 {
        if id_a == id_b {
            return id_a;
        }
        if id_a == NULL {
            return id_b;
        }
        if id_b == NULL {
            return id_a;
        }
        let (big, small) =
            if self.islands[id_a as usize].bodies.len() >= self.islands[id_b as usize].bodies.len() {
                (id_a, id_b)
            } else {
                (id_b, id_a)
            };
        let small_bodies = std::mem::take(&mut self.islands[small as usize].bodies);
        let small_contacts = std::mem::take(&mut self.islands[small as usize].contacts);
        let small_joints = std::mem::take(&mut self.islands[small as usize].joints);
        let small_removes = self.islands[small as usize].constraint_remove_count;
        let big_island = &mut self.islands[big as usize];
        for body_id in small_bodies {
            let body = &mut self.bodies[body_id as usize];
            body.island_id = big;
            body.island_index = big_island.bodies.len() as i32;
            big_island.bodies.push(body_id);
        }
        for link in small_contacts {
            let c = &mut self.contacts[link.contact_id as usize];
            c.island_id = big;
            c.island_index = big_island.contacts.len() as i32;
            big_island.contacts.push(link);
        }
        for link in small_joints {
            let idx = big_island.joints.len() as i32;
            big_island.joints.push(link);
            self.joint_islands[link.joint_id as usize] = (big, idx);
        }
        big_island.constraint_remove_count = big_island
            .constraint_remove_count
            .saturating_add(small_removes)
            .min(MAX_REMOVE_COUNT);
        self.destroy_island(small);
        big
    }

    /// Link an enabled non-filter joint into the island graph, waking sleeping endpoints and merging
    /// their islands so jointed bodies sleep and wake together.
    pub(crate) fn link_joint(&mut self, joint_id: i32, body_a: i32, body_b: i32) {
        let set_a = self.bodies[body_a as usize].set_index;
        let set_b = self.bodies[body_b as usize].set_index;
        if set_a >= FIRST_SLEEPING_SET {
            self.wake_solver_set(set_a);
        }
        if set_b >= FIRST_SLEEPING_SET {
            let set_b_now = self.bodies[body_b as usize].set_index;
            if set_b_now >= FIRST_SLEEPING_SET {
                self.wake_solver_set(set_b_now);
            }
        }
        let island_a = self.bodies[body_a as usize].island_id;
        let island_b = self.bodies[body_b as usize].island_id;
        let island_id = self.merge_islands(island_a, island_b);
        if island_id == NULL {
            return;
        }
        if joint_id as usize >= self.joint_islands.len() {
            self.joint_islands.resize(joint_id as usize + 1, (NULL, NULL));
        }
        let island = &mut self.islands[island_id as usize];
        let idx = island.joints.len() as i32;
        island.joints.push(JointLink {
            joint_id,
            body_a,
            body_b,
        });
        self.joint_islands[joint_id as usize] = (island_id, idx);
    }

    /// Unlink a joint from its island and record the constraint removal for a future split.
    pub(crate) fn unlink_joint(&mut self, joint_id: i32) {
        let Some(&(island_id, index)) = self.joint_islands.get(joint_id as usize) else {
            return;
        };
        if island_id == NULL {
            return;
        }
        let island = &mut self.islands[island_id as usize];
        let idx = index as usize;
        island.joints.swap_remove(idx);
        if let Some(moved) = island.joints.get(idx) {
            self.joint_islands[moved.joint_id as usize] = (island_id, idx as i32);
        }
        island.constraint_remove_count = island
            .constraint_remove_count
            .saturating_add(1)
            .min(MAX_REMOVE_COUNT);
        self.joint_islands[joint_id as usize] = (NULL, NULL);
    }

    /// Box3D's `b3LinkContact`: a contact started touching. Wake a sleeping side touched by an awake
    /// one, then merge the bodies' islands and add the contact.
    pub(crate) fn link_contact(&mut self, contact_id: i32) {
        let c = &self.contacts[contact_id as usize];
        let (a, b) = (c.body_a(), c.body_b());
        let set_a = self.bodies[a as usize].set_index;
        let set_b = self.bodies[b as usize].set_index;
        if set_a == AWAKE_SET && set_b >= FIRST_SLEEPING_SET {
            self.wake_solver_set(set_b);
        }
        if set_b == AWAKE_SET && set_a >= FIRST_SLEEPING_SET {
            self.wake_solver_set(set_a);
        }
        let island_a = self.bodies[a as usize].island_id;
        let island_b = self.bodies[b as usize].island_id;
        let island = self.merge_islands(island_a, island_b);
        self.add_contact_to_island(island, contact_id);
    }

    /// Box3D's `b3UnlinkContact`: swap-remove the contact from its island and count the removal.
    pub(crate) fn unlink_contact(&mut self, contact_id: i32) {
        let c = &self.contacts[contact_id as usize];
        let island_id = c.island_id;
        let index = c.island_index as usize;
        let island = &mut self.islands[island_id as usize];
        island.contacts.swap_remove(index);
        if let Some(moved) = island.contacts.get(index) {
            self.contacts[moved.contact_id as usize].island_index = index as i32;
        }
        island.constraint_remove_count = island
            .constraint_remove_count
            .saturating_add(1)
            .min(MAX_REMOVE_COUNT);
        let c = &mut self.contacts[contact_id as usize];
        c.island_id = NULL;
        c.island_index = NULL;
    }

    /// Box3D's `b3SplitIsland`: union-find the island's bodies over its contacts and give every
    /// connected component its own island, in the order of the first body of each component.
    pub(crate) fn split_island(&mut self, base_id: i32) {
        let _span = tracing::trace_span!("phys_core.split_island").entered();
        let base_bodies = std::mem::take(&mut self.islands[base_id as usize].bodies);
        let base_contacts = std::mem::take(&mut self.islands[base_id as usize].contacts);
        let base_joints = std::mem::take(&mut self.islands[base_id as usize].joints);
        let n = base_bodies.len();
        let mut parents = core::mem::take(&mut self.step_scratch.split_parents);
        parents.clear();
        parents.extend(0..n);
        let mut ranks = core::mem::take(&mut self.step_scratch.split_ranks);
        ranks.clear();
        ranks.resize(n, 0);
        let mut counts = core::mem::take(&mut self.step_scratch.split_counts);
        counts.clear();
        counts.resize(n, 0);
        let mut union_pair = |body_a: i32, body_b: i32| {
            let ia = self.bodies[body_a as usize].island_index;
            let ib = self.bodies[body_b as usize].island_index;
            let in_a = self.bodies[body_a as usize].island_id == base_id && ia != NULL;
            let in_b = self.bodies[body_b as usize].island_id == base_id && ib != NULL;
            if in_a && in_b {
                let ra = find(&mut parents, ia as usize);
                let rb = find(&mut parents, ib as usize);
                let root = if ra == rb {
                    ra
                } else if ranks[ra] < ranks[rb] {
                    parents[ra] = rb;
                    counts[rb] += counts[ra];
                    rb
                } else if ranks[ra] > ranks[rb] {
                    parents[rb] = ra;
                    counts[ra] += counts[rb];
                    ra
                } else {
                    parents[rb] = ra;
                    ranks[ra] += 1;
                    counts[ra] += counts[rb];
                    ra
                };
                counts[root] += 1;
            } else if in_a {
                let r = find(&mut parents, ia as usize);
                counts[r] += 1;
            } else if in_b {
                let r = find(&mut parents, ib as usize);
                counts[r] += 1;
            }
        };
        for link in &base_contacts {
            union_pair(link.body_a, link.body_b);
        }
        for link in &base_joints {
            union_pair(link.body_a, link.body_b);
        }
        let mut components = 0;
        for i in 0..n {
            parents[i] = find(&mut parents, i);
            if parents[i] == i {
                components += 1;
            }
        }
        if components <= 1 {
            let island = &mut self.islands[base_id as usize];
            island.bodies = base_bodies;
            island.contacts = base_contacts;
            island.joints = base_joints;
            island.constraint_remove_count = 0;
            self.step_scratch.split_parents = parents;
            self.step_scratch.split_ranks = ranks;
            self.step_scratch.split_counts = counts;
            return;
        }

        let set = self.islands[base_id as usize].set_index;
        let mut root_map = core::mem::take(&mut self.step_scratch.split_root_map);
        root_map.clear();
        root_map.resize(n, NULL);
        for &root in &parents[..n] {
            if root_map[root] == NULL {
                let id = self.create_island(set);
                self.islands[id as usize].bodies.reserve(counts[root] as usize);
                root_map[root] = id;
            }
        }
        for (i, &body_id) in base_bodies.iter().enumerate() {
            let island_id = root_map[parents[i]];
            let island = &mut self.islands[island_id as usize];
            let body = &mut self.bodies[body_id as usize];
            body.island_id = island_id;
            body.island_index = island.bodies.len() as i32;
            island.bodies.push(body_id);
        }
        for link in base_contacts {
            let island_a = self.bodies[link.body_a as usize].island_id;
            let island_id = if island_a != NULL {
                island_a
            } else {
                self.bodies[link.body_b as usize].island_id
            };
            let island = &mut self.islands[island_id as usize];
            let c = &mut self.contacts[link.contact_id as usize];
            c.island_id = island_id;
            c.island_index = island.contacts.len() as i32;
            island.contacts.push(link);
        }
        for link in base_joints {
            let island_a = self.bodies[link.body_a as usize].island_id;
            let island_id = if island_a != NULL {
                island_a
            } else {
                self.bodies[link.body_b as usize].island_id
            };
            let island = &mut self.islands[island_id as usize];
            let idx = island.joints.len() as i32;
            island.joints.push(link);
            self.joint_islands[link.joint_id as usize] = (island_id, idx);
        }
        self.destroy_island(base_id);
        self.step_scratch.split_parents = parents;
        self.step_scratch.split_ranks = ranks;
        self.step_scratch.split_counts = counts;
        self.step_scratch.split_root_map = root_map;
    }

    // ----- sleep and wake -----

    /// The sleep or wake event record of body `body_id`.
    pub(crate) fn sleep_event_of(&self, body_id: i32) -> crate::event::BodySleepEvent {
        let body = &self.bodies[body_id as usize];
        crate::event::BodySleepEvent {
            body_id: crate::world::BodyId::from_raw(body_id),
            shape_id: crate::event::ShapeId::new(body_id as u32, body.shape.generation),
            user_data: body.user_data,
        }
    }

    /// Box3D's `b3TrySleepIsland`: move an awake island, its bodies and its touching contacts into a new
    /// sleeping set. An island with a pending split stays awake.
    pub(crate) fn try_sleep_island(&mut self, island_id: i32) {
        if self.islands[island_id as usize].constraint_remove_count > 0 {
            return;
        }
        let sleep_set = self.set_ids.alloc();
        if sleep_set as usize == self.sets.len() {
            self.sets.push(SolverSet::default());
        }
        self.sets[sleep_set as usize] = SolverSet {
            alive: true,
            ..SolverSet::default()
        };

        let bodies = self.islands[island_id as usize].bodies.clone();
        for body_id in bodies {
            let event = self.sleep_event_of(body_id);
            self.events.push_sleep(event);
            let move_index = self.bodies[body_id as usize].body_move_index;
            if move_index != NULL {
                if let Some(ev) = self.events.body_move.get_mut(move_index as usize)
                    && ev.body_id.raw() == body_id
                {
                    ev.fell_asleep = true;
                }
                self.bodies[body_id as usize].body_move_index = NULL;
            }
            let body = &mut self.bodies[body_id as usize];
            let awake_local = body.local_index;
            body.set_index = sleep_set;
            body.local_index = self.sets[sleep_set as usize].bodies.len() as i32;
            body.linear_velocity = Vec3::ZERO;
            body.angular_velocity = Vec3::ZERO;
            body.delta_position = Vec3::ZERO;
            body.delta_rotation = Quaternion::IDENTITY;
            self.sets[sleep_set as usize].bodies.push(body_id);
            self.remove_body_from_set(AWAKE_SET, awake_local);
            self.mark_proxy_dirty(body_id);

            // Non-touching contacts whose other body is not awake move to the disabled set; one against
            // a still-awake body stays until that body sleeps too.
            let mut key = self.bodies[body_id as usize].head_contact_key;
            while key != NULL {
                let contact_id = key >> 1;
                let edge = (key & 1) as usize;
                let c = &self.contacts[contact_id as usize];
                key = c.edges[edge].next_key;
                if c.set_index == DISABLED_SET || c.color_index != NULL {
                    continue;
                }
                let other = c.edges[edge ^ 1].body_id;
                if self.bodies[other as usize].set_index == AWAKE_SET {
                    continue;
                }
                let local = c.local_index;
                self.remove_contact_from_set(AWAKE_SET, local);
                self.push_contact_to_set(DISABLED_SET, contact_id);
            }
        }

        let links = self.islands[island_id as usize].contacts.clone();
        for link in links {
            self.remove_contact_from_graph(link.contact_id);
            self.push_contact_to_set(sleep_set, link.contact_id);
        }

        let joint_links = self.islands[island_id as usize].joints.clone();
        for link in joint_links {
            if let Some(Some(j)) = self.joints.joints.get_mut(link.joint_id as usize)
                && j.color != NULL
            {
                self.graph.remove_joint_bits(j.color as usize, j.body_a, j.body_b);
                j.color = NULL;
            }
            self.sets[sleep_set as usize].joints.push(link.joint_id);
        }

        let local = self.islands[island_id as usize].local_index;
        self.remove_island_from_set(AWAKE_SET, local);
        let island = &mut self.islands[island_id as usize];
        island.set_index = sleep_set;
        island.local_index = self.sets[sleep_set as usize].islands.len() as i32;
        self.sets[sleep_set as usize].islands.push(island_id);
    }

    /// Box3D's `b3WakeSolverSet`: move a sleeping set's bodies, contacts and islands back to the awake
    /// set and destroy it. Woken bodies start from rest with a zero sleep timer.
    pub(crate) fn wake_solver_set(&mut self, set_id: i32) {
        let _span = tracing::trace_span!("phys_core.wake_set").entered();
        let set = std::mem::take(&mut self.sets[set_id as usize]);
        for body_id in set.bodies {
            let event = self.sleep_event_of(body_id);
            self.events.push_wake(event);
            let body = &mut self.bodies[body_id as usize];
            body.set_index = AWAKE_SET;
            body.local_index = self.sets[AWAKE_SET as usize].bodies.len() as i32;
            body.sleep_time = 0.0;
            body.linear_velocity = Vec3::ZERO;
            body.angular_velocity = Vec3::ZERO;
            body.delta_position = Vec3::ZERO;
            body.delta_rotation = Quaternion::IDENTITY;
            self.sets[AWAKE_SET as usize].bodies.push(body_id);
            self.mark_proxy_dirty(body_id);
            // A start-asleep body woken before its first step is an ordinary awake body: it
            // leaves the pending list, which holds only bodies still in a sleeping set.
            if !self.pending_asleep.is_empty()
                && let Ok(at) = self.pending_asleep.binary_search(&body_id)
            {
                self.pending_asleep.remove(at);
            }

            let mut key = self.bodies[body_id as usize].head_contact_key;
            while key != NULL {
                let contact_id = key >> 1;
                let edge = (key & 1) as usize;
                let c = &self.contacts[contact_id as usize];
                key = c.edges[edge].next_key;
                if c.set_index != DISABLED_SET {
                    continue;
                }
                let local = c.local_index;
                self.remove_contact_from_set(DISABLED_SET, local);
                self.push_contact_to_set(AWAKE_SET, contact_id);
            }
        }
        for contact_id in set.contacts {
            self.contacts[contact_id as usize].set_index = AWAKE_SET;
            self.add_contact_to_graph(contact_id);
        }
        for joint_id in set.joints {
            if let Some(Some(j)) = self.joints.joints.get_mut(joint_id as usize)
                && j.enabled
                && j.color == NULL
            {
                let dyn_a = self.bodies[j.body_a as usize].is_dynamic();
                let dyn_b = self.bodies[j.body_b as usize].is_dynamic();
                if dyn_a || dyn_b {
                    j.color = self.graph.assign_joint_color(j.body_a, j.body_b, dyn_a, dyn_b) as i32;
                }
            }
        }
        for island_id in set.islands {
            let island = &mut self.islands[island_id as usize];
            island.set_index = AWAKE_SET;
            island.local_index = self.sets[AWAKE_SET as usize].islands.len() as i32;
            self.sets[AWAKE_SET as usize].islands.push(island_id);
        }
        self.set_ids.free(set_id);
    }
}

#[cfg(test)]
mod counter_tests {
    use super::*;
    use crate::{BodyDef, BodyType, Shape, ShapeDef, WorldDef};

    #[test]
    fn merging_and_unlinking_at_the_removal_ceiling_never_wraps() {
        let mut world = World::new(WorldDef {
            enable_sleep: false,
            ..WorldDef::default()
        });
        for x in [0.0, 0.9] {
            world
                .create_body(&BodyDef::new(
                    BodyType::Dynamic,
                    Vec3::new(x, 0.0, 0.0),
                    ShapeDef::new(Shape::sphere(Vec3::ZERO, 0.5)),
                ))
                .expect("valid test fixture");
        }
        let a = world.bodies[0].island_id;
        let b = world.bodies[1].island_id;
        assert_ne!(a, b);
        world.islands[a as usize].constraint_remove_count = MAX_REMOVE_COUNT;
        world.islands[b as usize].constraint_remove_count = MAX_REMOVE_COUNT;
        let merged = world.merge_islands(a, b);
        assert_eq!(
            world.islands[merged as usize].constraint_remove_count,
            MAX_REMOVE_COUNT
        );
        world.step(0.0);
        assert_eq!(world.touching_contact_count(), 1);
        let cid = world
            .contacts
            .iter()
            .position(|c| c.alive && c.touching)
            .expect("valid test fixture") as i32;
        world.unlink_contact(cid);
        assert_eq!(
            world.islands[merged as usize].constraint_remove_count,
            MAX_REMOVE_COUNT
        );
    }
}
