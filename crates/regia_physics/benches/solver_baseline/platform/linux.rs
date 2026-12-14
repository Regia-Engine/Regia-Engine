// SPDX-License-Identifier: MPL-2.0
//! Linux and Android host facts from procfs.

use super::super::{parse_cpuinfo_model, parse_load1};
use super::HostFacts;

pub(super) fn probe() -> HostFacts {
    HostFacts {
        cpu: std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .as_deref()
            .and_then(parse_cpuinfo_model),
        load1: std::fs::read_to_string("/proc/loadavg")
            .ok()
            .as_deref()
            .and_then(parse_load1),
        busy_pct: None,
    }
}
