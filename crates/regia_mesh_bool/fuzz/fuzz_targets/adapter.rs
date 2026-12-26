// SPDX-License-Identifier: MPL-2.0
#![no_main]

#[path = "../input.rs"]
mod input;

libfuzzer_sys::fuzz_target!(|bytes: &[u8]| {
    input::exercise(bytes);
    input::exercise_cutters(bytes);
});
