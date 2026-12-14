// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/constraint_graph.c and src/constraint_graph.h, MIT licence.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

//! The constraint graph: touching awake contacts sorted into colors so that no dynamic body appears
//! twice in one color.
//!
//! A color's constraints touch disjoint bodies, so a wide or threaded solver can run a whole color at
//! once. Non-dynamic (static and kinematic) bodies never take a color bit: the solver never writes them,
//! so any number of contacts against one such body share a color. Dynamic-vs-dynamic contacts use colors
//! `0..DYNAMIC_COLOR_COUNT`; contacts against a non-dynamic body search from the top color down to color
//! 1, which keeps the low colors free for the dynamic pairs. A contact that fits no color goes to the
//! overflow color, which is solved serially.

use crate::body::NULL;
use crate::constants::{DYNAMIC_COLOR_COUNT, GRAPH_COLOR_COUNT, OVERFLOW_INDEX};
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetStateError, DetWriter};
use crate::world::World;

/// A growable bit set indexed by body id (Box3D's `b3BitSet`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct BitSet {
    words: Vec<u64>,
}

impl BitSet {
    pub fn get(&self, index: i32) -> bool {
        let i = index as usize;
        self.words.get(i / 64).is_some_and(|w| w & (1 << (i % 64)) != 0)
    }

    pub fn set(&mut self, index: i32) {
        let i = index as usize;
        if i / 64 >= self.words.len() {
            self.words.resize(i / 64 + 1, 0);
        }
        self.words[i / 64] |= 1 << (i % 64);
    }

    pub fn clear(&mut self, index: i32) {
        let i = index as usize;
        if let Some(w) = self.words.get_mut(i / 64) {
            *w &= !(1 << (i % 64));
        }
    }

    /// Clear every bit while retaining the existing storage for the next graph rebuild.
    pub fn clear_all(&mut self) {
        self.words.fill(0);
    }

    /// Clear every bit and size the set for `count` bits.
    pub fn reset(&mut self, count: usize) {
        self.words.clear();
        self.words.resize(count.div_ceil(64), 0);
    }

    pub(crate) fn trimmed(&self) -> &[u64] {
        let Self { words } = self;
        let mut n = words.len();
        while n > 0 && words[n - 1] == 0 {
            n -= 1;
        }
        &words[..n]
    }

    fn save(&self, w: &mut DetWriter) {
        w.seq(self.trimmed(), |w, v| w.u64(*v));
    }

    fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let words = r.seq(|r| r.u64())?;
        if words.last() == Some(&0) {
            return Err(DetStateError::bad_value("untrimmed bitset word"));
        }
        Ok(Self { words })
    }
}

impl StateHash for BitSet {
    fn hash_into(&self, mix: &mut Mix) {
        let words = self.trimmed();
        mix.u64(words.len() as u64);
        for w in words {
            mix.u64(*w);
        }
    }
}

/// One color: its body bits and its contacts in solve order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct GraphColor {
    pub body_set: BitSet,
    pub contacts: Vec<i32>,
}

/// The constraint graph (Box3D's `b3ConstraintGraph`, contacts and joints).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ConstraintGraph {
    pub colors: Vec<GraphColor>,
    /// Put every contact in the overflow color (a test and debugging switch).
    pub force_overflow: bool,
}

impl ConstraintGraph {
    /// Restore an existing color's dynamic body bits without changing its constraint order.
    pub(crate) fn retain_color(
        &mut self,
        color: usize,
        (body_a, body_b): (i32, i32),
        (dynamic_a, dynamic_b): (bool, bool),
    ) -> usize {
        if color != OVERFLOW_INDEX {
            if dynamic_a {
                self.colors[color].body_set.set(body_a);
            }
            if dynamic_b {
                self.colors[color].body_set.set(body_b);
            }
        }
        color
    }

    /// Assign a color inside one priority band, reserving its highest colors for fixed endpoints.
    pub(crate) fn assign_color_range(
        &mut self,
        (body_a, body_b): (i32, i32),
        (dynamic_a, dynamic_b): (bool, bool),
        (start, end): (usize, usize),
        reserved: usize,
    ) -> usize {
        if self.force_overflow {
            return OVERFLOW_INDEX;
        }
        if dynamic_a && dynamic_b {
            for i in start..end.saturating_sub(reserved) {
                let color = &mut self.colors[i];
                if !color.body_set.get(body_a) && !color.body_set.get(body_b) {
                    color.body_set.set(body_a);
                    color.body_set.set(body_b);
                    return i;
                }
            }
        } else if dynamic_a || dynamic_b {
            let dynamic = if dynamic_a { body_a } else { body_b };
            for i in (start + 1..end).rev() {
                let color = &mut self.colors[i];
                if !color.body_set.get(dynamic) {
                    color.body_set.set(dynamic);
                    return i;
                }
            }
        }
        OVERFLOW_INDEX
    }

    pub fn new(force_overflow: bool) -> Self {
        Self {
            colors: vec![GraphColor::default(); GRAPH_COLOR_COUNT],
            force_overflow,
        }
    }

    pub fn save(&self, w: &mut DetWriter) {
        let Self {
            colors,
            force_overflow,
        } = self;
        w.bool(*force_overflow);
        for GraphColor { body_set, contacts } in colors {
            body_set.save(w);
            w.seq(contacts, |w, v| w.i32(*v));
        }
    }

    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let force_overflow = r.bool()?;
        let mut colors = Vec::with_capacity(GRAPH_COLOR_COUNT);
        for _ in 0..GRAPH_COLOR_COUNT {
            let body_set = BitSet::load(r)?;
            let contacts = r.seq(|r| r.i32())?;
            colors.push(GraphColor { body_set, contacts });
        }
        Ok(Self {
            colors,
            force_overflow,
        })
    }

    /// Box3D's `b3AssignJointColor`: a joint between two dynamic bodies takes the first color free for both
    /// (colors `0..DYNAMIC_COLOR_COUNT`); a joint with one dynamic body searches from the top color down to
    /// color 1 for one free for that body; anything else, or no free color, is the overflow color. Joints
    /// share the colors' body bits with contacts, so a color never holds two constraints on one dynamic
    /// body.
    pub fn assign_joint_color(
        &mut self,
        body_a: i32,
        body_b: i32,
        dynamic_a: bool,
        dynamic_b: bool,
    ) -> usize {
        if self.force_overflow {
            return OVERFLOW_INDEX;
        }
        if dynamic_a && dynamic_b {
            for i in 0..DYNAMIC_COLOR_COUNT {
                let color = &mut self.colors[i];
                if color.body_set.get(body_a) || color.body_set.get(body_b) {
                    continue;
                }
                color.body_set.set(body_a);
                color.body_set.set(body_b);
                return i;
            }
        } else if dynamic_a || dynamic_b {
            let dynamic = if dynamic_a { body_a } else { body_b };
            for i in (1..OVERFLOW_INDEX).rev() {
                let color = &mut self.colors[i];
                if color.body_set.get(dynamic) {
                    continue;
                }
                color.body_set.set(dynamic);
                return i;
            }
        }
        OVERFLOW_INDEX
    }

    /// The bit half of Box3D's `b3RemoveJointFromGraph`: clear both bodies' bits in the joint's color (the
    /// overflow color keeps no bits). The caller drops the joint from its own color list.
    pub fn remove_joint_bits(&mut self, color_index: usize, body_a: i32, body_b: i32) {
        if color_index != OVERFLOW_INDEX
            && let Some(color) = self.colors.get_mut(color_index)
        {
            color.body_set.clear(body_a);
            color.body_set.clear(body_b);
        }
    }
}

impl StateHash for ConstraintGraph {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            colors,
            force_overflow,
        } = self;
        mix.u64(u64::from(*force_overflow));
        for GraphColor { body_set, contacts } in colors {
            body_set.hash_into(mix);
            mix.u64(contacts.len() as u64);
            for id in contacts {
                mix.u64(i64::from(*id) as u64);
            }
        }
    }
}

impl World {
    /// Box3D's `b3AssignContactColor`: the first color free for both bodies (dynamic pair) or for the
    /// dynamic body (pair against a static or kinematic body), else the overflow color.
    fn assign_contact_color(&mut self, body_a: i32, body_b: i32) -> usize {
        if self.graph.force_overflow {
            return OVERFLOW_INDEX;
        }
        let fixed_a = !self.bodies[body_a as usize].is_dynamic();
        let fixed_b = !self.bodies[body_b as usize].is_dynamic();
        if !fixed_a && !fixed_b {
            for i in 0..DYNAMIC_COLOR_COUNT {
                let color = &mut self.graph.colors[i];
                if color.body_set.get(body_a) || color.body_set.get(body_b) {
                    continue;
                }
                color.body_set.set(body_a);
                color.body_set.set(body_b);
                return i;
            }
        } else if !fixed_a || !fixed_b {
            let dynamic = if fixed_a { body_b } else { body_a };
            for i in (1..OVERFLOW_INDEX).rev() {
                let color = &mut self.graph.colors[i];
                if color.body_set.get(dynamic) {
                    continue;
                }
                color.body_set.set(dynamic);
                return i;
            }
        }
        OVERFLOW_INDEX
    }

    /// Box3D's `b3AddContactToGraph`: color a touching awake contact and append it to the color.
    pub(crate) fn add_contact_to_graph(&mut self, contact_id: i32) {
        let c = &self.contacts[contact_id as usize];
        let (a, b) = (c.body_a(), c.body_b());
        let color_index = self.assign_contact_color(a, b);
        let color = &mut self.graph.colors[color_index];
        let local_index = color.contacts.len() as i32;
        color.contacts.push(contact_id);
        let c = &mut self.contacts[contact_id as usize];
        c.color_index = color_index as i32;
        c.local_index = local_index;
    }

    /// Box3D's `b3RemoveContactFromGraph`: clear the bodies' bits (a non-dynamic body's bit was never
    /// set, so clearing it changes nothing) and swap-remove the contact from its color.
    pub(crate) fn remove_contact_from_graph(&mut self, contact_id: i32) {
        let c = &self.contacts[contact_id as usize];
        let (a, b) = (c.body_a(), c.body_b());
        let color_index = c.color_index as usize;
        let local_index = c.local_index as usize;
        let color = &mut self.graph.colors[color_index];
        if color_index != OVERFLOW_INDEX {
            color.body_set.clear(a);
            color.body_set.clear(b);
        }
        color.contacts.swap_remove(local_index);
        if let Some(&moved) = color.contacts.get(local_index) {
            self.contacts[moved as usize].local_index = local_index as i32;
        }
        let c = &mut self.contacts[contact_id as usize];
        c.color_index = NULL;
        c.local_index = NULL;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bit_set_grows_and_clears() {
        let mut s = BitSet::default();
        assert!(!s.get(200));
        s.set(200);
        s.set(3);
        assert!(s.get(200) && s.get(3));
        s.clear(200);
        assert!(!s.get(200));
        assert_eq!(s.trimmed().len(), 1);
    }
}
