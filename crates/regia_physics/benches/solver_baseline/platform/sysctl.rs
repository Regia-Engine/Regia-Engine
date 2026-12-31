// SPDX-License-Identifier: MPL-2.0
//! FreeBSD and macOS host facts from bounded sysctl commands.

use super::super::{HOST_PROBE_TIMEOUT, command_output, parse_load1};
use super::HostFacts;

/// The sysctl that holds the processor name on FreeBSD.
pub(super) const FREEBSD_CPU: &str = "hw.model";
/// The sysctl that holds the processor name on macOS, whose `hw.model` is the computer's model.
pub(super) const MACOS_CPU: &str = "machdep.cpu.brand_string";

/// Fills the facts still missing: the processor name from `cpu_key`, the load from `vm.loadavg`.
pub(super) fn probe(facts: &mut HostFacts, cpu_key: &str) {
    facts.cpu = facts.cpu.take().or_else(|| {
        command_output("sysctl", &["-n", cpu_key], HOST_PROBE_TIMEOUT)
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
    });
    facts.load1 = facts.load1.or_else(|| {
        command_output("sysctl", &["-n", "vm.loadavg"], HOST_PROBE_TIMEOUT)
            .as_deref()
            .and_then(parse_load1)
    });
}
