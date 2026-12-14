// SPDX-License-Identifier: MPL-2.0
//! The per-tick, per-component corpus trace, its text form and the first-divergence report
//! (ADR-11354).
//!
//! Text form (`regia-web-lockstep-trace-1`), one field per line, then one row per tick:
//!
//! ```text
//! format=regia-web-lockstep-trace-1
//! target=chrome-single
//! arithmetic=<16 hex digits>
//! components=bodies,trig,subnormal,signed_zero,nan_boundary,fused,fixed,rng,resync
//! ticks=10000
//! coverage=<8 comma-separated counts>
//! digest=<16 hex digits>
//! t 0 <16 hex> x 9
//! ...
//! end
//! ```
//!
//! The parser is strict: every header line in order, every row's tick index in sequence, exactly 16
//! hex digits per hash, the `digest=` line equal to [`CorpusTrace::trace_digest`] (covering target,
//! coverage, arithmetic hash and rows), and nothing after `end`. A runner that receives a damaged or
//! relabelled trace gets an error, never a partial comparison.

use std::fmt;

use super::corpus::{COMPONENT_COUNT, COMPONENT_NAMES, CorpusCoverage};

/// The `format=` value.
pub const TRACE_FORMAT: &str = "regia-web-lockstep-trace-1";

/// Most ticks a trace may hold (bounds a parse of untrusted browser output).
pub const MAX_TRACE_TICKS: usize = 1_000_000;

/// One target's corpus run: a hash per component per tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusTrace {
    /// The target label (`native-x86_64`, `chrome-single`, ...).
    pub target: String,
    /// [`super::ArithmeticProfile::hash`] of the build that recorded it.
    pub arithmetic_hash: u64,
    /// `ticks[t][c]` is component `c`'s hash after tick `t` stepped.
    pub ticks: Vec<[u64; COMPONENT_COUNT]>,
    /// The edge classes the run reached.
    pub coverage: CorpusCoverage,
}

/// Why a trace could not be read or compared.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TraceError {
    /// The text is not a well-formed trace (the line or field is named).
    Format(String),
    /// Two traces cannot be compared tick by tick (tick count or arithmetic profile differ).
    Shape(String),
}

impl fmt::Display for TraceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TraceError::Format(m) => write!(f, "malformed lockstep trace: {m}"),
            TraceError::Shape(m) => write!(f, "lockstep traces are not comparable: {m}"),
        }
    }
}

impl std::error::Error for TraceError {}

/// Where two traces first part.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CorpusDivergence {
    /// The first tick whose hashes differ.
    pub tick: u32,
    /// The first component (in [`COMPONENT_NAMES`] order) that differs there.
    pub component: &'static str,
    /// Every component that differs at that tick.
    pub components: Vec<&'static str>,
    /// The reference trace's hash of `component` at `tick`.
    pub reference: u64,
    /// The candidate trace's hash of `component` at `tick`.
    pub candidate: u64,
}

impl fmt::Display for CorpusDivergence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "first divergence at tick {} in component {} (reference {:016x}, candidate {:016x}; differing: {})",
            self.tick,
            self.component,
            self.reference,
            self.candidate,
            self.components.join(",")
        )
    }
}

impl CorpusTrace {
    /// FNV-1a 64 over the arithmetic hash, the tick count and every row: one target-independent
    /// number per run, compared across targets in [`super::LockstepProof`] and pinned by
    /// [`super::CORPUS_DIGEST`].
    pub fn digest(&self) -> u64 {
        let mut h = super::fnv1a(super::FNV_OFFSET, TRACE_FORMAT.as_bytes());
        h = super::fnv1a(h, &self.arithmetic_hash.to_le_bytes());
        h = super::fnv1a(h, &(self.ticks.len() as u64).to_le_bytes());
        for row in &self.ticks {
            for v in row {
                h = super::fnv1a(h, &v.to_le_bytes());
            }
        }
        h
    }

    /// FNV-1a 64 over the trace header (`target`, `coverage`) and [`CorpusTrace::digest`]: written
    /// to the `digest=` line of [`CorpusTrace::to_text`] and verified by [`CorpusTrace::parse`], so
    /// editing `target=` or `coverage=` on disk invalidates the trace (ADR-11879).
    pub fn trace_digest(&self) -> u64 {
        let mut h = super::fnv1a(super::FNV_OFFSET, TRACE_FORMAT.as_bytes());
        h = super::fnv1a(h, &(self.target.len() as u64).to_le_bytes());
        h = super::fnv1a(h, self.target.as_bytes());
        for c in self.coverage.to_array() {
            h = super::fnv1a(h, &c.to_le_bytes());
        }
        super::fnv1a(h, &self.digest().to_le_bytes())
    }

    /// The text form (module docs). The `digest=` line is [`CorpusTrace::trace_digest`].
    pub fn to_text(&self) -> String {
        use std::fmt::Write as _;
        let mut out = String::with_capacity(256 + self.ticks.len() * (8 + COMPONENT_COUNT * 17));
        let cov = self.coverage.to_array().map(|c| c.to_string()).join(",");
        // Writing to a String cannot fail.
        let _ = write!(
            out,
            "format={TRACE_FORMAT}\ntarget={}\narithmetic={:016x}\ncomponents={}\nticks={}\ncoverage={cov}\ndigest={:016x}\n",
            self.target,
            self.arithmetic_hash,
            COMPONENT_NAMES.join(","),
            self.ticks.len(),
            self.trace_digest()
        );
        for (t, row) in self.ticks.iter().enumerate() {
            let _ = write!(out, "t {t}");
            for v in row {
                let _ = write!(out, " {v:016x}");
            }
            out.push('\n');
        }
        out.push_str("end\n");
        out
    }

    /// Parse the text form strictly (module docs).
    pub fn parse(text: &str) -> Result<CorpusTrace, TraceError> {
        let fail = |m: String| Err(TraceError::Format(m));
        let mut lines = text.lines();
        let mut field = |key: &str| -> Result<&str, TraceError> {
            let line = lines
                .next()
                .ok_or_else(|| TraceError::Format(format!("missing {key}= line")))?;
            line.strip_prefix(key)
                .and_then(|r| r.strip_prefix('='))
                .ok_or_else(|| TraceError::Format(format!("expected {key}=, got {line:?}")))
        };
        if field("format")? != TRACE_FORMAT {
            return fail("unknown format".to_owned());
        }
        let target = field("target")?.to_owned();
        if !super::valid_label(&target) {
            return fail(format!("bad target label {target:?}"));
        }
        let arithmetic_hash = super::parse_hex16(field("arithmetic")?)
            .ok_or_else(|| TraceError::Format("bad arithmetic hash".into()))?;
        if field("components")? != COMPONENT_NAMES.join(",") {
            return fail("component list differs from this build's".to_owned());
        }
        let count: usize = field("ticks")?
            .parse()
            .map_err(|_| TraceError::Format("bad ticks".into()))?;
        if count > MAX_TRACE_TICKS {
            return fail(format!("{count} ticks is over the {MAX_TRACE_TICKS} limit"));
        }
        let cov: Vec<u32> = field("coverage")?
            .split(',')
            .map(|c| c.parse::<u32>())
            .collect::<Result<_, _>>()
            .map_err(|_| TraceError::Format("bad coverage".into()))?;
        let cov: [u32; 8] = cov
            .try_into()
            .map_err(|_| TraceError::Format("coverage needs 8 counts".into()))?;
        let digest =
            super::parse_hex16(field("digest")?).ok_or_else(|| TraceError::Format("bad digest".into()))?;
        let mut ticks = Vec::with_capacity(count);
        for t in 0..count {
            let line = lines
                .next()
                .ok_or_else(|| TraceError::Format(format!("missing row for tick {t}")))?;
            let mut parts = line.split(' ');
            if parts.next() != Some("t") || parts.next() != Some(t.to_string().as_str()) {
                return fail(format!("expected row for tick {t}, got {line:?}"));
            }
            let mut row = [0u64; COMPONENT_COUNT];
            for slot in &mut row {
                *slot = parts
                    .next()
                    .and_then(super::parse_hex16)
                    .ok_or_else(|| TraceError::Format(format!("bad hash in row {t}")))?;
            }
            if parts.next().is_some() {
                return fail(format!("extra field in row {t}"));
            }
            ticks.push(row);
        }
        if lines.next() != Some("end") || lines.next().is_some() {
            return fail("missing end line or trailing text".to_owned());
        }
        let trace = CorpusTrace {
            target,
            arithmetic_hash,
            ticks,
            coverage: CorpusCoverage::from_array(cov),
        };
        if trace.trace_digest() != digest {
            return fail("digest does not match the trace".to_owned());
        }
        Ok(trace)
    }
}

/// The first tick and component where `candidate` differs from `reference`, or `None` when every
/// hash of every tick agrees. Traces of different length or arithmetic profile are a
/// [`TraceError::Shape`], not a divergence: they did not run the same corpus.
pub fn first_divergence(
    reference: &CorpusTrace,
    candidate: &CorpusTrace,
) -> Result<Option<CorpusDivergence>, TraceError> {
    if reference.arithmetic_hash != candidate.arithmetic_hash {
        return Err(TraceError::Shape(format!(
            "arithmetic profile {:016x} vs {:016x}",
            reference.arithmetic_hash, candidate.arithmetic_hash
        )));
    }
    if reference.ticks.len() != candidate.ticks.len() {
        return Err(TraceError::Shape(format!(
            "{} ticks vs {} ticks",
            reference.ticks.len(),
            candidate.ticks.len()
        )));
    }
    for (t, (a, b)) in reference.ticks.iter().zip(&candidate.ticks).enumerate() {
        if a == b {
            continue;
        }
        let differing: Vec<usize> = (0..COMPONENT_COUNT).filter(|&c| a[c] != b[c]).collect();
        let first = differing[0];
        return Ok(Some(CorpusDivergence {
            tick: t as u32,
            component: COMPONENT_NAMES[first],
            components: differing.iter().map(|&c| COMPONENT_NAMES[c]).collect(),
            reference: a[first],
            candidate: b[first],
        }));
    }
    Ok(None)
}
