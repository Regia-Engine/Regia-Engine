// SPDX-License-Identifier: MPL-2.0
//! Portable fallback for targets without desktop process groups.
use std::process::{Child, Command};
pub(crate) fn shell(command: &str) -> Command {
    Command::new(command)
}
pub(crate) fn isolate(_command: &mut Command) {}
pub(crate) fn kill_tree(child: &mut Child) {
    let _ = child.kill();
}
