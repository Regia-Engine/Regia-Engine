// SPDX-License-Identifier: MPL-2.0
//! `.physrec` version 1 (ADR-15324, `docs/formats/physrec.md`). A bad file is an error. A good file
//! decodes and encodes back to the same bytes.

use regia_physics::recorder::{
    PHYSREC_FORMAT, PHYSREC_VERSION, canonical_physrec_bytes, read_physrec, write_physrec,
};

use super::{FuzzInput, FuzzTarget};

fn load_bytes(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let capture = read_physrec(bytes).map_err(|err| format!("{}: {err}", err.code()))?;
    write_physrec(&capture).map_err(|err| format!("{}: {err}", err.code()))
}

pub(super) fn targets() -> Vec<FuzzTarget> {
    vec![FuzzTarget {
        name: "physrec",
        format: Some(PHYSREC_FORMAT),
        format_version: PHYSREC_VERSION,
        round_trip: true,
        input: FuzzInput::Bytes {
            fixture: canonical_physrec_bytes,
            load: load_bytes,
        },
    }]
}
