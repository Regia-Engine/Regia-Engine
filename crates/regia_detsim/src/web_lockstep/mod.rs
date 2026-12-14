// SPDX-License-Identifier: MPL-2.0
//! Browser lockstep proof (spec 141 § 9, plan W10, ADR-11354): the arithmetic corpus, its per-tick
//! trace, and the gate that refuses lockstep until every required target has matched it.
//!
//! WebAssembly's IEEE float operations do not by themselves make a wasm build compute the same bits
//! as a native one: NaN sign and payload are not specified, transcendentals come from whatever
//! library a build links, and [`crate::fpu`]'s FTZ/DAZ guard sets no flag in wasm (there is none).
//! So browser lockstep is allowed only for one documented [`ArithmeticProfile`]:
//!
//! - every transcendental through [`crate::math`] (the pinned pure-Rust libm), never browser `Math`;
//! - NaNs folded to [`crate::float::CANONICAL_NAN_BITS`] at the hash ([`crate::golden::StateHasher::f32`]);
//!   `-0` stays distinct from `+0` in the hash, and [`crate::float::canonical`] folds `-0` to `+0`
//!   only for values stored through it;
//! - subnormals preserved: the native sim thread runs on the IEEE default environment
//!   ([`crate::fpu::ensure_default_fp_env`]) and wasm has no flush mode, so neither side flushes;
//! - fused multiply-add only where a call asks for it (Rust never contracts `a * b + c`);
//! - scalar code only (no SIMD, no relaxed SIMD), fixed tick, seed and iteration order.
//!
//! The [`corpus`] steps a fixed scenario for [`CORPUS_TICKS`] ticks from the checked-in
//! [`CORPUS_SEED`] and edge table, hashing each of its components every tick. A runner records a
//! [`CorpusTrace`] per target (native x86_64 and aarch64, each browser and each wasm artifact) and
//! [`first_divergence`] names the first tick and component where two traces part. The results go in
//! a [`LockstepProof`]; [`admit_lockstep`] refuses a session (error code
//! [`ERROR_LOCKSTEP_UNVERIFIED`]) unless both peers advertise the same [`DeterminismProfile`] and the
//! proof covers every row of [`REQUIRED_TARGETS`] with the reference digest. [`decide_session`]
//! applies the refusal before joining: a game that allows it plays server-authoritative instead and is
//! told why; a [`LiveSession`] never changes model after it starts. [`inspect_artifact`] tells the
//! `single` corpus wasm from the `threaded` one, and [`check_row_artifact`] refuses a row that ran the
//! other variant than its label names (ADR-11435); [`check_row_browser`] refuses a browser row whose
//! user agent is another browser than its label names (ADR-11509).
//!
//! ```
//! use regia_detsim::web_lockstep::{
//!     ArithmeticProfile, DeterminismProfile, JoinPolicy, SessionModel, admit_lockstep, decide_session,
//!     first_divergence, record_corpus,
//! };
//!
//! let a = record_corpus("native-x86_64", 120);
//! let b = record_corpus("wasm32-chrome-single", 120);
//! assert_eq!(first_divergence(&a, &b).expect("same shape"), None);
//!
//! // No proof yet: lockstep is refused before joining, server-authoritative play goes on.
//! let p = DeterminismProfile { game_code_hash: 1, content_hash: 2, arithmetic: ArithmeticProfile::current() };
//! let decision = decide_session(JoinPolicy::LockstepOrAuthoritative, admit_lockstep(&p, &p, None)).expect("ok");
//! assert_eq!(decision.model, SessionModel::ServerAuthoritative);
//! assert!(decision.lockstep_refusal.is_some());
//! ```

pub mod artifact;
pub mod browser;
pub mod corpus;
pub mod profile;
pub mod trace;

pub use artifact::{
    ArtifactError, ArtifactInfo, ArtifactVariant, EXPORT_PTR, EXPORT_RUN, MemoryImport, check_adopt_artifact,
    check_native_trace_label, check_row_artifact, check_trace_build, inspect_artifact, is_native_label,
    label_variant,
};
pub use browser::{BrowserFamily, RowBrowserMismatch, check_row_browser, label_browser, ua_browser};
pub use corpus::{
    COMPONENT_COUNT, COMPONENT_NAMES, CORPUS_DIGEST, CORPUS_NAME, CORPUS_SEED, CORPUS_TICKS, CorpusCoverage,
    EDGE_BITS, LockstepCorpus, Plant, record_corpus, record_corpus_with,
};
pub use profile::{
    ArithmeticProfile, CORPUS_VERSION, DeterminismProfile, ERROR_LOCKSTEP_MODEL_LOCKED,
    ERROR_LOCKSTEP_UNVERIFIED, JoinPolicy, LiveSession, LockstepProof, LockstepRefusal, ModelLocked,
    ProofError, ProofRow, REQUIRED_TARGETS, SessionDecision, SessionModel, admit_lockstep, decide_session,
};
pub use trace::{CorpusDivergence, CorpusTrace, TraceError, first_divergence};

/// FNV-1a 64 over bytes: the digest of traces and proofs (the same function as the golden harness).
pub(crate) fn fnv1a(mut hash: u64, bytes: &[u8]) -> u64 {
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// The FNV-1a 64 offset basis.
pub(crate) const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

/// Whether `label` is a valid target label: 1-64 bytes of lowercase ASCII letters, digits, `-`, `_`, `.`.
pub(crate) fn valid_label(label: &str) -> bool {
    !label.is_empty()
        && label.len() <= 64
        && label
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_' | b'.'))
}

/// Parse exactly 16 lowercase or uppercase hex digits.
pub(crate) fn parse_hex16(s: &str) -> Option<u64> {
    if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(s, 16).ok()
}
