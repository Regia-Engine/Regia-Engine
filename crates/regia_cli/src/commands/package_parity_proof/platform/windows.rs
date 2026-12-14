// SPDX-License-Identifier: MPL-2.0
//! Windows capture process cleanup.
use std::os::windows::process::CommandExt;
use std::process::{Child, Command};
pub(crate) fn shell(command: &str) -> Command {
    let mut cmd = Command::new("cmd");
    // `Command::arg` escapes inner quotes as `\"`, which cmd.exe does not parse. With
    // `/S /C "<command>"` cmd.exe removes only the outer pair and runs the rest as written.
    cmd.raw_arg(format!("/S /C \"{command}\""));
    cmd
}
pub(crate) fn isolate(_command: &mut Command) {}
pub(crate) fn kill_tree(child: &mut Child) {
    let tool = std::env::var_os("SystemRoot")
        .map(|root| std::path::PathBuf::from(root).join("System32/taskkill.exe"))
        .unwrap_or_else(|| "taskkill".into());
    let _ = Command::new(tool)
        .args(["/F", "/T", "/PID", &child.id().to_string()])
        .status();
    let _ = child.kill();
}
