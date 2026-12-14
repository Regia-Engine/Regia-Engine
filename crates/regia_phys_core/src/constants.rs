// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2025 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// include/box3d/constants.h, src/core.h, src/constraint_graph.h and src/contact_solver.h, MIT licence.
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

//! The solver core's tuning constants (lengths in metres, times in seconds).

/// The collision and constraint tolerance: shapes may overlap this much at rest.
pub const LINEAR_SLOP: f32 = 0.005;

/// Contact points are created this far before shapes touch, so the solver sees them coming.
pub const SPECULATIVE_DISTANCE: f32 = 4.0 * LINEAR_SLOP;

/// The largest rotation a body may make in one substep, in radians (a quarter turn).
pub const MAX_ROTATION: f32 = 0.25 * PI;

/// A body must rest this long before its island may sleep.
pub const TIME_TO_SLEEP: f32 = 0.5;

/// Newton iterations for the implicit gyroscopic torque.
pub const GYROSCOPIC_ITERATIONS: usize = 1;

/// The largest fat-AABB margin of a moving shape.
pub const MAX_AABB_MARGIN: f32 = 0.05;

/// A moving shape's fat-AABB margin as a fraction of its size, capped at [`MAX_AABB_MARGIN`].
pub const AABB_MARGIN_FRACTION: f32 = 0.125;

/// The shortest capsule segment the capsule-capsule manifold accepts.
pub const MIN_CAPSULE_LENGTH: f32 = LINEAR_SLOP;

/// The mesh rest offset (reserved for the mesh contact path; it sets the TOI separation limit).
pub const MESH_REST_OFFSET: f32 = LINEAR_SLOP;

/// A time-of-impact contact point is held rigid at this separation.
pub const TOI_RIGID_SEPARATION: f32 = 0.01 * LINEAR_SLOP;

/// Deeper points than this are never held rigid by a time-of-impact floor; they need the push out.
pub const TOI_RIGID_SEPARATION_LIMIT: f32 = -MESH_REST_OFFSET - LINEAR_SLOP;

/// Pi (Box3D's 12-digit constant rounds to this same `f32`).
pub const PI: f32 = core::f32::consts::PI;

/// A large length used as the start value of a running minimum extent.
pub const HUGE: f32 = 100_000.0;

/// Contact points per manifold.
pub const MAX_MANIFOLD_POINTS: usize = 4;

/// Most manifolds one contact holds.
pub const MAX_MANIFOLDS: usize = 8;

/// `FLT_EPSILON`, the gap between 1 and the next `f32`.
pub const FLT_EPSILON: f32 = f32::EPSILON;

/// `FLT_MIN`, the smallest positive normal `f32`.
pub const FLT_MIN: f32 = f32::MIN_POSITIVE;

/// `FLT_MAX`, the largest finite `f32`.
pub const FLT_MAX: f32 = f32::MAX;

/// Overlap allowed before a pair counts as touching.
pub const OVERLAP_SLOP: f32 = 0.1 * LINEAR_SLOP;

/// Relative motion under which a contact reuses its manifold instead of recomputing it.
pub const CONTACT_RECYCLE_DISTANCE: f32 = 10.0 * LINEAR_SLOP;

/// Relative rotation cosine above which a contact reuses its manifold (about 7.07 degrees).
pub const CONTACT_RECYCLE_ANGULAR_DISTANCE: f32 = 0.992_403_88;

/// Sine tolerance under which two edges count as parallel.
pub const PARALLEL_EDGE_TOL: f32 = 0.005;

/// Most points in a shape-cast proxy.
pub const MAX_SHAPE_CAST_POINTS: usize = 128;

/// Colors in the constraint graph, the last one being the overflow color.
pub const GRAPH_COLOR_COUNT: usize = 24;

/// The overflow color: constraints that fit no other color, solved serially.
pub const OVERFLOW_INDEX: usize = GRAPH_COLOR_COUNT - 1;

/// Colors open to dynamic-vs-dynamic constraints; the colors above it are left for constraints against
/// a static body, which only need the dynamic body's bit.
pub const DYNAMIC_COLOR_COUNT: usize = GRAPH_COLOR_COUNT - 4;

/// The minimum friction-centre weight of a speculative point.
pub const MIN_FRICTION_WEIGHT: f32 = 1e-10;

/// Velocity iterations per substep.
pub const SOLVER_ITERATIONS: usize = 1;

/// Relax iterations per substep.
pub const RELAX_ITERATIONS: usize = 1;
