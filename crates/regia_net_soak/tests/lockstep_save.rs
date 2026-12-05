// SPDX-License-Identifier: MPL-2.0
//! Lockstep start-from-save on the soak transport (spec 123 § 15 row 3).
//!
//! A 4-seat match is saved at tick `SAVE_TICK` and opened on a new host. Seats 0 and 1 are
//! different humans. Seats 2 and 3 are host-input AI. The world hash matches a reference that
//! never stopped, for every tick after the save.

use regia_net_soak::lockstep_save::{
    MismatchProof, PairProof, SAVE_TICK, corrupt_seat_pair, host_mismatch, sample_pair, script_pair,
};

fn assert_bit_identical(label: &str, proof: &PairProof) {
    assert_eq!(
        proof.pending_frames, 1,
        "{label}: pending frames are kept in the file"
    );
    assert_eq!(proof.saved_delay, 9, "{label}: the file records its own delay");
    assert_ne!(
        proof.old_identity, proof.new_identity,
        "{label}: the new human kept the saved identity"
    );
    assert_ne!(
        proof.reference.seat1_name, proof.resume.seat1_name,
        "{label}: seat 1 kept its name"
    );
    assert_ne!(
        proof.reference.peer_seat1, proof.resume.peer_seat1,
        "{label}: seat 1 kept its peer id ({:?})",
        proof.reference.peer_seat1
    );
    assert_eq!(proof.resume.fault, None, "{label}: the start faulted");
    assert!(
        proof.resume.reloaded.is_empty(),
        "{label}: unexpected reload {:?}",
        proof.resume.reloaded
    );
    assert_eq!(proof.resume.start_vote_state, "agreed", "{label}: vote state");
    assert_eq!(
        proof.resume.countdown_through,
        Some(SAVE_TICK + 4),
        "{label}: the countdown used the saved delay"
    );
    let end = SAVE_TICK + proof.extra;
    for tick in (SAVE_TICK + 1)..=end {
        let reference = proof
            .reference
            .hashes
            .get(&tick)
            .copied()
            .unwrap_or_else(|| panic!("{label}: reference has no hash at {tick}"));
        let resume = proof
            .resume
            .hashes
            .get(&tick)
            .copied()
            .unwrap_or_else(|| panic!("{label}: resume has no hash at {tick}"));
        assert_eq!(reference, resume, "{label}: world hash diverged at {tick}");
        let seat_ref = proof
            .reference
            .seat1_hashes
            .get(&tick)
            .copied()
            .unwrap_or_else(|| panic!("{label}: reference seat 1 has no hash at {tick}"));
        let seat_new = proof
            .resume
            .seat1_hashes
            .get(&tick)
            .copied()
            .unwrap_or_else(|| panic!("{label}: resume seat 1 has no hash at {tick}"));
        assert_eq!(
            seat_ref, reference,
            "{label}: reference seat 1 diverged at {tick}"
        );
        assert_eq!(seat_new, reference, "{label}: resume seat 1 diverged at {tick}");
    }
    let first = proof.reference.hashes[&(SAVE_TICK + 1)];
    let last = proof.reference.hashes[&end];
    eprintln!(
        "{label}: ticks {}..={end} first {first:#x} last {last:#x} frames {} peer {:?} -> {:?}",
        SAVE_TICK + 1,
        proof.reference.frames,
        proof.reference.peer_seat1,
        proof.resume.peer_seat1
    );
}

#[test]
fn script_good_wifi_matches_the_reference() {
    let proof = script_pair("good-wifi", 1_200).expect("good-wifi script");
    assert_bit_identical("good-wifi script", &proof);
}

#[test]
fn sample_ai_matches_the_reference() {
    let proof = sample_pair("good-wifi", 1_200).expect("sample ai");
    assert_bit_identical("sample ai", &proof);
}

#[test]
fn script_bad_wifi_matches_the_reference() {
    let proof = script_pair("bad-wifi", 1_200).expect("bad-wifi script");
    assert_bit_identical("bad-wifi script", &proof);
}

#[test]
fn a_corrupt_seat_is_reloaded_and_the_match_matches() {
    let mut proof = corrupt_seat_pair("good-wifi", 64).expect("corrupt seat");
    assert!(
        proof.resume.reloaded.contains(&1),
        "seat 1 was not reloaded: {:?}",
        proof.resume.reloaded
    );
    proof.resume.reloaded = Vec::new();
    assert_bit_identical("corrupt seat", &proof);
}

#[test]
fn a_corrupt_host_ends_with_match_save_state_mismatch() {
    let proof: MismatchProof = host_mismatch("good-wifi").expect("host mismatch");
    assert_eq!(proof.fault.as_deref(), Some("match_save_state_mismatch"));
    assert_eq!(proof.frames, 0, "a mismatched host built a frame");
    assert_eq!(proof.vote_state, "mismatch");
    eprintln!("host mismatch: {:?} frames {}", proof.fault, proof.frames);
}
