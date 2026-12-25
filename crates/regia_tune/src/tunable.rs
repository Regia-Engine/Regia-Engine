// SPDX-License-Identifier: MPL-2.0
//! [`Tunable`] is what a param struct implements so a sim can copy live dials onto itself.

use crate::dial::DialSpec;
use crate::error::TuneError;
use crate::set::TuneSet;

/// A struct whose fields are dials.
///
/// `dials` describes the fields. `seed` registers each one with the current field value as both
/// the shipped and the live value. `apply` copies the committed live values back. An ECS-free game
/// calls `apply` on its own param struct after [`TuneSet::generation`] changes.
pub trait Tunable {
    /// Specs in field order.
    fn dials() -> Vec<DialSpec>;

    /// Registers every dial. A second call on the same set returns `tune_duplicate_id`.
    fn seed(&self, set: &mut TuneSet) -> Result<(), TuneError>;

    /// Copies committed live values onto `self`. Queued edits are ignored until the next tick.
    fn apply(&mut self, set: &TuneSet);
}
