// SPDX-License-Identifier: MPL-2.0
//! Deterministic spatial, floor, terrain-ray and swept-sphere hull queries (spec 142 § 5).

pub mod closed_form;
pub mod floor;
pub mod free_spot;
pub mod layered;
pub mod segment_grid;
pub mod sphere_entry;
pub mod terrain_ray;
pub mod unified;
pub mod world;

/// Geometric contact queries and reusable batches.
pub mod contacts;
