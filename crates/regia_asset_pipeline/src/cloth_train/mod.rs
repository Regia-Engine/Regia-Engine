// SPDX-License-Identifier: MPL-2.0
//! Training of the learned cloth model (spec 55 § 11.10), desktop only.
//!
//! The trainer simulates generated garments on generated bodies with the network it trains. Every step
//! runs one solver iteration per garment, takes the incremental potential at the proposed positions as
//! the loss, and sends its gradient back through that one network pass. There is no teacher, no recorded
//! simulation and no scanned or captured data: [`dataset`] refuses a manifest that names any.
//!
//! - [`dataset`]: the manifest and its provenance check.
//! - [`body`], [`motion`], [`surface`], [`garments`]: the generator.
//! - [`episode`]: the solver loop with contact and step truncation.
//! - [`backprop`]: the network with a hand-written backward pass.
//! - [`optimizer`], [`train`], [`checkpoint`]: the training run, which can stop and resume.
//! - [`evaluate`]: the acceptance run on a garment the training never sees.

pub mod backprop;
pub mod body;
pub mod checkpoint;
pub mod dataset;
pub mod episode;
pub mod error;
pub mod evaluate;
pub mod garments;
pub mod motion;
pub mod optimizer;
pub mod rng;
pub mod surface;
pub mod train;

pub use error::ClothTrainError;
