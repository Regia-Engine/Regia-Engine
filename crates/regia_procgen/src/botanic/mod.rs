// SPDX-License-Identifier: MPL-2.0
//! Plant crown light, leaf-card shapes and the CPU mirror of the foliage light (ADR-16503).
//!
//! The crown bake, the card mesh and the light terms are a Rust port of botanic-gen. This module
//! is the engine side: it owns the types the plant nodes call and does not change a mesh unless
//! the caller asks.

mod cards;
mod crown;
mod light;
mod preview;

pub use cards::{CardMesh, CardParams, CardShape, build_card};
pub use crown::{CROWN_AO_STRENGTH, CROWN_NORMAL_BLEND, bake_crown_light};
pub use light::{foliage_light, puff, through_face, transmission_tint};
pub use preview::{LookPreview, ShadeStats, preview_pngs, shade_plant};
