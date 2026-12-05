// SPDX-License-Identifier: MPL-2.0
//! Rule 8: the iOS device agent workflow needs a feature-level coverage-map entry.

#[test]
fn ios_device_agent_workflow_is_in_the_coverage_map() {
    let coverage = include_str!("../../../book/COVERAGE.md");
    assert!(
        coverage
            .lines()
            .any(|line| line.starts_with('|') && line.contains("](agents/ios-device.md")),
        "Rule 8 requires a feature coverage row for the iOS LAN dev listener and its guide; \
         the absence of a new RPC method only means no method-table row is needed"
    );
}
