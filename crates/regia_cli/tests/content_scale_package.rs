// SPDX-License-Identifier: MPL-2.0
//! CT-32 acceptance for the package-stream workload (ADR-8684): the hygiene scan streams a
//! synthetic package through one bounded window, finds the planted term at the very end, and a
//! stream over a configured limit is never a complete row.

use regia_asset_pipeline::content_scale::{HostInfo, RowStatus, ScaleLimits, ScaleReport, Workload};
use regia_cli::package_hygiene::Policy;
use regia_cli::package_hygiene::scale::{StreamFill, run_package_stream};
use regia_test_utils::unique_temp_dir;

fn policy() -> Policy {
    Policy {
        forbidden_strings: vec!["scale-proof-planted-term".into()],
        // The default name, secret and e-mail rules include unbounded patterns: a file larger than
        // max_memory_bytes is refused with unbounded_regex (see the next test). These are the
        // bounded-width rules that stream.
        scan_names: false,
        scan_secrets: false,
        scan_emails: false,
        scan_window_bytes: 64 * 1024,
        max_memory_bytes: 1 << 20,
        ..Policy::default()
    }
}

/// 8 MiB through a 64 KiB window: every byte is scanned once, the charged memory stays under the
/// policy's memory cap whatever the stream length, and the term that closes the stream is found.
#[test]
fn package_stream_scans_every_byte_in_bounded_memory() {
    let dir = unique_temp_dir("scale-package");
    let size = 8 << 20;
    let row = run_package_stream(size, &policy(), &dir, StreamFill::Pattern);
    assert_eq!(row.status, RowStatus::Complete, "{} {:?}", row.detail, row.code);
    assert_eq!(row.workload, Workload::PackageStream);
    assert_eq!(row.counters.read_bytes, size);
    assert_eq!(row.counters.reads, 1);
    assert_eq!(
        row.counters.findings, 1,
        "the planted term at the end of the stream"
    );
    assert!(
        row.counters.peak_charged_bytes <= 1 << 20,
        "{}",
        row.counters.peak_charged_bytes
    );
    let double = run_package_stream(2 * size, &policy(), &dir, StreamFill::Pattern);
    assert_eq!(double.status, RowStatus::Complete);
    assert_eq!(
        double.counters.peak_charged_bytes, row.counters.peak_charged_bytes,
        "the window, not the stream, sets the charged memory"
    );
    assert!(double.counters.work <= 2 * row.counters.work + 1);
    let sparse = run_package_stream(size, &policy(), &dir, StreamFill::Sparse);
    assert_eq!(sparse.status, RowStatus::Complete);
    assert_eq!(sparse.counters.read_bytes, size);
    assert_eq!(sparse.counters.findings, 0);
    assert!(
        std::fs::read_dir(&dir).expect("dir").next().is_none(),
        "the stream file is removed"
    );
    std::fs::remove_dir_all(dir).expect("cleanup");
}

/// A stream over the policy's total-bytes cap fails with the scan's limit code; a configured
/// scale limit under the stream size makes a complete scan incomplete.
#[test]
fn package_stream_over_a_limit_is_never_complete() {
    let dir = unique_temp_dir("scale-package-limit");
    let size = 1 << 20;
    let capped = Policy {
        max_total_bytes: size - 1,
        ..policy()
    };
    let row = run_package_stream(size, &capped, &dir, StreamFill::Pattern);
    assert_eq!(row.status, RowStatus::Failed);
    assert_eq!(row.code.as_deref(), Some("package_hygiene_limit"));
    // The default rule set cannot stream: a stream over its memory cap is refused, never a
    // silently partial scan.
    let defaults = Policy::default();
    let over_cap = defaults.max_memory_bytes + (1 << 20);
    let refused = run_package_stream(over_cap, &defaults, &dir, StreamFill::Pattern);
    assert_eq!(refused.status, RowStatus::Failed);
    assert_eq!(refused.code.as_deref(), Some("package_hygiene_limit"));
    let mut ok = run_package_stream(size, &policy(), &dir, StreamFill::Pattern);
    assert!(!ok.apply_limits(&ScaleLimits {
        max_elements: Some(size - 1),
        ..Default::default()
    }));
    assert_eq!(ok.status, RowStatus::Incomplete);
    let report = ScaleReport::new(HostInfo::current("dev"), vec![ok]);
    assert!(!report.all_complete());
    report.verify().expect("identity");
    std::fs::remove_dir_all(dir).expect("cleanup");
}
