// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// include/box3d/collision.h, src/contact.c and src/contact.h, MIT licence.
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
//! The world's contact record between two bodies' shapes: list links, solver set, graph color and
//! island, around one [`ContactSim`] that holds the manifold, the warm-start impulses and the mixed
//! material.

use crate::body::{Body, BodyType, NULL};
use crate::hash::{Mix, StateHash};
use crate::state::{DetReader, DetState, DetStateError, DetWriter};

pub mod sim;

use sim::{ContactBody, ContactShape};
pub use sim::{ContactSim, Manifold, ManifoldPoint};

/// One end of a contact in a body's contact list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ContactEdge {
    pub body_id: i32,
    pub prev_key: i32,
    pub next_key: i32,
}

/// A potential or actual contact between two bodies (Box3D's `b3Contact`, with its `b3ContactSim`).
///
/// Ordered hot-first (`edges` + compound child indices + `sim` header) so contact classification in
/// `prepare_layout` reads a single leading cache line before touching cold island/graph links.
#[repr(C)]
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Contact {
    pub edges: [ContactEdge; 2],
    /// Compound child index on body A (`NULL` when body A is not a compound).
    pub child_a: i32,
    /// Compound child index on body B (`NULL` when body B is not a compound).
    pub child_b: i32,
    /// The narrowphase state: manifold, touch and transition flags, recycling pose and caches.
    pub sim: ContactSim,
    /// The solver set: awake (2), disabled (1) or a sleeping set.
    pub set_index: i32,
    /// The graph color while touching and awake, else `NULL`.
    pub color_index: i32,
    /// Position in the color's list or the set's contact list.
    pub local_index: i32,
    pub island_id: i32,
    pub island_index: i32,
    pub alive: bool,
    /// The contact is linked into the island graph (Box3D's contact touching flag).
    pub touching: bool,
}

impl Contact {
    /// A new, not touching contact with Box3D's creation defaults: speculative points on and
    /// recycling allowed.
    pub fn new(body_a: i32, body_b: i32) -> Self {
        Self::with_children(body_a, NULL, body_b, NULL)
    }

    /// The value every free contact slot holds. Free slots are hashed and saved like live ones.
    pub(crate) fn dead() -> Self {
        Self {
            alive: false,
            ..Self::new(NULL, NULL)
        }
    }

    /// A new contact with explicit compound child indices (`NULL` for non-compound shapes).
    pub fn with_children(body_a: i32, child_a: i32, body_b: i32, child_b: i32) -> Self {
        Self {
            alive: true,
            set_index: NULL,
            color_index: NULL,
            local_index: NULL,
            edges: [
                ContactEdge {
                    body_id: body_a,
                    prev_key: NULL,
                    next_key: NULL,
                },
                ContactEdge {
                    body_id: body_b,
                    prev_key: NULL,
                    next_key: NULL,
                },
            ],
            child_a,
            child_b,
            island_id: NULL,
            island_index: NULL,
            touching: false,
            sim: ContactSim::new(true, true),
        }
    }

    pub fn body_a(&self) -> i32 {
        self.edges[0].body_id
    }

    pub fn body_b(&self) -> i32 {
        self.edges[1].body_id
    }

    pub fn save(&self, w: &mut DetWriter) {
        let Self {
            alive,
            set_index,
            color_index,
            local_index,
            edges,
            child_a,
            child_b,
            island_id,
            island_index,
            touching,
            sim,
        } = self;
        w.bool(*alive);
        for v in [*set_index, *color_index, *local_index] {
            w.i32(v);
        }
        for &ContactEdge {
            body_id,
            prev_key,
            next_key,
        } in edges
        {
            w.i32(body_id);
            w.i32(prev_key);
            w.i32(next_key);
        }
        w.i32(*child_a);
        w.i32(*child_b);
        w.i32(*island_id);
        w.i32(*island_index);
        w.bool(*touching);
        DetState::save(sim, w);
    }

    pub fn load(r: &mut DetReader<'_>) -> Result<Self, DetStateError> {
        let alive = r.bool()?;
        let set_index = r.i32()?;
        let color_index = r.i32()?;
        let local_index = r.i32()?;
        let mut edges = [ContactEdge {
            body_id: NULL,
            prev_key: NULL,
            next_key: NULL,
        }; 2];
        for e in &mut edges {
            *e = ContactEdge {
                body_id: r.i32()?,
                prev_key: r.i32()?,
                next_key: r.i32()?,
            };
        }
        let child_a = r.i32()?;
        let child_b = r.i32()?;
        Ok(Self {
            alive,
            set_index,
            color_index,
            local_index,
            edges,
            child_a,
            child_b,
            island_id: r.i32()?,
            island_index: r.i32()?,
            touching: r.bool()?,
            sim: <ContactSim as DetState>::load(r)?,
        })
    }
}

impl StateHash for Contact {
    fn hash_into(&self, mix: &mut Mix) {
        let Self {
            alive,
            set_index,
            color_index,
            local_index,
            edges,
            child_a,
            child_b,
            island_id,
            island_index,
            touching,
            sim,
        } = self;
        mix.u64(u64::from(*alive));
        for v in [*set_index, *color_index, *local_index] {
            mix.u64(i64::from(v) as u64);
        }
        for &ContactEdge {
            body_id,
            prev_key,
            next_key,
        } in edges
        {
            for v in [body_id, prev_key, next_key] {
                mix.u64(i64::from(v) as u64);
            }
        }
        if *child_a != NULL || *child_b != NULL {
            mix.u64(i64::from(*child_a) as u64);
            mix.u64(i64::from(*child_b) as u64);
        }
        mix.u64(i64::from(*island_id) as u64);
        mix.u64(i64::from(*island_index) as u64);
        mix.u64(u64::from(*touching));
        sim.hash_into(mix);
    }
}

/// The pose a contact reads from `body` (Box3D's `b3BodySim` fields the narrowphase uses).
#[inline(always)]
pub(crate) fn contact_body(body: &Body) -> ContactBody {
    ContactBody {
        transform: body.transform,
        center: body.center,
        local_center: body.local_center,
        max_extent: body.max_extent,
        is_static: body.body_type == BodyType::Static,
        is_fast: body.is_fast,
    }
}

/// The shape a contact reads from `body`, including the per-shape hit-event switch.
#[inline(always)]
pub(crate) fn contact_shape(body: &Body) -> ContactShape<'_> {
    ContactShape {
        shape: &body.shape.geometry,
        material: body.shape.material,
        enable_hit_events: body.shape.enable_hit_events,
    }
}
