// SPDX-License-Identifier: MPL-2.0
//! Articulations: trees of rigid links in reduced coordinates.
//!
//! A chain of bodies held together by separate joint constraints stretches at the joints when the
//! solver runs out of iterations or the mass ratios are large. An [`Articulation`] has no joint
//! constraints to satisfy: its state is the joint coordinates themselves, and each link's pose
//! follows from its parent's, so a joint cannot separate.
//!
//! * Links hang off one another in a tree through [`JointKind::Fixed`], [`JointKind::Revolute`],
//!   [`JointKind::Prismatic`] and [`JointKind::Spherical`] joints; the root attaches to the world
//!   through any of those or floats on a [`JointKind::Free`] joint.
//! * Every axis has an armature, viscous damping, dry friction and a velocity motor, and every
//!   axis with a scalar coordinate has limits ([`AxisDef`]).
//! * [`Articulation::step`] advances the tree under gravity, joint forces and external wrenches. An
//!   articulation stepped this way moves alone: it does not collide.
//! * [`World::create_articulation`](crate::world::World::create_articulation) puts an articulation
//!   in a world instead: every link gets a body, so links collide, stack, sleep and are saved with
//!   the world, and ordinary joints may attach to them ([`WorldArticulationDef`]).
//! * [`Articulation::mass_matrix`], [`Articulation::forward_dynamics`],
//!   [`Articulation::inverse_dynamics`] and [`Articulation::inverse_kinematics`] expose the pieces.
//! * [`ArticulationSet`] steps many articulations on a task executor.
//!
//! Links are ordered by their keys, not by the order they are passed in, and every transcendental
//! goes through the [`DetMath`](crate::DetMath) provider: the same links and inputs give the same
//! bits on any thread count and for any insertion order.
//!
//! # Example
//!
//! A one meter pendulum released from the horizontal swings through the bottom at the speed its
//! fall of one meter gives it.
//!
//! ```
//! use regia_phys_core::articulation::{Articulation, JointKind, LinkDef, LinkJoint, StepInput};
//! use regia_phys_core::linalg::{Mat3, Transform};
//! use regia_phys_core::{PinnedLibm, Vec3};
//!
//! // The hinge turns about the z axis of the joint frame, at the world origin. The bob is a point
//! // mass one meter from the hinge along the link's x axis.
//! let pendulum = LinkDef {
//!     key: 1,
//!     parent: None,
//!     joint: LinkJoint::new(JointKind::Revolute, Transform::IDENTITY, Transform::IDENTITY),
//!     mass: 2.0,
//!     center_of_mass: Vec3::new(1.0, 0.0, 0.0),
//!     inertia: Mat3::ZERO,
//! };
//! let math = PinnedLibm;
//! let mut articulation = Articulation::new(&[pendulum], &math)?;
//!
//! let gravity = Vec3::new(0.0, -9.81, 0.0);
//! let input = StepInput::new(1.0 / 60.0, 4, gravity);
//! let mut fastest = 0.0_f32;
//! for _ in 0..60 {
//!     articulation.step(&input, &math);
//!     let speed = articulation.velocities()[0].abs();
//!     if speed > fastest {
//!         fastest = speed;
//!     }
//! }
//! // v² = 2 g h with h = 1 m.
//! assert!((fastest * fastest - 2.0 * 9.81).abs() < 0.05);
//! // The bob is still one meter from the hinge.
//! let bob = articulation.link_center_of_mass(0);
//! assert!((bob.length() - 1.0).abs() < 1.0e-5);
//! # Ok::<(), regia_phys_core::articulation::ArticulationError>(())
//! ```

mod coupling;
mod dynamics;
mod factor;
mod ik;
mod joint;
mod set;
mod tree;

pub use coupling::{ArticulationId, ArticulationLinkDef, WorldArticulationDef, WorldArticulationError};
pub(crate) use coupling::{ArticulationStore, solve_with_links};
pub use dynamics::StepInput;
pub use ik::{IkOptions, IkOutcome};
pub use joint::{ArticulationError, AxisDef, JointKind, LinkDef, LinkJoint};
pub use set::ArticulationSet;
pub use tree::Articulation;
