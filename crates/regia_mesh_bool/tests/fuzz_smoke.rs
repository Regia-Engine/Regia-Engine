// SPDX-License-Identifier: MPL-2.0
//! Stable bounded mutation corpus for the same entry used by cargo-fuzz.
#[path = "../fuzz/input.rs"]
mod input;

#[test]
fn adapter_seeded_mutations() {
    let mut state = 0x1540_2ace_1234_9876_u64;
    for _ in 0..2_000 {
        let mut bytes = [0; 24];
        for byte in &mut bytes {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
        input::exercise(&bytes);
    }
}

#[test]
fn adapter_seed_corpus() {
    for bytes in [
        include_bytes!("../fuzz/seeds/adapter/overlap").as_slice(),
        include_bytes!("../fuzz/seeds/adapter/identical").as_slice(),
        include_bytes!("../fuzz/seeds/adapter/open").as_slice(),
        include_bytes!("../fuzz/seeds/adapter/extreme").as_slice(),
    ] {
        input::exercise(bytes);
    }
}

#[test]
fn random_sheared_cutters_stay_closed() {
    let mut state = 0x1541_3ace_1234_9876_u64;
    for _ in 0..512 {
        let mut bytes = [0; 24];
        for byte in &mut bytes {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *byte = state as u8;
        }
        input::exercise_cutters(&bytes);
    }
}
