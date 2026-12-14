// SPDX-License-Identifier: MPL-2.0
//! Targets without process groups cannot run a contained host probe.

use regia_test_utils::regia::platform::child_bind::ChildGroup;
use std::process::{Child, Command};

pub(super) fn new() -> Option<ChildGroup> {
    None
}

pub(super) fn configure(_command: &mut Command) {}

pub(super) fn stop_group(_child: &Child) {}
