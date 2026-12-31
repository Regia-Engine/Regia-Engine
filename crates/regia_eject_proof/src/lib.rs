// SPDX-License-Identifier: MPL-2.0
//! The proof that an ejected logic graph behaves as the interpreted one (spec 143 § 4.5,
//! ADR-15359). The build script ejects every corpus graph; the modules it writes are compiled here
//! as ordinary Rust, and the crate's tests step each one beside the interpreter.

pub mod corpus;
pub mod tasks;

/// The ejected corpus graphs, one module each, in corpus order.
pub mod generated {
    include!(concat!(env!("OUT_DIR"), "/mods.rs"));
}
