// SPDX-License-Identifier: MPL-2.0
//! The corpus artifact check behind the threaded proof rows (spec 141 § 4 and § 9, ADR-11435): a
//! `single` corpus wasm imports nothing and exports its own memory; a `threaded` one imports exactly one
//! shared memory with a maximum and nothing else. A row label names its variant (`chrome-threaded`), and
//! a row is refused when the artifact it ran is the other variant, so a single build can never be
//! recorded as a threaded row (or the reverse). The modules here are encoded by hand from the
//! WebAssembly core binary format.

use regia_detsim::web_lockstep::{
    ArtifactError, ArtifactVariant, MemoryImport, check_adopt_artifact, check_native_trace_label,
    check_row_artifact, check_trace_build, inspect_artifact, is_native_label, label_variant,
};

const RUN: &str = "regia_web_lockstep_run";
const PTR: &str = "regia_web_lockstep_ptr";

fn leb(mut v: u32, out: &mut Vec<u8>) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn name(s: &str, out: &mut Vec<u8>) {
    leb(s.len() as u32, out);
    out.extend_from_slice(s.as_bytes());
}

fn section(id: u8, body: &[u8], out: &mut Vec<u8>) {
    out.push(id);
    leb(body.len() as u32, out);
    out.extend_from_slice(body);
}

/// Memory limits: `(min, max, shared)`.
type Limits = (u32, Option<u32>, bool);

fn limits((min, max, shared): Limits, out: &mut Vec<u8>) {
    let flag = u8::from(max.is_some()) | if shared { 0x02 } else { 0 };
    out.push(flag);
    leb(min, out);
    if let Some(m) = max {
        leb(m, out);
    }
}

/// A module with one function type, the given imports (memory or a function), two functions and the
/// given exports. Function bodies are not needed to inspect imports and exports, so there is no code
/// section beyond what makes the counts consistent for a reader that only walks sections.
struct Module {
    memory_imports: Vec<(&'static str, &'static str, Limits)>,
    func_imports: Vec<(&'static str, &'static str)>,
    own_memory: Option<Limits>,
    exports: Vec<(&'static str, u8)>,
    custom: bool,
}

impl Module {
    fn single() -> Self {
        Module {
            memory_imports: vec![],
            func_imports: vec![],
            own_memory: Some((17, None, false)),
            exports: vec![("memory", 2), (RUN, 0), (PTR, 0)],
            custom: true,
        }
    }

    fn threaded() -> Self {
        Module {
            memory_imports: vec![("env", "memory", (17, Some(8192), true))],
            func_imports: vec![],
            own_memory: None,
            exports: vec![(RUN, 0), (PTR, 0)],
            custom: true,
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = b"\0asm".to_vec();
        out.extend_from_slice(&1u32.to_le_bytes());
        if self.custom {
            let mut body = Vec::new();
            name("producers", &mut body);
            body.extend_from_slice(&[1, 2, 3]);
            section(0, &body, &mut out);
        }
        // Type section: one `() -> ()` type.
        section(1, &[1, 0x60, 0, 0], &mut out);
        let n_imports = self.memory_imports.len() + self.func_imports.len();
        if n_imports > 0 {
            let mut body = Vec::new();
            leb(n_imports as u32, &mut body);
            for (m, f) in &self.func_imports {
                name(m, &mut body);
                name(f, &mut body);
                body.push(0);
                leb(0, &mut body);
            }
            for (m, f, l) in &self.memory_imports {
                name(m, &mut body);
                name(f, &mut body);
                body.push(2);
                limits(*l, &mut body);
            }
            section(2, &body, &mut out);
        }
        // Function section: two functions of type 0.
        section(3, &[2, 0, 0], &mut out);
        if let Some(l) = self.own_memory {
            let mut body = vec![1];
            limits(l, &mut body);
            section(5, &body, &mut out);
        }
        let mut body = Vec::new();
        leb(self.exports.len() as u32, &mut body);
        for (n, kind) in &self.exports {
            name(n, &mut body);
            body.push(*kind);
            leb(0, &mut body);
        }
        section(7, &body, &mut out);
        // Code section: two empty bodies.
        section(10, &[2, 2, 0, 0x0b, 2, 0, 0x0b], &mut out);
        out
    }
}

#[test]
fn web_lockstep_artifact_single_has_no_imports_and_exports_memory() {
    let info = inspect_artifact(&Module::single().encode()).expect("single artifact");
    assert_eq!(info.variant, ArtifactVariant::Single);
    assert_eq!(info.memory_import, None);
    assert!(info.exports.iter().any(|e| e == RUN));
    assert!(info.exports.iter().any(|e| e == PTR));
}

#[test]
fn web_lockstep_artifact_threaded_imports_one_shared_memory() {
    let info = inspect_artifact(&Module::threaded().encode()).expect("threaded artifact");
    assert_eq!(info.variant, ArtifactVariant::Threaded);
    assert_eq!(
        info.memory_import,
        Some(MemoryImport {
            module: "env".into(),
            field: "memory".into(),
            min_pages: 17,
            max_pages: 8192,
        })
    );
}

#[test]
fn web_lockstep_artifact_rejects_other_shapes() {
    // An imported memory that is not shared is neither variant.
    let mut m = Module::threaded();
    m.memory_imports[0].2 = (17, Some(8192), false);
    assert_eq!(inspect_artifact(&m.encode()), Err(ArtifactError::MemoryNotShared));

    // Any function import (glue the page does not provide) is refused.
    let mut m = Module::single();
    m.func_imports.push(("wbg", "__wbindgen_throw"));
    assert!(matches!(
        inspect_artifact(&m.encode()),
        Err(ArtifactError::UnexpectedImport { .. })
    ));

    // A single build that does not export its memory cannot hand the trace back.
    let mut m = Module::single();
    m.exports.retain(|(n, _)| *n != "memory");
    assert_eq!(
        inspect_artifact(&m.encode()),
        Err(ArtifactError::MissingExport("memory".into()))
    );

    // Both corpus exports are required.
    let mut m = Module::threaded();
    m.exports.retain(|(n, _)| *n != PTR);
    assert_eq!(
        inspect_artifact(&m.encode()),
        Err(ArtifactError::MissingExport(PTR.into()))
    );

    // Not wasm at all, a wrong version, and every truncation of a valid module.
    assert_eq!(inspect_artifact(b"<html>"), Err(ArtifactError::NotWasm));
    let mut v2 = Module::single().encode();
    v2[4] = 2;
    assert_eq!(inspect_artifact(&v2), Err(ArtifactError::NotWasm));
    let good = Module::threaded().encode();
    for cut in 8..good.len() {
        assert!(
            inspect_artifact(&good[..cut]).is_err(),
            "truncated at {cut} of {} must be refused",
            good.len()
        );
    }
}

#[test]
fn web_lockstep_artifact_row_label_must_match_variant() {
    assert_eq!(label_variant("chrome-threaded"), ArtifactVariant::Threaded);
    assert_eq!(label_variant("firefox-single"), ArtifactVariant::Single);
    assert_eq!(label_variant("chrome-single-windows"), ArtifactVariant::Single);
    assert_eq!(
        label_variant("chrome-threaded-macos-arm64"),
        ArtifactVariant::Threaded
    );

    let single = inspect_artifact(&Module::single().encode()).expect("single");
    let threaded = inspect_artifact(&Module::threaded().encode()).expect("threaded");
    assert_eq!(check_row_artifact("chrome-single", &single), Ok(()));
    assert_eq!(check_row_artifact("chrome-threaded", &threaded), Ok(()));
    assert_eq!(
        check_row_artifact("chrome-threaded", &single),
        Err(ArtifactError::LabelVariantMismatch {
            label: "chrome-threaded".into(),
            artifact: ArtifactVariant::Single,
        })
    );
    assert_eq!(
        check_row_artifact("firefox-single", &threaded),
        Err(ArtifactError::LabelVariantMismatch {
            label: "firefox-single".into(),
            artifact: ArtifactVariant::Threaded,
        })
    );
}

/// Native row labels (`native-*`) must never be accepted for a wasm artifact.
#[test]
fn web_lockstep_artifact_refuses_native_labels() {
    let single = inspect_artifact(&Module::single().encode()).expect("single");
    let threaded = inspect_artifact(&Module::threaded().encode()).expect("threaded");
    for label in [
        "native-x86_64",
        "native-aarch64",
        "native-x86_64-windows",
        "native",
    ] {
        assert!(is_native_label(label), "{label}");
        assert_eq!(
            check_row_artifact(label, &single),
            Err(ArtifactError::NativeLabelNotWasm {
                label: label.to_owned(),
            })
        );
        assert_eq!(
            check_row_artifact(label, &threaded),
            Err(ArtifactError::NativeLabelNotWasm {
                label: label.to_owned(),
            })
        );
    }
    assert!(!is_native_label("chrome-single"));
    assert!(!is_native_label("jsc-shell"));
    assert!(!is_native_label("nativex-single"));
}

/// `adopt` must require `--wasm` (an inspected threaded artifact) for every
/// `threaded` label and refuse `native-*` labels.
#[test]
fn web_lockstep_adopt_requires_wasm_for_threaded_and_refuses_native() {
    let single = inspect_artifact(&Module::single().encode()).expect("single");
    let threaded = inspect_artifact(&Module::threaded().encode()).expect("threaded");
    assert_eq!(
        check_adopt_artifact("chrome-threaded", None),
        Err(ArtifactError::MissingArtifactForThreaded {
            label: "chrome-threaded".into(),
        })
    );
    assert_eq!(
        check_adopt_artifact("chrome-threaded", Some(&single)),
        Err(ArtifactError::LabelVariantMismatch {
            label: "chrome-threaded".into(),
            artifact: ArtifactVariant::Single,
        })
    );
    assert_eq!(check_adopt_artifact("chrome-threaded", Some(&threaded)), Ok(()));
    assert_eq!(check_adopt_artifact("chrome-single", None), Ok(()));
    assert_eq!(check_adopt_artifact("chrome-single", Some(&single)), Ok(()));
    assert_eq!(
        check_adopt_artifact("native-x86_64", None),
        Err(ArtifactError::NativeLabelNotWasm {
            label: "native-x86_64".into(),
        })
    );
}

/// The corpus wasm stamps its raw traces `wasm32-single` or `wasm32-threaded`, and the stamp maps back
/// to exactly that variant; no other `target=` value names a corpus build (ADR-12310).
#[test]
fn web_lockstep_build_stamp_names_one_variant() {
    for v in [ArtifactVariant::Single, ArtifactVariant::Threaded] {
        assert_eq!(ArtifactVariant::from_build_stamp(v.build_stamp()), Some(v));
    }
    assert_eq!(ArtifactVariant::Single.build_stamp(), "wasm32-single");
    assert_eq!(ArtifactVariant::Threaded.build_stamp(), "wasm32-threaded");
    for other in [
        "wasm32",
        "native-x86_64",
        "chrome-single",
        "chrome-threaded",
        "single",
        "",
        "wasm32-single-x",
    ] {
        assert_eq!(ArtifactVariant::from_build_stamp(other), None, "{other:?}");
    }
}

/// A raw capture fills a row only when its build stamp is the variant the label names: a native
/// trace, the other build's trace, a relabelled row trace or the unsplit `wasm32` stamp is refused
/// (ADR-12310).
#[test]
fn web_lockstep_trace_build_must_match_row_variant() {
    let ok = [
        ("chrome-single", "wasm32-single"),
        ("safari-single", "wasm32-single"),
        ("jsc-shell", "wasm32-single"),
        ("chrome-threaded", "wasm32-threaded"),
        ("chrome-threaded-macos-arm64", "wasm32-threaded"),
    ];
    for (label, stamp) in ok {
        assert_eq!(check_trace_build(label, stamp), Ok(()), "{label} <- {stamp}");
    }
    let refused = [
        ("chrome-threaded", "wasm32-single"),
        ("chrome-single", "wasm32-threaded"),
        ("chrome-single", "native-x86_64"),
        ("safari-single", "native-aarch64"),
        ("chrome-threaded", "native-x86_64"),
        ("chrome-single", "wasm32"),
        ("chrome-threaded", "wasm32"),
        ("chrome-single", "chrome-single"),
        ("safari-threaded", "chrome-threaded"),
    ];
    for (label, stamp) in refused {
        assert_eq!(
            check_trace_build(label, stamp),
            Err(ArtifactError::TraceBuildMismatch {
                label: label.into(),
                stamp: stamp.into(),
            }),
            "{label} <- {stamp}"
        );
    }
    assert_eq!(
        check_trace_build("native-x86_64", "wasm32-single"),
        Err(ArtifactError::NativeLabelNotWasm {
            label: "native-x86_64".into(),
        })
    );
}

/// The native `trace` command takes only `native-*` labels: a native run written under a browser row
/// label would fill that row without a browser (ADR-12310).
#[test]
fn web_lockstep_native_trace_label_must_be_native() {
    for label in [
        "native-x86_64",
        "native-aarch64",
        "native-x86_64-windows",
        "native",
    ] {
        assert_eq!(check_native_trace_label(label), Ok(()), "{label}");
    }
    for label in [
        "chrome-single",
        "chrome-threaded",
        "safari-single",
        "jsc-shell",
        "nativex-single",
        "wasm32-single",
    ] {
        assert_eq!(
            check_native_trace_label(label),
            Err(ArtifactError::TraceLabelNotNative { label: label.into() }),
            "{label}"
        );
    }
}
