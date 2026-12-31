// SPDX-License-Identifier: MPL-2.0
//! `release-evidence` v1 (the scenario record of a release, ADR-16774) under seeded mutation:
//! `canonical_evidence_json` answers the writer's canonical bytes or an error, never panics or hangs, and
//! whatever it accepts re-encodes to the same bytes. The fixture is the registry example
//! `docs/formats/release-evidence.example.json`. The fuzz-target registry
//! (`crates/regia_agent/tests/fuzz_targets.rs`) names these tests: `regia_release_chunks` is a pipeline crate
//! that `regia_agent` must not link (ADR-10356).

use regia_release_chunks::canonical_evidence_json;
use regia_test_utils::fuzz::{
    FuzzRng, fuzz_text_loader, fuzz_text_values_loader, mutate_text, mutate_text_values,
};

const FIXTURE: &str = include_str!("../../../docs/formats/release-evidence.example.json");
const HARNESS_ITERATIONS: usize = 2000;
const VALUE_ITERATIONS: usize = 1000;
const PROPERTY_ITERATIONS: u32 = 1000;

fn load(text: &str) -> Result<String, String> {
    let bytes = canonical_evidence_json(text.as_bytes()).map_err(|err| err.to_string())?;
    String::from_utf8(bytes).map_err(|err| format!("bug: the canonical evidence is not UTF-8: {err}"))
}

#[test]
fn release_evidence_never_panics() {
    load(FIXTURE).expect("the documented example loads");
    fuzz_text_loader(FIXTURE, 0x5EED_0001, HARNESS_ITERATIONS, load);
}

#[test]
fn release_evidence_values_never_panics() {
    fuzz_text_values_loader(FIXTURE, 0x00A1_0001, VALUE_ITERATIONS, load);
}

/// Every mutation the reader accepts re-encodes to the same bytes, and every rejection names a reason.
#[test]
fn release_evidence_round_trips_what_it_accepts() {
    let mut rng = FuzzRng::new(0xF0_2201);
    let (mut accepted, mut rejected) = (0u32, 0u32);
    for i in 0..PROPERTY_ITERATIONS {
        // Even iterations corrupt the syntax; odd ones keep it well formed and corrupt the values.
        let input = if i % 2 == 0 {
            mutate_text(FIXTURE, &mut rng)
        } else {
            mutate_text_values(FIXTURE, &mut rng)
        };
        match load(&input) {
            Ok(canonical) => {
                accepted += 1;
                assert_eq!(
                    load(&canonical).as_deref(),
                    Ok(canonical.as_str()),
                    "mutation {i}: the canonical evidence does not round trip"
                );
            }
            Err(error) => {
                rejected += 1;
                assert!(!error.is_empty(), "mutation {i}: an empty error");
            }
        }
    }
    assert!(
        accepted > 0,
        "no mutation loaded: the property was never exercised"
    );
    assert!(
        rejected > 0,
        "no mutation was rejected: the fixture is not being corrupted"
    );
}
