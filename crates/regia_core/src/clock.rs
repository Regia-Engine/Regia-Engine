// SPDX-License-Identifier: MPL-2.0
//! The monotonic clock seam (spec 141 § 4, ADR-11334).
//!
//! [`Instant`] is `std::time::Instant` on every native target, so native code and public signatures are
//! unchanged. On `wasm32` it is `web_time::Instant`, which reads `performance.now()`: the standard
//! library's `Instant::now` panics there. Frame-loop code that times itself (`regia_app`'s phase clock,
//! `RealTime::tick`) uses this alias so the same app runs in a browser. Sleeping is not part of the
//! seam: a browser host never blocks its thread.

#[cfg(not(target_arch = "wasm32"))]
pub use std::time::Instant;

#[cfg(target_arch = "wasm32")]
pub use web_time::Instant;

#[cfg(test)]
mod tests {
    use super::Instant;

    #[test]
    fn the_native_instant_is_the_standard_library_type() {
        // A type check, not a timing check: the alias must be the standard library type natively.
        let now: std::time::Instant = Instant::now();
        let later = now + std::time::Duration::from_millis(5);
        assert_eq!(later.duration_since(now), std::time::Duration::from_millis(5));
    }
}
