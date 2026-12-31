// SPDX-License-Identifier: MPL-2.0
//! The fullscreen output size is known in `Startup`, before any switch, on a real window (Linux):
//! a private X server, and a headless sway at fractional scales where the size is compared with
//! what the window gets after the switch. Each test reports a skip when its server is missing.
#![cfg(target_os = "linux")]
// Wrapping winit's own Wayland connection to give the window a buffer (`wayland_buffer`).
#![allow(unsafe_code)]

use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use regia_app::prelude::*;
use regia_platform::{
    FullscreenOutputs, Monitors, PlatformPlugin, PrimaryWindow, VideoModeRequest, Window, WindowMode,
};
use regia_test_utils::process::{PrivateDisplay, Running, output_within};

/// Set for the child process, which opens the window: `startup` or `switch`.
const CHILD: &str = "REGIA_TEST_OUTPUT_SIZE_CHILD";
/// How long the compositor has to answer the switch before the window is reported as it is.
const SWITCH_BOUND: Duration = Duration::from_secs(10);

fn report(monitors: Res<Monitors>, outputs: Res<FullscreenOutputs>) {
    let line = |mode| match outputs.next_size(&monitors, mode, None) {
        Ok(size) => format!(
            "{}x{} at {} note {}",
            size.physical_size.0,
            size.physical_size.1,
            size.scale_factor,
            size.note.unwrap_or("none")
        ),
        Err(code) => code.to_owned(),
    };
    println!("\nstartup monitors: {}", monitors.monitors.len());
    println!("startup borderless: {}", line(WindowMode::BorderlessFullscreen));
    println!(
        "startup exclusive: {}",
        line(WindowMode::ExclusiveFullscreen(VideoModeRequest::default()))
    );
}

fn exit_now(mut exit: MessageWriter<AppExit>) {
    exit.write(AppExit::Success);
}

/// A compositor shows a window, and so sizes and scales it, only once the window has a buffer. The
/// child has no renderer: this attaches a small blank one on winit's own connection.
mod wayland_buffer {
    use std::os::fd::AsFd as _;

    use regia_app::prelude::*;
    use regia_platform::{PrimaryWindow, WindowHandles};
    use wayland_client::backend::{Backend, ObjectId};
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::{wl_buffer, wl_registry, wl_shm, wl_shm_pool, wl_surface};
    use wayland_client::{Connection, Dispatch, Proxy as _, QueueHandle, delegate_noop};
    use winit::raw_window_handle::{
        HasDisplayHandle as _, HasWindowHandle as _, RawDisplayHandle, RawWindowHandle,
    };

    /// Buffer edge in pixels: a multiple of every integer scale tested.
    const EDGE: i32 = 64;

    struct Quiet;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Quiet {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
    delegate_noop!(Quiet: ignore wl_shm::WlShm);
    delegate_noop!(Quiet: ignore wl_shm_pool::WlShmPool);
    delegate_noop!(Quiet: ignore wl_buffer::WlBuffer);

    /// `Update`: attaches the buffer once, on the first frame.
    pub fn show(
        window: Single<Entity, With<PrimaryWindow>>,
        handles: Res<WindowHandles>,
        mut shown: Local<bool>,
    ) {
        if std::mem::replace(&mut *shown, true) {
            return;
        }
        let os = handles.get(*window).expect("an open window");
        let (Ok(RawDisplayHandle::Wayland(display)), Ok(RawWindowHandle::Wayland(surface))) = (
            os.display_handle().map(|h| h.as_raw()),
            os.window_handle().map(|h| h.as_raw()),
        ) else {
            panic!("not a Wayland window");
        };
        // SAFETY: the display is winit's live connection; the window is open for this whole call and
        // everything made from the backend is dropped at its end. A foreign backend does not
        // disconnect the display.
        let backend = unsafe { Backend::from_foreign_display(display.display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        // SAFETY: the pointer is the open window's live `wl_surface` on this connection.
        let id = unsafe {
            ObjectId::from_ptr(
                wl_surface::WlSurface::interface(),
                surface.surface.as_ptr().cast(),
            )
        }
        .expect("a wl_surface");
        let surface = wl_surface::WlSurface::from_id(&connection, id).expect("surface proxy");
        let (globals, queue) = registry_queue_init::<Quiet>(&connection).expect("globals");
        let shm: wl_shm::WlShm = globals.bind(&queue.handle(), 1..=1, ()).expect("wl_shm");
        let path = std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("runtime dir"))
            .join("output-size-buffer");
        let file = std::fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .expect("buffer file");
        let bytes = EDGE * EDGE * 4;
        file.set_len(bytes.unsigned_abs().into()).expect("buffer size");
        let pool = shm.create_pool(file.as_fd(), bytes, &queue.handle(), ());
        let format = wl_shm::Format::Xrgb8888;
        let buffer = pool.create_buffer(0, EDGE, EDGE, EDGE * 4, format, &queue.handle(), ());
        surface.attach(Some(&buffer), 0, 0);
        surface.damage(0, 0, EDGE, EDGE);
        surface.commit();
        connection.flush().expect("flush");
    }
}

/// Goes fullscreen on the first frame, prints each size the window gets and exits once it has the
/// size reported at start-up.
fn switch(
    mut window: Single<&mut Window, With<PrimaryWindow>>,
    monitors: Res<Monitors>,
    outputs: Res<FullscreenOutputs>,
    mut last: Local<(u32, u32)>,
    mut started: Local<Option<Instant>>,
    mut exit: MessageWriter<AppExit>,
) {
    let started = *started.get_or_insert_with(|| {
        window.mode = WindowMode::BorderlessFullscreen;
        Instant::now()
    });
    if window.physical_size != *last {
        *last = window.physical_size;
        println!("window: {}x{} at {}", last.0, last.1, window.scale_factor);
    }
    let wanted = outputs
        .next_size(&monitors, WindowMode::BorderlessFullscreen, None)
        .map(|size| size.physical_size);
    if wanted == Ok(*last) || started.elapsed() > SWITCH_BOUND {
        println!("final: {}x{} at {}", last.0, last.1, window.scale_factor);
        exit.write(AppExit::Success);
    }
}

/// The child half: inert unless [`CHILD`] is set.
#[test]
fn child_opens_a_window() {
    let Some(what) = std::env::var_os(CHILD) else {
        return;
    };
    let mut app = App::new();
    app.add_plugins(PlatformPlugin).add_systems(Startup, report);
    if what == "switch" {
        app.add_systems(Update, (wayland_buffer::show, switch).chain());
    } else {
        app.add_systems(Update, exit_now);
    }
    app.run();
}

fn run_child(what: &str, display: impl FnOnce(&mut Command)) -> String {
    let mut command = Command::new(std::env::current_exe().expect("test binary"));
    command
        .args(["--exact", "child_opens_a_window", "--nocapture"])
        .env(CHILD, what)
        // libtest runs the child test off the main thread.
        .env("REGIA_WINIT_ANY_THREAD", "1");
    display(&mut command);
    let output = output_within(&mut command, Duration::from_secs(60)).expect("run the child");
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "stdout: {stdout}\nstderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    stdout
}

#[track_caller]
fn assert_line(stdout: &str, line: &str) {
    assert!(
        stdout.lines().any(|l| l == line),
        "no line `{line}` in:\n{stdout}"
    );
}

/// On X11 a 4K screen reports 3840x2160 in `Startup` at 100, 150 and 175 percent.
#[test]
fn x11_reports_the_output_size_in_startup() {
    let Some(display) = PrivateDisplay::start_sized(3840, 2160) else {
        eprintln!("skip: no Xvfb");
        return;
    };
    for scale in ["1", "1.5", "1.75"] {
        let stdout = run_child("startup", |command| {
            display.apply(command);
            command.env("WINIT_X11_SCALE_FACTOR", scale);
        });
        assert_line(&stdout, "startup monitors: 1");
        assert_line(
            &stdout,
            &format!("startup borderless: 3840x2160 at {scale} note none"),
        );
        assert_line(
            &stdout,
            &format!("startup exclusive: 3840x2160 at {scale} note none"),
        );
    }
}

/// A headless sway with one output, ended on drop.
struct Sway {
    _process: Running,
    runtime: std::path::PathBuf,
    socket: String,
}

impl Sway {
    /// `None` when sway is not installed or did not come up.
    fn start(mode: &str, scale: &str) -> Option<Self> {
        use std::os::unix::fs::PermissionsExt as _;
        let runtime = regia_test_utils::unique_temp_dir("output-size-sway");
        std::fs::set_permissions(&runtime, std::fs::Permissions::from_mode(0o700)).ok()?;
        let config = runtime.join("config");
        std::fs::write(
            &config,
            format!("xwayland disable\noutput HEADLESS-1 mode --custom {mode}@60Hz scale {scale}\n"),
        )
        .ok()?;
        let child = Command::new("sway")
            .arg("--config")
            .arg(&config)
            .env("XDG_RUNTIME_DIR", &runtime)
            .env("WLR_BACKENDS", "headless")
            .env("WLR_RENDERER", "pixman")
            .env("WLR_LIBINPUT_NO_DEVICES", "1")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let process = Running(child);
        // The socket appears once the compositor accepts clients.
        for _ in 0..100 {
            let socket = std::fs::read_dir(&runtime).ok()?.flatten().find_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                (name.starts_with("wayland-") && !name.ends_with(".lock")).then_some(name)
            });
            if let Some(socket) = socket {
                return Some(Self {
                    _process: process,
                    runtime,
                    socket,
                });
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        None
    }

    fn apply(&self, command: &mut Command) {
        command
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("WAYLAND_DISPLAY", &self.socket)
            .env_remove("DISPLAY");
    }
}

/// On Wayland the size reported in `Startup` is the size the window has after the switch, also
/// where the compositor's rounding of the logical size makes it differ from the mode.
#[test]
fn wayland_reports_the_size_the_switch_gives() {
    for (mode, scale, known) in [
        ("3840x2160", "1.5", Some("3840x2160")),
        ("3840x2160", "1", Some("3840x2160")),
        ("3840x2160", "2", Some("3840x2160")),
        ("2560x1440", "1.5", None),
    ] {
        let Some(sway) = Sway::start(mode, scale) else {
            eprintln!("skip: no sway");
            return;
        };
        let stdout = run_child("switch", |command| sway.apply(command));
        let after = |prefix: &str| {
            stdout
                .lines()
                .find_map(|l| l.strip_prefix(prefix))
                .unwrap_or_else(|| panic!("no `{prefix}` line in:\n{stdout}"))
                .to_owned()
        };
        let reported = after("startup borderless: ");
        let given = after("final: ");
        assert_eq!(
            reported,
            format!("{given} note none"),
            "{mode} at {scale}:\n{stdout}"
        );
        assert_eq!(
            after("startup exclusive: "),
            format!("{given} note exclusive_unavailable_wayland")
        );
        if let Some(size) = known {
            assert_eq!(given, format!("{size} at {scale}"));
        }
    }
}
