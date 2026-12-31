// SPDX-License-Identifier: MPL-2.0
//! The step catalogue of `regia setup` (spec 125 § 6.3): each step has a stable id, a consent
//! class, an admin flag, a check (is it done already?), its sizes and an action.

use std::path::{Path, PathBuf};

use regia_render::quality::DeviceClass;
use serde_json::Value;

use super::SetupError;
use super::answers::Answers;
use super::host::{CommandSpec, Host};
use super::state::SetupState;

/// Who may approve a step (spec 125 § 6.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Consent {
    /// Local work inside the engine folder, the projects folder or Regia's own config.
    None,
    /// Fetches bytes from the network; the plan gives source and size.
    Download,
    /// Writes a file outside those folders (a shell profile, `PATH`).
    WriteOutside,
    /// Needs elevated rights: only the user, by running the printed command.
    Admin,
    /// A legal act (the licence): only the user.
    UserOnly,
}

impl Consent {
    /// The class name of the plan JSON.
    pub fn name(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Download => "download",
            Self::WriteOutside => "write_outside",
            Self::Admin => "admin",
            Self::UserOnly => "user_only",
        }
    }

    /// Whether `regia setup run` may ever execute a step of this class.
    pub fn runnable(self) -> bool {
        matches!(self, Self::None | Self::Download | Self::WriteOutside)
    }
}

/// Where a step stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepState {
    /// Nothing to do.
    Done,
    /// To do.
    Todo,
    /// Not needed for these answers.
    Skipped,
    /// Waits for another step (by id).
    Blocked(String),
}

impl StepState {
    /// `done`, `todo`, `skipped` or `blocked`.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Todo => "todo",
            Self::Skipped => "skipped",
            Self::Blocked(_) => "blocked",
        }
    }
}

/// One step as the plan shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct StepView {
    /// Where it stands.
    pub state: StepState,
    /// The consent class for these answers (`warm_build` is `none` once `build_tools` ran).
    pub consent: Consent,
    /// One line.
    pub summary: String,
    /// The exact command the user runs (admin and user-only steps, and manual follow-ups).
    pub user_command: Option<String>,
    /// Why the command is needed.
    pub why: Option<String>,
    /// Where downloads come from.
    pub source: Option<String>,
    /// Bytes downloaded (`None`: decided by a package manager or installer).
    pub download_bytes: Option<u64>,
    /// Bytes written to disk.
    pub disk_bytes: Option<u64>,
    /// The sizes are estimates from a documented table, not a manifest.
    pub estimate: bool,
    /// The folder whose volume the disk bytes land on.
    pub volume: Option<PathBuf>,
    /// The problem code of a todo or blocked step (`gpu_software_only`, `rustup_missing`).
    pub code: Option<&'static str>,
    /// What fixes it.
    pub fix: Option<String>,
    /// Nothing waits for this step.
    pub optional: bool,
}

impl StepView {
    fn new(state: StepState, consent: Consent, summary: impl Into<String>) -> Self {
        Self {
            state,
            consent,
            summary: summary.into(),
            user_command: None,
            why: None,
            source: None,
            download_bytes: Some(0),
            disk_bytes: Some(0),
            estimate: false,
            volume: None,
            code: None,
            fix: None,
            optional: false,
        }
    }

    pub(super) fn done(consent: Consent, summary: impl Into<String>) -> Self {
        Self::new(StepState::Done, consent, summary)
    }

    pub(super) fn todo(consent: Consent, summary: impl Into<String>) -> Self {
        Self::new(StepState::Todo, consent, summary)
    }

    pub(super) fn skipped(consent: Consent, summary: impl Into<String>) -> Self {
        Self::new(StepState::Skipped, consent, summary)
    }

    fn sizes(
        mut self,
        download: Option<u64>,
        disk: Option<u64>,
        estimate: bool,
        volume: Option<PathBuf>,
    ) -> Self {
        self.download_bytes = download;
        self.disk_bytes = disk;
        self.estimate = estimate;
        self.volume = volume;
        self
    }

    fn command(mut self, command: impl Into<String>, why: impl Into<String>) -> Self {
        self.user_command = Some(command.into());
        self.why = Some(why.into());
        self
    }

    pub(super) fn problem(mut self, code: &'static str, fix: impl Into<String>) -> Self {
        self.code = Some(code);
        self.fix = Some(fix.into());
        self
    }
}

/// What a step's check and action see.
pub struct Ctx<'a> {
    /// The machine.
    pub host: &'a dyn Host,
    /// The answers in force.
    pub answers: &'a Answers,
    /// The state file as read.
    pub state: &'a SetupState,
    /// The pinned toolchain.
    pub toolchain: Toolchain,
}

/// Something an action installed or wrote, for the state file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The kind (`toolchain`, `profile_line`, ...).
    pub kind: &'static str,
    /// The file or folder.
    pub path: Option<PathBuf>,
    /// The value.
    pub value: Option<String>,
}

/// A step of the catalogue.
pub struct Step {
    /// Stable id.
    pub id: &'static str,
    /// Consent class.
    pub consent: Consent,
    /// Needs administrator rights.
    pub admin: bool,
    /// Whether the step exists on an OS at all (`system_packages` is Linux only).
    pub applies: fn(os: &str) -> bool,
    /// The check: done, todo, skipped, with sizes.
    pub check: fn(&Ctx) -> StepView,
    /// The action (never called for admin and user-only steps). Returns the result line.
    pub action: fn(&Ctx, &mut Vec<Installed>) -> Result<String, SetupError>,
}

fn any_os(_: &str) -> bool {
    true
}
fn linux(os: &str) -> bool {
    os == "linux"
}
fn linux_or_freebsd(os: &str) -> bool {
    matches!(os, "linux" | "freebsd")
}
fn windows(os: &str) -> bool {
    os == "windows"
}
fn macos(os: &str) -> bool {
    os == "macos"
}

fn never(_: &Ctx, _: &mut Vec<Installed>) -> Result<String, SetupError> {
    Err(SetupError::new(
        "setup_needs_user",
        "this step is the user's to run",
        "run the step's user_command yourself",
    ))
}

/// The catalogue, in plan order.
pub const STEPS: &[Step] = &[
    Step {
        id: "licence",
        consent: Consent::UserOnly,
        admin: false,
        applies: any_os,
        check: check_licence,
        action: never,
    },
    Step {
        id: "system_packages",
        consent: Consent::Admin,
        admin: true,
        applies: linux_or_freebsd,
        check: check_system_packages,
        action: never,
    },
    Step {
        id: "diagnostic_tools",
        consent: Consent::Admin,
        admin: true,
        applies: linux_or_freebsd,
        check: check_diagnostic_tools,
        action: never,
    },
    Step {
        id: "gpu_driver",
        consent: Consent::Admin,
        admin: true,
        applies: any_os,
        check: check_gpu_driver,
        action: never,
    },
    Step {
        id: "windows_build_tools",
        consent: Consent::Admin,
        admin: true,
        applies: windows,
        check: check_windows_build_tools,
        action: never,
    },
    Step {
        id: "xcode_clt",
        consent: Consent::Admin,
        admin: true,
        applies: macos,
        check: check_xcode_clt,
        action: never,
    },
    Step {
        id: "rust_toolchain",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_rust_toolchain,
        action: run_rust_toolchain,
    },
    Step {
        id: "engine_archive",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_engine_archive,
        action: run_engine_archive,
    },
    Step {
        id: "build_tools",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_build_tools,
        action: run_build_tools,
    },
    Step {
        id: "path",
        consent: Consent::WriteOutside,
        admin: false,
        applies: any_os,
        check: check_path,
        action: run_path,
    },
    Step {
        id: "android_sdk",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_android_sdk,
        action: run_android_sdk,
    },
    Step {
        id: "platform_tools",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_platform_tools,
        action: run_platform_tools,
    },
    Step {
        id: "android_ndk",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_android_ndk,
        action: run_android_ndk,
    },
    Step {
        id: "jdk",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_jdk,
        action: run_jdk,
    },
    Step {
        id: "gradle",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_gradle,
        action: run_gradle,
    },
    Step {
        id: "cargo_ndk",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_cargo_ndk,
        action: run_cargo_ndk,
    },
    Step {
        id: "android_targets",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_android_targets,
        action: run_android_targets,
    },
    Step {
        id: "windows_cross",
        consent: Consent::Download,
        admin: false,
        applies: linux,
        check: check_windows_cross,
        action: run_windows_cross,
    },
    Step {
        id: "deck",
        consent: Consent::Download,
        admin: false,
        applies: linux,
        check: check_deck,
        action: run_deck,
    },
    Step {
        id: "editor_prefs",
        consent: Consent::None,
        admin: false,
        applies: any_os,
        check: check_editor_prefs,
        action: run_editor_prefs,
    },
    Step {
        id: "project",
        consent: Consent::None,
        admin: false,
        applies: any_os,
        check: check_project,
        action: run_project,
    },
    Step {
        id: "warm_build",
        consent: Consent::Download,
        admin: false,
        applies: any_os,
        check: check_warm_build,
        action: run_warm_build,
    },
    Step {
        id: "connect",
        consent: Consent::WriteOutside,
        admin: false,
        applies: any_os,
        check: super::connect::check_step,
        action: super::connect::run_step,
    },
    Step {
        id: "verify",
        consent: Consent::None,
        admin: false,
        applies: any_os,
        check: check_verify,
        action: run_verify,
    },
];

/// The step with `id`.
pub fn step(id: &str) -> Option<&'static Step> {
    STEPS.iter().find(|s| s.id == id)
}

/// The steps another step waits for when they are not done (beyond the licence gate).
pub fn depends_on(id: &str) -> &'static [&'static str] {
    match id {
        "build_tools" => &[
            "system_packages",
            "windows_build_tools",
            "xcode_clt",
            "rust_toolchain",
        ],
        "project" => &["engine_archive"],
        "warm_build" => &["rust_toolchain", "project"],
        "connect" => &["project"],
        "verify" => &["warm_build"],
        "cargo_ndk" | "android_targets" | "windows_cross" | "deck" => &["rust_toolchain"],
        _ => &[],
    }
}

/// The steps that run before the licence is accepted: the bootstrap's own (spec 125 § 8).
pub const BEFORE_LICENCE: &[&str] = &["rust_toolchain", "build_tools", "engine_archive"];

const MB: u64 = 1_000_000;
const GB: u64 = 1_000_000_000;

fn ok_stdout(host: &dyn Host, spec: CommandSpec) -> Result<String, SetupError> {
    let line = spec.line();
    let out = host.spawn(&spec)?;
    if out.success {
        Ok(out.stdout)
    } else if out.stderr.trim().is_empty() {
        Err(SetupError::new(
            "setup_step_failed",
            format!("`{line}` failed"),
            "read the command's output above, fix the cause and run the step again",
        ))
    } else {
        // A captured command's error text is not on the terminal: it goes into the message.
        Err(SetupError::new(
            "setup_step_failed",
            format!("`{line}` failed: {}", excerpt(&out.stderr)),
            "fix the cause the message names and run the step again",
        ))
    }
}

fn exe(os: &str, name: &str) -> String {
    if os == "windows" {
        format!("{name}.exe")
    } else {
        name.to_string()
    }
}

/// Quotes a path for a printed command line.
pub fn shell_path(path: &Path) -> String {
    let text = path.display().to_string();
    if text.contains(char::is_whitespace) {
        format!("\"{text}\"")
    } else {
        text
    }
}

fn regia_cmd(ctx: &Ctx, rest: &str) -> String {
    format!("{} {rest}", shell_path(&ctx.host.regia_exe()))
}

// ---------------------------------------------------------------------------------------------
// licence

/// `licence.ron` (spec 125 § 8), as far as this step reads it.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct LicenceFile {
    version: String,
    sha256: String,
    requires_acceptance: bool,
}

fn licence_file(ctx: &Ctx) -> Option<LicenceFile> {
    let candidates = [
        Some(ctx.answers.engine_dir.clone()),
        ctx.answers.running_engine.clone(),
    ];
    candidates.into_iter().flatten().find_map(|dir| {
        let text = std::fs::read_to_string(dir.join("licence.ron")).ok()?;
        ron::from_str::<LicenceFile>(&text).ok()
    })
}

fn check_licence(ctx: &Ctx) -> StepView {
    let c = Consent::UserOnly;
    let Some(file) = licence_file(ctx) else {
        return StepView::done(c, "This release needs no licence acceptance (no licence.ron)");
    };
    if !file.requires_acceptance {
        return StepView::done(c, format!("Licence {} needs no acceptance", file.version));
    }
    let recorded = ctx
        .state
        .licence
        .as_ref()
        .and_then(|l| l.get("sha256"))
        .and_then(Value::as_str);
    if recorded == Some(file.sha256.as_str()) {
        return StepView::done(c, format!("Licence {} accepted", file.version));
    }
    let (code, summary) = if recorded.is_some() {
        (
            "licence_changed",
            "The licence changed since you accepted it: read and accept it again (you, not your assistant)",
        )
    } else {
        (
            "licence_not_accepted",
            "Accept the Regia Engine licence (you, not your assistant)",
        )
    };
    StepView::todo(c, summary)
        .command(
            regia_cmd(ctx, "licence accept"),
            "only you can accept the licence, in your own terminal",
        )
        .problem(
            code,
            "run the user_command yourself in a terminal and type the phrase it asks for",
        )
}

// ---------------------------------------------------------------------------------------------
// system packages

/// One Linux distribution family's packages, or FreeBSD's (`book/start/install.md` § 2 shows the same rows; a
/// test keeps them equal).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DistroPackages {
    /// `debian`, `fedora`, `arch` or `freebsd`.
    pub family: &'static str,
    /// The first cell of the book's table row.
    pub label: &'static str,
    /// The install command before the package names.
    pub install: &'static str,
    /// The compiler, `pkg-config` and the development headers (`system_packages`).
    pub build: &'static [&'static str],
    /// `vulkaninfo` and `spirv-val` (`diagnostic_tools`).
    pub diagnostic: &'static [&'static str],
}

impl DistroPackages {
    /// The `system_packages` command.
    pub fn build_command(&self) -> String {
        format!("{} {}", self.install, self.build.join(" "))
    }

    /// The `diagnostic_tools` command.
    pub fn diagnostic_command(&self) -> String {
        format!("{} {}", self.install, self.diagnostic.join(" "))
    }
}

/// The distributions the book documents, in its table's order.
pub const DISTRO_PACKAGES: &[DistroPackages] = &[
    DistroPackages {
        family: "debian",
        label: "Debian, Ubuntu",
        install: "sudo apt install",
        build: &[
            "build-essential",
            "pkg-config",
            "libasound2-dev",
            "libudev-dev",
            "libdbus-1-dev",
            "libxkbcommon-dev",
            "libwayland-dev",
            "mesa-vulkan-drivers",
        ],
        diagnostic: &["vulkan-tools", "spirv-tools"],
    },
    DistroPackages {
        family: "fedora",
        label: "Fedora",
        install: "sudo dnf install",
        build: &[
            "gcc",
            "gcc-c++",
            "make",
            "pkgconf-pkg-config",
            "alsa-lib-devel",
            "systemd-devel",
            "dbus-devel",
            "libxkbcommon-devel",
            "wayland-devel",
            "mesa-vulkan-drivers",
        ],
        diagnostic: &["vulkan-tools", "spirv-tools"],
    },
    DistroPackages {
        family: "arch",
        label: "Arch",
        install: "sudo pacman -S --needed",
        build: &[
            "base-devel",
            "pkgconf",
            "alsa-lib",
            "systemd-libs",
            "dbus",
            "libxkbcommon",
            "wayland",
            "vulkan-icd-loader",
        ],
        diagnostic: &["vulkan-tools", "spirv-tools"],
    },
    // The base system has `cc` and neither `sudo` nor `curl` (which setup's downloads run): the
    // command is for a root shell.
    DistroPackages {
        family: "freebsd",
        label: "FreeBSD (as root)",
        install: "pkg install",
        build: &[
            "pkgconf",
            "alsa-lib",
            "libxkbcommon",
            "wayland",
            "vulkan-loader",
            "mesa-dri",
            "curl",
        ],
        diagnostic: &["vulkan-tools", "spirv-tools"],
    },
];

/// The distribution family of `/etc/os-release` text (`ID`, then `ID_LIKE`).
pub fn distro_family(os_release: &str) -> Option<&'static DistroPackages> {
    let field = |key: &str| {
        os_release.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').to_ascii_lowercase())
        })
    };
    let mut ids: Vec<String> = field("ID").into_iter().collect();
    if let Some(like) = field("ID_LIKE") {
        ids.extend(like.split_whitespace().map(str::to_string));
    }
    ids.iter().find_map(|id| {
        let family = match id.as_str() {
            "debian" | "ubuntu" | "linuxmint" | "pop" => "debian",
            "fedora" | "rhel" | "centos" => "fedora",
            "arch" | "manjaro" | "endeavouros" | "cachyos" | "steamos" => "arch",
            "freebsd" => "freebsd",
            _ => return None,
        };
        DISTRO_PACKAGES.iter().find(|d| d.family == family)
    })
}

fn distro_name(os_release: &str) -> String {
    os_release
        .lines()
        .find_map(|l| l.strip_prefix("NAME="))
        .map_or_else(|| "Linux".to_string(), |v| v.trim_matches('"').to_string())
}

/// The `pkg-config` probe of the build headers on `os`.
pub(crate) fn pkg_config_libs(os: &str) -> &'static [&'static str] {
    if os == "freebsd" {
        // FreeBSD's build links neither udev nor the C D-Bus library.
        &["--exists", "alsa", "xkbcommon", "wayland-client"]
    } else {
        PKG_CONFIG_LIBS
    }
}

/// The libraries [`pkg_config_libs`] asks for on Linux.
pub(crate) const PKG_CONFIG_LIBS: &[&str] = &[
    "--exists",
    "alsa",
    "libudev",
    "dbus-1",
    "xkbcommon",
    "wayland-client",
];

fn check_system_packages(ctx: &Ctx) -> StepView {
    let c = Consent::Admin;
    let release = ctx.host.os_release().unwrap_or_default();
    let compiler = ctx.host.probe("cc", &["--version"]).is_some();
    let headers = ctx
        .host
        .probe("pkg-config", pkg_config_libs(ctx.host.os()))
        .is_some();
    let name = distro_name(&release);
    if compiler && headers {
        return StepView::done(c, format!("Compiler and build headers present ({name})"));
    }
    let why = if ctx.host.os() == "freebsd" {
        "the engine links ALSA, xkbcommon and Wayland and draws with Vulkan; setup downloads with curl"
    } else {
        "the engine needs a C/C++ compiler and links ALSA, udev, D-Bus, xkbcommon and Wayland"
    };
    let view = StepView::todo(c, format!("Install the compiler and build headers ({name})"))
        .sizes(None, None, false, None);
    match distro_family(&release) {
        Some(d) => view.command(d.build_command(), why),
        None => view.problem(
            "system_packages_distro_unknown",
            "install a C/C++ compiler, pkg-config and the ALSA, udev, D-Bus, xkbcommon and Wayland development packages with your distribution's package manager (book/start/install.md § 2 lists them for Debian, Fedora and Arch)",
        ),
    }
}

fn check_diagnostic_tools(ctx: &Ctx) -> StepView {
    let c = Consent::Admin;
    let have = ctx.host.probe("spirv-val", &["--version"]).is_some()
        && ctx.host.probe("vulkaninfo", &["--summary"]).is_some();
    let mut view = if have {
        StepView::done(c, "vulkaninfo and spirv-val present")
    } else {
        let release = ctx.host.os_release().unwrap_or_default();
        let view =
            StepView::todo(c, "Optional: install vulkaninfo and spirv-val").sizes(None, None, false, None);
        match distro_family(&release) {
            Some(d) => view.command(
                d.diagnostic_command(),
                "`regia doctor` reads vulkaninfo; shader tests run spirv-val",
            ),
            None => view.problem(
                "system_packages_distro_unknown",
                "install vulkan-tools and spirv-tools with your package manager",
            ),
        }
    };
    view.optional = true;
    view
}

// ---------------------------------------------------------------------------------------------
// GPU driver, platform build tools

fn vendor_page(vendor: u32, os: &str) -> &'static str {
    match (vendor, os) {
        (0x10de, _) => "https://www.nvidia.com/Download/index.aspx",
        (_, "linux") => {
            "your GPU's Vulkan driver from your distribution (Mesa: mesa-vulkan-drivers, vulkan-radeon or vulkan-intel; NVIDIA: the proprietary driver)"
        }
        (_, "freebsd") => {
            "your GPU's Vulkan driver from packages (AMD and Intel: pkg install mesa-dri drm-kmod, then load the kernel module as drm-kmod's message says; NVIDIA: pkg install nvidia-driver)"
        }
        (0x1002, _) => "https://www.amd.com/en/support",
        (0x8086, _) => "https://www.intel.com/content/www/us/en/download-center/home.html",
        (_, "macos") => "macOS includes the Metal driver: install the macOS updates",
        _ => "your GPU vendor's driver page (NVIDIA, AMD or Intel)",
    }
}

fn check_gpu_driver(ctx: &Ctx) -> StepView {
    let c = Consent::Admin;
    let adapters = ctx.host.adapters();
    let os = ctx.host.os();
    let mut view = if let Some(a) = adapters.adapters.iter().find(|a| a.class != DeviceClass::Cpu) {
        StepView::done(c, format!("{} ({}) with a working driver", a.name, a.backend))
    } else if let Some(a) = adapters.adapters.first() {
        StepView::todo(
            c,
            format!(
                "Only a software rasterizer ({}): install your GPU's driver for full speed",
                a.name
            ),
        )
        .command(
            vendor_page(0, os),
            "everything works on the software rasterizer, slowly",
        )
        .problem(
            "gpu_software_only",
            "install or update your GPU's driver, then run regia setup --plan again",
        )
        .sizes(None, None, false, None)
    } else {
        StepView::todo(c, "No GPU adapter answers: install your GPU's driver")
            .command(
                vendor_page(0, os),
                "Regia Engine renders with Vulkan, Direct3D 12 or Metal",
            )
            .problem(
                "gpu_none",
                "install your GPU's driver (on Linux, Mesa's lavapipe works for headless use)",
            )
            .sizes(None, None, false, None)
    };
    view.optional = true;
    view
}

const VSWHERE: &str = r"C:\Program Files (x86)\Microsoft Visual Studio\Installer\vswhere.exe";

fn check_windows_build_tools(ctx: &Ctx) -> StepView {
    let c = Consent::Admin;
    let vswhere = ctx.host.env("ProgramFiles(x86)").map_or_else(
        || VSWHERE.to_string(),
        |p| format!(r"{p}\Microsoft Visual Studio\Installer\vswhere.exe"),
    );
    let found = ctx
        .host
        .probe(
            &vswhere,
            &[
                "-products",
                "*",
                "-requires",
                "Microsoft.VisualStudio.Component.VC.Tools.x86.x64",
                "-property",
                "installationPath",
            ],
        )
        .is_some_and(|out| !out.trim().is_empty());
    if found {
        return StepView::done(c, "Visual Studio Build Tools with the C++ workload present");
    }
    StepView::todo(c, "Install Visual Studio Build Tools with the C++ workload (~2-6 GB, by the installer)")
        .command(
            "winget install --id Microsoft.VisualStudio.2022.BuildTools --override \"--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended\"",
            "Rust on Windows links with the MSVC linker and the Windows SDK",
        )
        .sizes(None, None, false, None)
}

fn check_xcode_clt(ctx: &Ctx) -> StepView {
    let c = Consent::Admin;
    if ctx.host.probe("xcode-select", &["-p"]).is_some() {
        return StepView::done(c, "Xcode command-line tools present");
    }
    StepView::todo(c, "Install the Xcode command-line tools (~1-2 GB, by Apple)")
        .command(
            "xcode-select --install",
            "they provide the linker, the C compiler and git",
        )
        .sizes(None, None, false, None)
}

// ---------------------------------------------------------------------------------------------
// Rust

/// `rust-toolchain.toml`'s `[toolchain]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// `1.99.0`.
    pub channel: String,
    /// `rustfmt`, `clippy`, `rust-src`.
    pub components: Vec<String>,
    /// The targets the file lists (rustup installs them all).
    pub targets: Vec<String>,
}

impl Toolchain {
    /// The pin this `regia` was released with (equal to the repository's `rust-toolchain.toml`; a
    /// test keeps them equal).
    pub fn builtin() -> Self {
        Self {
            channel: "1.99.0".into(),
            components: vec!["rustfmt".into(), "clippy".into(), "rust-src".into()],
            targets: vec![
                "x86_64-unknown-linux-gnu".into(),
                "x86_64-pc-windows-msvc".into(),
                "aarch64-linux-android".into(),
                "x86_64-linux-android".into(),
            ],
        }
    }

    /// Parses `rust-toolchain.toml` text.
    pub fn parse(text: &str) -> Option<Self> {
        let doc: toml::Table = text.parse().ok()?;
        let t = doc.get("toolchain")?.as_table()?;
        let list = |key: &str| -> Vec<String> {
            t.get(key)
                .and_then(toml::Value::as_array)
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default()
        };
        Some(Self {
            channel: t.get("channel")?.as_str()?.to_string(),
            components: list("components"),
            targets: list("targets"),
        })
    }

    /// The engine folder's file, else [`Toolchain::builtin`].
    pub fn for_engine(dir: &Path) -> Self {
        std::fs::read_to_string(dir.join("rust-toolchain.toml"))
            .ok()
            .and_then(|t| Self::parse(&t))
            .unwrap_or_else(Self::builtin)
    }
}

/// Download and installed sizes of the pinned toolchain, measured once per pin and published on
/// `book/agents/setup.md` (rustup's channel manifest states hashes, not sizes): the host
/// toolchain with the `minimal` profile and the three components, then each extra target's
/// standard library (measured with rustup 1.29.3 for 1.99.0 on x86_64 Linux: 140 MB / about
/// 720 MB for the host, 24-30 MB / 123-152 MB per target; the four-target file installs 1.15 GB).
pub const TOOLCHAIN_HOST_DOWNLOAD: u64 = 140 * MB;
/// Installed size of the host toolchain with the three components.
pub const TOOLCHAIN_HOST_DISK: u64 = 720 * MB;
/// Download size of one extra target's standard library.
pub const TOOLCHAIN_TARGET_DOWNLOAD: u64 = 30 * MB;
/// Installed size of one extra target's standard library.
pub const TOOLCHAIN_TARGET_DISK: u64 = 155 * MB;

/// The host's Rust target triple.
pub fn host_triple(os: &str, arch: &str) -> String {
    match os {
        "windows" => format!("{arch}-pc-windows-msvc"),
        "macos" => format!("{arch}-apple-darwin"),
        "freebsd" => format!("{arch}-unknown-freebsd"),
        _ => format!("{arch}-unknown-linux-gnu"),
    }
}

/// The targets the answers need beyond the host's.
fn answer_targets(ctx: &Ctx) -> Vec<String> {
    let mut out = Vec::new();
    if ctx.answers.has_target("android") {
        out.extend([
            "aarch64-linux-android".to_string(),
            "x86_64-linux-android".to_string(),
        ]);
    }
    if ctx.answers.has_target("windows_cross") {
        out.push("x86_64-pc-windows-msvc".into());
    }
    out
}

/// Every target `rust_toolchain` installs: the file's list (rustup reads it in the engine folder),
/// the answers' cross targets, without the host's own.
fn wanted_targets(ctx: &Ctx) -> Vec<String> {
    let host = host_triple(ctx.host.os(), ctx.host.arch());
    let mut out: Vec<String> = Vec::new();
    for t in ctx.toolchain.targets.iter().cloned().chain(answer_targets(ctx)) {
        if t != host && !out.contains(&t) {
            out.push(t);
        }
    }
    out
}

/// `rustup` by name, or under the cargo home setup installed it into.
pub fn rustup_program(ctx: &Ctx) -> Option<String> {
    if ctx.host.probe("rustup", &["--version"]).is_some() {
        return Some("rustup".into());
    }
    let home = cargo_home(ctx.host)?;
    let path = home.join("bin").join(exe(ctx.host.os(), "rustup"));
    let text = path.display().to_string();
    ctx.host.probe(&text, &["--version"]).map(|_| text)
}

/// `cargo` by name, or under the cargo home.
pub fn cargo_program(ctx: &Ctx) -> String {
    if ctx.host.probe("cargo", &["--version"]).is_some() {
        return "cargo".into();
    }
    cargo_home(ctx.host).map_or_else(
        || "cargo".into(),
        |home| {
            home.join("bin")
                .join(exe(ctx.host.os(), "cargo"))
                .display()
                .to_string()
        },
    )
}

/// `CARGO_HOME`, else `~/.cargo`.
pub fn cargo_home(host: &dyn Host) -> Option<PathBuf> {
    host.env("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| super::answers::home(host).map(|h| h.join(".cargo")))
}

/// `RUSTUP_HOME`, else `~/.rustup`.
fn rustup_home(host: &dyn Host) -> Option<PathBuf> {
    host.env("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| super::answers::home(host).map(|h| h.join(".rustup")))
}

fn toolchain_sizes(with_host: bool, targets: usize) -> (u64, u64) {
    let host = u64::from(with_host);
    let n = targets as u64;
    (
        host * TOOLCHAIN_HOST_DOWNLOAD + n * TOOLCHAIN_TARGET_DOWNLOAD,
        host * TOOLCHAIN_HOST_DISK + n * TOOLCHAIN_TARGET_DISK,
    )
}

fn installed_targets(ctx: &Ctx, rustup: &str) -> Vec<String> {
    ctx.host
        .probe(
            rustup,
            &[
                "target",
                "list",
                "--installed",
                "--toolchain",
                &ctx.toolchain.channel,
            ],
        )
        .map(|t| t.lines().map(|l| l.trim().to_string()).collect())
        .unwrap_or_default()
}

fn check_rust_toolchain(ctx: &Ctx) -> StepView {
    let c = Consent::Download;
    let channel = ctx.toolchain.channel.clone();
    let components = ctx.toolchain.components.join(", ");
    let wanted = wanted_targets(ctx);
    let source = Some("https://static.rust-lang.org".to_string());
    let volume = rustup_home(ctx.host);
    if let Some(rustup) = rustup_program(ctx) {
        let has_toolchain = ctx
            .host
            .probe(&rustup, &["toolchain", "list"])
            .is_some_and(|t| t.lines().any(|l| l.trim_start().starts_with(&channel)));
        let have = if has_toolchain {
            installed_targets(ctx, &rustup)
        } else {
            Vec::new()
        };
        let missing: Vec<&String> = wanted.iter().filter(|t| !have.contains(t)).collect();
        if has_toolchain && missing.is_empty() {
            return StepView::done(c, format!("Rust {channel} with {components} and its targets"));
        }
        let (dl, disk) = toolchain_sizes(!has_toolchain, missing.len());
        let mut view = StepView::todo(
            c,
            format!(
                "Rust {channel} with {components}{}",
                if missing.is_empty() {
                    String::new()
                } else {
                    format!(
                        " and the targets {} (rust-toolchain.toml lists them, so rustup installs them all)",
                        missing.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", ")
                    )
                }
            ),
        )
        .sizes(Some(dl), Some(disk), true, volume);
        view.source = source;
        return view;
    }
    let distro = ctx.host.probe("rustc", &["--version"]);
    if let Some(version) = distro
        .as_deref()
        .filter(|v| v.split_whitespace().nth(1) == Some(channel.as_str()))
    {
        let cross: Vec<String> = answer_targets(ctx);
        if cross.is_empty() {
            return StepView::done(
                c,
                format!("Distribution Rust ({version}) matches the pin; desktop builds work without rustup"),
            )
            .problem(
                "rustup_missing",
                "cross targets (Android, Windows) need rustup: https://rustup.rs",
            );
        }
        let mut view = StepView::new(
            StepState::Blocked("rustup".into()),
            c,
            format!("Distribution Rust ({version}) builds desktop games, but the targets {} need rustup", cross.join(", ")),
        )
        .problem(
            "rustup_missing",
            "install rustup at user level (regia setup installs it when no distribution rustc of the pinned version is present; or follow https://rustup.rs) to add the cross targets",
        );
        let (dl, disk) = toolchain_sizes(true, cross.len());
        view = view.sizes(Some(dl), Some(disk), true, volume);
        return view;
    }
    let (dl, disk) = toolchain_sizes(true, wanted.len());
    let mut view = StepView::todo(
        c,
        format!(
            "Install rustup (user level) and Rust {channel} with {components}{}",
            if wanted.is_empty() {
                String::new()
            } else {
                format!(" and the targets {}", wanted.join(", "))
            }
        ),
    )
    .sizes(Some(dl + 10 * MB), Some(disk + 20 * MB), true, volume);
    view.source = source;
    if let Some(v) = distro {
        view.why = Some(format!(
            "the distribution's {v} is not the pinned {channel}; rustup installs beside it and does not remove it"
        ));
    }
    view
}

fn run_rust_toolchain(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let rustup = match rustup_program(ctx) {
        Some(r) => r,
        None => {
            let r = install_rustup(ctx)?;
            installed.push(Installed {
                kind: "rustup",
                path: cargo_home(ctx.host),
                value: None,
            });
            r
        }
    };
    let had = ctx.host.probe(&rustup, &["toolchain", "list"]).is_some_and(|t| {
        t.lines()
            .any(|l| l.trim_start().starts_with(&ctx.toolchain.channel))
    });
    let mut args: Vec<String> = vec![
        "toolchain".into(),
        "install".into(),
        ctx.toolchain.channel.clone(),
        "--profile".into(),
        "minimal".into(),
    ];
    for c in &ctx.toolchain.components {
        args.extend(["--component".into(), c.clone()]);
    }
    let targets = wanted_targets(ctx);
    for t in &targets {
        args.extend(["--target".into(), t.clone()]);
    }
    ok_stdout(ctx.host, CommandSpec::action(&rustup, &args))?;
    if !had {
        installed.push(Installed {
            kind: "toolchain",
            path: None,
            value: Some(ctx.toolchain.channel.clone()),
        });
    }
    for t in targets {
        installed.push(Installed {
            kind: "rust_target",
            path: None,
            value: Some(t),
        });
    }
    Ok(format!("installed Rust {}", ctx.toolchain.channel))
}

/// Downloads `rustup-init` for the host, checks it against the published `.sha256`, and runs it
/// at user level without touching the shell profile (the `path` step does that, with consent).
fn install_rustup(ctx: &Ctx) -> Result<String, SetupError> {
    let os = ctx.host.os();
    let triple = host_triple(os, ctx.host.arch());
    let name = exe(os, "rustup-init");
    let url = format!("https://static.rust-lang.org/rustup/dist/{triple}/{name}");
    let dir = ctx.host.config_dir()?.join("downloads");
    let dest = dir.join(&name);
    let sum_file = dir.join(format!("{name}.sha256"));
    super::download::fetch(ctx.host, &format!("{url}.sha256"), &sum_file)?;
    let expected = std::fs::read_to_string(&sum_file)
        .ok()
        .and_then(|t| t.split_whitespace().next().map(str::to_ascii_lowercase))
        .ok_or_else(|| {
            SetupError::new(
                "download_failed",
                format!("{url}.sha256 is empty"),
                "try again later",
            )
        })?;
    super::download::fetch_checked(ctx.host, &url, &dest, &super::download::Expect::Sha256(expected))?;
    let _ = std::fs::remove_file(&sum_file);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755));
    }
    let args: Vec<String> = [
        "-y",
        "--no-modify-path",
        "--default-toolchain",
        "none",
        "--profile",
        "minimal",
    ]
    .iter()
    .map(|s| (*s).to_string())
    .collect();
    ok_stdout(ctx.host, CommandSpec::action(dest.display().to_string(), &args))?;
    let _ = std::fs::remove_file(&dest);
    let home = cargo_home(ctx.host).ok_or_else(|| {
        SetupError::new(
            "setup_step_failed",
            "no home directory for rustup",
            "set HOME (USERPROFILE on Windows)",
        )
    })?;
    Ok(home.join("bin").join(exe(os, "rustup")).display().to_string())
}

// ---------------------------------------------------------------------------------------------
// Engine

/// One archive of the release hash list (`regia-release-hashes.txt`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseFile {
    /// File name.
    pub name: String,
    /// Size in bytes.
    pub size: u64,
    /// SHA-256, lowercase hex.
    pub sha256: String,
    /// BLAKE3, lowercase hex.
    pub blake3: String,
}

/// The release hash list file name.
pub const RELEASE_INDEX: &str = "regia-release-hashes.txt";

/// Parses the release hash list: one archive per line, `<size> <sha256> <blake3> <file name>`,
/// `#` comments (the provisional layout until the release tooling publishes tools archives).
pub fn parse_release_index(text: &str) -> Vec<ReleaseFile> {
    text.lines()
        .map(|l| l.split('#').next().unwrap_or("").trim())
        .filter(|l| !l.is_empty())
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let size = f.next()?.parse().ok()?;
            let sha256 = f.next()?.to_ascii_lowercase();
            let blake3 = f.next()?.to_ascii_lowercase();
            let name = f.next()?.to_string();
            // Reject any path separator or parent traversal before joining onto search folders.
            let mut comps = Path::new(&name).components();
            let single_normal = matches!(comps.next(), Some(std::path::Component::Normal(_)))
                && comps.next().is_none()
                && !name.contains('/')
                && !name.contains('\\');
            if !single_normal {
                return None;
            }
            Some(ReleaseFile {
                size,
                sha256,
                blake3,
                name,
            })
        })
        .collect()
}

/// The tools archive name for a version and triple.
pub fn tools_archive_name(version: &str, triple: &str, os: &str) -> String {
    let ext = if os == "windows" { "zip" } else { "tar.gz" };
    format!("regia-tools-{version}-{triple}.{ext}")
}

fn check_engine_archive(ctx: &Ctx) -> StepView {
    let c = Consent::Download;
    if ctx.answers.install_from != "release" {
        return StepView::skipped(c, "Building from source (install_from = source)");
    }
    let dir = &ctx.answers.engine_dir;
    if regia_cli::new_project::is_engine_dir(dir)
        && dir.join("bin").join(exe(ctx.host.os(), "regia")).is_file()
    {
        let found = std::fs::read_to_string(dir.join("bin").join("VERSION"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(found) = found
            && found != regia_core::engine_version::CURRENT.to_string()
        {
            return StepView::todo(
                c,
                format!(
                    "Replace mismatched tools ({found} != {}) in {}",
                    regia_core::engine_version::CURRENT,
                    dir.display()
                ),
            )
            .problem(
                "engine_version_mismatch",
                format!(
                    "bin/VERSION in {} is {found}, expected {}",
                    dir.display(),
                    regia_core::engine_version::CURRENT
                ),
            );
        }
        return StepView::done(c, format!("Engine and tools in {}", dir.display()));
    }
    let version = regia_core::engine_version::CURRENT.to_string();
    let triple = host_triple(ctx.host.os(), ctx.host.arch());
    let tools = tools_archive_name(&version, &triple, ctx.host.os());
    let source = format!("regia-engine-{version}.tar.gz");
    let index = ctx.answers.release_index.clone().unwrap_or_default();
    let size = |name: &str| index.iter().find(|f| f.name == name).map(|f| f.size);
    let (Some(t), Some(s)) = (size(&tools), size(&source)) else {
        if let Some(base) = ctx.host.env(RELEASE_BASE_URL_ENV) {
            let mut view = StepView::todo(
                c,
                format!(
                    "Download release index, {source} and {tools} into {}",
                    dir.display()
                ),
            )
            .sizes(None, None, false, Some(dir.clone()));
            view.source = Some(base);
            return view;
        }
        return StepView::todo(
            c,
            format!("Download the engine and tools archives into {}", dir.display()),
        )
        .sizes(None, None, false, Some(dir.clone()))
        .problem(
            "archive_no_tools_for_host",
            format!("no {tools} is published for this host: set install_from=source"),
        );
    };
    let mut view = StepView::todo(
        c,
        format!("Download and verify {source} and {tools} into {}", dir.display()),
    )
    .sizes(Some(t + s), Some((t + s) * 4), false, Some(dir.clone()));
    view.source = Some(
        ctx.host
            .env(RELEASE_BASE_URL_ENV)
            .unwrap_or_else(|| "the release host".into()),
    );
    view
}

/// Environment variable naming a base URL for downloading release archives (`engine_archive`).
pub const RELEASE_BASE_URL_ENV: &str = "REGIA_RELEASE_BASE_URL";

/// Checks, downloads (when `REGIA_RELEASE_BASE_URL` is configured), verifies by BLAKE3+size, and
/// unpacks the release engine source archive and host tools archive into `engine_dir` through an
/// atomic sibling stage with rollback on error (ADR-13679).
fn run_engine_archive(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let engine = &ctx.answers.engine_dir;
    let version = regia_core::engine_version::CURRENT.to_string();
    let triple = host_triple(ctx.host.os(), ctx.host.arch());
    let tools_name = tools_archive_name(&version, &triple, ctx.host.os());
    let source_name = format!("regia-engine-{version}.tar.gz");

    let mut dirs: Vec<PathBuf> = vec![engine.clone()];
    dirs.extend(engine.parent().map(Path::to_path_buf));
    dirs.extend(ctx.host.regia_exe().parent().map(Path::to_path_buf));

    // The swap deletes the folder it replaces, so only an earlier unpacked release may be replaced.
    // A source checkout also holds `crates/regia`: its history and local edits must never be
    // deleted, even when a release build put a `bin/regia` into it. `.git` is a file in a worktree.
    if engine.join(".git").exists() {
        return Err(SetupError::new(
            "engine_dir_not_empty",
            format!("{} is a source checkout (it has .git)", engine.display()),
            "choose an empty or new folder with `regia setup answers set engine_dir=...`",
        ));
    }
    let unpacked_release = regia_cli::new_project::is_engine_dir(engine)
        && engine.join("bin").join(exe(ctx.host.os(), "regia")).is_file();
    // Refuse unpacking into a non-empty folder containing unrelated files.
    if engine.is_dir() && !unpacked_release {
        let allowed = [RELEASE_INDEX, source_name.as_str(), tools_name.as_str()];
        let unexpected = std::fs::read_dir(engine)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .any(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                !allowed.iter().any(|ok| *ok == name)
            });
        if unexpected {
            return Err(SetupError::new(
                "engine_dir_not_empty",
                format!("{} already holds other files", engine.display()),
                "choose an empty or new folder with `regia setup answers set engine_dir=...`",
            ));
        }
    }

    let base_url = ctx.host.env(RELEASE_BASE_URL_ENV);
    let dl_dir = ctx.host.config_dir()?.join("downloads");

    // Resolve the release index: use the local index if it lists both archives, otherwise fetch
    // `regia-release-hashes.txt` from `REGIA_RELEASE_BASE_URL` into the downloads cache.
    let mut fetched_index_text: Option<String> = None;
    let mut index = ctx.answers.release_index.clone().unwrap_or_default();
    let has_both = |idx: &[ReleaseFile]| {
        idx.iter().any(|f| f.name == source_name) && idx.iter().any(|f| f.name == tools_name)
    };
    if !has_both(&index)
        && let Some(base) = base_url.as_deref()
    {
        let idx_url = format!("{}/{}", base.trim_end_matches('/'), RELEASE_INDEX);
        let idx_dest = dl_dir.join(RELEASE_INDEX);
        super::download::fetch(ctx.host, &idx_url, &idx_dest)?;
        let text = std::fs::read_to_string(&idx_dest).map_err(|err| {
            SetupError::new(
                "download_failed",
                format!("cannot read downloaded {}: {err}", idx_dest.display()),
                "run the step again",
            )
        })?;
        index = parse_release_index(&text);
        fetched_index_text = Some(text);
    }

    // Verify any already-downloaded local archives against the release index first; delete bad ones.
    for file in &index {
        let Some(path) = dirs.iter().map(|d| d.join(&file.name)).find(|p| p.is_file()) else {
            continue;
        };
        let expect = super::download::Expect::Blake3 {
            hash: file.blake3.clone(),
            size: file.size,
        };
        if !super::download::matches(&path, &expect) {
            let _ = std::fs::remove_file(&path);
            return Err(SetupError::new(
                "download_hash_mismatch",
                format!(
                    "{} does not match regia-release-hashes.txt; it was deleted",
                    path.display()
                ),
                "download the archive again from the release host",
            ));
        }
    }

    let Some(source_entry) = index.iter().find(|f| f.name == source_name) else {
        return Err(SetupError::new(
            "archive_no_tools_for_host",
            format!("{source_name} is not listed in regia-release-hashes.txt"),
            "set install_from=source or provide regia-release-hashes.txt from the release",
        ));
    };
    let Some(tools_entry) = index.iter().find(|f| f.name == tools_name) else {
        return Err(SetupError::new(
            "archive_no_tools_for_host",
            format!("no {tools_name} is listed in regia-release-hashes.txt for this host"),
            "set install_from=source",
        ));
    };

    let resolve_archive = |entry: &ReleaseFile| -> Result<PathBuf, SetupError> {
        if let Some(existing) = dirs.iter().map(|d| d.join(&entry.name)).find(|p| p.is_file()) {
            return Ok(existing);
        }
        let Some(base) = base_url.as_deref() else {
            return Err(SetupError::new(
                "archive_no_tools_for_host",
                format!(
                    "{} is not downloaded and {RELEASE_BASE_URL_ENV} is not set",
                    entry.name
                ),
                "download the release archives beside regia-release-hashes.txt, set REGIA_RELEASE_BASE_URL, or answer install_from=source",
            ));
        };
        let url = format!("{}/{}", base.trim_end_matches('/'), entry.name);
        let dest = dl_dir.join(&entry.name);
        let expect = super::download::Expect::Blake3 {
            hash: entry.blake3.clone(),
            size: entry.size,
        };
        super::download::fetch_checked(ctx.host, &url, &dest, &expect)?;
        Ok(dest)
    };

    let source_path = resolve_archive(source_entry)?;
    let tools_path = resolve_archive(tools_entry)?;

    // Unpack and validate completely inside a sibling staging directory before touching `engine`.
    // Any unpack or validation failure drops `stage`, leaving a fresh `engine` absent and an
    // existing `engine` untouched.
    let stage = super::archive::StageDir::beside(engine, "engine")?;
    super::archive::unpack_archive(&source_path, stage.path(), true, None)?;
    let bin_dir = stage.path().join("bin");
    super::archive::unpack_archive(&tools_path, &bin_dir, true, Some("bin"))?;

    // Check optional tools VERSION marker against the source/current version.
    if let Ok(tools_ver) = std::fs::read_to_string(bin_dir.join("VERSION")) {
        let tools_ver = tools_ver.trim();
        if !tools_ver.is_empty() && tools_ver != version {
            return Err(SetupError::new(
                "engine_version_mismatch",
                format!("tools archive version `{tools_ver}` does not match engine version `{version}`"),
                "download both archives from the same release",
            ));
        }
    }
    if !regia_cli::new_project::is_engine_dir(stage.path())
        || !bin_dir.join(exe(ctx.host.os(), "regia")).is_file()
    {
        return Err(SetupError::new(
            "setup_step_failed",
            format!(
                "unpacked archives in {} did not produce a complete engine checkout and bin/regia",
                engine.display()
            ),
            "check the release archives against regia-release-hashes.txt",
        ));
    }
    // Keep the release index inside the committed engine folder for future plan checks.
    if let Some(text) = fetched_index_text {
        let _ = std::fs::write(stage.path().join(RELEASE_INDEX), text);
    } else if engine.join(RELEASE_INDEX).is_file() && !stage.path().join(RELEASE_INDEX).is_file() {
        let _ = std::fs::copy(engine.join(RELEASE_INDEX), stage.path().join(RELEASE_INDEX));
    }

    stage.commit_replace(engine)?;
    installed.push(Installed {
        kind: "engine_dir",
        path: Some(engine.clone()),
        value: Some(version),
    });
    Ok(format!("unpacked engine and tools into {}", engine.display()))
}

/// The folder the tools are run from: `<engine>/bin` (release) or the cargo target's `release/`.
pub fn tools_bin_dir(ctx: &Ctx) -> PathBuf {
    let engine = &ctx.answers.engine_dir;
    if ctx.answers.install_from == "release" {
        return engine.join("bin");
    }
    cargo_target_dir(ctx, engine).join("release")
}

/// Where cargo builds for a build run in `base` (the engine or a project) on this host: one rule
/// for the tools' folder and the warm build's check (`CARGO_TARGET_DIR`, then
/// `CARGO_BUILD_TARGET_DIR`, else `base/target`; `regia run --json` uses it too).
pub fn cargo_target_dir(ctx: &Ctx, base: &Path) -> PathBuf {
    crate::commands::run::cargo_target_dir(&|key| ctx.host.env(key), base)
}

fn registry_crates(engine: &Path) -> usize {
    std::fs::read_to_string(engine.join("Cargo.lock"))
        .map(|t| {
            t.lines()
                .filter(|l| l.starts_with("source = \"registry+"))
                .count()
        })
        .unwrap_or(0)
}

/// Average compressed crate size used for the first build's download estimate.
pub const CRATE_DOWNLOAD_ESTIMATE: u64 = 350_000;
/// Disk used by a release build of the tools (target folder), estimated.
pub const BUILD_TOOLS_DISK_ESTIMATE: u64 = 9 * GB;
/// Disk used by a first debug build of a template project, estimated.
pub const WARM_BUILD_DISK_ESTIMATE: u64 = 6 * GB;

fn check_build_tools(ctx: &Ctx) -> StepView {
    let c = Consent::Download;
    if ctx.answers.install_from != "source" {
        return StepView::skipped(c, "Prebuilt tools (install_from = release)");
    }
    let bin = tools_bin_dir(ctx);
    let os = ctx.host.os();
    if bin.join(exe(os, "regia")).is_file() && bin.join(exe(os, "regia-editor")).is_file() {
        return StepView::done(c, format!("regia and regia-editor built in {}", bin.display()));
    }
    let crates = registry_crates(&ctx.answers.engine_dir) as u64;
    let mut view = StepView::todo(
        c,
        format!(
            "Build regia and regia-editor (release) in {}",
            ctx.answers.engine_dir.display()
        ),
    )
    .sizes(
        Some(crates * CRATE_DOWNLOAD_ESTIMATE),
        Some(BUILD_TOOLS_DISK_ESTIMATE),
        true,
        Some(ctx.answers.engine_dir.clone()),
    );
    view.source = Some("https://crates.io (the locked crates of Cargo.lock)".into());
    view
}

fn run_build_tools(ctx: &Ctx, _installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let args: Vec<String> = ["build", "--release", "-p", "regia_cli", "-p", "regia_editor"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let jobs = ctx.answers.build_jobs.to_string();
    ok_stdout(
        ctx.host,
        CommandSpec::action(cargo_program(ctx), &args)
            .in_dir(&ctx.answers.engine_dir)
            .with_env("CARGO_BUILD_JOBS", &jobs),
    )?;
    Ok(format!("built the tools in {}", tools_bin_dir(ctx).display()))
}

// ---------------------------------------------------------------------------------------------
// PATH

/// The marker every profile line carries.
pub const PROFILE_MARKER: &str = "# added by regia setup";

/// The shell profile file and the line `path` adds for `dirs`, or `None` for an unknown shell.
pub fn profile_line(host: &dyn Host, dirs: &[PathBuf]) -> Option<(PathBuf, String)> {
    let home = super::answers::home(host)?;
    let shell = host
        .env("SHELL")
        .map(|s| super::host::base_name(&s))
        .unwrap_or_default();
    let joined = |sep: &str| {
        dirs.iter()
            .map(|d| d.display().to_string())
            .collect::<Vec<_>>()
            .join(sep)
    };
    match shell.as_str() {
        "bash" => {
            let file = if host.os() == "macos" {
                ".bash_profile"
            } else {
                ".bashrc"
            };
            Some((
                home.join(file),
                format!("export PATH=\"{}:$PATH\" {PROFILE_MARKER}", joined(":")),
            ))
        }
        "zsh" => {
            let dir = host.env("ZDOTDIR").map_or(home, PathBuf::from);
            Some((
                dir.join(".zshrc"),
                format!("export PATH=\"{}:$PATH\" {PROFILE_MARKER}", joined(":")),
            ))
        }
        "fish" => {
            let config = host
                .env("XDG_CONFIG_HOME")
                .map_or_else(|| home.join(".config"), PathBuf::from);
            let quoted = dirs
                .iter()
                .map(|d| format!("\"{}\"", d.display()))
                .collect::<Vec<_>>()
                .join(" ");
            Some((
                config.join("fish/conf.d/regia.fish"),
                format!("set -gx PATH {quoted} $PATH {PROFILE_MARKER}"),
            ))
        }
        _ => None,
    }
}

fn path_dirs(ctx: &Ctx) -> Vec<PathBuf> {
    let mut dirs = vec![tools_bin_dir(ctx)];
    if ctx.state.installed.iter().any(|i| i.kind == "rustup")
        && let Some(home) = cargo_home(ctx.host)
    {
        dirs.push(home.join("bin"));
    }
    for item in &ctx.state.installed {
        let Some(path) = &item.path else { continue };
        match item.kind.as_str() {
            "android_sdk" | "jdk" | "gradle" => {
                let bin = path.join("bin");
                if bin.is_dir() && !dirs.contains(&bin) {
                    dirs.push(bin);
                }
            }
            "zig" if path.is_dir() && !dirs.contains(path) => {
                dirs.push(path.clone());
            }
            _ => {}
        }
    }
    dirs
}

fn on_env_path(ctx: &Ctx, dir: &Path) -> bool {
    let sep = if ctx.host.os() == "windows" { ';' } else { ':' };
    ctx.host
        .env("PATH")
        .is_some_and(|p| p.split(sep).any(|e| Path::new(e) == dir))
}

/// Command the user can paste to prepend `dirs` to the Windows user Path.
///
/// The script is UTF-16LE base64 (`-EncodedCommand`). A quote, dollar or backtick in a
/// directory stays inside the script as data. The setup run path does not paste this string:
/// it writes the new Path through `REGIA_SETUP_NEW_PATH`.
pub(super) fn windows_path_command(dirs: &[PathBuf]) -> String {
    let mut joined = dirs
        .iter()
        .map(|d| d.display().to_string())
        .collect::<Vec<_>>()
        .join(";");
    joined.push(';');
    // `'` is the only character that ends a PowerShell single-quoted literal; it is written twice.
    let quoted = format!("'{}'", joined.replace('\'', "''"));
    let script = format!(
        "[Environment]::SetEnvironmentVariable('Path', {quoted} + [Environment]::GetEnvironmentVariable('Path', 'User'), 'User')"
    );
    let mut utf16le = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        utf16le.extend_from_slice(&unit.to_le_bytes());
    }
    use base64::Engine as _;
    let encoded = base64::engine::general_purpose::STANDARD.encode(&utf16le);
    format!("powershell -NoProfile -EncodedCommand {encoded}")
}

fn windows_path_contains(path_list: &str, dir: &Path) -> bool {
    let want = dir
        .display()
        .to_string()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    path_list
        .split(';')
        .any(|entry| entry.trim().trim_end_matches(['\\', '/']).to_ascii_lowercase() == want)
}

pub(super) fn windows_user_path(host: &dyn Host) -> Option<String> {
    host.probe(
        "powershell",
        &[
            "-NoProfile",
            "-Command",
            "[Environment]::GetEnvironmentVariable('Path', 'User')",
        ],
    )
}

fn check_path(ctx: &Ctx) -> StepView {
    let c = Consent::WriteOutside;
    let dirs = path_dirs(ctx);
    if dirs.iter().all(|d| on_env_path(ctx, d)) {
        return StepView::done(c, format!("{} is on PATH", dirs[0].display()));
    }
    if ctx.host.os() == "windows" {
        if let Some(user_path) = windows_user_path(ctx.host)
            && dirs.iter().all(|d| windows_path_contains(&user_path, d))
        {
            return StepView::done(
                c,
                format!("{} is in your user Path (open a new terminal)", dirs[0].display()),
            );
        }
        return StepView::todo(c, format!("Add {} to your user Path", dirs[0].display()))
            .command(windows_path_command(&dirs), "so a new terminal finds regia");
    }
    match profile_line(ctx.host, &dirs) {
        Some((file, line)) => {
            let present = std::fs::read_to_string(&file).is_ok_and(|t| t.lines().any(|l| l.trim() == line));
            if present {
                StepView::done(
                    c,
                    format!("{} adds the tools to PATH (open a new terminal)", file.display()),
                )
            } else {
                let mut view = StepView::todo(c, format!("Add `{line}` to {}", file.display()));
                view.why = Some("so a new terminal finds regia".into());
                view
            }
        }
        None => StepView::todo(c, format!("Add {} to PATH", dirs[0].display())).problem(
            "path_profile_unknown",
            format!(
                "your shell's profile is not one regia setup knows: add {} to PATH in it yourself",
                dirs.iter()
                    .map(|d| d.display().to_string())
                    .collect::<Vec<_>>()
                    .join(" and ")
            ),
        ),
    }
}

fn run_path(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let dirs = path_dirs(ctx);
    let unknown =
        |fix: String| SetupError::new("path_profile_unknown", "no shell profile this step knows", fix);
    if ctx.host.os() == "windows" {
        // A failed Get is not an empty Path: writing from "" would replace the user's Path.
        let Some(existing) = windows_user_path(ctx.host) else {
            return Err(SetupError::new(
                "setup_step_failed",
                "cannot read the Windows user Path",
                "check that PowerShell can read [Environment]::GetEnvironmentVariable('Path', 'User') and retry",
            ));
        };
        let missing: Vec<String> = dirs
            .iter()
            .filter(|d| !windows_path_contains(&existing, d))
            .map(|d| d.display().to_string())
            .collect();
        if !missing.is_empty() {
            let added = missing.join(";");
            let updated = if existing.trim().is_empty() {
                added.clone()
            } else {
                // Entries the user has, empty ones included, stay exactly as they are.
                format!("{added};{existing}")
            };
            let args: Vec<String> = vec![
                "-NoProfile".into(),
                "-Command".into(),
                "[Environment]::SetEnvironmentVariable('Path', $env:REGIA_SETUP_NEW_PATH, 'User')".into(),
            ];
            ok_stdout(
                ctx.host,
                CommandSpec::action("powershell", &args).with_env("REGIA_SETUP_NEW_PATH", &updated),
            )?;
            installed.push(Installed {
                kind: "windows_user_path",
                path: None,
                value: Some(added),
            });
        }
        return Ok(format!(
            "added {} to your Windows user Path (open a new terminal)",
            dirs[0].display()
        ));
    }
    let Some((file, line)) = profile_line(ctx.host, &dirs) else {
        return Err(unknown(format!(
            "add {} to PATH in your shell's profile",
            dirs.iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(" and ")
        )));
    };
    let mut text = std::fs::read_to_string(&file).unwrap_or_default();
    if !text.lines().any(|l| l.trim() == line) {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(&line);
        text.push('\n');
        super::state::write_atomic(&file, text.as_bytes()).map_err(|err| {
            SetupError::new(
                "setup_step_failed",
                format!("cannot write {}: {err}", file.display()),
                "check the file's permissions",
            )
        })?;
    }
    installed.push(Installed {
        kind: "profile_line",
        path: Some(file.clone()),
        value: Some(line),
    });
    Ok(format!(
        "added the tools to PATH in {} (open a new terminal)",
        file.display()
    ))
}

// ---------------------------------------------------------------------------------------------
// Android, Windows cross, Deck

/// Environment variable naming a base URL for downloading third-party toolchain archives
/// (`android_sdk`, `jdk`, `gradle`, `zig`) together with `<archive>.sha256` sidecars.
pub const TOOLCHAIN_BASE_URL_ENV: &str = "REGIA_TOOLCHAIN_BASE_URL";

/// Pinned Android SDK command-line tools revision.
const ANDROID_CMDLINE_REV: &str = "11076708";
/// Pinned Gradle version installed by the `gradle` step.
const GRADLE_VERSION: &str = "8.10.2";
/// Pinned Zig version installed by the `deck` step.
const ZIG_VERSION: &str = "0.14.1";

/// User-level folder where `regia setup` installs managed third-party toolchains (`jdk`,
/// `gradle`, `zig`), so it never touches system directories or user-managed installs.
pub fn managed_tools_dir(host: &dyn Host) -> Option<PathBuf> {
    match host.os() {
        "windows" => host
            .env("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| super::answers::home(host).map(|h| h.join("AppData").join("Local")))
            .map(|d| d.join("Regia").join("tools")),
        "macos" => super::answers::home(host).map(|h| h.join("Regia").join("tools")),
        _ => host
            .env("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|d| d.is_absolute())
            .or_else(|| super::answers::home(host).map(|h| h.join(".local").join("share")))
            .map(|d| d.join("regia").join("tools")),
    }
}

/// Default user-level Android SDK folder when neither `ANDROID_HOME` nor `ANDROID_SDK_ROOT` is set.
fn default_android_sdk_dir(host: &dyn Host) -> Option<PathBuf> {
    match host.os() {
        "windows" => host
            .env("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| super::answers::home(host).map(|h| h.join("AppData").join("Local")))
            .map(|d| d.join("Android").join("Sdk")),
        "macos" => super::answers::home(host).map(|h| h.join("Library").join("Android").join("sdk")),
        _ => super::answers::home(host).map(|h| h.join("Android").join("Sdk")),
    }
}

fn android_skip(ctx: &Ctx) -> Option<StepView> {
    (!ctx.answers.has_target("android"))
        .then(|| StepView::skipped(Consent::Download, "Android is not a target (targets)"))
}

fn sdk_dir(ctx: &Ctx) -> Option<PathBuf> {
    ctx.host
        .env("ANDROID_HOME")
        .or_else(|| ctx.host.env("ANDROID_SDK_ROOT"))
        .map(PathBuf::from)
        .or_else(|| default_android_sdk_dir(ctx.host).filter(|d| d.is_dir()))
}

fn target_sdk_dir(ctx: &Ctx) -> Result<PathBuf, SetupError> {
    ctx.host
        .env("ANDROID_HOME")
        .or_else(|| ctx.host.env("ANDROID_SDK_ROOT"))
        .map(PathBuf::from)
        .or_else(|| default_android_sdk_dir(ctx.host))
        .ok_or_else(|| {
            SetupError::new(
                "setup_step_failed",
                "no home directory for the Android SDK",
                "set HOME (USERPROFILE on Windows) or ANDROID_HOME",
            )
        })
}

fn bat(os: &str, name: &str) -> String {
    if os == "windows" {
        format!("{name}.bat")
    } else {
        name.to_string()
    }
}

struct ToolchainSpec {
    label: &'static str,
    installed_kind: &'static str,
    installed_value: String,
    archive_name: String,
    default_url: String,
    url_env: &'static str,
    sha256_env: &'static str,
    dest: PathBuf,
    expected_rel_bin: PathBuf,
}

/// Whether `name` is the plain file name of an archive this step can unpack.
///
/// The name comes from a vendor's document or URL and is joined onto the download folder, so a
/// name with a separator, a drive or a parent step is refused.
pub(super) fn is_archive_file_name(name: &str) -> bool {
    if name.contains(['/', '\\', ':', '\0']) {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".tar.gz")
        || lower.ends_with(".tgz")
        || lower.ends_with(".tar.xz")
        || lower.ends_with(".zip")
        || lower.ends_with(".tar")
}

/// Last path segment of `url` when it is an archive name; otherwise `fallback`.
///
/// Query strings are stripped. The Adoptium binary endpoint ends in `eclipse`, which is not an
/// archive name, so the caller supplies the managed archive name instead.
pub(super) fn local_archive_file_name(url: &str, fallback: &str) -> String {
    let segment = url.split('?').next().unwrap_or("");
    let name = segment.rsplit('/').next().unwrap_or("");
    if is_archive_file_name(name) {
        name.to_string()
    } else {
        fallback.to_string()
    }
}

fn valid_sha256_hex(text: &str) -> Option<String> {
    let hash = text.trim().to_ascii_lowercase();
    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hash)
    } else {
        None
    }
}

/// Adoptium latest-assets document: `(link, sha256, archive file name)` from the first asset.
///
/// The assets list carries `package.link`, `package.name` and `package.checksum`. The binary
/// endpoint's last segment is `eclipse` and `{that url}.sha256` is not a checksum file.
pub(super) fn parse_adoptium_asset(text: &str) -> Option<(String, String, String)> {
    let value: Value = serde_json::from_str(text).ok()?;
    let package = value.as_array()?.first()?.pointer("/binary/package")?;
    let link = package.get("link")?.as_str()?.to_string();
    let name = package.get("name")?.as_str()?;
    if !is_archive_file_name(name) {
        return None;
    }
    let checksum = valid_sha256_hex(package.get("checksum")?.as_str()?)?;
    Some((link, checksum, name.to_string()))
}

/// Zig download index entry for `version` and `{arch}-{os}`: `(tarball url, shasum)`.
///
/// Index keys are `{arch}-{os}` (for example `x86_64-linux`). The tarball name follows that
/// order. The index publishes `shasum`; there is no `.sha256` file beside the tarball.
pub(super) fn parse_zig_index(text: &str, version: &str, target: &str) -> Option<(String, String)> {
    let value: Value = serde_json::from_str(text).ok()?;
    let entry = value.get(version)?.get(target)?;
    let url = entry.get("tarball")?.as_str()?.to_string();
    if !is_archive_file_name(&local_archive_file_name(&url, "")) {
        return None;
    }
    let sha = valid_sha256_hex(entry.get("shasum")?.as_str()?)?;
    Some((url, sha))
}

fn adoptium_assets_url(os: &str, arch: &str) -> String {
    let adoptium_os = match os {
        "macos" => "mac",
        other => other,
    };
    let adoptium_arch = match arch {
        "x86_64" => "x64",
        other => other,
    };
    format!(
        "https://api.adoptium.net/v3/assets/latest/21/hotspot?architecture={adoptium_arch}&image_type=jdk&os={adoptium_os}&vendor=eclipse"
    )
}

fn fetch_vendor_text(host: &dyn Host, url: &str, file_name: &str) -> Result<String, SetupError> {
    let dest = host.config_dir()?.join("downloads").join(file_name);
    super::download::fetch(host, url, &dest)?;
    let text = match std::fs::read_to_string(&dest) {
        Ok(text) => text,
        Err(err) => {
            let _ = std::fs::remove_file(&dest);
            return Err(SetupError::new(
                "download_failed",
                format!("cannot read {url}: {err}"),
                "check the network connection and run the step again",
            ));
        }
    };
    let _ = std::fs::remove_file(&dest);
    Ok(text)
}

struct ResolvedToolchain {
    url: String,
    file_name: String,
    /// Set when the digest is already known. `None` means fetch `{url}.sha256`.
    sha256: Option<String>,
}

fn sha_from_env(host: &dyn Host, key: &str) -> Option<String> {
    host.env(key).map(|h| h.trim().to_ascii_lowercase())
}

fn resolve_toolchain(ctx: &Ctx, spec: &ToolchainSpec) -> Result<ResolvedToolchain, SetupError> {
    if let Some(explicit) = ctx.host.env(spec.url_env) {
        return Ok(ResolvedToolchain {
            file_name: local_archive_file_name(&explicit, &spec.archive_name),
            sha256: sha_from_env(ctx.host, spec.sha256_env),
            url: explicit,
        });
    }
    if let Some(base) = ctx.host.env(TOOLCHAIN_BASE_URL_ENV) {
        let url = format!("{}/{}", base.trim_end_matches('/'), spec.archive_name);
        return Ok(ResolvedToolchain {
            url,
            file_name: spec.archive_name.clone(),
            sha256: sha_from_env(ctx.host, spec.sha256_env),
        });
    }
    match spec.label {
        "jdk" => {
            let index = adoptium_assets_url(ctx.host.os(), ctx.host.arch());
            let text = fetch_vendor_text(ctx.host, &index, "adoptium-jdk-21.json")?;
            let (link, checksum, name) = parse_adoptium_asset(&text).ok_or_else(|| {
                SetupError::new(
                    "download_failed",
                    "Adoptium assets list did not contain a JDK archive link, name and SHA-256",
                    "set REGIA_JDK_URL to an archive and REGIA_JDK_SHA256 to its digest, or set REGIA_TOOLCHAIN_BASE_URL",
                )
            })?;
            Ok(ResolvedToolchain {
                url: link,
                file_name: name,
                sha256: Some(sha_from_env(ctx.host, spec.sha256_env).unwrap_or(checksum)),
            })
        }
        "zig" => {
            let index = "https://ziglang.org/download/index.json";
            let text = fetch_vendor_text(ctx.host, index, "zig-download-index.json")?;
            let target = format!("{}-{}", ctx.host.arch(), ctx.host.os());
            let (link, checksum) = parse_zig_index(&text, ZIG_VERSION, &target).ok_or_else(|| {
                SetupError::new(
                    "download_failed",
                    format!("Zig download index has no {ZIG_VERSION} archive for {target}"),
                    "set REGIA_ZIG_URL to an archive and REGIA_ZIG_SHA256 to its digest, or set REGIA_TOOLCHAIN_BASE_URL",
                )
            })?;
            Ok(ResolvedToolchain {
                file_name: local_archive_file_name(&link, &spec.archive_name),
                sha256: Some(sha_from_env(ctx.host, spec.sha256_env).unwrap_or(checksum)),
                url: link,
            })
        }
        "android_sdk" => {
            // Google publishes no SHA-256 sidecar beside the command-line tools zip.
            let Some(raw) = ctx.host.env(spec.sha256_env) else {
                return Err(SetupError::new(
                    "download_failed",
                    "Google does not publish a SHA-256 sidecar for the Android command-line tools archive",
                    "set REGIA_ANDROID_SDK_SHA256 to the archive's SHA-256, or set REGIA_TOOLCHAIN_BASE_URL (or REGIA_ANDROID_SDK_URL) to a mirror that publishes <archive>.sha256",
                ));
            };
            let sha = valid_sha256_hex(&raw).ok_or_else(|| {
                SetupError::new(
                    "download_failed",
                    "REGIA_ANDROID_SDK_SHA256 is not a 64-digit hex SHA-256",
                    "set REGIA_ANDROID_SDK_SHA256 to the archive's lowercase SHA-256 hex digest",
                )
            })?;
            Ok(ResolvedToolchain {
                url: spec.default_url.clone(),
                file_name: spec.archive_name.clone(),
                sha256: Some(sha),
            })
        }
        _ => Ok(ResolvedToolchain {
            file_name: local_archive_file_name(&spec.default_url, &spec.archive_name),
            sha256: sha_from_env(ctx.host, spec.sha256_env),
            url: spec.default_url.clone(),
        }),
    }
}

fn fetch_sha256_sidecar(host: &dyn Host, url: &str, sum_file: &Path) -> Result<String, SetupError> {
    let sum_url = format!("{url}.sha256");
    super::download::fetch(host, &sum_url, sum_file)?;
    let text = match std::fs::read_to_string(sum_file) {
        Ok(text) => text,
        Err(err) => {
            let _ = std::fs::remove_file(sum_file);
            return Err(SetupError::new(
                "download_failed",
                format!("cannot read {}: {err}", sum_file.display()),
                "verify the toolchain archive checksum file and retry",
            ));
        }
    };
    let _ = std::fs::remove_file(sum_file);
    let token = text.split_whitespace().next().and_then(valid_sha256_hex);
    token.ok_or_else(|| {
        SetupError::new(
            "download_failed",
            format!("{sum_url} does not contain a valid SHA-256 hex digest"),
            "verify the toolchain archive checksum file and retry",
        )
    })
}

fn fetch_and_unpack_toolchain(
    ctx: &Ctx,
    spec: &ToolchainSpec,
    installed: &mut Vec<Installed>,
) -> Result<String, SetupError> {
    let resolved = resolve_toolchain(ctx, spec)?;
    let dl_dir = ctx.host.config_dir()?.join("downloads");
    let archive_file_name = resolved.file_name.as_str();
    let archive_dest = dl_dir.join(archive_file_name);

    let expected_sha = if let Some(hash) = resolved.sha256 {
        hash
    } else {
        let sum_file = dl_dir.join(format!("{archive_file_name}.sha256"));
        fetch_sha256_sidecar(ctx.host, &resolved.url, &sum_file)?
    };

    super::download::fetch_checked(
        ctx.host,
        &resolved.url,
        &archive_dest,
        &super::download::Expect::Sha256(expected_sha),
    )?;

    // Unpack into a sibling staging dir and validate the expected binary before committing.
    let stage = super::archive::StageDir::beside(&spec.dest, spec.label)?;
    let unpack_src = if archive_file_name.to_ascii_lowercase().ends_with(".tar.xz") {
        let xz_stage = super::archive::StageDir::beside(&spec.dest, "xz")?;
        let xz_copy = xz_stage.path().join(archive_file_name);
        std::fs::copy(&archive_dest, &xz_copy).map_err(|err| {
            SetupError::new(
                "setup_step_failed",
                format!("cannot stage {}: {err}", archive_dest.display()),
                "check disk space and retry",
            )
        })?;
        ok_stdout(
            ctx.host,
            CommandSpec::action("xz", &["-d".into(), "-f".into(), xz_copy.display().to_string()]),
        )?;
        let tar_path = xz_copy.with_extension("");
        super::archive::unpack_archive(&tar_path, stage.path(), true, None)?;
        None
    } else {
        Some(&archive_dest)
    };
    if let Some(src) = unpack_src {
        super::archive::unpack_archive(src, stage.path(), true, None)?;
    }

    if !stage.path().join(&spec.expected_rel_bin).is_file() {
        return Err(SetupError::new(
            "setup_step_failed",
            format!(
                "unpacked {} archive did not contain {}",
                spec.label,
                spec.expected_rel_bin.display()
            ),
            "check the downloaded archive and retry",
        ));
    }

    stage.commit_replace(&spec.dest)?;
    let _ = std::fs::remove_file(&archive_dest);
    installed.push(Installed {
        kind: spec.installed_kind,
        path: Some(spec.dest.clone()),
        value: Some(spec.installed_value.clone()),
    });
    Ok(format!("installed {} into {}", spec.label, spec.dest.display()))
}

fn android_cmdline_archive(os: &str) -> String {
    let tag = match os {
        "windows" => "win",
        "macos" => "mac",
        _ => "linux",
    };
    format!("commandlinetools-{tag}-{ANDROID_CMDLINE_REV}_latest.zip")
}

fn check_android_sdk(ctx: &Ctx) -> StepView {
    if let Some(v) = android_skip(ctx) {
        return v;
    }
    let c = Consent::Download;
    if let Some(sdk) = sdk_dir(ctx)
        && (sdk.join("cmdline-tools").is_dir() || sdk.join("platforms").is_dir())
    {
        return StepView::done(c, format!("Android SDK in {}", sdk.display()));
    }
    let volume = target_sdk_dir(ctx)
        .ok()
        .or_else(|| super::answers::home(ctx.host));
    let mut v = StepView::todo(c, "Android SDK command-line tools").sizes(
        Some(150 * MB),
        Some(400 * MB),
        true,
        volume,
    );
    v.source = Some(
        ctx.host
            .env(TOOLCHAIN_BASE_URL_ENV)
            .unwrap_or_else(|| "https://dl.google.com/android/repository".into()),
    );
    v
}

fn run_android_sdk(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let sdk = target_sdk_dir(ctx)?;
    let archive_name = android_cmdline_archive(ctx.host.os());
    let dest = sdk.join("cmdline-tools").join("latest");
    let spec = ToolchainSpec {
        label: "android_sdk",
        installed_kind: "android_sdk",
        installed_value: ANDROID_CMDLINE_REV.into(),
        default_url: format!("https://dl.google.com/android/repository/{archive_name}"),
        archive_name,
        url_env: "REGIA_ANDROID_SDK_URL",
        sha256_env: "REGIA_ANDROID_SDK_SHA256",
        dest,
        expected_rel_bin: PathBuf::from("bin").join(bat(ctx.host.os(), "sdkmanager")),
    };
    fetch_and_unpack_toolchain(ctx, &spec, installed)
}

fn check_platform_tools(ctx: &Ctx) -> StepView {
    if let Some(v) = android_skip(ctx) {
        return v;
    }
    let c = Consent::Download;
    let adb = sdk_dir(ctx).map(|s| s.join("platform-tools").join(exe(ctx.host.os(), "adb")));
    if adb.as_ref().is_some_and(|a| a.is_file()) || ctx.host.probe("adb", &["version"]).is_some() {
        return StepView::done(c, "Android platform-tools (adb)");
    }
    let mut v = StepView::todo(c, "Android platform-tools (adb)").sizes(
        Some(15 * MB),
        Some(45 * MB),
        true,
        target_sdk_dir(ctx)
            .ok()
            .or_else(|| super::answers::home(ctx.host)),
    );
    v.source = Some("https://dl.google.com/android/repository".into());
    v
}

fn ndk_major(name: &str) -> Option<u32> {
    name.split('.').next()?.parse().ok()
}

fn check_android_ndk(ctx: &Ctx) -> StepView {
    if let Some(v) = android_skip(ctx) {
        return v;
    }
    let c = Consent::Download;
    let explicit = ctx
        .host
        .env("ANDROID_NDK_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_dir());
    let under_sdk = sdk_dir(ctx).and_then(|s| {
        std::fs::read_dir(s.join("ndk"))
            .ok()?
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| ndk_major(n).is_some_and(|m| m >= 27))
            .max()
    });
    if explicit.is_some() || under_sdk.is_some() {
        return StepView::done(c, "Android NDK r27 or newer");
    }
    let mut v = StepView::todo(c, "Android NDK r27 or newer").sizes(
        Some(1800 * MB),
        Some(4500 * MB),
        true,
        target_sdk_dir(ctx)
            .ok()
            .or_else(|| super::answers::home(ctx.host)),
    );
    v.source = Some("https://dl.google.com/android/repository".into());
    v
}

fn java_major(host: &dyn Host, program: &str) -> Option<u32> {
    let out = host
        .spawn(&CommandSpec::check(program, &["-version"]))
        .ok()
        .filter(|o| o.success)?;
    crate::android::toolchain::parse_java_major(&format!("{}\n{}", out.stderr, out.stdout))
}

fn managed_jdk_dir(host: &dyn Host) -> Option<PathBuf> {
    managed_tools_dir(host).map(|d| d.join("jdk"))
}

fn jdk_archive_name(os: &str, arch: &str) -> String {
    let ext = if os == "windows" { "zip" } else { "tar.gz" };
    format!("temurin-jdk-21-{os}-{arch}.{ext}")
}

fn check_jdk(ctx: &Ctx) -> StepView {
    if let Some(v) = android_skip(ctx) {
        return v;
    }
    let c = Consent::Download;
    if java_major(ctx.host, "java").is_some_and(|m| m >= 17) {
        return StepView::done(c, "JDK 17 or newer");
    }
    if let Some(dir) = managed_jdk_dir(ctx.host) {
        let bin = dir.join("bin").join(exe(ctx.host.os(), "java"));
        let recorded = ctx
            .state
            .installed
            .iter()
            .any(|i| i.kind == "jdk" && i.path.as_deref() == Some(dir.as_path()));
        if bin.is_file()
            && (recorded || java_major(ctx.host, &bin.display().to_string()).is_some_and(|m| m >= 17))
        {
            return StepView::done(c, format!("JDK 21 in {}", dir.display()));
        }
    }
    let mut v = StepView::todo(c, "JDK 21 (Temurin, user-level)").sizes(
        Some(200 * MB),
        Some(350 * MB),
        true,
        managed_tools_dir(ctx.host).or_else(|| super::answers::home(ctx.host)),
    );
    v.source = Some(
        ctx.host
            .env(TOOLCHAIN_BASE_URL_ENV)
            .unwrap_or_else(|| "https://api.adoptium.net".into()),
    );
    v
}

fn run_jdk(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let dest = managed_jdk_dir(ctx.host).ok_or_else(|| {
        SetupError::new(
            "setup_step_failed",
            "no home directory for JDK",
            "set HOME (USERPROFILE on Windows)",
        )
    })?;
    let archive_name = jdk_archive_name(ctx.host.os(), ctx.host.arch());
    // Used only when an explicit URL or toolchain mirror is set. With neither, the assets list
    // supplies the archive link, file name and SHA-256 (the binary endpoint is not an archive).
    let default_url = adoptium_assets_url(ctx.host.os(), ctx.host.arch());
    let spec = ToolchainSpec {
        label: "jdk",
        installed_kind: "jdk",
        installed_value: "21".into(),
        archive_name,
        default_url,
        url_env: "REGIA_JDK_URL",
        sha256_env: "REGIA_JDK_SHA256",
        dest,
        expected_rel_bin: PathBuf::from("bin").join(exe(ctx.host.os(), "java")),
    };
    fetch_and_unpack_toolchain(ctx, &spec, installed)
}

fn managed_gradle_dir(host: &dyn Host) -> Option<PathBuf> {
    managed_tools_dir(host).map(|d| d.join("gradle"))
}

fn check_gradle(ctx: &Ctx) -> StepView {
    if let Some(v) = android_skip(ctx) {
        return v;
    }
    let c = Consent::Download;
    if ctx.host.probe("gradle", &["--version"]).is_some() {
        return StepView::done(c, "Gradle");
    }
    if let Some(dir) = managed_gradle_dir(ctx.host) {
        let bin = dir.join("bin").join(bat(ctx.host.os(), "gradle"));
        let recorded = ctx
            .state
            .installed
            .iter()
            .any(|i| i.kind == "gradle" && i.path.as_deref() == Some(dir.as_path()));
        if bin.is_file()
            && (recorded
                || ctx
                    .host
                    .probe(&bin.display().to_string(), &["--version"])
                    .is_some())
        {
            return StepView::done(c, format!("Gradle in {}", dir.display()));
        }
    }
    let mut v = StepView::todo(c, format!("Gradle {GRADLE_VERSION} (user-level)")).sizes(
        Some(150 * MB),
        Some(200 * MB),
        true,
        managed_tools_dir(ctx.host).or_else(|| super::answers::home(ctx.host)),
    );
    v.source = Some(
        ctx.host
            .env(TOOLCHAIN_BASE_URL_ENV)
            .unwrap_or_else(|| "https://services.gradle.org/distributions".into()),
    );
    v
}

fn run_gradle(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let dest = managed_gradle_dir(ctx.host).ok_or_else(|| {
        SetupError::new(
            "setup_step_failed",
            "no home directory for Gradle",
            "set HOME (USERPROFILE on Windows)",
        )
    })?;
    let archive_name = format!("gradle-{GRADLE_VERSION}-bin.zip");
    let spec = ToolchainSpec {
        label: "gradle",
        installed_kind: "gradle",
        installed_value: GRADLE_VERSION.into(),
        default_url: format!("https://services.gradle.org/distributions/{archive_name}"),
        archive_name,
        url_env: "REGIA_GRADLE_URL",
        sha256_env: "REGIA_GRADLE_SHA256",
        dest,
        expected_rel_bin: PathBuf::from("bin").join(bat(ctx.host.os(), "gradle")),
    };
    fetch_and_unpack_toolchain(ctx, &spec, installed)
}

/// Pinned Android NDK package installed by `sdkmanager` (r27+, matches book/start/install.md § 5).
pub const ANDROID_NDK_PACKAGE: &str = "ndk;27.0.12077973";

pub(super) fn find_sdkmanager(ctx: &Ctx) -> Option<String> {
    let bin_name = bat(ctx.host.os(), "sdkmanager");
    if let Some(sdk) = sdk_dir(ctx) {
        let latest = sdk
            .join("cmdline-tools")
            .join("latest")
            .join("bin")
            .join(&bin_name);
        if latest.is_file() {
            return Some(latest.display().to_string());
        }
        if let Ok(entries) = std::fs::read_dir(sdk.join("cmdline-tools")) {
            for entry in entries.filter_map(Result::ok) {
                let cand = entry.path().join("bin").join(&bin_name);
                if cand.is_file() {
                    return Some(cand.display().to_string());
                }
            }
        }
        let legacy = sdk.join("tools").join("bin").join(&bin_name);
        if legacy.is_file() {
            return Some(legacy.display().to_string());
        }
    }
    ctx.host
        .probe("sdkmanager", &["--version"])
        .map(|_| "sdkmanager".to_string())
}

fn install_sdkmanager_package(
    ctx: &Ctx,
    package: &str,
    installed: &mut Vec<Installed>,
) -> Result<String, SetupError> {
    let Some(sdkmanager) = find_sdkmanager(ctx) else {
        return Err(SetupError::new(
            "setup_step_manual",
            format!("sdkmanager is not installed; cannot install `{package}` automatically"),
            "run the android_sdk step first (or install the Android SDK command-line tools as book/start/install.md § 5 shows and set ANDROID_HOME), then re-run this step",
        ));
    };
    let mut args = Vec::new();
    let sdk = sdk_dir(ctx);
    if let Some(dir) = &sdk {
        args.push(format!("--sdk_root={}", dir.display()));
    }
    args.push(package.to_string());
    let mut spec = CommandSpec::action(&sdkmanager, &args);
    if ctx.host.env("JAVA_HOME").is_none()
        && let Some(jdk) = managed_jdk_dir(ctx.host).filter(|d| d.is_dir())
    {
        spec = spec.with_env("JAVA_HOME", &jdk.display().to_string());
    }
    ok_stdout(ctx.host, spec)?;
    installed.push(Installed {
        kind: "android_package",
        path: sdk,
        value: Some(package.to_string()),
    });
    Ok(format!("installed Android package {package} via sdkmanager"))
}

fn run_platform_tools(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    install_sdkmanager_package(ctx, "platform-tools", installed)
}

fn run_android_ndk(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    install_sdkmanager_package(ctx, ANDROID_NDK_PACKAGE, installed)
}

fn cargo_tool(ctx: &Ctx, sub: &str) -> bool {
    ctx.host.probe(&cargo_program(ctx), &[sub, "--version"]).is_some()
}

fn install_cargo_tool(ctx: &Ctx, krate: &str, installed: &mut Vec<Installed>) -> Result<(), SetupError> {
    let args: Vec<String> = vec!["install".into(), krate.into(), "--locked".into()];
    ok_stdout(ctx.host, CommandSpec::action(cargo_program(ctx), &args))?;
    installed.push(Installed {
        kind: "cargo_tool",
        path: None,
        value: Some(krate.into()),
    });
    Ok(())
}

fn check_cargo_ndk(ctx: &Ctx) -> StepView {
    if let Some(v) = android_skip(ctx) {
        return v;
    }
    let c = Consent::Download;
    if cargo_tool(ctx, "ndk") {
        return StepView::done(c, "cargo-ndk");
    }
    let mut v = StepView::todo(c, "cargo install cargo-ndk").sizes(
        Some(20 * MB),
        Some(150 * MB),
        true,
        cargo_home(ctx.host),
    );
    v.source = Some("https://crates.io".into());
    v
}

fn run_cargo_ndk(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    install_cargo_tool(ctx, "cargo-ndk", installed)?;
    Ok("installed cargo-ndk".into())
}

const ANDROID_TARGETS: &[&str] = &["aarch64-linux-android", "x86_64-linux-android"];

fn check_android_targets(ctx: &Ctx) -> StepView {
    if let Some(v) = android_skip(ctx) {
        return v;
    }
    let c = Consent::Download;
    let Some(rustup) = rustup_program(ctx) else {
        return StepView::new(
            StepState::Blocked("rustup".into()),
            c,
            "The Android Rust targets need rustup",
        )
        .problem(
            "rustup_missing",
            "install rustup (https://rustup.rs) to add the Android targets",
        )
        .sizes(
            Some(2 * TOOLCHAIN_TARGET_DOWNLOAD),
            Some(2 * TOOLCHAIN_TARGET_DISK),
            true,
            rustup_home(ctx.host),
        );
    };
    let have = installed_targets(ctx, &rustup);
    let missing: Vec<&str> = ANDROID_TARGETS
        .iter()
        .copied()
        .filter(|t| !have.iter().any(|h| h == t))
        .collect();
    if missing.is_empty() {
        return StepView::done(c, "Rust Android targets");
    }
    let n = missing.len() as u64;
    let mut v = StepView::todo(c, format!("rustup target add {}", missing.join(" "))).sizes(
        Some(n * TOOLCHAIN_TARGET_DOWNLOAD),
        Some(n * TOOLCHAIN_TARGET_DISK),
        true,
        rustup_home(ctx.host),
    );
    v.source = Some("https://static.rust-lang.org".into());
    v
}

fn run_android_targets(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let rustup = rustup_program(ctx).ok_or_else(|| {
        SetupError::new(
            "rustup_missing",
            "rustup is not installed",
            "run the rust_toolchain step first",
        )
    })?;
    let mut args: Vec<String> = vec![
        "target".into(),
        "add".into(),
        "--toolchain".into(),
        ctx.toolchain.channel.clone(),
    ];
    args.extend(ANDROID_TARGETS.iter().map(|t| (*t).to_string()));
    ok_stdout(ctx.host, CommandSpec::action(&rustup, &args))?;
    for t in ANDROID_TARGETS {
        installed.push(Installed {
            kind: "rust_target",
            path: None,
            value: Some((*t).to_string()),
        });
    }
    Ok("added the Android targets".into())
}

fn check_windows_cross(ctx: &Ctx) -> StepView {
    let c = Consent::Download;
    if !ctx.answers.has_target("windows_cross") {
        return StepView::skipped(c, "Windows cross builds are not a target (targets)");
    }
    let xwin = cargo_tool(ctx, "xwin");
    let clang = ctx.host.probe("clang-cl", &["--version"]).is_some();
    if xwin && clang {
        return StepView::done(c, "cargo-xwin and clang-cl");
    }
    let mut v = StepView::todo(
        c,
        "cargo install cargo-xwin (the MSVC target comes with rust_toolchain)",
    )
    .sizes(Some(900 * MB), Some(2500 * MB), true, cargo_home(ctx.host));
    v.source = Some("https://crates.io and the Microsoft CRT/SDK download cargo-xwin fetches".into());
    if !clang {
        v.user_command = Some("install clang (it provides clang-cl) with your package manager, e.g. `sudo apt install clang` / `sudo dnf install clang` / `sudo pacman -S clang`".into());
        v.why = Some("cargo-xwin compiles C parts with clang-cl".into());
    }
    v
}

fn run_windows_cross(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    if !cargo_tool(ctx, "xwin") {
        install_cargo_tool(ctx, "cargo-xwin", installed)?;
    }
    if ctx.host.probe("clang-cl", &["--version"]).is_none() {
        return Err(SetupError::new(
            "setup_needs_user",
            "clang-cl is missing and needs your package manager",
            "install clang with your package manager (an administrator command you run yourself), then run the step again",
        ));
    }
    Ok("installed cargo-xwin".into())
}

fn managed_zig_dir(host: &dyn Host) -> Option<PathBuf> {
    managed_tools_dir(host).map(|d| d.join("zig"))
}

fn has_zig(ctx: &Ctx) -> bool {
    if ctx.host.probe("zig", &["version"]).is_some() {
        return true;
    }
    if let Some(dir) = managed_zig_dir(ctx.host) {
        let bin = dir.join(exe(ctx.host.os(), "zig"));
        let recorded = ctx
            .state
            .installed
            .iter()
            .any(|i| i.kind == "zig" && i.path.as_deref() == Some(dir.as_path()));
        if bin.is_file() && (recorded || ctx.host.probe(&bin.display().to_string(), &["version"]).is_some()) {
            return true;
        }
    }
    false
}

fn check_deck(ctx: &Ctx) -> StepView {
    let c = Consent::Download;
    if !ctx.answers.has_target("deck") {
        return StepView::skipped(c, "The Steam Deck is not a target (targets)");
    }
    let zigbuild = cargo_tool(ctx, "zigbuild");
    let zig = has_zig(ctx);
    if zigbuild && zig {
        return StepView::done(c, "cargo-zigbuild and zig");
    }
    let mut v = StepView::todo(
        c,
        format!("cargo install cargo-zigbuild, and zig {ZIG_VERSION} (user-level)"),
    )
    .sizes(
        Some(80 * MB),
        Some(400 * MB),
        true,
        managed_tools_dir(ctx.host).or_else(|| cargo_home(ctx.host)),
    );
    v.source = Some(
        ctx.host
            .env(TOOLCHAIN_BASE_URL_ENV)
            .unwrap_or_else(|| "https://crates.io and https://ziglang.org/download".into()),
    );
    v
}

fn run_deck(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    if !cargo_tool(ctx, "zigbuild") {
        install_cargo_tool(ctx, "cargo-zigbuild", installed)?;
    }
    if !has_zig(ctx) {
        let dest = managed_zig_dir(ctx.host).ok_or_else(|| {
            SetupError::new(
                "setup_step_failed",
                "no home directory for zig",
                "set HOME (USERPROFILE on Windows)",
            )
        })?;
        let os = ctx.host.os();
        let arch = ctx.host.arch();
        // Mirror archives keep `{os}-{arch}` and `.tar.gz` (`.zip` on Windows). The default
        // download reads the index, whose keys and tarball names are `{arch}-{os}`.
        let mirror_ext = if os == "windows" { "zip" } else { "tar.gz" };
        let archive_name = format!("zig-{os}-{arch}-{ZIG_VERSION}.{mirror_ext}");
        let default_url = "https://ziglang.org/download/index.json".to_string();
        let spec = ToolchainSpec {
            label: "zig",
            installed_kind: "zig",
            installed_value: ZIG_VERSION.into(),
            archive_name,
            default_url,
            url_env: "REGIA_ZIG_URL",
            sha256_env: "REGIA_ZIG_SHA256",
            dest,
            expected_rel_bin: PathBuf::from(exe(os, "zig")),
        };
        fetch_and_unpack_toolchain(ctx, &spec, installed)?;
    }
    Ok(format!("installed cargo-zigbuild and zig {ZIG_VERSION}"))
}

// ---------------------------------------------------------------------------------------------
// Editor preferences, project, warm build, verify

/// Whether `value` is a valid desktop `render.quality_tier` preference (spec 125 § 6.3).
fn is_valid_editor_quality_tier(value: &str) -> bool {
    value.eq_ignore_ascii_case("auto")
        || regia_render::quality::QualityTier::from_name(value)
            .is_some_and(regia_render::quality::QualityTier::is_desktop)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
enum PrefRonValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Text(String),
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct PrefRonFile {
    #[serde(default = "default_prefs_version")]
    format_version: u32,
    #[serde(default)]
    values: std::collections::BTreeMap<String, PrefRonValue>,
}

fn default_prefs_version() -> u32 {
    1
}

fn recommended_tier_label(ctx: &Ctx) -> String {
    let adapters = ctx.host.adapters();
    let best = adapters
        .adapters
        .iter()
        .find(|a| a.class != DeviceClass::Cpu)
        .or_else(|| adapters.adapters.first());
    let Some(adapter) = best else {
        return "no GPU adapter".into();
    };
    let det = regia_render::quality::detect(adapter, &regia_render::quality::GpuTierTable::builtin());
    format!("{} on this GPU", det.tier.name())
}

fn check_editor_prefs(ctx: &Ctx) -> StepView {
    let c = Consent::None;
    let rec = recommended_tier_label(ctx);
    let path = match ctx.host.config_dir() {
        Ok(dir) => dir.join("editor_prefs.ron"),
        Err(err) => return StepView::todo(c, format!("Name a settings folder: {err}")),
    };
    let text = match regia_core::regular_file::read_to_string(&path) {
        Ok(t) => t,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return StepView::done(c, format!("Editor quality: auto ({rec})"));
        }
        Err(err) => {
            return StepView::todo(c, format!("Repair unreadable {} ({err})", path.display()));
        }
    };
    let parsed: PrefRonFile = match ron::from_str(&text) {
        Ok(f) => f,
        Err(_) => {
            return StepView::todo(
                c,
                format!(
                    "Repair unparsable {} so render.quality_tier is auto",
                    path.display()
                ),
            );
        }
    };
    match parsed.values.get("render.quality_tier") {
        None => StepView::done(c, format!("Editor quality: auto ({rec})")),
        Some(PrefRonValue::Text(v)) if is_valid_editor_quality_tier(v) => {
            StepView::done(c, format!("Editor quality: {v} ({rec})"))
        }
        Some(_) => StepView::todo(
            c,
            format!(
                "Reset invalid render.quality_tier in {} to auto ({rec})",
                path.display()
            ),
        ),
    }
}

fn run_editor_prefs(ctx: &Ctx, _installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let path = ctx.host.config_dir()?.join("editor_prefs.ron");
    let mut doc = match regia_core::regular_file::read_to_string(&path) {
        Ok(text) => ron::from_str::<PrefRonFile>(&text).map_err(|err| {
            SetupError::new(
                "setup_step_failed",
                format!("cannot parse {}: {err}", path.display()),
                "fix the syntax error in editor_prefs.ron or move it aside before rerunning setup",
            )
        })?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(format!("Editor quality: auto ({})", recommended_tier_label(ctx)));
        }
        Err(err) => {
            return Err(SetupError::new(
                "setup_step_failed",
                format!("cannot read {}: {err}", path.display()),
                "check the editor config folder's permissions",
            ));
        }
    };
    doc.values.remove("render.quality_tier");
    let serialized = ron::ser::to_string_pretty(&doc, regia_core::ron_fmt::ron_pretty()).map_err(|err| {
        SetupError::new(
            "setup_step_failed",
            format!("cannot serialize {}: {err}", path.display()),
            "check editor_prefs.ron",
        )
    })?;
    super::state::write_atomic(&path, format!("{serialized}\n").as_bytes()).map_err(|err| {
        SetupError::new(
            "setup_step_failed",
            format!("cannot write {}: {err}", path.display()),
            "check the editor config folder's permissions",
        )
    })?;
    Ok(format!("Editor quality: auto ({})", recommended_tier_label(ctx)))
}

/// The project folder the answers name.
pub fn project_dir(answers: &Answers) -> PathBuf {
    let name =
        regia_cli::new_project::crate_name_for(&answers.project_name).unwrap_or_else(|_| "my_game".into());
    answers.projects_dir.join(name)
}

fn check_project(ctx: &Ctx) -> StepView {
    let dir = project_dir(ctx.answers);
    if dir.join("Regia.toml").is_file() {
        return StepView::done(Consent::None, format!("Project {}", dir.display()));
    }
    if !regia_cli::new_project::is_engine_dir(&ctx.answers.engine_dir) {
        let by = if ctx.answers.install_from == "release" {
            "engine_archive"
        } else {
            "engine_dir"
        };
        return StepView::new(
            StepState::Blocked(by.into()),
            Consent::None,
            format!("{} holds no engine source yet", ctx.answers.engine_dir.display()),
        )
        .problem(
            "setup_step_blocked",
            "fetch the engine source into engine_dir first (the bootstrap of AGENTS.md), or answer engine_dir=<the engine folder>",
        );
    }
    StepView::todo(
        Consent::None,
        format!(
            "Create \"{}\" from the {} template in {}",
            ctx.answers.project_name,
            ctx.answers.template,
            ctx.answers.projects_dir.display()
        ),
    )
    .sizes(
        Some(0),
        Some(5 * MB),
        false,
        Some(ctx.answers.projects_dir.clone()),
    )
}

fn run_project(ctx: &Ctx, installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let parent = &ctx.answers.projects_dir;
    std::fs::create_dir_all(parent).map_err(|err| {
        SetupError::new(
            "setup_step_failed",
            format!("cannot create {}: {err}", parent.display()),
            "check the projects folder's permissions",
        )
    })?;
    let args: Vec<String> = vec![
        "new".into(),
        ctx.answers.project_name.clone(),
        "--template".into(),
        ctx.answers.template.clone(),
        "--path".into(),
        parent.display().to_string(),
        "--engine-source".into(),
        format!("path:{}", ctx.answers.engine_dir.display()),
    ];
    // `regia new` prints the project path on stdout: captured, so with `--json` stdout carries
    // setup's events only (the step's `result` names the path).
    ok_stdout(
        ctx.host,
        CommandSpec::action(ctx.host.regia_exe().display().to_string(), &args).captured(),
    )?;
    let dir = project_dir(ctx.answers);
    installed.push(Installed {
        kind: "project",
        path: Some(dir.clone()),
        value: None,
    });
    Ok(dir.display().to_string())
}

/// The launcher `regia run` builds and starts in `dir`: its package and binary names. `None` when
/// the project has neither a `launcher/` nor a net game's client (a quick app).
fn launcher(dir: &Path) -> Option<(String, String)> {
    let package = crate::commands::run::launcher_package(dir).ok()?;
    let bin = crate::commands::run::launcher_bin_name(dir).ok()?;
    Some((package, bin))
}

/// `cargo build` of exactly what `regia run` in `dir` builds (its package, features and profile:
/// `crate::commands::run::launcher_build_args`), so the game `verify` starts does not compile first.
fn launcher_build(ctx: &Ctx, dir: &Path, package: &str) -> CommandSpec {
    let mut args = vec!["build".to_string()];
    args.extend(crate::commands::run::launcher_build_args(
        dir, package, false, false,
    ));
    CommandSpec::action(cargo_program(ctx), &args)
        .in_dir(dir)
        .with_env("CARGO_BUILD_JOBS", &ctx.answers.build_jobs.to_string())
}

/// What the warm build leaves behind in `dir`: the launcher binary `regia run` starts, under the
/// host's cargo target folder ([`cargo_target_dir`], so a user-wide `CARGO_TARGET_DIR` counts), or
/// the target folder itself for a project without a launcher.
pub fn warm_build_output(ctx: &Ctx, dir: &Path) -> PathBuf {
    let target = cargo_target_dir(ctx, dir);
    match launcher(dir) {
        Some((_, bin)) => crate::commands::run::launcher_binary(&target, &bin, false),
        None => target,
    }
}

fn check_warm_build(ctx: &Ctx) -> StepView {
    let dir = project_dir(ctx.answers);
    let key = dir.display().to_string();
    let cached = ctx
        .state
        .steps
        .get("build_tools")
        .is_some_and(|r| r.state == "done");
    let consent = if cached { Consent::None } else { Consent::Download };
    let output = warm_build_output(ctx, &dir);
    let recorded = ctx.state.done_with("warm_build", &key);
    if recorded && output.exists() {
        return StepView::done(
            consent,
            format!("{} is built ({})", dir.display(), output.display()),
        );
    }
    let crates = registry_crates(&ctx.answers.engine_dir) as u64;
    let dl = if cached {
        0
    } else {
        crates * CRATE_DOWNLOAD_ESTIMATE
    };
    let summary = if recorded {
        format!(
            "Build {} again: {} is gone (the target folder was cleaned, or CARGO_TARGET_DIR changed)",
            dir.display(),
            output.display()
        )
    } else {
        format!(
            "Build {} once so the editor and `regia run` start fast",
            dir.display()
        )
    };
    let mut v = StepView::todo(consent, summary).sizes(
        Some(dl),
        Some(WARM_BUILD_DISK_ESTIMATE),
        true,
        Some(ctx.answers.projects_dir.clone()),
    );
    if !cached {
        v.source = Some("https://crates.io (the locked crates of Cargo.lock)".into());
    }
    v
}

fn run_warm_build(ctx: &Ctx, _installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let dir = project_dir(ctx.answers);
    let jobs = ctx.answers.build_jobs.to_string();
    // The workspace (the editor builds the game with the editor's features) ...
    ok_stdout(
        ctx.host,
        CommandSpec::action(cargo_program(ctx), &["build".to_string()])
            .in_dir(&dir)
            .with_env("CARGO_BUILD_JOBS", &jobs),
    )?;
    // ... and the launcher as `regia run` builds it: its own feature set, so the workspace build
    // above does not cover it (cards-2 PO-380: the first `regia run` rebuilt 181 crates).
    if let Some((package, _)) = launcher(&dir) {
        ok_stdout(ctx.host, launcher_build(ctx, &dir, &package))?;
    }
    Ok(dir.display().to_string())
}

fn check_verify(ctx: &Ctx) -> StepView {
    let dir = project_dir(ctx.answers);
    if ctx.state.done_with("verify", &dir.display().to_string()) {
        return StepView::done(
            Consent::None,
            format!(
                "{} ran, answered the agent protocol and drew a frame",
                dir.display()
            ),
        );
    }
    StepView::todo(
        Consent::None,
        format!(
            "Run {} and check it through the agent protocol (a screenshot)",
            dir.display()
        ),
    )
}

/// The condition `play.wait_until` waits for, per template (`book/start/first-agent-check.md`).
pub fn ready_condition(template: &str) -> Option<&'static str> {
    match template {
        "first_person" | "first-person" => Some(
            r#"{"condition":{"entity":{"name":"Gate"},"component":"Door","path":"open","op":"eq","value":false},"timeout_ms":60000}"#,
        ),
        _ => None,
    }
}

/// Where `verify` writes the game's output (`regia run`'s and the game's stdout and stderr),
/// fresh each run.
pub fn verify_log(dir: &Path) -> PathBuf {
    regia_core::brand::project_state_dir(dir).join("setup-verify.log")
}

fn verify_failed(what: &str, log: &Path) -> SetupError {
    SetupError::new(
        "verify_sample_failed",
        format!("the project did not pass the agent check: {what}"),
        format!(
            "read the game's output in {} (or run `regia run` in the project), fix the cause, then run the verify step again",
            log.display()
        ),
    )
}

fn verify_interrupted() -> SetupError {
    SetupError::new(
        "setup_interrupted",
        "verify was interrupted; the game and everything it started were stopped",
        "run the verify step again",
    )
}

/// At most this many characters of an agent answer go into an error message.
const ANSWER_EXCERPT: usize = 240;

fn excerpt(text: &str) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    match flat.char_indices().nth(ANSWER_EXCERPT) {
        Some((i, _)) => format!("{}...", &flat[..i]),
        None => flat,
    }
}

/// Whether `regia agent call play.wait_until` printed a result whose `satisfied` is `true`.
pub fn wait_until_satisfied(stdout: &str) -> bool {
    serde_json::from_str::<Value>(stdout.trim())
        .ok()
        .and_then(|v| v.get("satisfied").and_then(Value::as_bool))
        == Some(true)
}

fn run_verify(ctx: &Ctx, _installed: &mut Vec<Installed>) -> Result<String, SetupError> {
    let dir = project_dir(ctx.answers);
    let regia = ctx.host.regia_exe().display().to_string();
    let log = verify_log(&dir);
    let host_platform = match ctx.host.os() {
        "windows" => "windows",
        "macos" => "macos",
        _ => "linux",
    };
    let doctor: Vec<String> = ["doctor", "--platform", host_platform, "--json"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    // The doctor's report is information here; its failures are the other steps' business. Its
    // JSON is captured: on `--json` stdout carries only setup's events.
    let _ = ctx
        .host
        .spawn(&CommandSpec::action(&regia, &doctor).in_dir(&dir).captured());
    // Build what `regia run` starts first, in the foreground (a no-op after `warm_build`): the
    // `agent.hello` attempts below count the game's start only, never a compile.
    if let Some((package, _)) = launcher(&dir) {
        let build = launcher_build(ctx, &dir, &package);
        let line = build.line();
        if !ctx.host.spawn(&build)?.success {
            if ctx.host.interrupted() {
                return Err(verify_interrupted());
            }
            return Err(SetupError::new(
                "verify_sample_failed",
                format!("the project did not pass the agent check: `{line}` failed"),
                "read cargo's first error above, fix it, then run the verify step again",
            ));
        }
    }
    let headless = ctx.host.os() == "linux"
        && ctx.host.env("WAYLAND_DISPLAY").is_none()
        && ctx.host.env("DISPLAY").is_none();
    let mut game = if headless {
        let args: Vec<String> = vec!["-a".into(), regia.clone(), "run".into()];
        CommandSpec::action("xvfb-run", &args)
    } else {
        CommandSpec::action(&regia, &["run".to_string()])
    }
    .in_dir(&dir);
    game.background = true;
    let _ = std::fs::remove_file(&log);
    game.log = Some(log.clone());
    ctx.host.spawn(&game)?;
    // Agent calls read their answer: captured, never shown.
    let call = |method: &str, extra: &[&str]| -> Result<super::host::ExecOutput, SetupError> {
        let mut args: Vec<String> = vec!["agent".into(), "call".into(), method.into()];
        args.extend(extra.iter().map(|s| (*s).to_string()));
        ctx.host
            .spawn(&CommandSpec::action(&regia, &args).in_dir(&dir).captured())
    };
    let mut answered = false;
    let result = (|| {
        for _ in 0..ctx.answers.verify_attempts {
            if ctx.host.interrupted() {
                return Err(verify_interrupted());
            }
            if call("agent.hello", &[])?.success {
                answered = true;
                break;
            }
            if !ctx.host.background_running() {
                return Err(verify_failed(
                    "the game exited before it answered agent.hello",
                    &log,
                ));
            }
            ctx.host.pause(2);
        }
        if !answered {
            return Err(verify_failed("agent.hello never answered", &log));
        }
        if let Some(cond) = ready_condition(&ctx.answers.template) {
            let out = call("play.wait_until", &[cond])?;
            if !out.success || !wait_until_satisfied(&out.stdout) {
                let answer = if out.success { &out.stdout } else { &out.stderr };
                return Err(verify_failed(
                    &format!(
                        "play.wait_until did not see the template's ready condition (the game answered: {})",
                        excerpt(answer)
                    ),
                    &log,
                ));
            }
        }
        let shot = ctx.host.config_dir()?.join("verify-screenshot.png");
        let shot_text = shot.display().to_string();
        if !call("seeing.screenshot", &["--out", &shot_text])?.success {
            return Err(verify_failed("seeing.screenshot failed", &log));
        }
        let uniform = image_is_uniform(&shot);
        let _ = std::fs::remove_file(&shot);
        match uniform {
            Some(false) => Ok(()),
            Some(true) => Err(SetupError::new(
                "verify_screenshot_uniform",
                "the screenshot is one flat color: the game started but drew nothing",
                "check the GPU driver (regia doctor), then run the verify step again",
            )),
            None => Err(verify_failed("the screenshot could not be read", &log)),
        }
    })();
    // Every exit path stops the game and everything it started (`regia run`, cargo, `Xvfb`): a
    // game that answered is asked to quit and given a minute; one that never answered, or an
    // interrupted run, is stopped at once.
    if answered && !ctx.host.interrupted() {
        let _ = call("quit.request", &[]);
        ctx.host.wait_background(60);
    } else {
        ctx.host.wait_background(0);
    }
    match result {
        Err(_) if ctx.host.interrupted() => Err(verify_interrupted()),
        other => other.map(|()| dir.display().to_string()),
    }
}

/// Whether every pixel of the image at `path` is the same (`None`: not readable).
pub fn image_is_uniform(path: &Path) -> Option<bool> {
    let img = image::open(path).ok()?.to_rgba8();
    let first = *img.pixels().next()?;
    Some(img.pixels().all(|p| *p == first))
}
