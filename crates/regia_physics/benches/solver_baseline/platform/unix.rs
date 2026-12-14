// SPDX-License-Identifier: MPL-2.0
//! Unix process groups for Linux, Android and macOS host probes.

use regia_test_utils::regia::platform::child_bind::{ChildGroup, kill_process_group};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command};

pub(super) fn new() -> Option<ChildGroup> {
    Some(ChildGroup::new())
}

pub(super) fn configure(command: &mut Command) {
    command.process_group(0);
}

pub(super) fn stop_group(child: &Child) {
    // The caller has not reaped the leader, so the group id cannot have been reused.
    let _ = kill_process_group(child.id());
}
