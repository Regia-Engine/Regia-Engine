// SPDX-License-Identifier: MPL-2.0
//! Linux OS transport: owned headless sway, native evdev keys, wlrctl pointer/axis and grim screenshots.
use crate::play_physical::PhysicalHost;
use anyhow::{Context, Result, bail};
use std::os::unix::fs::PermissionsExt;
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// An isolated compositor/player session. Dropping it stops every child the transport owns.
pub struct SwayHost {
    player: Option<Process>,
    compositor: Process,
    keyboard: Option<regia::platform::WaylandPhysicalKeyboard>,
    runtime: PathBuf,
    display: String,
    out: PathBuf,
    log: PathBuf,
    started: Instant,
    max_duration: Duration,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    signals: Vec<signal_hook::SigId>,
}

impl SwayHost {
    /// Start a new headless compositor and packaged executable; `out` must not exist.
    /// No player agent socket, token or feature is used. All tool arguments bypass a shell.
    ///
    /// # Errors
    /// Missing tools, failed child launch, existing output, or compositor readiness timeout.
    pub fn launch(executable: &Path, args: &[String], out: &Path, max_millis: u64) -> Result<Self> {
        if max_millis == 0 || max_millis > 3_600_000 {
            bail!("physical_params: max duration must be 1..3600000 ms");
        }
        let executable = fs::canonicalize(executable)?;
        for tool in ["sway", "wlrctl", "grim"] {
            // Only checks availability; never sends input to the host's own desktop session.
            let exists = std::env::var_os("PATH")
                .into_iter()
                .flat_map(|p| std::env::split_paths(&p).collect::<Vec<_>>())
                .any(|dir| {
                    fs::metadata(dir.join(tool))
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
                });
            if !exists {
                bail!("physical_tools: required program {tool} is unavailable");
            }
        }
        fs::create_dir(out)
            .context("physical_output: output must be a new directory with an existing parent")?;
        let out = fs::canonicalize(out)?;
        let runtime = out.join("runtime");
        fs::create_dir(&runtime)?;
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700))?;
        let home = out.join("home");
        fs::create_dir(&home)?;
        let config = out.join("sway.conf");
        fs::write(
            &config,
            "xwayland disable\noutput HEADLESS-1 mode 1280x720\nseat seat0 fallback true\nfocus_follows_mouse no\ndefault_border none\n",
        )?;
        let compositor_log = fs::File::create(out.join("compositor.log"))?;
        let child = regia_core::program::command("sway")
            .args(["--config"])
            .arg(config)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("HOME", &home)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DISPLAY")
            .env_remove("SWAYSOCK")
            .stdin(Stdio::null())
            .stdout(compositor_log.try_clone()?)
            .stderr(compositor_log)
            .spawn()?;
        let compositor = Process(child);
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut host = Self {
            player: None,
            compositor,
            keyboard: None,
            runtime,
            display: String::new(),
            log: out.join("player.log"),
            out,
            started: Instant::now(),
            max_duration: Duration::from_millis(max_millis),
            cancelled,
            signals: Vec::new(),
        };
        for signal in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
            host.signals
                .push(signal_hook::flag::register(signal, host.cancelled.clone())?);
        }
        for _ in 0..200 {
            if host.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                bail!("physical_cancelled: session interrupted");
            }
            if let Some(status) = host.compositor.0.try_wait()? {
                bail!("physical_compositor: sway exited {status}");
            }
            let display = fs::read_dir(&host.runtime)?.filter_map(|e| e.ok()).find(|e| {
                let name = e.file_name();
                let name = name.to_string_lossy();
                name.starts_with("wayland-") && !name.ends_with(".lock")
            });
            if let Some(display) = display {
                host.display = display.file_name().to_string_lossy().into_owned();
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if host.display.is_empty() {
            bail!("physical_compositor: no Wayland display after 200 polls");
        }
        host.keyboard = Some(
            regia::platform::WaylandPhysicalKeyboard::connect(
                &host.runtime.join(&host.display),
                &host.runtime.join("keymap.xkb"),
            )
            .map_err(|e| anyhow::anyhow!("physical_input: native virtual keyboard: {e}"))?,
        );
        host.check()?;
        let player_log = fs::File::create(&host.log)?;
        let mut command = Command::new(&executable);
        command
            .args(args)
            .current_dir(executable.parent().unwrap_or(Path::new(".")))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env_remove("DISPLAY")
            .env_remove("SWAYSOCK")
            .env_remove("REGIA_AGENT_TOKEN")
            .env_remove("REGIA_AGENT_SOCKET")
            .stdin(Stdio::null())
            .stdout(player_log.try_clone()?)
            .stderr(player_log);
        host.environment(&mut command);
        host.player = Some(Process(command.spawn()?));
        Ok(host)
    }
    fn environment(&self, command: &mut Command) {
        command
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("WAYLAND_DISPLAY", &self.display);
    }
    fn check(&mut self) -> Result<()> {
        if self.cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            bail!("physical_cancelled: session interrupted");
        }
        for path in [&self.log, &self.out.join("compositor.log")] {
            if fs::metadata(path).is_ok_and(|m| m.len() > 16 * 1024 * 1024) {
                bail!("physical_log: session log exceeds 16 MiB");
            }
        }
        if self.started.elapsed() >= self.max_duration {
            bail!("physical_budget: session duration exceeded");
        }
        if let Some(status) = self.compositor.0.try_wait()? {
            bail!("physical_compositor: sway exited {status}");
        }
        if let Some(player) = &mut self.player
            && let Some(status) = player.0.try_wait()?
        {
            bail!("physical_player: player exited {status}");
        }
        Ok(())
    }
    fn tool(&mut self, program: &str, args: &[String]) -> Result<()> {
        self.check()?;
        let mut command = regia_core::program::command_at(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        self.environment(&mut command);
        let mut process = Process(command.spawn()?);
        loop {
            if let Some(status) = process.0.try_wait()? {
                if !status.success() {
                    bail!("physical_input: {program} exited {status}");
                }
                return Ok(());
            }
            self.check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
impl PhysicalHost for SwayHost {
    fn key(&mut self, key: &str, down: bool) -> Result<()> {
        if down {
            self.check()?;
        }
        let code = crate::play_physical::evdev_code(key)?;
        self.keyboard
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("physical_input: no virtual keyboard"))?
            .key(code, down)
            .map_err(|e| anyhow::anyhow!("physical_input: evdev edge: {e}"))?;
        Ok(())
    }
    fn pointer(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.tool(
            "wlrctl",
            &["pointer".into(), "move".into(), dx.to_string(), dy.to_string()],
        )
    }
    fn scroll(&mut self, dy: i32) -> Result<()> {
        self.tool(
            "wlrctl",
            &["pointer".into(), "scroll".into(), dy.to_string(), "0".into()],
        )
    }
    fn click(&mut self, button: &str) -> Result<()> {
        let button = crate::play_physical::mouse_button(button)?;
        self.tool("wlrctl", &["pointer".into(), "click".into(), button])
    }
    fn wait(&mut self, millis: u64) -> Result<()> {
        let duration = Duration::from_millis(millis);
        if duration > self.max_duration.saturating_sub(self.started.elapsed()) {
            bail!("physical_budget: wait exceeds remaining duration");
        }
        let end = Instant::now() + duration;
        loop {
            self.check()?;
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            std::thread::sleep((end - now).min(Duration::from_millis(25)));
        }
    }
    fn log(&mut self) -> Result<String> {
        self.check()?;
        use std::io::Read;
        let mut bytes = Vec::new();
        fs::File::open(&self.log)?
            .take(16 * 1024 * 1024 + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() > 16 * 1024 * 1024 {
            bail!("physical_log: player log exceeds 16 MiB");
        }
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
    fn screenshot(&mut self, index: usize) -> Result<()> {
        let path = self.out.join(format!("frame-{index:04}.png"));
        self.tool("grim", &[path.to_string_lossy().into_owned()])
    }
}
impl Drop for SwayHost {
    fn drop(&mut self) {
        self.keyboard.take();
        self.player.take();
        for id in self.signals.drain(..) {
            signal_hook::low_level::unregister(id);
        }
        // `compositor` is dropped after this function, after its clients have stopped.
    }
}
