// SPDX-License-Identifier: MPL-2.0
//! `web_lockstep_hash_corpus` (spec 141 § 9, plan W10, ADR-11354): the browser lockstep arithmetic
//! corpus. 10,000 fixed ticks from the checked-in seed and edge table, a hash per component per tick,
//! and the first divergent tick and component when two targets part.
//!
//! These tests cover the native half and the trace format. The browser and second-architecture rows
//! come from the `web_lockstep_matrix` example (a native Rust driver that serves the wasm corpus to a
//! real browser and collects its trace); `cross_target_traces_match_the_native_run` compares those
//! traces when a runner supplies them, and fails on a missing required row.

use regia_detsim::golden::DetScenario;
use regia_detsim::web_lockstep::{
    COMPONENT_COUNT, COMPONENT_NAMES, CORPUS_DIGEST, CORPUS_TICKS, CorpusTrace, LockstepCorpus, Plant,
    REQUIRED_TARGETS, TraceError, first_divergence, record_corpus, record_corpus_with,
};

/// The corpus is 10,000 ticks, and two native runs give the same hash for every component of every tick.
#[test]
fn web_lockstep_hash_corpus_is_reproducible_for_10000_ticks() {
    assert_eq!(CORPUS_TICKS, 10_000);
    let a = record_corpus("native-test-a", CORPUS_TICKS);
    let b = record_corpus("native-test-b", CORPUS_TICKS);
    assert_eq!(a.ticks.len(), 10_000);
    assert_eq!(
        a.ticks, b.ticks,
        "a native rerun must reproduce every per-tick component hash"
    );
    assert_eq!(a.digest(), b.digest());
    assert_eq!(
        a.digest(),
        CORPUS_DIGEST,
        "corpus digest moved; bump CORPUS_VERSION, update CORPUS_DIGEST, and re-record every proof row"
    );
    assert_eq!(first_divergence(&a, &b).expect("same shape"), None);
    // Every component moves: a component whose hash never changes proves nothing.
    for (c, name) in COMPONENT_NAMES.iter().enumerate() {
        let distinct = a.ticks.windows(2).filter(|w| w[0][c] != w[1][c]).count();
        assert!(distinct > 0, "component {name} never changed over the corpus");
    }
}

/// The corpus reaches every float edge class the profile names: subnormal results, negative zeros,
/// NaNs and infinities at the validation boundary, fused against unfused differences, and resyncs.
#[test]
fn web_lockstep_hash_corpus_covers_float_edges() {
    let trace = record_corpus("native-coverage", CORPUS_TICKS);
    let c = trace.coverage;
    assert!(c.subnormal_results > 0, "{c:?}");
    assert!(c.negative_zero_results > 0, "{c:?}");
    assert!(c.nan_results > 0, "{c:?}");
    assert!(c.infinity_results > 0, "{c:?}");
    assert!(c.boundary_rejections > 0, "{c:?}");
    assert!(c.fused_differs > 0, "{c:?}");
    assert!(c.resyncs >= 3, "{c:?}");
    // A subnormal must survive: the run is on the IEEE default environment and so is wasm.
    assert!(c.subnormal_survivals > 0, "{c:?}");
}

/// A planted single-bit change in one component at tick 6,000 is reported at that tick and names that
/// component first, with the hashes of both sides.
#[test]
fn web_lockstep_hash_corpus_reports_first_divergent_component() {
    let reference = record_corpus("native-reference", CORPUS_TICKS);
    for (component, name) in COMPONENT_NAMES.iter().enumerate() {
        let mut planted = LockstepCorpus::new().with_plant(Plant {
            tick: 6_000,
            component,
            bit: 3,
        });
        let candidate = record_corpus_with(&mut planted, "planted", CORPUS_TICKS);
        let d = first_divergence(&reference, &candidate)
            .expect("same shape")
            .unwrap_or_else(|| panic!("a plant in {name} must diverge"));
        assert_eq!(d.tick, 6_000, "{name}: {d}");
        assert_eq!(d.component, *name, "{d}");
        assert_ne!(d.reference, d.candidate);
        assert!(d.to_string().contains(name), "{d}");
    }
}

/// Replay and resync: a corpus restored from its tick-5,000 snapshot reproduces every later
/// component hash of the uninterrupted run; a damaged snapshot is refused.
#[test]
fn web_lockstep_corpus_replays_from_a_mid_run_snapshot() {
    let full = record_corpus("native-full", CORPUS_TICKS);
    let mut corpus = LockstepCorpus::new();
    let run = corpus.default_run();
    corpus.reset(&run);
    for tick in 0..5_000 {
        corpus.step(tick);
    }
    let snapshot = corpus.snapshot();
    let mut resumed = LockstepCorpus::restore(&snapshot).expect("own snapshot restores");
    assert_eq!(resumed.component_hashes(), full.ticks[4_999]);
    for tick in 5_000..CORPUS_TICKS {
        resumed.step(tick);
        assert_eq!(
            resumed.component_hashes(),
            full.ticks[tick as usize],
            "replay diverged at tick {tick}"
        );
    }
    assert!(
        LockstepCorpus::restore(&snapshot[1..]).is_none(),
        "a short snapshot must be refused"
    );
}

/// The trace text round-trips exactly; malformed and mismatched traces are errors, not silent passes.
#[test]
fn web_lockstep_trace_round_trips_and_rejects_malformed() {
    let trace = record_corpus("native-x86_64", 300);
    let text = trace.to_text();
    let back = CorpusTrace::parse(&text).expect("own output parses");
    assert_eq!(back, trace);
    assert_eq!(back.digest(), trace.digest());

    assert!(matches!(CorpusTrace::parse(""), Err(TraceError::Format(_))));
    let truncated: String = text.lines().take(12).map(|l| format!("{l}\n")).collect();
    assert!(
        CorpusTrace::parse(&truncated).is_err(),
        "a short trace must not parse"
    );
    let bad_hex = text.replacen("\nt 5 ", "\nt 5 zz", 1);
    assert!(CorpusTrace::parse(&bad_hex).is_err());
    let wrong_digest = text.replacen("digest=", "digest=0", 1);
    assert!(
        CorpusTrace::parse(&wrong_digest).is_err(),
        "a digest that does not match the rows is an error"
    );

    let longer = record_corpus("native-x86_64", 301);
    assert!(matches!(
        first_divergence(&trace, &longer),
        Err(TraceError::Shape(_))
    ));
    let mut other_profile = trace.clone();
    other_profile.arithmetic_hash ^= 1;
    assert!(matches!(
        first_divergence(&trace, &other_profile),
        Err(TraceError::Shape(_))
    ));
}

/// The scenario plugs into the golden harness too (`hash_state` feeds every component).
#[test]
fn web_lockstep_corpus_is_a_det_scenario() {
    let corpus = LockstepCorpus::new();
    assert_eq!(corpus.name(), "web_lockstep_corpus");
    assert_eq!(corpus.default_run().ticks, CORPUS_TICKS);
    assert_eq!(COMPONENT_NAMES.len(), COMPONENT_COUNT);
}

/// The browser and second-architecture rows. A runner (the `web_lockstep_matrix` example) writes one
/// `<label>.trace` per target into `REGIA_WEB_LOCKSTEP_TRACES`; each must equal this native run at
/// every tick. `REGIA_WEB_LOCKSTEP_REQUIRE=all` makes every row of [`REQUIRED_TARGETS`] mandatory, or
/// a comma list names the rows this host must supply. Ignored by default: it needs browser output.
#[test]
#[ignore = "needs browser traces from the web_lockstep_matrix example (REGIA_WEB_LOCKSTEP_TRACES)"]
#[expect(
    clippy::disallowed_methods,
    reason = "the runner names its trace directory; the environment is a test input, never a tick input (ADR-11354)"
)]
fn cross_target_traces_match_the_native_run() {
    let Some(dir) = std::env::var_os("REGIA_WEB_LOCKSTEP_TRACES") else {
        panic!("REGIA_WEB_LOCKSTEP_TRACES is not set: a cross-target run needs browser traces");
    };
    let dir = std::path::PathBuf::from(dir);
    let required: Vec<String> = match std::env::var("REGIA_WEB_LOCKSTEP_REQUIRE").ok().as_deref() {
        None | Some("") => Vec::new(),
        Some("all") => REQUIRED_TARGETS.iter().map(|s| (*s).to_owned()).collect(),
        Some(list) => list.split(',').map(|s| s.trim().to_owned()).collect(),
    };
    let reference = record_corpus("native-test", CORPUS_TICKS);
    let mut seen = Vec::new();
    let mut failures = Vec::new();
    let entries = std::fs::read_dir(&dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
    for entry in entries {
        let path = entry.expect("dir entry").path();
        if path.extension().and_then(|e| e.to_str()) != Some("trace") {
            continue;
        }
        let label = path.file_stem().and_then(|s| s.to_str()).unwrap_or("").to_owned();
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
        match CorpusTrace::parse(&text) {
            Err(e) => failures.push(format!("{label}: unreadable trace: {e}")),
            Ok(trace) => {
                if trace.target != label {
                    failures.push(format!(
                        "{label}: trace target is {:?}, expected {label:?}",
                        trace.target
                    ));
                } else {
                    match first_divergence(&reference, &trace) {
                        Err(e) => failures.push(format!("{label}: {e}")),
                        Ok(Some(d)) => failures.push(format!("{label}: {d}")),
                        Ok(None) => {}
                    }
                    seen.push(trace.target);
                }
            }
        }
    }
    for row in &required {
        if !seen.contains(row) {
            failures.push(format!("{row}: required row missing from {}", dir.display()));
        }
    }
    assert!(!seen.is_empty(), "no .trace files in {}", dir.display());
    assert!(
        failures.is_empty(),
        "cross-target lockstep corpus failures:\n{}",
        failures.join("\n")
    );
}

/// Editing `target=` or `coverage=` in a trace file must invalidate its
/// digest so a single-row capture cannot be silently relabelled on disk.
#[test]
fn web_lockstep_trace_digest_covers_target_and_coverage() {
    let trace = record_corpus("chrome-single", 30);
    let text = trace.to_text();
    assert_eq!(CorpusTrace::parse(&text).expect("original parses"), trace);

    let retargeted = text.replacen("target=chrome-single", "target=chrome-threaded", 1);
    assert_ne!(retargeted, text);
    assert!(
        CorpusTrace::parse(&retargeted).is_err(),
        "editing target= in a trace file must fail the digest check"
    );

    let cov_line = text
        .lines()
        .find(|l| l.starts_with("coverage="))
        .expect("coverage line")
        .to_owned();
    let tampered_cov = text.replacen(&cov_line, "coverage=0,0,0,0,0,0,0,0", 1);
    assert_ne!(tampered_cov, text);
    assert!(
        CorpusTrace::parse(&tampered_cov).is_err(),
        "editing coverage= in a trace file must fail the digest check"
    );
}

/// The ignored cross-target test must check `trace.target` against the file's
/// required row label rather than trusting the filename stem alone.
#[test]
#[expect(
    clippy::disallowed_methods,
    reason = "spawns this test binary in a subprocess with isolated env vars to test the ignored cross-target runner"
)]
fn web_lockstep_cross_target_rejects_mismatched_file_target() {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "regia-web-lockstep-target-mismatch-{}-{n}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");

    // Write a trace whose internal target= is chrome-single under the filename chrome-threaded.trace.
    let single = record_corpus("chrome-single", CORPUS_TICKS);
    std::fs::write(dir.join("chrome-threaded.trace"), single.to_text()).expect("write trace");

    let exe = std::env::current_exe().expect("current test exe");
    let output = std::process::Command::new(&exe)
        .args(["--ignored", "--exact", "cross_target_traces_match_the_native_run"])
        .env("REGIA_WEB_LOCKSTEP_TRACES", &dir)
        .env("REGIA_WEB_LOCKSTEP_REQUIRE", "chrome-threaded")
        .output()
        .expect("run cross_target_traces_match_the_native_run");

    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        !output.status.success(),
        "cross_target_traces_match_the_native_run must reject chrome-threaded.trace when trace.target is chrome-single\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
