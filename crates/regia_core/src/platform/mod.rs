// SPDX-License-Identifier: MPL-2.0
//! Target-specific foundation services.

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) mod web;
