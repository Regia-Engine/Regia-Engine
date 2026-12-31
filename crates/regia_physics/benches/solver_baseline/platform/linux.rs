// SPDX-License-Identifier: MPL-2.0
//! Linux and Android host facts from procfs.

use super::super::{parse_cpuinfo_model, parse_load1};
use super::HostFacts;

pub(super) fn probe() -> HostFacts {
    HostFacts {
        cpu: regia_test_utils::regia::platform::procfs::cpu_info()
            .ok()
            .as_deref()
            .and_then(parse_cpuinfo_model),
        load1: regia_test_utils::regia::platform::procfs::load_average()
            .ok()
            .as_deref()
            .and_then(parse_load1),
        busy_pct: None,
    }
}
