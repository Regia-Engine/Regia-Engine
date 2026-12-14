// SPDX-License-Identifier: MPL-2.0
//! Windows jobs keep a probe's descendants inside its cleanup boundary.

#[cfg(windows)]
use regia_test_utils::regia::platform::child_bind::ChildGroup;
#[cfg(windows)]
use std::process::{Child, Command};

use super::super::{HOST_PROBE_TIMEOUT, command_output, parse_windows_probe};
use super::HostFacts;

#[cfg(windows)]
pub(super) fn new() -> Option<ChildGroup> {
    let group = ChildGroup::new();
    group.os_bound().then_some(group)
}

#[cfg(windows)]
pub(super) fn configure(_command: &mut Command) {}

#[cfg(windows)]
pub(super) fn stop_group(_child: &Child) {}

pub(super) fn probe(facts: &mut HostFacts) {
    let probe = command_output(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$p = Get-CimInstance Win32_Processor; \"$($p[0].Name)|$(($p | Measure-Object LoadPercentage -Average).Average)\"",
        ],
        HOST_PROBE_TIMEOUT,
    );
    let (name, busy) = probe.as_deref().map_or((None, None), parse_windows_probe);
    facts.cpu = facts
        .cpu
        .take()
        .or(name)
        .or_else(|| std::env::var("PROCESSOR_IDENTIFIER").ok());
    facts.busy_pct = busy;
}
