// SPDX-License-Identifier: MPL-2.0
//! `web_lockstep_unverified_refused` (spec 141 § 9, plan W10, ADR-11354): a lockstep session is
//! admitted only when both peers advertise the same determinism profile and a complete corpus proof
//! covers that profile's arithmetic. Anything else is refused before joining with
//! `web_lockstep_unverified`; a game that allows it still gets a server-authoritative session, and a
//! started session never changes model.

use regia_detsim::web_lockstep::{
    ArithmeticProfile, CORPUS_DIGEST, DeterminismProfile, ERROR_LOCKSTEP_MODEL_LOCKED,
    ERROR_LOCKSTEP_UNVERIFIED, JoinPolicy, LiveSession, LockstepProof, LockstepRefusal, ProofRow,
    REQUIRED_TARGETS, SessionModel, admit_lockstep, decide_session,
};

fn profile() -> DeterminismProfile {
    DeterminismProfile {
        game_code_hash: 0x1111,
        content_hash: 0x2222,
        arithmetic: ArithmeticProfile::current(),
    }
}

fn proof_for(p: &DeterminismProfile, rows: &[&str]) -> LockstepProof {
    let digest = CORPUS_DIGEST;
    LockstepProof {
        arithmetic_hash: p.arithmetic.hash(),
        reference_digest: digest,
        rows: rows
            .iter()
            .map(|l| ProofRow {
                label: (*l).to_owned(),
                digest,
                divergence: None,
            })
            .collect(),
    }
}

/// Mismatched profiles refuse lockstep before joining and name the fields that differ.
#[test]
fn web_lockstep_unverified_refused_on_profile_mismatch() {
    let local = profile();
    let complete = proof_for(&local, REQUIRED_TARGETS);
    let mut remote = profile();
    remote.content_hash = 0x3333;
    remote.arithmetic.math_bits_version += 1;
    let refusal = admit_lockstep(&local, &remote, Some(&complete)).expect_err("different profiles");
    assert_eq!(refusal.code(), ERROR_LOCKSTEP_UNVERIFIED);
    let LockstepRefusal::ProfileMismatch { fields } = &refusal else {
        panic!("{refusal}")
    };
    assert!(fields.contains(&"content_hash"), "{fields:?}");
    assert!(fields.contains(&"arithmetic.math_bits_version"), "{fields:?}");
    assert!(refusal.to_string().contains("content_hash"));
}

/// Matching profiles without proof, with a partial proof, with a diverged row, or with a proof for
/// another arithmetic profile are all unproven.
#[test]
fn web_lockstep_unverified_refused_without_complete_proof() {
    let p = profile();
    assert!(matches!(
        admit_lockstep(&p, &p, None),
        Err(LockstepRefusal::NoProof)
    ));

    let partial = proof_for(&p, &["native-x86_64", "native-aarch64", "chrome-single"]);
    let Err(LockstepRefusal::Unproven { missing, diverged }) = admit_lockstep(&p, &p, Some(&partial)) else {
        panic!("a partial proof must refuse");
    };
    assert!(missing.iter().any(|m| m == "safari-single"), "{missing:?}");
    assert!(missing.iter().any(|m| m == "chrome-threaded"), "{missing:?}");
    assert!(diverged.is_empty());

    let mut bad = proof_for(&p, REQUIRED_TARGETS);
    bad.rows[4].digest ^= 1;
    bad.rows[4].divergence = Some("tick 17 component subnormal".to_owned());
    let Err(LockstepRefusal::Unproven { missing, diverged }) = admit_lockstep(&p, &p, Some(&bad)) else {
        panic!("a diverged row must refuse");
    };
    assert!(missing.is_empty());
    assert_eq!(diverged, vec![REQUIRED_TARGETS[4].to_owned()]);

    let mut other = proof_for(&p, REQUIRED_TARGETS);
    other.arithmetic_hash ^= 1;
    assert!(matches!(
        admit_lockstep(&p, &p, Some(&other)),
        Err(LockstepRefusal::ProofForOtherProfile { .. })
    ));

    for refusal in [
        admit_lockstep(&p, &p, None).expect_err("none"),
        admit_lockstep(&p, &p, Some(&partial)).expect_err("partial"),
    ] {
        assert_eq!(refusal.code(), ERROR_LOCKSTEP_UNVERIFIED);
    }
}

/// A complete, matching proof admits lockstep.
#[test]
fn complete_matching_proof_admits_lockstep() {
    let p = profile();
    let proof = proof_for(&p, REQUIRED_TARGETS);
    admit_lockstep(&p, &p, Some(&proof)).expect("complete proof");
    let decision = decide_session(
        JoinPolicy::LockstepOrAuthoritative,
        admit_lockstep(&p, &p, Some(&proof)),
    )
    .expect("admitted");
    assert_eq!(decision.model, SessionModel::Lockstep);
    assert!(decision.lockstep_refusal.is_none());
}

/// A refusal before joining: a lockstep-only game does not join; a game that allows it joins
/// server-authoritative, and the decision carries the refusal (not a silent switch).
#[test]
fn refusal_keeps_server_authoritative_play_and_reports_it() {
    let p = profile();
    let refused = decide_session(JoinPolicy::LockstepRequired, admit_lockstep(&p, &p, None));
    assert_eq!(
        refused.expect_err("lockstep-only game").code(),
        ERROR_LOCKSTEP_UNVERIFIED
    );

    let decision = decide_session(JoinPolicy::LockstepOrAuthoritative, admit_lockstep(&p, &p, None))
        .expect("authoritative");
    assert_eq!(decision.model, SessionModel::ServerAuthoritative);
    assert!(matches!(
        decision.lockstep_refusal,
        Some(LockstepRefusal::NoProof)
    ));

    let authoritative = decide_session(JoinPolicy::ServerAuthoritative, admit_lockstep(&p, &p, None))
        .expect("an authoritative game never needs a proof");
    assert_eq!(authoritative.model, SessionModel::ServerAuthoritative);
    assert!(authoritative.lockstep_refusal.is_none());
}

/// A started session keeps its model: no live conversion in either direction.
#[test]
fn live_session_never_changes_model() {
    let p = profile();
    let proof = proof_for(&p, REQUIRED_TARGETS);
    let lockstep =
        decide_session(JoinPolicy::LockstepRequired, admit_lockstep(&p, &p, Some(&proof))).expect("ok");
    let mut live = LiveSession::start(&lockstep);
    assert_eq!(live.model(), SessionModel::Lockstep);
    let err = live
        .switch_model(SessionModel::ServerAuthoritative)
        .expect_err("no live conversion");
    assert_eq!(err.code(), ERROR_LOCKSTEP_MODEL_LOCKED);
    assert_eq!(live.model(), SessionModel::Lockstep);
    live.switch_model(SessionModel::Lockstep)
        .expect("staying is not a change");

    let authoritative = decide_session(JoinPolicy::LockstepOrAuthoritative, admit_lockstep(&p, &p, None))
        .expect("authoritative");
    let mut live = LiveSession::start(&authoritative);
    assert!(live.switch_model(SessionModel::Lockstep).is_err());
    assert_eq!(live.model(), SessionModel::ServerAuthoritative);
}

/// The proof ledger text round-trips and a corrupt ledger is an error, not an empty (and so
/// trivially "complete") proof.
#[test]
fn proof_ledger_round_trips_and_rejects_malformed() {
    let p = profile();
    let mut proof = proof_for(&p, &["native-x86_64", "chrome-single"]);
    proof.rows[1].divergence = Some("tick 9 component trig".to_owned());
    let text = proof.to_text();
    assert_eq!(LockstepProof::parse(&text).expect("own output"), proof);
    assert!(LockstepProof::parse("").is_err());
    assert!(LockstepProof::parse(&text.replace("arithmetic=", "arithmetic=zz")).is_err());
    assert!(LockstepProof::parse(&format!("{text}row bad\n")).is_err());
}

/// The arithmetic profile hash moves with every field and is stable for the same values.
#[test]
fn arithmetic_profile_hash_covers_every_field() {
    let base = ArithmeticProfile::current();
    // Exhaustive destructure so adding a new field fails to compile until it is covered below.
    let ArithmeticProfile {
        math_bits_version: _,
        canonical_nan_bits: _,
        subnormals_preserved: _,
        fused_ops_explicit_only: _,
        scalar_only: _,
        tick_hz: _,
        corpus_seed: _,
        corpus_ticks: _,
        corpus_version: _,
    } = base;
    assert_eq!(base.hash(), ArithmeticProfile::current().hash());
    assert!(
        base.subnormals_preserved,
        "wasm cannot flush subnormals: the profile preserves them"
    );
    let mut variants = Vec::new();
    let mut v = base;
    v.math_bits_version += 1;
    variants.push(v);
    let mut v = base;
    v.canonical_nan_bits ^= 1;
    variants.push(v);
    let mut v = base;
    v.subnormals_preserved = false;
    variants.push(v);
    let mut v = base;
    v.fused_ops_explicit_only = false;
    variants.push(v);
    let mut v = base;
    v.scalar_only = false;
    variants.push(v);
    let mut v = base;
    v.tick_hz += 1;
    variants.push(v);
    let mut v = base;
    v.corpus_seed ^= 1;
    variants.push(v);
    let mut v = base;
    v.corpus_ticks += 1;
    variants.push(v);
    let mut v = base;
    v.corpus_version += 1;
    variants.push(v);
    for v in variants {
        assert_ne!(v.hash(), base.hash(), "{v:?}");
        assert!(!v.differences(&base).is_empty());
    }
    let mut bumped = base;
    bumped.corpus_version += 1;
    assert_eq!(bumped.differences(&base), vec!["arithmetic.corpus_version"]);
}

/// A complete proof whose reference digest is forged or stale (not this
/// build's pinned corpus digest) must be refused before joining.
#[test]
fn web_lockstep_unverified_refused_on_unpinned_reference_digest() {
    let p = profile();
    for bogus_digest in [0xabcd_ef01_2345_6789u64, 0xe5a8_ec7f_430b_e606u64] {
        let forged = LockstepProof {
            arithmetic_hash: p.arithmetic.hash(),
            reference_digest: bogus_digest,
            rows: REQUIRED_TARGETS
                .iter()
                .map(|l| ProofRow {
                    label: (*l).to_owned(),
                    digest: bogus_digest,
                    divergence: None,
                })
                .collect(),
        };
        let refusal = admit_lockstep(&p, &p, Some(&forged))
            .expect_err("a proof with an unpinned or stale reference digest must be refused");
        assert_eq!(refusal.code(), ERROR_LOCKSTEP_UNVERIFIED);
        assert_eq!(
            refusal,
            LockstepRefusal::ReferenceDigestMismatch {
                proof: bogus_digest,
                expected: CORPUS_DIGEST,
            }
        );
        let join = decide_session(
            JoinPolicy::LockstepRequired,
            admit_lockstep(&p, &p, Some(&forged)),
        );
        assert_eq!(
            join.expect_err("LockstepRequired must not join on an unpinned digest")
                .code(),
            ERROR_LOCKSTEP_UNVERIFIED
        );
    }
}
