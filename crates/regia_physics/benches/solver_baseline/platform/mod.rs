// SPDX-License-Identifier: MPL-2.0
//! Process containment for host-fact commands.

use regia_test_utils::regia::platform::child_bind::ChildGroup;
use std::process::{Child, Command};

use super::HostLoad;

mod linux;
mod sysctl;

#[cfg(unix)]
mod unix;
#[cfg(not(any(unix, windows)))]
mod unsupported;
mod windows;
#[cfg(unix)]
use unix as imp;
#[cfg(not(any(unix, windows)))]
use unsupported as imp;
#[cfg(windows)]
use windows as imp;

/// A command's Unix process group or Windows job, separate from the benchmark's processes.
pub(super) struct ProbeGroup(ChildGroup);

impl ProbeGroup {
    pub(super) fn new() -> Option<Self> {
        imp::new().map(Self)
    }

    pub(super) fn spawn(&self, command: &mut Command) -> std::io::Result<Child> {
        imp::configure(command);
        let spawned = self.0.spawn(command)?;
        let mut child = spawned.child;
        if let Some(error) = spawned.outside {
            self.stop(&mut child);
            return Err(error);
        }
        Ok(child)
    }

    pub(super) fn stop(&self, child: &mut Child) {
        imp::stop_group(child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// Optional source readings before the common unknown-name fallback.
struct HostFacts {
    cpu: Option<String>,
    load1: Option<f64>,
    busy_pct: Option<f64>,
}

/// Samples host sources while keeping every command and parser type-checked on every target.
pub(super) fn host_load() -> HostLoad {
    let logical_cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let mut facts = linux::probe();
    if cfg!(target_os = "freebsd") {
        sysctl::probe(&mut facts, sysctl::FREEBSD_CPU);
    }
    if cfg!(target_os = "macos") {
        sysctl::probe(&mut facts, sysctl::MACOS_CPU);
    }
    if cfg!(windows) {
        windows::probe(&mut facts);
    }
    HostLoad {
        cpu: facts.cpu.unwrap_or_else(|| "unknown".to_owned()),
        logical_cpus,
        load1: facts.load1,
        busy_pct: facts.busy_pct,
    }
}
