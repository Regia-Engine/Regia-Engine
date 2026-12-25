// SPDX-License-Identifier: MPL-2.0
//! Registration helpers for the script host. This module does not link a scripting runtime.
//!
//! `declare` is setup: it is allowed while live editing is locked, so a shipping build can still
//! register the dials its scripts named. `get` reads the committed live value.

use crate::dial::{DialSpec, TuneValue};
use crate::error::{self, TuneError};
use crate::set::TuneSet;

/// One dial a script wants registered, plus the value the field holds at registration.
pub struct LuaDialRequest {
    /// Spec the host built from the script table.
    pub spec: DialSpec,
    /// Initial shipped and live value. Must already match `spec.kind`.
    pub initial: TuneValue,
}

/// Registers `req`. A duplicate id is `tune_duplicate_id`. An initial value outside the range is
/// `tune_out_of_range`.
pub fn declare(set: &mut TuneSet, req: LuaDialRequest) -> Result<(), TuneError> {
    let tag = req.spec.kind.as_str();
    let LuaDialRequest { spec, initial } = req;
    match (tag, initial) {
        ("f32", TuneValue::F32(initial)) => {
            set.register_f32(spec, initial)?;
        }
        ("i32", TuneValue::I32(initial)) => {
            set.register_i32(spec, initial)?;
        }
        ("bool", TuneValue::Bool(initial)) => {
            set.register_bool(spec, initial)?;
        }
        ("choice", TuneValue::Choice(initial)) => {
            set.register_choice(spec, initial)?;
        }
        ("multiplier", TuneValue::Multiplier(initial)) => {
            set.register_multiplier(spec, initial)?;
        }
        _ => return Err(error::kind_mismatch(&spec.id)),
    }
    Ok(())
}

/// Committed live value. Unknown ids are `tune_unknown_id`.
pub fn get(set: &TuneSet, id: &str) -> Result<TuneValue, TuneError> {
    set.get(id).ok_or_else(|| error::unknown_id(id))
}
