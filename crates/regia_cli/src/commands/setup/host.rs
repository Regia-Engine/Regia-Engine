// SPDX-License-Identifier: MPL-2.0
//! What `regia setup` may ask of the machine (spec 125 § 6.3): the [`Host`] trait, its one
//! spawner with the elevation deny list, and the real system.
//!
//! Files are read and written on the real file system (the tests root everything in a temporary
//! fake home); the host abstracts what a test cannot fake with files: the OS, the environment,
//! child processes, free space and the GPU adapters.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regia_render::gpu_select::HostAdapters;

use super::SetupError;

/// Why a child process runs: a probe that changes nothing, or a step's action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// A read-only probe (`pkg-config --exists`, `rustup --version`).
    Check,
    /// A step's action (`rustup toolchain install`, `cargo build`).
    Action,
}

/// One child process to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    /// The program (a name on `PATH` or an absolute path).
    pub program: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// The working directory (`None`: inherited).
    pub cwd: Option<PathBuf>,
    /// Extra environment variables.
    pub env: Vec<(String, String)>,
    /// Probe or action.
    pub purpose: Purpose,
    /// Start it and return at once (the game `verify` runs while it calls the agent protocol). It
    /// runs in its own process group (Unix) or job object (Windows), so
    /// [`Host::wait_background`] stops everything it started (`regia run`, cargo, the game, an X
    /// server), not only the process itself.
    pub background: bool,
    /// An action whose standard output the step reads (an agent call): captured into
    /// [`ExecOutput::stdout`] instead of shown. A probe's output is always captured; an action's is
    /// shown unless this is set.
    pub capture: bool,
    /// A background child's standard output and error are appended to this file (else dropped).
    pub log: Option<PathBuf>,
}

impl CommandSpec {
    /// A probe.
    pub fn check(program: impl Into<String>, args: &[&str]) -> Self {
        Self {
            program: program.into(),
            args: args.iter().map(|a| (*a).to_string()).collect(),
            cwd: None,
            env: Vec::new(),
            purpose: Purpose::Check,
            background: false,
            capture: false,
            log: None,
        }
    }

    /// An action. Every action gets `RUSTUP_AUTO_INSTALL=0` (spec 125 § 6.1): a `cargo` or `rustc`
    /// call inside the engine folder must never install a toolchain or targets on its own.
    pub fn action(program: impl Into<String>, args: &[String]) -> Self {
        Self {
            program: program.into(),
            args: args.to_vec(),
            cwd: None,
            env: vec![("RUSTUP_AUTO_INSTALL".into(), "0".into())],
            purpose: Purpose::Action,
            background: false,
            capture: false,
            log: None,
        }
    }

    /// With its standard output captured ([`CommandSpec::capture`]).
    #[must_use]
    pub fn captured(mut self) -> Self {
        self.capture = true;
        self
    }

    /// In `dir`.
    #[must_use]
    pub fn in_dir(mut self, dir: &Path) -> Self {
        self.cwd = Some(dir.to_path_buf());
        self
    }

    /// With `key=value` in the environment.
    #[must_use]
    pub fn with_env(mut self, key: &str, value: &str) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    /// The command line as the user would type it.
    pub fn line(&self) -> String {
        let mut line = quote(&self.program);
        for a in &self.args {
            line.push(' ');
            line.push_str(&quote(a));
        }
        line
    }
}

fn quote(text: &str) -> String {
    if text.is_empty() || text.contains(char::is_whitespace) {
        format!("\"{text}\"")
    } else {
        text.to_string()
    }
}

/// How a child process ended.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExecOutput {
    /// Exited with status 0 (a background start: started).
    pub success: bool,
    /// Its standard output.
    pub stdout: String,
    /// Its standard error.
    pub stderr: String,
}

/// What the setup steps may ask of the machine. The real implementation is [`System`]; the tests
/// use a fake that records every spawn.
pub trait Host {
    /// `linux`, `windows` or `macos` (`std::env::consts::OS`).
    fn os(&self) -> &str;
    /// `x86_64`, `aarch64` (`std::env::consts::ARCH`).
    fn arch(&self) -> &str;
    /// An environment variable (empty counts as unset).
    fn env(&self, key: &str) -> Option<String>;
    /// `/etc/os-release` (Linux), when readable.
    fn os_release(&self) -> Option<String>;
    /// Free bytes on the volume holding `path` (or its nearest existing ancestor).
    fn free_bytes(&self, path: &Path) -> Option<u64>;
    /// The GPU adapters (doctor's `host` section).
    fn adapters(&self) -> HostAdapters;
    /// The absolute path of the running `regia`.
    fn regia_exe(&self) -> PathBuf;
    /// The folder `regia setup` keeps `setup-state.json` in (the editor's config folder).
    ///
    /// # Errors
    ///
    /// `config_dir_unresolved` or `config_dir_remote`: there is none, and no other folder takes its place.
    fn config_dir(&self) -> Result<PathBuf, SetupError>;
    /// Starts a child process. Only [`Host::spawn`] calls this.
    ///
    /// # Errors
    ///
    /// The program could not be started.
    fn exec(&self, cmd: &CommandSpec) -> std::io::Result<ExecOutput>;
    /// Waits for every background child started so far, up to `timeout_s` seconds each, then stops
    /// what is left with everything it started: on Unix its process group gets `SIGTERM`, a short
    /// grace, then `SIGKILL`; on Windows its job object is closed. Nothing a background child
    /// started outlives this call (a process that left the group on purpose, such as a daemon
    /// calling `setsid`, aside).
    fn wait_background(&self, timeout_s: u64);
    /// Whether a background child started so far is still running (`false` when none was started
    /// or every one has exited). The default, for a host that starts no background child, is
    /// `false`.
    fn background_running(&self) -> bool {
        false
    }
    /// Whether the user interrupted `regia setup` (Ctrl-C, `SIGTERM`, `SIGHUP`) since a background
    /// child was started. The first such signal only sets this, so the step can stop its
    /// background children; a second one ends `regia setup` at once. The default is `false`.
    fn interrupted(&self) -> bool {
        false
    }
    /// Waits `seconds` between retries (the fake returns at once). Returns early when
    /// [`Host::interrupted`].
    fn pause(&self, seconds: u64);

    /// The one function that starts child processes for `regia setup`. It refuses every elevation
    /// tool of [`refusal`] with `setup_admin_refused` before anything starts, as a defense in depth
    /// behind the steps' admin flags.
    ///
    /// # Errors
    ///
    /// `setup_admin_refused`, or the program could not be started.
    fn spawn(&self, cmd: &CommandSpec) -> Result<ExecOutput, SetupError> {
        if let Some(why) = refusal(&cmd.program, &cmd.args) {
            return Err(SetupError::new(
                "setup_admin_refused",
                format!("refused to start `{}`: {why}", cmd.line()),
                "regia setup never runs administrator commands: run the step's `user_command` yourself",
            ));
        }
        self.exec(cmd).map_err(|err| {
            SetupError::new(
                "setup_spawn_failed",
                format!("cannot start `{}`: {err}", cmd.line()),
                "check that the program is installed and on PATH",
            )
        })
    }

    /// The trimmed stdout of a probe that exited 0.
    fn probe(&self, program: &str, args: &[&str]) -> Option<String> {
        self.spawn(&CommandSpec::check(program, args))
            .ok()
            .filter(|out| out.success)
            .map(|out| out.stdout.trim().to_string())
    }
}

/// The base name of `program`, lowercase, without a Windows executable extension: `/usr/bin/sudo`,
/// `SUDO.EXE` and `C:\Windows\System32\sudo.exe` all give `sudo`.
#[must_use]
pub fn base_name(program: &str) -> String {
    let last = program
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(program)
        .to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com"] {
        if let Some(stem) = last.strip_suffix(ext) {
            return stem.to_string();
        }
    }
    last
}

/// Programs refused whatever their arguments.
pub const DENIED_PROGRAMS: &[&str] = &[
    "sudo",
    "su",
    "doas",
    "pkexec",
    "run0",
    "runas",
    "gsudo",
    "winget",
    "msiexec",
    "vs_installer",
    "vs_buildtools",
    "vs_community",
    "vs_professional",
    "vs_enterprise",
    "setup_vs",
    "xdotool",
    "ydotool",
];

/// Why `program args` is refused, or `None` when it may run (spec 125 § 6.3's deny list: by base
/// name and argument pattern, so an absolute path does not get past it).
#[must_use]
pub fn refusal(program: &str, args: &[String]) -> Option<String> {
    let base = base_name(program);
    if DENIED_PROGRAMS.contains(&base.as_str()) || base.starts_with("vs_") {
        return Some(format!(
            "`{base}` raises privileges, installs system software or drives the GUI"
        ));
    }
    let joined = args.join(" ").to_ascii_lowercase();
    match base.as_str() {
        "osascript" if joined.contains("administrator privileges") => {
            Some("`osascript ... with administrator privileges` asks for an administrator password".into())
        }
        "powershell" | "pwsh" if joined.contains("-verb runas") || joined.contains("start-process") => {
            Some("PowerShell `Start-Process` / `-Verb RunAs` starts an elevated process".into())
        }
        "cmd" if joined.contains("runas") => Some("`runas` starts a process as another user".into()),
        // A shell that runs one of the refused programs.
        "sh" | "bash" | "zsh" | "fish" | "dash" | "cmd" | "powershell" | "pwsh" | "env" => {
            let words: Vec<String> = args
                .iter()
                .flat_map(|a| a.split(|c: char| c.is_whitespace() || c == ';' || c == '&' || c == '|'))
                .filter(|w| !w.is_empty())
                .map(str::to_string)
                .collect();
            words.iter().enumerate().find_map(|(i, w)| {
                let inner = base_name(w);
                (DENIED_PROGRAMS.contains(&inner.as_str()) || inner.starts_with("vs_"))
                    .then(|| format!("`{base}` would run `{inner}`"))
                    .or_else(|| {
                        (base == "env" && i == 0)
                            .then(|| refusal(w, &words[1..]))
                            .flatten()
                    })
            })
        }
        _ => None,
    }
}

/// A background child and what stops its process tree.
struct Background {
    child: std::process::Child,
    /// Windows: the job object the child and everything it starts run in (closing it, when this
    /// value drops, ends them); elsewhere it holds nothing and the child's process group is
    /// signalled instead. Only held, never read.
    _group: regia::platform::child_bind::ChildGroup,
}

/// Ticks of [`TICK`] a stopped background tree gets between `SIGTERM` and `SIGKILL` (5 s): `regia
/// run` passes the signal on, the game saves nothing here, `Xvfb` removes its lock file.
#[cfg(unix)]
const STOP_GRACE_TICKS: u32 = 50;
/// One poll of a background child.
const TICK: std::time::Duration = std::time::Duration::from_millis(100);

/// The real machine.
#[derive(Default)]
pub struct System {
    background: std::sync::Mutex<Vec<Background>>,
    /// Raised by the first `SIGINT` / `SIGTERM` / `SIGHUP` once a background child was started.
    interrupt: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The signal handlers are installed (once, before the first background child starts).
    signals: std::sync::OnceLock<()>,
    /// Install them at all ([`System::with_interrupt_handlers`]).
    handle_interrupts: bool,
}

impl System {
    /// The machine this process runs on, without interrupt handlers ([`Host::interrupted`] stays
    /// `false`; a signal keeps its default action).
    pub fn new() -> Self {
        Self::default()
    }

    /// The machine as `regia setup` uses it: before the first background child starts, the
    /// interrupt handlers of `install_interrupt_handlers` are installed.
    pub fn with_interrupt_handlers() -> Self {
        Self {
            background: std::sync::Mutex::default(),
            interrupt: std::sync::Arc::default(),
            signals: std::sync::OnceLock::new(),
            handle_interrupts: true,
        }
    }

    /// Installs the interrupt handlers (Unix): the first `SIGINT`, `SIGTERM` or `SIGHUP` raises
    /// [`Host::interrupted`] so the step stops its background children (they run in their own
    /// process group, so the terminal's Ctrl-C does not reach them); a second one ends this process
    /// with exit code 130. Installed only when a background child starts, so the other steps keep
    /// the default (Ctrl-C ends `regia setup` and its foreground child at once).
    fn install_interrupt_handlers(&self) {
        self.signals.get_or_init(|| {
            #[cfg(unix)]
            for signal in [
                signal_hook::consts::SIGINT,
                signal_hook::consts::SIGTERM,
                signal_hook::consts::SIGHUP,
            ] {
                // Registration order matters: the shutdown checks the flag before the second
                // action raises it, so only a signal that finds it raised ends the process.
                let _ = signal_hook::flag::register_conditional_shutdown(
                    signal,
                    130,
                    std::sync::Arc::clone(&self.interrupt),
                );
                let _ = signal_hook::flag::register(signal, std::sync::Arc::clone(&self.interrupt));
            }
        });
    }

    fn spawn_background(&self, cmd: &CommandSpec, command: &mut Command) -> std::io::Result<()> {
        let (out, err) = match &cmd.log {
            Some(path) => {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
                (Stdio::from(file.try_clone()?), Stdio::from(file))
            }
            None => (Stdio::null(), Stdio::null()),
        };
        command.stdout(out).stderr(err);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt as _;
            // Its own process group: everything it starts (cargo, the game, `Xvfb`) can be
            // stopped together, whatever reparents to init.
            command.process_group(0);
        }
        regia::platform::child_bind::bind_to_parent(command);
        if self.handle_interrupts {
            self.install_interrupt_handlers();
        }
        let group = regia::platform::child_bind::ChildGroup::new();
        let spawned = group.spawn(command)?;
        if let Ok(mut list) = self.background.lock() {
            list.push(Background {
                child: spawned.child,
                _group: group,
            });
        }
        Ok(())
    }
}

/// Stops `bg` and everything it started (see [`Host::wait_background`]).
fn stop_tree(mut bg: Background) {
    #[cfg(unix)]
    {
        let pgid = bg.child.id();
        signal_group("-TERM", pgid);
        for _ in 0..STOP_GRACE_TICKS {
            // `try_wait` reaps the leader once it exits; the group's other members keep its id
            // reserved (POSIX), so the group signals below cannot reach an unrelated process.
            let leader_done = !matches!(bg.child.try_wait(), Ok(None));
            if leader_done && !signal_group("-0", pgid) {
                break;
            }
            std::thread::sleep(TICK);
        }
        let _ = regia::platform::child_bind::kill_process_group(pgid);
    }
    let _ = bg.child.kill();
    let _ = bg.child.wait();
    // `bg._group` drops here: on Windows closing the job object ends every process left in it.
}

/// Sends `signal` (`-TERM`, `-0`) to process group `pgid` with the `kill` program; `true` when it
/// reached a process (for `-0`: the group still has a member).
#[cfg(unix)]
fn signal_group(signal: &str, pgid: u32) -> bool {
    pgid > 1
        && regia_core::program::command("kill")
            .args([signal, "--", &format!("-{pgid}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

impl Host for System {
    fn os(&self) -> &str {
        std::env::consts::OS
    }

    fn arch(&self) -> &str {
        std::env::consts::ARCH
    }

    fn env(&self, key: &str) -> Option<String> {
        regia_core::brand::env_var(key).ok().filter(|v| !v.is_empty())
    }

    fn os_release(&self) -> Option<String> {
        std::fs::read_to_string("/etc/os-release")
            .or_else(|_| std::fs::read_to_string("/usr/lib/os-release"))
            .ok()
    }

    fn free_bytes(&self, path: &Path) -> Option<u64> {
        let mut dir = path.to_path_buf();
        while !dir.exists() {
            dir = dir.parent()?.to_path_buf();
        }
        if cfg!(windows) {
            let drive = dir
                .canonicalize()
                .ok()?
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .chars()
                .next()?;
            let script = format!("(Get-PSDrive -Name {drive}).Free");
            self.probe("powershell", &["-NoProfile", "-Command", &script])?
                .parse()
                .ok()
        } else {
            let target = dir.to_string_lossy();
            let out = self.probe("df", &["-Pk", &target])?;
            let row = out.lines().filter(|l| !l.trim().is_empty()).nth(1)?;
            row.split_whitespace()
                .nth(3)?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        }
    }

    fn adapters(&self) -> HostAdapters {
        regia_render::gpu_select::host_adapters()
    }

    fn regia_exe(&self) -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.canonicalize().ok())
            .unwrap_or_else(|| PathBuf::from("regia"))
    }

    fn config_dir(&self) -> Result<PathBuf, SetupError> {
        Ok(regia_core::user_config::resolve_user_config_dir()?)
    }

    fn exec(&self, cmd: &CommandSpec) -> std::io::Result<ExecOutput> {
        let mut command = regia_core::program::command_at(&cmd.program);
        command.args(&cmd.args).stdin(Stdio::null());
        if let Some(dir) = &cmd.cwd {
            command.current_dir(dir);
        }
        for (k, v) in &cmd.env {
            command.env(k, v);
        }
        if cmd.background {
            self.spawn_background(cmd, &mut command)?;
            return Ok(ExecOutput {
                success: true,
                ..ExecOutput::default()
            });
        }
        if cmd.purpose == Purpose::Action && !cmd.capture {
            // Actions show their own progress (cargo, rustup) on stderr.
            let status = crate::process::status(command.stdout(Stdio::inherit()).stderr(Stdio::inherit()))?;
            return Ok(ExecOutput {
                success: status.success(),
                ..ExecOutput::default()
            });
        }
        let out = command.output()?;
        Ok(ExecOutput {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }

    fn pause(&self, seconds: u64) {
        for _ in 0..seconds * 10 {
            if self.interrupted() {
                return;
            }
            std::thread::sleep(TICK);
        }
    }

    fn wait_background(&self, timeout_s: u64) {
        let list: Vec<Background> = match self.background.lock() {
            Ok(mut list) => list.drain(..).collect(),
            Err(_) => return,
        };
        for mut bg in list {
            let mut waited = 0;
            while waited < timeout_s * 10 && !self.interrupted() && matches!(bg.child.try_wait(), Ok(None)) {
                std::thread::sleep(TICK);
                waited += 1;
            }
            stop_tree(bg);
        }
    }

    fn background_running(&self) -> bool {
        self.background
            .lock()
            .map(|mut list| list.iter_mut().any(|bg| matches!(bg.child.try_wait(), Ok(None))))
            .unwrap_or(false)
    }

    fn interrupted(&self) -> bool {
        self.interrupt.load(std::sync::atomic::Ordering::SeqCst)
    }
}

impl Drop for System {
    /// A step that returned without [`Host::wait_background`] (an early `?`) still leaves nothing
    /// running.
    fn drop(&mut self) {
        self.wait_background(0);
    }
}

#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
mod tests {
    use super::*;

    /// Whether process `pid` is gone (or a zombie waiting for its reaper).
    fn gone(pid: &str) -> bool {
        !regia_test_utils::process::process_running(pid.parse().expect("a pid"))
    }

    /// v08-po-setup-verify-orphans (cards-1 PO-380): `verify` starts `xvfb-run -a regia run`, which
    /// starts `Xvfb`, cargo and the game; stopping only the process it started left the game and
    /// `Xvfb` running under init. A stand-in tree (a shell that starts a long `sleep` and waits) is
    /// stopped with everything it started.
    #[test]
    fn a_stopped_background_child_takes_its_whole_process_tree_with_it() {
        let dir = regia_test_utils::unique_temp_dir("setup_bg_tree");
        let pid_file = dir.join("grandchild.pid");
        let script = format!(
            "sleep 3000 & echo $! > '{0}.tmp' && mv '{0}.tmp' '{0}'; wait",
            pid_file.display()
        );
        let host = System::new();
        let mut cmd = CommandSpec::action("sh", &["-c".to_string(), script]);
        cmd.background = true;
        let started = host.exec(&cmd).expect("spawn");
        assert!(started.success);
        // Wait for the condition (the grandchild wrote its pid), not for a time.
        let mut tries = 0;
        while !pid_file.is_file() && tries < 3000 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            tries += 1;
        }
        let pid = std::fs::read_to_string(&pid_file).expect("the grandchild started");
        let pid = pid.trim().to_string();
        assert!(!gone(&pid), "the grandchild runs before the stop");
        // What verify does on a failure: no grace for a game that never answered.
        host.wait_background(0);
        // The grandchild was signalled; its reaper (init or a subreaper) collects it.
        let mut tries = 0;
        while !gone(&pid) && tries < 3000 {
            std::thread::sleep(std::time::Duration::from_millis(10));
            tries += 1;
        }
        let left = !gone(&pid);
        if left {
            let _ = Command::new("kill").args(["-KILL", &pid]).status();
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            !left,
            "the background child's grandchild {pid} outlived wait_background"
        );
    }
}
