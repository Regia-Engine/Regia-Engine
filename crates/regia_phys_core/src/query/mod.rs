// SPDX-License-Identifier: MPL-2.0
//! Deterministic spatial, floor and terrain-ray queries (spec 142 § 5).

pub mod closed_form;
pub mod floor;
pub mod layered;
pub mod segment_grid;
pub mod terrain_ray;
pub mod unified;
pub mod world;
