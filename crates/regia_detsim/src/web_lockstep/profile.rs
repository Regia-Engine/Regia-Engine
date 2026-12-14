// SPDX-License-Identifier: MPL-2.0
//! The determinism profile, the corpus proof ledger and the lockstep admission gate (ADR-11354).
//!
//! Proof ledger text form (`regia-web-lockstep-proof-1`):
//!
//! ```text
//! format=regia-web-lockstep-proof-1
//! arithmetic=<16 hex digits>
//! reference=<16 hex digits>
//! row native-x86_64 <16 hex digits>
//! row chrome-single <16 hex digits> tick 17 component subnormal ...
//! end
//! ```
//!
//! A row's optional text after the digest is its divergence report; a row with a report, or whose
//! digest is not the reference digest, has failed.

use std::fmt;

use crate::float::CANONICAL_NAN_BITS;
use crate::golden::StateHasher;

use super::corpus::{CORPUS_DIGEST, CORPUS_SEED, CORPUS_TICKS};

/// The error code of every lockstep refusal (spec 141 § 10): lockstep is not proven for this session.
pub const ERROR_LOCKSTEP_UNVERIFIED: &str = "web_lockstep_unverified";

/// The error code of a request to change a started session's model (no live conversion).
pub const ERROR_LOCKSTEP_MODEL_LOCKED: &str = "web_lockstep_model_locked";

/// The `format=` value of a proof ledger.
pub const PROOF_FORMAT: &str = "regia-web-lockstep-proof-1";

/// The corpus rows a proof needs before browser lockstep is allowed (spec 141 § 9): native x86_64 and
/// aarch64, and both wasm artifacts (`single`, `threaded`) in Chrome, Firefox and Safari.
pub const REQUIRED_TARGETS: &[&str] = &[
    "native-x86_64",
    "native-aarch64",
    "chrome-single",
    "chrome-threaded",
    "firefox-single",
    "firefox-threaded",
    "safari-single",
    "safari-threaded",
];

/// Version of the corpus itself (its components, edge table and steps). A change to any of them is a
/// new corpus and needs a new proof.
pub const CORPUS_VERSION: u32 = 2;

/// The arithmetic rules a lockstep build follows (module docs of [`super`]). Every field is in the hash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArithmeticProfile {
    /// [`crate::MATH_BITS_VERSION`]: which bits [`crate::math`] produces.
    pub math_bits_version: u32,
    /// The canonical NaN at hash and serialization boundaries.
    pub canonical_nan_bits: u32,
    /// Subnormals are kept (no flush-to-zero or denormals-are-zero on any target).
    pub subnormals_preserved: bool,
    /// Fused multiply-add only where a call asks for it; no contraction.
    pub fused_ops_explicit_only: bool,
    /// Scalar float code only: no SIMD and no relaxed SIMD on a lockstep path.
    pub scalar_only: bool,
    /// The fixed tick rate.
    pub tick_hz: u32,
    /// The corpus seed the proof ran.
    pub corpus_seed: u64,
    /// The corpus length the proof ran.
    pub corpus_ticks: u32,
    /// [`CORPUS_VERSION`].
    pub corpus_version: u32,
}

impl ArithmeticProfile {
    /// The profile this build implements.
    pub const fn current() -> Self {
        ArithmeticProfile {
            math_bits_version: crate::MATH_BITS_VERSION,
            canonical_nan_bits: CANONICAL_NAN_BITS,
            subnormals_preserved: true,
            fused_ops_explicit_only: true,
            scalar_only: true,
            tick_hz: crate::tick::TICK_RATE_HZ,
            corpus_seed: CORPUS_SEED,
            corpus_ticks: CORPUS_TICKS,
            corpus_version: CORPUS_VERSION,
        }
    }

    /// FNV-1a 64 over every field, in declaration order.
    pub fn hash(&self) -> u64 {
        let mut h = StateHasher::new();
        h.u32("math_bits_version", self.math_bits_version);
        h.u32("canonical_nan_bits", self.canonical_nan_bits);
        h.bool("subnormals_preserved", self.subnormals_preserved);
        h.bool("fused_ops_explicit_only", self.fused_ops_explicit_only);
        h.bool("scalar_only", self.scalar_only);
        h.u32("tick_hz", self.tick_hz);
        h.u64("corpus_seed", self.corpus_seed);
        h.u32("corpus_ticks", self.corpus_ticks);
        h.u32("corpus_version", self.corpus_version);
        h.finish()
    }

    /// The fields that differ from `other`, as `arithmetic.<field>` paths.
    pub fn differences(&self, other: &ArithmeticProfile) -> Vec<&'static str> {
        let checks = [
            (
                self.math_bits_version != other.math_bits_version,
                "arithmetic.math_bits_version",
            ),
            (
                self.canonical_nan_bits != other.canonical_nan_bits,
                "arithmetic.canonical_nan_bits",
            ),
            (
                self.subnormals_preserved != other.subnormals_preserved,
                "arithmetic.subnormals_preserved",
            ),
            (
                self.fused_ops_explicit_only != other.fused_ops_explicit_only,
                "arithmetic.fused_ops_explicit_only",
            ),
            (self.scalar_only != other.scalar_only, "arithmetic.scalar_only"),
            (self.tick_hz != other.tick_hz, "arithmetic.tick_hz"),
            (self.corpus_seed != other.corpus_seed, "arithmetic.corpus_seed"),
            (self.corpus_ticks != other.corpus_ticks, "arithmetic.corpus_ticks"),
            (
                self.corpus_version != other.corpus_version,
                "arithmetic.corpus_version",
            ),
        ];
        checks
            .into_iter()
            .filter_map(|(differs, name)| differs.then_some(name))
            .collect()
    }
}

/// What a lockstep peer advertises before joining: its game code, its content and its arithmetic.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeterminismProfile {
    /// Hash of the game's simulation code build (the game supplies it).
    pub game_code_hash: u64,
    /// Hash of the cooked content the simulation reads (the game supplies it).
    pub content_hash: u64,
    /// The arithmetic rules.
    pub arithmetic: ArithmeticProfile,
}

impl DeterminismProfile {
    /// FNV-1a 64 over the code hash, the content hash and the arithmetic hash.
    pub fn hash(&self) -> u64 {
        let mut h = StateHasher::new();
        h.u64("game_code_hash", self.game_code_hash);
        h.u64("content_hash", self.content_hash);
        h.u64("arithmetic", self.arithmetic.hash());
        h.finish()
    }

    /// The fields that differ from `other` (`game_code_hash`, `content_hash`, `arithmetic.<field>`).
    pub fn differences(&self, other: &DeterminismProfile) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.game_code_hash != other.game_code_hash {
            out.push("game_code_hash");
        }
        if self.content_hash != other.content_hash {
            out.push("content_hash");
        }
        out.extend(self.arithmetic.differences(&other.arithmetic));
        out
    }
}

/// One target's corpus result in a [`LockstepProof`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofRow {
    /// Target label (a [`REQUIRED_TARGETS`] entry or an extra row such as `edge-single`).
    pub label: String,
    /// [`super::CorpusTrace::digest`] of that target's trace.
    pub digest: u64,
    /// The first-divergence report when the row did not match.
    pub divergence: Option<String>,
}

/// The corpus results for one arithmetic profile: the reference digest (native x86_64) and a row per
/// target that ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LockstepProof {
    /// [`ArithmeticProfile::hash`] the corpus ran under.
    pub arithmetic_hash: u64,
    /// The reference trace's digest.
    pub reference_digest: u64,
    /// One row per target that ran; extra rows must match too.
    pub rows: Vec<ProofRow>,
}

impl LockstepProof {
    /// `Ok` when this proof is for `arithmetic_hash`, its `reference_digest` equals this build's
    /// pinned [`CORPUS_DIGEST`], every [`REQUIRED_TARGETS`] row is present, and every row (required
    /// or extra) matched the reference.
    pub fn verify(&self, arithmetic_hash: u64) -> Result<(), LockstepRefusal> {
        if self.arithmetic_hash != arithmetic_hash {
            return Err(LockstepRefusal::ProofForOtherProfile {
                proof: self.arithmetic_hash,
                profile: arithmetic_hash,
            });
        }
        if self.reference_digest != CORPUS_DIGEST {
            return Err(LockstepRefusal::ReferenceDigestMismatch {
                proof: self.reference_digest,
                expected: CORPUS_DIGEST,
            });
        }
        let missing: Vec<String> = REQUIRED_TARGETS
            .iter()
            .filter(|t| !self.rows.iter().any(|r| r.label == **t))
            .map(|t| (*t).to_owned())
            .collect();
        let diverged: Vec<String> = self
            .rows
            .iter()
            .filter(|r| r.digest != self.reference_digest || r.divergence.is_some())
            .map(|r| r.label.clone())
            .collect();
        if missing.is_empty() && diverged.is_empty() {
            Ok(())
        } else {
            Err(LockstepRefusal::Unproven { missing, diverged })
        }
    }

    /// The text form (module docs). Control characters in a divergence report become spaces.
    pub fn to_text(&self) -> String {
        let mut out = format!(
            "format={PROOF_FORMAT}\narithmetic={:016x}\nreference={:016x}\n",
            self.arithmetic_hash, self.reference_digest
        );
        for r in &self.rows {
            out.push_str(&format!("row {} {:016x}", r.label, r.digest));
            if let Some(d) = &r.divergence {
                out.push(' ');
                out.extend(d.chars().map(|c| if c.is_control() { ' ' } else { c }));
            }
            out.push('\n');
        }
        out.push_str("end\n");
        out
    }

    /// Parse the text form strictly: header in order, valid unique labels, `end` last.
    pub fn parse(text: &str) -> Result<LockstepProof, ProofError> {
        let bad = |m: &str| Err(ProofError(m.to_owned()));
        let mut lines = text.lines();
        if lines.next() != Some(&format!("format={PROOF_FORMAT}")[..]) {
            return bad("missing or unknown format line");
        }
        let hex = |line: Option<&str>, key: &str| {
            line.and_then(|l| l.strip_prefix(key))
                .and_then(|r| r.strip_prefix('='))
                .and_then(super::parse_hex16)
        };
        let Some(arithmetic_hash) = hex(lines.next(), "arithmetic") else {
            return bad("bad arithmetic line");
        };
        let Some(reference_digest) = hex(lines.next(), "reference") else {
            return bad("bad reference line");
        };
        let mut rows: Vec<ProofRow> = Vec::new();
        loop {
            let Some(line) = lines.next() else {
                return bad("missing end line");
            };
            if line == "end" {
                break;
            }
            let Some(rest) = line.strip_prefix("row ") else {
                return bad("expected a row line");
            };
            let mut parts = rest.splitn(3, ' ');
            let label = parts.next().unwrap_or("");
            if !super::valid_label(label) || rows.iter().any(|r| r.label == label) {
                return bad("bad or duplicate row label");
            }
            let Some(digest) = parts.next().and_then(super::parse_hex16) else {
                return bad("bad row digest");
            };
            let divergence = parts.next().map(str::to_owned);
            rows.push(ProofRow {
                label: label.to_owned(),
                digest,
                divergence,
            });
        }
        if lines.next().is_some() {
            return bad("text after end");
        }
        Ok(LockstepProof {
            arithmetic_hash,
            reference_digest,
            rows,
        })
    }
}

/// A malformed proof ledger (the reason is named).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofError(pub String);

impl fmt::Display for ProofError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed lockstep proof: {}", self.0)
    }
}

impl std::error::Error for ProofError {}

/// Why lockstep was refused. Every variant has the code [`ERROR_LOCKSTEP_UNVERIFIED`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockstepRefusal {
    /// The peers' determinism profiles differ in these fields.
    ProfileMismatch {
        /// `game_code_hash`, `content_hash` or `arithmetic.<field>`.
        fields: Vec<&'static str>,
    },
    /// No corpus proof is available.
    NoProof,
    /// The proof is for another arithmetic profile.
    ProofForOtherProfile {
        /// The proof's arithmetic hash.
        proof: u64,
        /// The session's arithmetic hash.
        profile: u64,
    },
    /// The proof's reference digest does not match this build's pinned [`CORPUS_DIGEST`].
    ReferenceDigestMismatch {
        /// The proof's reference digest.
        proof: u64,
        /// This build's pinned [`CORPUS_DIGEST`].
        expected: u64,
    },
    /// The proof lacks required rows or has rows that diverged.
    Unproven {
        /// Required target labels with no row.
        missing: Vec<String>,
        /// Rows whose trace differed from the reference.
        diverged: Vec<String>,
    },
}

impl LockstepRefusal {
    /// The protocol error code, [`ERROR_LOCKSTEP_UNVERIFIED`].
    pub const fn code(&self) -> &'static str {
        ERROR_LOCKSTEP_UNVERIFIED
    }
}

impl fmt::Display for LockstepRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{ERROR_LOCKSTEP_UNVERIFIED}: ")?;
        match self {
            LockstepRefusal::ProfileMismatch { fields } => {
                write!(f, "peer determinism profiles differ in {}", fields.join(", "))
            }
            LockstepRefusal::NoProof => {
                write!(f, "no native/browser corpus proof for this arithmetic profile")
            }
            LockstepRefusal::ProofForOtherProfile { proof, profile } => {
                write!(
                    f,
                    "the corpus proof is for arithmetic {proof:016x}, the session runs {profile:016x}"
                )
            }
            LockstepRefusal::ReferenceDigestMismatch { proof, expected } => {
                write!(
                    f,
                    "the corpus proof's reference digest is {proof:016x}, this build expects {expected:016x}"
                )
            }
            LockstepRefusal::Unproven { missing, diverged } => write!(
                f,
                "corpus proof incomplete (missing: {}; diverged: {})",
                if missing.is_empty() {
                    "none".to_owned()
                } else {
                    missing.join(", ")
                },
                if diverged.is_empty() {
                    "none".to_owned()
                } else {
                    diverged.join(", ")
                }
            ),
        }
    }
}

impl std::error::Error for LockstepRefusal {}

/// Admit a lockstep session between `local` and `remote` under `proof`, before joining. Refused
/// unless the profiles are identical and `proof` verifies for their arithmetic.
pub fn admit_lockstep(
    local: &DeterminismProfile,
    remote: &DeterminismProfile,
    proof: Option<&LockstepProof>,
) -> Result<(), LockstepRefusal> {
    let fields = local.differences(remote);
    if !fields.is_empty() {
        return Err(LockstepRefusal::ProfileMismatch { fields });
    }
    proof
        .ok_or(LockstepRefusal::NoProof)?
        .verify(local.arithmetic.hash())
}

/// The simulation model a session runs, fixed when it starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionModel {
    /// Server-authoritative prediction and interpolation (the browser default).
    ServerAuthoritative,
    /// Deterministic lockstep (admitted only with a complete proof).
    Lockstep,
}

/// What a game asks for when it joins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinPolicy {
    /// Server-authoritative only; no proof needed.
    ServerAuthoritative,
    /// Lockstep or nothing: a refusal means the game does not join.
    LockstepRequired,
    /// Lockstep when admitted, otherwise server-authoritative, with the refusal reported.
    LockstepOrAuthoritative,
}

/// The model chosen before joining, and the lockstep refusal if one forced the fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDecision {
    /// The model the session starts with.
    pub model: SessionModel,
    /// Set when lockstep was asked for and refused (the game shows or logs it; never a silent switch).
    pub lockstep_refusal: Option<LockstepRefusal>,
}

/// Choose the session model before joining from the game's `policy` and [`admit_lockstep`]'s result.
pub fn decide_session(
    policy: JoinPolicy,
    admission: Result<(), LockstepRefusal>,
) -> Result<SessionDecision, LockstepRefusal> {
    match (policy, admission) {
        (JoinPolicy::ServerAuthoritative, _) => Ok(SessionDecision {
            model: SessionModel::ServerAuthoritative,
            lockstep_refusal: None,
        }),
        (_, Ok(())) => Ok(SessionDecision {
            model: SessionModel::Lockstep,
            lockstep_refusal: None,
        }),
        (JoinPolicy::LockstepRequired, Err(refusal)) => Err(refusal),
        (JoinPolicy::LockstepOrAuthoritative, Err(refusal)) => Ok(SessionDecision {
            model: SessionModel::ServerAuthoritative,
            lockstep_refusal: Some(refusal),
        }),
    }
}

/// A request to change a started session's model ([`ERROR_LOCKSTEP_MODEL_LOCKED`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelLocked {
    /// The session's model.
    pub model: SessionModel,
    /// The model that was asked for.
    pub requested: SessionModel,
}

impl ModelLocked {
    /// The protocol error code, [`ERROR_LOCKSTEP_MODEL_LOCKED`].
    pub const fn code(&self) -> &'static str {
        ERROR_LOCKSTEP_MODEL_LOCKED
    }
}

impl fmt::Display for ModelLocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{ERROR_LOCKSTEP_MODEL_LOCKED}: a started {:?} session cannot become {:?}; end it and join again",
            self.model, self.requested
        )
    }
}

impl std::error::Error for ModelLocked {}

/// A started session: its model is fixed. A lockstep match that desyncs is handled by the lockstep
/// host's quorum (`regia_net::lockstep`) or ends; it never continues as another model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveSession {
    model: SessionModel,
}

impl LiveSession {
    /// Start a session with `decision`'s model.
    pub const fn start(decision: &SessionDecision) -> Self {
        LiveSession {
            model: decision.model,
        }
    }

    /// The session's model.
    pub const fn model(&self) -> SessionModel {
        self.model
    }

    /// Refuse any change of model; asking for the current model is not a change.
    pub fn switch_model(&mut self, requested: SessionModel) -> Result<(), ModelLocked> {
        if requested == self.model {
            Ok(())
        } else {
            Err(ModelLocked {
                model: self.model,
                requested,
            })
        }
    }
}
