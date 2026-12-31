// SPDX-License-Identifier: MPL-2.0
//! Unix capture process groups.
use std::{
    os::unix::process::CommandExt,
    process::{Child, Command},
};
pub(crate) fn shell(command: &str) -> Command {
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", &format!("exec {command}")]);
    cmd
}
pub(crate) fn isolate(command: &mut Command) {
    command.process_group(0);
}
pub(crate) fn kill_tree(child: &mut Child) {
    // Only the group created for this child, never a process-name pattern.
    // Use sh's builtin, as the existing package harness does: minimal hosts may
    // have no standalone kill executable. The PID is a positional argument.
    let _ = Command::new("/bin/sh")
        .args([
            "-c",
            r#"kill -s KILL -- "-$1" 2>/dev/null || kill -s KILL "-$1""#,
            "regia-parity-cleanup",
            &child.id().to_string(),
        ])
        .status();
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::process::Stdio;
    #[test]
    fn cleanup_signals_only_the_isolated_child_group() {
        let mut command = Command::new("sh");
        command
            .args(["-c", "printf 'ready\\n'; read line"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped());
        isolate(&mut command);
        let mut child = command.spawn().expect("child");
        let stdout = child.stdout.take().expect("stdout");
        let mut ready = String::new();
        std::io::BufReader::new(stdout)
            .read_line(&mut ready)
            .expect("readiness");
        assert_eq!(ready, "ready\n");
        kill_tree(&mut child);
        assert!(!child.wait().expect("reaped").success());
    }
}
