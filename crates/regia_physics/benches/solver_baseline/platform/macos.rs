// SPDX-License-Identifier: MPL-2.0
//! macOS host facts from bounded sysctl commands.

use super::super::{HOST_PROBE_TIMEOUT, command_output, parse_load1};
use super::HostFacts;

pub(super) fn probe(facts: &mut HostFacts) {
    facts.cpu = facts.cpu.take().or_else(|| {
        command_output("sysctl", &["-n", "machdep.cpu.brand_string"], HOST_PROBE_TIMEOUT)
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
    });
    facts.load1 = facts.load1.or_else(|| {
        command_output("sysctl", &["-n", "vm.loadavg"], HOST_PROBE_TIMEOUT)
            .as_deref()
            .and_then(parse_load1)
    });
}
