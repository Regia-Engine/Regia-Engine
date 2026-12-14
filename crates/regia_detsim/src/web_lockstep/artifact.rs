// SPDX-License-Identifier: MPL-2.0
//! Which corpus artifact a proof row ran (spec 141 § 4 and § 9, ADR-11435).
//!
//! A browser game ships two wasm artifacts, `single` and `threaded`, and the proof needs a row for each
//! in every browser. The corpus wasm comes in the same two builds:
//!
//! - **single**: imports nothing and exports its own (non-shared) `memory`;
//! - **threaded**: built with atomics and bulk memory against a rebuilt standard library, it imports
//!   exactly one memory, which is shared and has a maximum, and nothing else.
//!
//! Both export `regia_web_lockstep_run` and `regia_web_lockstep_ptr`. [`inspect_artifact`] reads the
//! import and export sections of the WebAssembly binary (the core specification's binary format: module
//! preamble, sections, LEB128 integers, import descriptors and memory limits, with the threads
//! proposal's shared-limits flag) and refuses every other shape. [`check_row_artifact`] refuses a row
//! whose label names the other variant, so a single build can never stand in for a threaded row.

use std::fmt;

/// The corpus export that records the trace.
pub const EXPORT_RUN: &str = "regia_web_lockstep_run";
/// The corpus export that locates the trace text.
pub const EXPORT_PTR: &str = "regia_web_lockstep_ptr";

/// The two wasm artifacts of a browser game (spec 141 § 4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactVariant {
    /// Plain linear memory, no workers.
    Single,
    /// Shared linear memory (atomics, bulk memory), run under cross-origin isolation.
    Threaded,
}

impl ArtifactVariant {
    /// `single` or `threaded`.
    pub fn as_str(self) -> &'static str {
        match self {
            ArtifactVariant::Single => "single",
            ArtifactVariant::Threaded => "threaded",
        }
    }

    /// The `target=` stamp this corpus build writes into the raw trace it records: `wasm32-single` or
    /// `wasm32-threaded` (see [`check_trace_build`]).
    pub const fn build_stamp(self) -> &'static str {
        match self {
            ArtifactVariant::Single => "wasm32-single",
            ArtifactVariant::Threaded => "wasm32-threaded",
        }
    }

    /// The build a raw trace's `target=` stamp names, or `None` when it is not a corpus wasm stamp
    /// (a native trace, a relabelled row trace, or the unsplit `wasm32` stamp of older builds).
    pub fn from_build_stamp(stamp: &str) -> Option<ArtifactVariant> {
        [ArtifactVariant::Single, ArtifactVariant::Threaded]
            .into_iter()
            .find(|v| v.build_stamp() == stamp)
    }
}

impl fmt::Display for ArtifactVariant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The shared memory a threaded artifact imports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryImport {
    /// Import module name (the page passes the memory under it).
    pub module: String,
    /// Import field name.
    pub field: String,
    /// Initial size in 64 KiB pages.
    pub min_pages: u32,
    /// Maximum size in 64 KiB pages (a shared memory always has one).
    pub max_pages: u32,
}

/// What [`inspect_artifact`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactInfo {
    /// Which build this is.
    pub variant: ArtifactVariant,
    /// The imported shared memory (threaded only).
    pub memory_import: Option<MemoryImport>,
    /// Every export name, in module order.
    pub exports: Vec<String>,
}

/// Why an artifact is not a corpus artifact, or not the one a row needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArtifactError {
    /// No `\0asm` preamble or not binary format version 1.
    NotWasm,
    /// The bytes end inside a section or field.
    Truncated,
    /// A section or field is not valid binary format.
    Malformed(&'static str),
    /// An import other than one shared memory.
    UnexpectedImport {
        /// Import module name.
        module: String,
        /// Import field name.
        field: String,
    },
    /// The imported memory is not shared (or has no maximum).
    MemoryNotShared,
    /// A required export is absent.
    MissingExport(String),
    /// The row's label names one variant and the artifact is the other.
    LabelVariantMismatch {
        /// The row label.
        label: String,
        /// What the artifact actually is.
        artifact: ArtifactVariant,
    },
    /// A native row label (`native-*`) cannot be satisfied by a wasm artifact (ADR-11879).
    NativeLabelNotWasm {
        /// The row label.
        label: String,
    },
    /// A `threaded` row label requires an inspected threaded wasm artifact (`--wasm`, ADR-11879).
    MissingArtifactForThreaded {
        /// The row label.
        label: String,
    },
    /// A raw capture's `target=` stamp is not the corpus wasm build the row label names: a native
    /// trace, the other variant's build, or a stamp no corpus build writes (ADR-12310).
    TraceBuildMismatch {
        /// The row label.
        label: String,
        /// The raw trace's `target=` value.
        stamp: String,
    },
    /// `trace` records this host's native run, so its label must be a `native-*` label (ADR-12310).
    TraceLabelNotNative {
        /// The row label.
        label: String,
    },
}

impl fmt::Display for ArtifactError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ArtifactError::NotWasm => f.write_str("not a WebAssembly version 1 binary"),
            ArtifactError::Truncated => f.write_str("wasm binary is truncated"),
            ArtifactError::Malformed(what) => write!(f, "malformed wasm binary: {what}"),
            ArtifactError::UnexpectedImport { module, field } => write!(
                f,
                "unexpected import {module}.{field}: a corpus artifact imports nothing (single) or one shared memory (threaded)"
            ),
            ArtifactError::MemoryNotShared => {
                f.write_str("imported memory is not shared with a maximum, so this is neither variant")
            }
            ArtifactError::MissingExport(name) => write!(f, "missing export {name}"),
            ArtifactError::LabelVariantMismatch { label, artifact } => write!(
                f,
                "row {label} names the {} artifact but the wasm is the {artifact} build",
                label_variant(label)
            ),
            ArtifactError::NativeLabelNotWasm { label } => write!(
                f,
                "row {label} is a native row and cannot be satisfied by a wasm artifact or adopt; record it with `trace`"
            ),
            ArtifactError::MissingArtifactForThreaded { label } => write!(
                f,
                "row {label} names the threaded artifact and requires --wasm <corpus.wasm>"
            ),
            ArtifactError::TraceBuildMismatch { label, stamp } => write!(
                f,
                "row {label} needs a trace recorded by the {} corpus build (target={}), but the trace says target={stamp}",
                label_variant(label),
                label_variant(label).build_stamp()
            ),
            ArtifactError::TraceLabelNotNative { label } => write!(
                f,
                "row {label} is not a native row; `trace` records this host's native run, so browser rows come from `serve` or `adopt`"
            ),
        }
    }
}

impl std::error::Error for ArtifactError {}

/// Whether `label` names a native (non-wasm) target row: its first `-`-separated word is `native`
/// (`native-x86_64`, `native-aarch64`, `native-x86_64-windows`, `native`).
pub fn is_native_label(label: &str) -> bool {
    label.split('-').next() == Some("native")
}

/// The variant a row label names: `threaded` when one of its `-`-separated words is `threaded`
/// (`chrome-threaded`, `chrome-threaded-macos-arm64`), else `single`.
pub fn label_variant(label: &str) -> ArtifactVariant {
    if label.split('-').any(|w| w == "threaded") {
        ArtifactVariant::Threaded
    } else {
        ArtifactVariant::Single
    }
}

/// Refuse a native row label or a row whose label names the other variant than `info`.
pub fn check_row_artifact(label: &str, info: &ArtifactInfo) -> Result<(), ArtifactError> {
    if is_native_label(label) {
        return Err(ArtifactError::NativeLabelNotWasm {
            label: label.to_owned(),
        });
    }
    if label_variant(label) == info.variant {
        Ok(())
    } else {
        Err(ArtifactError::LabelVariantMismatch {
            label: label.to_owned(),
            artifact: info.variant,
        })
    }
}

/// Validate a row label and optional wasm artifact during `adopt` (ADR-11879): refuses `native-*`
/// labels, requires an inspected threaded artifact for every `threaded` label, and checks any
/// supplied artifact against the label.
pub fn check_adopt_artifact(label: &str, info: Option<&ArtifactInfo>) -> Result<(), ArtifactError> {
    if is_native_label(label) {
        return Err(ArtifactError::NativeLabelNotWasm {
            label: label.to_owned(),
        });
    }
    match info {
        Some(info) => check_row_artifact(label, info),
        None if label_variant(label) == ArtifactVariant::Threaded => {
            Err(ArtifactError::MissingArtifactForThreaded {
                label: label.to_owned(),
            })
        }
        None => Ok(()),
    }
}

/// Refuse a raw browser or engine-shell capture for row `label` unless its `target=` value `stamp`
/// is the build stamp ([`ArtifactVariant::build_stamp`]) of the variant the label names. The corpus
/// wasm writes that stamp from its build flags, so a native trace or the other build's trace cannot
/// be relabelled into the row (ADR-12310). A `native-*` label is refused as in [`check_row_artifact`].
pub fn check_trace_build(label: &str, stamp: &str) -> Result<(), ArtifactError> {
    if is_native_label(label) {
        return Err(ArtifactError::NativeLabelNotWasm {
            label: label.to_owned(),
        });
    }
    if ArtifactVariant::from_build_stamp(stamp) == Some(label_variant(label)) {
        Ok(())
    } else {
        Err(ArtifactError::TraceBuildMismatch {
            label: label.to_owned(),
            stamp: stamp.to_owned(),
        })
    }
}

/// Refuse a label that is not a `native-*` label for a native `trace` run (ADR-12310).
pub fn check_native_trace_label(label: &str) -> Result<(), ArtifactError> {
    if is_native_label(label) {
        Ok(())
    } else {
        Err(ArtifactError::TraceLabelNotNative {
            label: label.to_owned(),
        })
    }
}

/// A bounds-checked reader over a byte slice.
struct Reader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, pos: 0 }
    }

    fn done(&self) -> bool {
        self.pos == self.bytes.len()
    }

    fn byte(&mut self) -> Result<u8, ArtifactError> {
        let b = *self.bytes.get(self.pos).ok_or(ArtifactError::Truncated)?;
        self.pos += 1;
        Ok(b)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], ArtifactError> {
        let end = self.pos.checked_add(n).ok_or(ArtifactError::Truncated)?;
        let s = self.bytes.get(self.pos..end).ok_or(ArtifactError::Truncated)?;
        self.pos = end;
        Ok(s)
    }

    /// Unsigned LEB128, at most 5 bytes, value within `u32`.
    fn u32(&mut self) -> Result<u32, ArtifactError> {
        let mut value: u32 = 0;
        for i in 0..5 {
            let b = self.byte()?;
            let bits = u32::from(b & 0x7f);
            if i == 4 && bits > 0x0f {
                return Err(ArtifactError::Malformed("integer too large"));
            }
            value |= bits << (7 * i);
            if b & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(ArtifactError::Malformed("integer representation too long"))
    }

    fn size(&mut self) -> Result<usize, ArtifactError> {
        usize::try_from(self.u32()?).map_err(|_| ArtifactError::Malformed("length"))
    }

    fn name(&mut self) -> Result<String, ArtifactError> {
        let n = self.size()?;
        let raw = self.take(n)?;
        String::from_utf8(raw.to_vec()).map_err(|_| ArtifactError::Malformed("name is not UTF-8"))
    }

    /// Limits: `(min, max, shared)`. Flags 0 (min), 1 (min, max), 3 (shared min, max); anything else
    /// (64-bit memories, shared without a maximum) is refused.
    fn limits(&mut self) -> Result<(u32, Option<u32>, bool), ArtifactError> {
        match self.byte()? {
            0x00 => Ok((self.u32()?, None, false)),
            0x01 => Ok((self.u32()?, Some(self.u32()?), false)),
            0x03 => Ok((self.u32()?, Some(self.u32()?), true)),
            _ => Err(ArtifactError::Malformed("limits flag")),
        }
    }
}

/// Read the import and export sections of a corpus wasm and classify it (module docs).
pub fn inspect_artifact(bytes: &[u8]) -> Result<ArtifactInfo, ArtifactError> {
    if bytes.len() < 8 || &bytes[..4] != b"\0asm" || bytes[4..8] != [1, 0, 0, 0] {
        return Err(ArtifactError::NotWasm);
    }
    let mut r = Reader::new(&bytes[8..]);
    let mut memory_import = None;
    let mut exports = Vec::new();
    let mut exports_memory = false;
    // Defined functions in the function section and bodies in the code section: the format requires the
    // same count, which also catches a file cut off at a section boundary before its code section.
    let mut functions = 0u32;
    let mut bodies = 0u32;
    while !r.done() {
        let id = r.byte()?;
        let size = r.size()?;
        let mut s = Reader::new(r.take(size)?);
        match id {
            2 => {
                for _ in 0..s.u32()? {
                    let module = s.name()?;
                    let field = s.name()?;
                    match s.byte()? {
                        0x02 => {
                            let (min, max, shared) = s.limits()?;
                            let max = match (max, shared) {
                                (Some(m), true) => m,
                                _ => return Err(ArtifactError::MemoryNotShared),
                            };
                            if memory_import.is_some() {
                                return Err(ArtifactError::UnexpectedImport { module, field });
                            }
                            memory_import = Some(MemoryImport {
                                module,
                                field,
                                min_pages: min,
                                max_pages: max,
                            });
                        }
                        0x00 | 0x01 | 0x03 | 0x04 => {
                            return Err(ArtifactError::UnexpectedImport { module, field });
                        }
                        _ => return Err(ArtifactError::Malformed("import kind")),
                    }
                }
                if !s.done() {
                    return Err(ArtifactError::Malformed("import section length"));
                }
            }
            7 => {
                for _ in 0..s.u32()? {
                    let name = s.name()?;
                    let kind = s.byte()?;
                    if kind > 0x04 {
                        return Err(ArtifactError::Malformed("export kind"));
                    }
                    s.u32()?;
                    exports_memory |= kind == 0x02 && name == "memory";
                    exports.push(name);
                }
                if !s.done() {
                    return Err(ArtifactError::Malformed("export section length"));
                }
            }
            3 => functions = s.u32()?,
            10 => bodies = s.u32()?,
            0..=13 => {}
            _ => return Err(ArtifactError::Malformed("section id")),
        }
    }
    if functions != bodies {
        return Err(ArtifactError::Malformed(
            "function and code section counts differ",
        ));
    }
    for required in [EXPORT_RUN, EXPORT_PTR] {
        if !exports.iter().any(|e| e == required) {
            return Err(ArtifactError::MissingExport(required.to_owned()));
        }
    }
    let variant = if memory_import.is_some() {
        ArtifactVariant::Threaded
    } else if exports_memory {
        ArtifactVariant::Single
    } else {
        return Err(ArtifactError::MissingExport("memory".to_owned()));
    };
    Ok(ArtifactInfo {
        variant,
        memory_import,
        exports,
    })
}
