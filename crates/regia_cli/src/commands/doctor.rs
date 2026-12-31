// SPDX-License-Identifier: MPL-2.0
//! `regia doctor` — check toolchains and print fixes
//! (`docs/specs/21-tooling-and-packaging.md` § 1, `AGENTS.md` § 5, ADR-1379).
//!
//! Every check is a [`Check`]: the section it belongs to (`host`, `rust`, `linux`, `windows`,
//! `deck`, `macos`, `ios`, `android`, `gpu`), what was found, a status, a stable snake_case `code` and, for a
//! warning or a failure, the command that fixes it. `--json` prints the checks as one JSON
//! document (schema 1, `book/agents/doctor.md`) instead of the text report. A failed check makes
//! the command exit 1 and a check that could not run ([`CheckStatus::Incomplete`]) exit 3, so
//! `regia doctor && regia package` stops on both.
//!
//! The checks that run commands go through a probe (the real system, or a fake in the tests), so
//! each platform's checks are tested on any host.
//!
//! The `host` section (always run, spec 125 § 6.2, ADR-10134) says what the machine is: OS, CPU,
//! memory, one row per GPU adapter, the graphics APIs and the display. The JSON's `recommended`
//! object names the adapter the editor and games use and the quality tier the game's first
//! launch picks on it (`regia_render::quality::detect` with the built-in table), the install tier
//! that allows it, the build jobs and a cold-build estimate. `--redact` hides the home directory,
//! the user name and adapter UUIDs.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Result, bail};
use clap::Args;
use regia_render::gpu_select::HostAdapters;
use regia_render::hwrt::{AccelLimits, HwrtReason, HwrtRequest};
use regia_render::quality::{AdapterProfile, DeviceClass, GpuTierTable, QualityTier, detect};
use serde_json::{Value, json};

use crate::android::toolchain;
use crate::process;

#[path = "doctor_ios.rs"]
mod ios;
#[path = "doctor_project.rs"]
mod project;

/// Version of the `--json` document.
pub const DOCTOR_SCHEMA: u32 = 1;

/// The platforms `--platform` accepts.
pub const PLATFORMS: &[&str] = &[
    "linux", "windows", "android", "macos", "ios", "deck", "gpu", "project", "all",
];

/// The Apple Silicon target macOS packages build for (ADR-8821 item 1).
const MACOS_TARGET: &str = "aarch64-apple-darwin";

/// The oldest zig `cargo-zigbuild` builds the Deck bundle with (the CI pin, `.github/workflows/ci.yml`).
const MIN_ZIG: [u32; 2] = [0, 14];

/// Arguments of `regia doctor`.
#[derive(Debug, Clone, Args)]
pub struct DoctorArgs {
    /// Check a specific platform (`linux`, `windows`, `android`, `macos`, `ios`, `deck`, `all`), `gpu`
    /// for the GPU ray-tracing probe alone, or `project` for the game project's root settings alone.
    /// Omit to check all that apply on this host (Android problems are warnings then, not failures);
    /// the `project` section joins when `--project` holds a `Regia.toml`.
    #[arg(long)]
    pub platform: Option<String>,

    /// Project directory (looks for rust-toolchain.toml to pick the right Rust version, and checks
    /// the root settings of a game project: `Cargo.toml`, `.cargo/config.toml`).
    #[arg(long, default_value = ".")]
    pub project: PathBuf,

    /// Verify the integrity (whole-file content hash) of every `.fpak` in this directory, e.g. a
    /// shipped game's `content/` folder. Only this check runs when given.
    #[arg(long, value_name = "DIR")]
    pub verify_paks: Option<PathBuf>,

    /// Print the checks (or, with `--verify-paks`, the pak results) as JSON (`book/agents/doctor.md`) instead of the text report.
    #[arg(long)]
    pub json: bool,

    /// Hide personal details before sharing the report: the home directory becomes `~`, the user
    /// name `<user>`, and adapter UUIDs are dropped, in every detail and fix (text and JSON).
    #[arg(long)]
    pub redact: bool,
}

/// How one check came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    /// Found and usable.
    Ok,
    /// Missing or old, but only some workflows need it.
    Warn,
    /// Missing: the workflows of this platform cannot run.
    Fail,
    /// The check could not run (no device, no network, a missing tool, another host): what it checks
    /// is not known, so it is neither a pass nor a failure.
    Incomplete,
    /// A fact, never a problem (the GPU ray-tracing probe's lines, the log-sharing setting).
    Info,
}

impl CheckStatus {
    /// `ok`, `warn`, `fail`, `incomplete` or `info`.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
            Self::Incomplete => "incomplete",
            Self::Info => "info",
        }
    }
}

/// One doctor check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// `host`, `rust`, `linux`, `windows`, `deck`, `macos`, `ios`, `android`, `gpu` or `project`.
    pub section: &'static str,
    /// The tool or item checked (`rustc`, `cargo-xwin`, `zig`, ...).
    pub name: String,
    /// The outcome.
    pub status: CheckStatus,
    /// Stable snake_case code: `ok`, or what is wrong (`cargo_xwin_missing`, ...). The codes are
    /// listed in `book/agents/doctor.md`.
    pub code: &'static str,
    /// What was found (a version line, a path), or what is missing.
    pub detail: String,
    /// The command or step that fixes a warning or failure, or lets an incomplete check run.
    pub fix: Option<String>,
    /// Whether an [`Incomplete`](CheckStatus::Incomplete) outcome decides the run. `false` for a
    /// platform checked as a courtesy ([`soften_android`]) and for an optional tool whose question
    /// another check answers ([`Check::optional`]).
    pub required: bool,
}

impl Check {
    fn ok(section: &'static str, name: &str, detail: impl Into<String>) -> Self {
        Self {
            section,
            name: name.to_string(),
            status: CheckStatus::Ok,
            code: "ok",
            detail: detail.into(),
            fix: None,
            required: true,
        }
    }

    fn info(section: &'static str, name: &str, code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            section,
            name: name.to_string(),
            status: CheckStatus::Info,
            code,
            detail: detail.into(),
            fix: None,
            required: true,
        }
    }

    fn problem(
        section: &'static str,
        name: &str,
        status: CheckStatus,
        code: &'static str,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            section,
            name: name.to_string(),
            status,
            code,
            detail: detail.into(),
            fix: Some(fix.into()),
            required: true,
        }
    }

    /// A check that could not run: `detail` says what did not answer, `fix` what lets it run.
    fn incomplete(
        section: &'static str,
        name: &str,
        code: &'static str,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self::problem(section, name, CheckStatus::Incomplete, code, detail, fix)
    }

    /// The check without a say in the outcome while it is incomplete.
    fn optional(mut self) -> Self {
        self.required = false;
        self
    }

    /// Whether the check could not run and the run was asked to check it.
    fn blocks_as_incomplete(&self) -> bool {
        self.status == CheckStatus::Incomplete && self.required
    }

    /// The check as a JSON object (`book/agents/doctor.md`). `required: false` is written only on an
    /// incomplete check that does not decide the outcome.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut row = json!({
            "section": self.section,
            "name": self.name,
            "status": self.status.label(),
            "code": self.code,
            "detail": self.detail,
            "fix": self.fix,
        });
        if self.status == CheckStatus::Incomplete && !self.required {
            row["required"] = json!(false);
        }
        row
    }
}

/// What the checks may ask of the machine. The real implementation runs commands and reads the
/// file system; the tests use a fake.
pub(crate) trait Probe {
    /// The trimmed stdout of `program args` when it ran and exited 0.
    fn output(&self, program: &str, args: &[&str]) -> Option<String>;
    /// `std::env::consts::OS` of the host.
    fn host_os(&self) -> &str;
    /// Whether `path` is a file.
    fn is_file(&self, path: &Path) -> bool;
    /// Whether `path` is a directory with at least one entry.
    fn non_empty_dir(&self, path: &Path) -> bool;
    /// An environment variable.
    fn env(&self, key: &str) -> Option<String>;
    /// Free bytes on the volume holding `path`, when the host can tell.
    fn free_bytes(&self, path: &Path) -> Option<u64>;
    /// OS version, architecture, CPU and memory (the `host` section).
    fn host_facts(&self) -> HostFacts;
    /// Every GPU adapter as the quality detector sees it, and the one a device would take.
    fn adapters(&self) -> HostAdapters;
    /// The entries of directory `path` (empty when it cannot be read).
    fn list_dir(&self, _path: &Path) -> Vec<PathBuf> {
        Vec::new()
    }
    /// Runs `program args` with every `{json}` argument replaced by a fresh temporary file path and,
    /// when it exits 0, answers what it wrote there (`xcrun devicectl ... --json-output <file>`).
    /// The file is removed afterwards.
    fn output_via_file(&self, _program: &str, _args: &[&str]) -> Option<String> {
        None
    }
}

/// The real machine. Commands run in the project directory, so a `rust-toolchain.toml` there picks
/// the toolchain whose version and targets are reported.
struct System {
    cwd: Option<PathBuf>,
}

impl Probe for System {
    fn output(&self, program: &str, args: &[&str]) -> Option<String> {
        let mut command = regia_core::program::command_at(program);
        command.args(args);
        if let Some(cwd) = &self.cwd {
            command.current_dir(cwd);
        }
        process::try_output(&mut command).map(|s| s.trim().to_string())
    }

    fn host_os(&self) -> &str {
        std::env::consts::OS
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }

    fn non_empty_dir(&self, path: &Path) -> bool {
        std::fs::read_dir(path).is_ok_and(|mut d| d.next().is_some())
    }

    fn env(&self, key: &str) -> Option<String> {
        regia_core::brand::env_var(key).ok().filter(|v| !v.is_empty())
    }

    fn free_bytes(&self, path: &Path) -> Option<u64> {
        if cfg!(windows) {
            let drive = path
                .canonicalize()
                .ok()?
                .to_string_lossy()
                .trim_start_matches(r"\\?\")
                .chars()
                .next()?;
            let script = format!("(Get-PSDrive -Name {drive}).Free");
            let out = self.output("powershell", &["-NoProfile", "-Command", &script])?;
            out.trim().parse().ok()
        } else {
            let target = path.to_string_lossy();
            let out = self.output("df", &["-Pk", &target])?;
            parse_df_free_bytes(&out)
        }
    }

    fn list_dir(&self, path: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(path)
            .map(|entries| entries.filter_map(|e| e.ok().map(|e| e.path())).collect())
            .unwrap_or_default()
    }

    fn output_via_file(&self, program: &str, args: &[&str]) -> Option<String> {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = std::env::temp_dir().join(format!("regia-doctor-{}-{n}.json", std::process::id()));
        let file_arg = file.to_string_lossy().into_owned();
        let args: Vec<&str> = args
            .iter()
            .map(|a| {
                if *a == ios::JSON_FILE {
                    file_arg.as_str()
                } else {
                    *a
                }
            })
            .collect();
        let text = if self.output(program, &args).is_some() {
            std::fs::read_to_string(&file).ok()
        } else {
            None
        };
        let _ = std::fs::remove_file(&file);
        text
    }

    fn host_facts(&self) -> HostFacts {
        let info = regia::platform::OsInfo::detect();
        let (physical_cores, ram_available) = match self.host_os() {
            "linux" | "android" => (
                regia::platform::procfs::cpu_info()
                    .ok()
                    .and_then(|t| cpuinfo_physical_cores(&t)),
                regia::platform::procfs::memory_info()
                    .ok()
                    .and_then(|t| meminfo_available_bytes(&t)),
            ),
            "macos" => (
                self.output("sysctl", &["-n", "hw.physicalcpu"])
                    .and_then(|t| t.trim().parse().ok()),
                None,
            ),
            "freebsd" => (
                self.output("sysctl", &["-n", "kern.smp.cores"])
                    .and_then(|t| t.trim().parse().ok()),
                None,
            ),
            _ => (None, None),
        };
        HostFacts {
            os_version: info.version,
            arch: std::env::consts::ARCH.to_string(),
            cpu_model: info.cpu_model,
            physical_cores,
            threads: info.cpu_count.max(1),
            ram_total: (info.total_ram_bytes > 0).then_some(info.total_ram_bytes),
            ram_available,
        }
    }

    fn adapters(&self) -> HostAdapters {
        regia_render::gpu_select::host_adapters()
    }
}

/// Free bytes from `df -Pk` output: the "Available" column of the last row, in KiB.
fn parse_df_free_bytes(text: &str) -> Option<u64> {
    let row = text.lines().filter(|l| !l.trim().is_empty()).nth(1)?;
    let kib: u64 = row.split_whitespace().nth(3)?.parse().ok()?;
    kib.checked_mul(1024)
}

/// What the machine is, for the `host` section (spec 125 § 6.2).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct HostFacts {
    /// Distribution and kernel, Windows edition and build, or macOS version. Empty when unknown.
    pub(crate) os_version: String,
    /// `std::env::consts::ARCH` (`x86_64`, `aarch64`).
    pub(crate) arch: String,
    /// Processor model name. Empty when unknown.
    pub(crate) cpu_model: String,
    /// Physical cores, when the host says.
    pub(crate) physical_cores: Option<usize>,
    /// Logical threads available to the process (at least 1).
    pub(crate) threads: usize,
    /// Physical RAM in bytes, when the host says.
    pub(crate) ram_total: Option<u64>,
    /// RAM available to new processes in bytes, when the host says.
    pub(crate) ram_available: Option<u64>,
}

/// Physical cores in `/proc/cpuinfo` text: the distinct `(physical id, core id)` pairs. `None`
/// when the text has no such fields (most Arm kernels).
fn cpuinfo_physical_cores(text: &str) -> Option<usize> {
    let mut cores = std::collections::BTreeSet::new();
    for block in text.split("\n\n") {
        let field = |key: &str| {
            block.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                (k.trim() == key).then(|| v.trim().to_string())
            })
        };
        if let (Some(package), Some(core)) = (field("physical id"), field("core id")) {
            cores.insert((package, core));
        }
    }
    (!cores.is_empty()).then_some(cores.len())
}

/// `MemAvailable` from `/proc/meminfo`, in bytes.
fn meminfo_available_bytes(text: &str) -> Option<u64> {
    let line = text.lines().find(|l| l.starts_with("MemAvailable:"))?;
    let mut fields = line["MemAvailable:".len()..].split_whitespace();
    let value: u64 = fields.next()?.parse().ok()?;
    match fields.next() {
        Some("kB") | None => value.checked_mul(1024),
        Some(_) => None,
    }
}

const GIB: u64 = 1 << 30;

/// Below this much RAM the editor build does not fit (`ram_too_low`): 8 GiB nominal, less the
/// up to 1 GiB firmware, the kernel and an integrated GPU keep before `MemTotal` (ADR-10134).
const RAM_FAIL_BYTES: u64 = 7 * GIB;
/// Below this much RAM parallel builds are limited (`ram_low`): 16 GiB nominal, less 1 GiB.
const RAM_WARN_BYTES: u64 = 15 * GIB;
/// Under this many threads a cold build takes hours (`cpu_few_threads`).
const MIN_THREADS: usize = 4;
/// RAM each build job wants; `build_jobs` is capped so each job has this much available.
const BUILD_JOB_BYTES: u64 = 2 * GIB;

/// Cold build of the editor in minutes by build jobs: `(at least this many jobs, [low, high])`,
/// most jobs first. A fixed estimate documented in `book/user-guide/doctor.md`; never measured
/// by the doctor and never checked against a clock.
const COLD_BUILD_MINUTES: [(usize, [u32; 2]); 8] = [
    (32, [12, 25]),
    (24, [15, 30]),
    (16, [20, 40]),
    (12, [25, 45]),
    (8, [35, 70]),
    (6, [50, 90]),
    (4, [70, 140]),
    (1, [150, 300]),
];

/// The cold-build range for `jobs` build jobs ([`COLD_BUILD_MINUTES`]).
fn cold_build_minutes(jobs: usize) -> [u32; 2] {
    COLD_BUILD_MINUTES
        .iter()
        .find(|(min, _)| jobs >= *min)
        .map_or([150, 300], |(_, range)| *range)
}

/// Build jobs: the logical threads, capped so each job has [`BUILD_JOB_BYTES`] of available RAM
/// (total RAM when the host does not report available RAM). At least 1.
fn build_jobs(facts: &HostFacts) -> usize {
    let threads = facts.threads.max(1);
    match facts.ram_available.or(facts.ram_total) {
        Some(bytes) => threads.min(
            usize::try_from(bytes / BUILD_JOB_BYTES)
                .unwrap_or(usize::MAX)
                .max(1),
        ),
        None => threads,
    }
}

/// `1.5 GiB`.
fn gib_label(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

/// The adapter Regia would choose when no device answers for it: discrete before integrated
/// before virtual and unclassified, software last; on equal class the most VRAM; on equal VRAM
/// the first listed (Vulkan before DX12).
fn best_adapter(adapters: &[AdapterProfile]) -> Option<usize> {
    let class_rank = |c: DeviceClass| match c {
        DeviceClass::Discrete => 4,
        DeviceClass::Integrated => 3,
        DeviceClass::Virtual => 2,
        DeviceClass::Other => 1,
        DeviceClass::Cpu => 0,
    };
    adapters
        .iter()
        .enumerate()
        .max_by_key(|(i, a)| (class_rank(a.class), a.vram_mb.unwrap_or(0), std::cmp::Reverse(*i)))
        .map(|(i, _)| i)
}

/// The adapter `recommended` names: the one a device would take when the probe knows it (so the
/// doctor and the editor agree on hybrid laptops), else [`best_adapter`].
fn recommended_index(adapters: &HostAdapters) -> Option<usize> {
    adapters
        .engine_pick
        .filter(|i| *i < adapters.adapters.len())
        .or_else(|| best_adapter(&adapters.adapters))
}

/// The smallest built-in install tier (`regia_framework::install_tier`, ADR-8036) whose
/// `preset_max` allows `tier` (VeryLow and Low → `minimal`, Medium → `low`, High → `high`,
/// Ultra → `ultra`; the mobile and Deck tiers by their desktop neighbours).
fn install_tier_for(tier: QualityTier) -> &'static str {
    let rank = |t: QualityTier| match t {
        QualityTier::MobileLow | QualityTier::VeryLow | QualityTier::Low => 0,
        QualityTier::MobileHigh | QualityTier::Deck | QualityTier::Medium => 1,
        QualityTier::High => 2,
        QualityTier::Ultra => 3,
    };
    let want = rank(tier);
    regia_framework::install_tier::BUILTIN_TIER_IDS
        .into_iter()
        .find(|id| {
            regia_framework::install_tier::builtin(id)
                .ok()
                .and_then(|t| QualityTier::from_name(&t.preset_max))
                .is_some_and(|max| rank(max) >= want)
        })
        .unwrap_or("ultra")
}

/// The top-level `recommended` object (spec 125 § 6.2).
#[derive(Debug, Clone, PartialEq)]
struct Recommended {
    /// `<adapter name> (<backend>)`.
    adapter: String,
    vendor_id: u32,
    device_id: u32,
    quality_tier: QualityTier,
    install_tier: &'static str,
    rule: String,
    evidence: String,
    reason: String,
    build_jobs: usize,
    cold_build_minutes: [u32; 2],
}

impl Recommended {
    /// What the game's first launch picks on this machine, `None` with no adapter.
    fn of(facts: &HostFacts, adapters: &HostAdapters) -> Option<Self> {
        let adapter = &adapters.adapters[recommended_index(adapters)?];
        let detection = detect(adapter, &GpuTierTable::builtin());
        let jobs = build_jobs(facts);
        Some(Self {
            adapter: adapter_label(adapter),
            vendor_id: adapter.vendor,
            device_id: adapter.device,
            quality_tier: detection.tier,
            install_tier: install_tier_for(detection.tier),
            rule: detection.rule,
            evidence: detection.evidence,
            reason: detection.reason,
            build_jobs: jobs,
            cold_build_minutes: cold_build_minutes(jobs),
        })
    }

    fn to_json(&self) -> Value {
        json!({
            "adapter": self.adapter,
            "vendor_id": self.vendor_id,
            "device_id": self.device_id,
            "quality_tier": self.quality_tier.name(),
            "install_tier": self.install_tier,
            "rule": self.rule,
            "evidence": self.evidence,
            "reason": self.reason,
            "build_jobs": self.build_jobs,
            "cold_build_minutes": self.cold_build_minutes,
        })
    }

    fn text(&self) -> String {
        format!(
            "\n[Recommended]\n  adapter: {}\n  quality tier: {} ({}, {})\n  install tier: {}\n  build jobs: {}; a cold build of the editor takes about {}-{} min (estimate)\n  reason: {}\n",
            self.adapter,
            self.quality_tier,
            self.rule,
            self.evidence,
            self.install_tier,
            self.build_jobs,
            self.cold_build_minutes[0],
            self.cold_build_minutes[1],
            self.reason,
        )
    }
}

/// `NVIDIA GeForce RTX 4070 (Vulkan)`.
fn adapter_label(adapter: &AdapterProfile) -> String {
    if adapter.backend.is_empty() {
        adapter.name.clone()
    } else {
        format!("{} ({})", adapter.name, adapter.backend)
    }
}

/// The `host` section: `os`, `cpu`, `memory`, one `gpu` row per adapter, `graphics_api`, `display`.
fn check_host(probe: &dyn Probe, facts: &HostFacts, adapters: &HostAdapters) -> Vec<Check> {
    let mut out = vec![
        check_os(probe.host_os(), facts),
        check_cpu(facts),
        check_memory(facts),
    ];
    out.extend(check_gpus(probe.host_os(), adapters));
    out.push(check_graphics_api(probe.host_os(), &adapters.adapters));
    out.push(check_display(probe));
    out
}

/// The oldest macOS major version Regia Engine supports: macOS 13 Ventura (ADR-8821 item 2).
const MACOS_MIN_MAJOR: u32 = 13;

/// The major version in the macOS `os_version` string (`macOS 26.6` gives 26). `None` when
/// `sw_vers` did not answer (`macOS`) or the version is not a number.
fn macos_major(version: &str) -> Option<u32> {
    let number = version.trim().strip_prefix("macOS")?.trim();
    number.split('.').next()?.parse().ok()
}

/// The oldest FreeBSD major release Regia Engine supports (ADR-15360).
const FREEBSD_MIN_MAJOR: u32 = 14;

/// The major release in a FreeBSD `os_version` string (`FreeBSD 14.4-RELEASE (kernel 14.4-RELEASE-p2)` gives
/// 14): the lower of the userland's and the running kernel's when the string names both, since a program needs
/// both at the supported release. `None` when the string holds neither number.
fn freebsd_major(version: &str) -> Option<u32> {
    let major_after = |marker: &str| -> Option<u32> {
        let rest = version.split_once(marker)?.1;
        let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        rest[..end].parse().ok()
    };
    match (major_after("FreeBSD "), major_after("(kernel ")) {
        (Some(userland), Some(kernel)) => Some(userland.min(kernel)),
        (userland, kernel) => userland.or(kernel),
    }
}

/// The `os` row: Linux and Windows on x86_64 or aarch64, FreeBSD 14 or later on x86_64 (ADR-15360), and
/// macOS on Apple Silicon at macOS 13 or later (ADR-8821), are supported hosts. An Intel Mac and FreeBSD on
/// aarch64 are `os_arch_unsupported`, an older macOS or FreeBSD `os_too_old`, anything else `os_unsupported`.
/// With an unknown macOS version the minimum cannot be checked: `os_version_unknown`. An unknown FreeBSD version
/// is not flagged.
fn check_os(os: &str, facts: &HostFacts) -> Check {
    let s = "host";
    let what = if facts.os_version.is_empty() {
        os.to_string()
    } else {
        facts.os_version.clone()
    };
    let detail = format!("{what}, {} ({os})", facts.arch);
    let arch = facts.arch.as_str();
    match (os, arch) {
        ("linux" | "windows", "x86_64" | "aarch64") => Check::ok(s, "os", detail),
        ("macos", "aarch64") => match macos_major(&facts.os_version) {
            Some(major) if major < MACOS_MIN_MAJOR => Check::problem(
                s,
                "os",
                CheckStatus::Fail,
                "os_too_old",
                format!(
                    "{detail}: Regia Engine supports macOS {MACOS_MIN_MAJOR} Ventura or later; packages are built for \
                     macOS {MACOS_MIN_MAJOR}.0 and do not start on older versions"
                ),
                format!(
                    "update macOS to {MACOS_MIN_MAJOR} Ventura or later (System Settings > General > Software Update)"
                ),
            ),
            Some(_) => Check::ok(s, "os", detail),
            None => Check::incomplete(
                s,
                "os",
                "os_version_unknown",
                format!(
                    "{detail}: the macOS version could not be read, so the macOS {MACOS_MIN_MAJOR} minimum was not checked"
                ),
                format!("run `sw_vers -productVersion`; it must be {MACOS_MIN_MAJOR} or later"),
            ),
        },
        ("macos", "x86_64") => Check::problem(
            s,
            "os",
            CheckStatus::Fail,
            "os_arch_unsupported",
            format!(
                "{detail}: on macOS, Regia Engine supports Apple Silicon (M1 or later) only; there is no Intel build"
            ),
            "use an Apple Silicon Mac (M1 or later) with the aarch64-apple-darwin build of the tools; under Rosetta, \
             install the native aarch64 Rust toolchain and rebuild",
        ),
        ("freebsd", "x86_64") => match freebsd_major(&facts.os_version) {
            Some(major) if major < FREEBSD_MIN_MAJOR => Check::problem(
                s,
                "os",
                CheckStatus::Fail,
                "os_too_old",
                format!("{detail}: Regia Engine supports FreeBSD {FREEBSD_MIN_MAJOR} or later"),
                format!("upgrade the system and its kernel to FreeBSD {FREEBSD_MIN_MAJOR} or later"),
            ),
            _ => Check::ok(s, "os", detail),
        },
        ("freebsd", "aarch64") => Check::problem(
            s,
            "os",
            CheckStatus::Fail,
            "os_arch_unsupported",
            format!(
                "{detail}: on FreeBSD, Regia Engine supports x86_64 (amd64) only; there is no aarch64 build"
            ),
            "use an x86_64 (amd64) FreeBSD machine with the x86_64-unknown-freebsd build of the tools",
        ),
        _ => Check::problem(
            s,
            "os",
            CheckStatus::Fail,
            "os_unsupported",
            format!(
                "{detail}: Regia Engine's tools run on Linux and Windows (x86_64 or aarch64), FreeBSD (x86_64) and \
                 macOS (Apple Silicon)"
            ),
            "use a Linux or Windows machine on x86_64 or aarch64, a FreeBSD machine on x86_64, or an Apple Silicon Mac",
        ),
    }
}

fn check_cpu(facts: &HostFacts) -> Check {
    let s = "host";
    let mut parts = Vec::new();
    if !facts.cpu_model.is_empty() {
        parts.push(facts.cpu_model.clone());
    }
    if let Some(cores) = facts.physical_cores {
        parts.push(format!("{cores} cores"));
    }
    parts.push(format!("{} threads", facts.threads));
    let detail = parts.join(", ");
    if facts.threads < MIN_THREADS {
        Check::problem(
            s,
            "cpu",
            CheckStatus::Warn,
            "cpu_few_threads",
            format!("{detail}: with under {MIN_THREADS} threads a cold build takes hours"),
            "build on a machine with more cores, or use a prebuilt tools archive when one exists for this OS",
        )
    } else {
        Check::ok(s, "cpu", detail)
    }
}

fn check_memory(facts: &HostFacts) -> Check {
    let s = "host";
    let Some(total) = facts.ram_total else {
        return Check::incomplete(
            s,
            "memory",
            "ram_unreadable",
            "total RAM could not be read on this host",
            "compare the machine's RAM with the 8 GiB minimum (16 GiB recommended) by hand",
        );
    };
    let detail = match facts.ram_available {
        Some(avail) => format!("{} total, {} available", gib_label(total), gib_label(avail)),
        None => format!("{} total", gib_label(total)),
    };
    if total < RAM_FAIL_BYTES {
        Check::problem(
            s,
            "memory",
            CheckStatus::Fail,
            "ram_too_low",
            format!("{detail}: the editor build needs 8 GiB"),
            "build on a machine with 8 GiB of RAM or more (16 GiB recommended)",
        )
    } else if total < RAM_WARN_BYTES {
        Check::problem(
            s,
            "memory",
            CheckStatus::Warn,
            "ram_low",
            format!("{detail}: under 16 GiB limits parallel builds"),
            "close other programs while building, or build with fewer jobs (`cargo build -j <recommended.build_jobs>`)",
        )
    } else {
        Check::ok(s, "memory", detail)
    }
}

/// The OS setting that makes a hybrid laptop give the editor its discrete GPU.
fn discrete_gpu_fix(os: &str) -> &'static str {
    match os {
        "windows" => {
            "Settings > System > Display > Graphics: set regia-editor and your game to High performance (or set REGIA_GPU_NAME to part of the discrete GPU's name)"
        }
        "macos" => {
            "System Settings > Battery > Options: turn automatic graphics switching off (or set REGIA_GPU_NAME to part of the discrete GPU's name)"
        }
        _ => {
            "run on the discrete GPU: Mesa `DRI_PRIME=1`, NVIDIA `__NV_PRIME_RENDER_OFFLOAD=1`, or set REGIA_GPU_NAME to part of its name"
        }
    }
}

/// How to install the hardware Vulkan driver on a FreeBSD host: the kernel half is a package of its own there.
const FREEBSD_GPU_DRIVER: &str = "install your GPU's Vulkan driver (AMD and Intel: `pkg install mesa-dri drm-kmod`, then load the kernel module as drm-kmod's message says; NVIDIA: `pkg install nvidia-driver`)";

/// How to install any Vulkan driver on a FreeBSD host, the software one included (`mesa-dri` ships lavapipe).
const FREEBSD_ANY_VULKAN: &str = "install your GPU's Vulkan driver (AMD and Intel: `pkg install mesa-dri drm-kmod`, then load the kernel module as drm-kmod's message says; NVIDIA: `pkg install nvidia-driver`); `pkg install mesa-dri` alone gives Mesa's lavapipe for software rendering";

/// One `gpu` row per adapter, or a `gpu_none` failure.
fn check_gpus(os: &str, adapters: &HostAdapters) -> Vec<Check> {
    let s = "host";
    let list = &adapters.adapters;
    if list.is_empty() {
        return vec![Check::problem(
            s,
            "gpu",
            CheckStatus::Fail,
            "gpu_none",
            "no GPU adapter on Regia Engine's backends (Vulkan, Direct3D 12, Metal)",
            match os {
                "linux" => {
                    "install your GPU's Vulkan driver (Mesa: vulkan-radeon / vulkan-intel; NVIDIA: the proprietary driver), or Mesa's lavapipe (vulkan-swrast) for software rendering"
                }
                "freebsd" => FREEBSD_ANY_VULKAN,
                _ => "install or update your GPU's driver",
            },
        )];
    }
    let hardware = list.iter().any(|a| a.class != DeviceClass::Cpu);
    let discrete = list.iter().any(|a| a.class == DeviceClass::Discrete);
    let chosen = recommended_index(adapters);
    list.iter()
        .enumerate()
        .map(|(i, a)| {
            let vram = a.vram_label().map_or_else(|| "VRAM unknown".to_string(), |v| format!("{v} VRAM"));
            let class = if a.class == DeviceClass::Cpu {
                "software"
            } else {
                a.class.name()
            };
            let mut detail = format!(
                "#{i} {} (vendor 0x{:04x}, device 0x{:04x}), {vram}, {}, {class}",
                a.name, a.vendor, a.device, a.backend
            );
            if !a.driver.is_empty() {
                detail.push_str(&format!(", driver {}", a.driver));
            }
            if chosen == Some(i) {
                detail.push_str("; the editor and games use this one");
            }
            if a.class == DeviceClass::Cpu && !hardware {
                Check::problem(
                    s,
                    "gpu",
                    CheckStatus::Warn,
                    "gpu_software_only",
                    format!("{detail}: only a software rasterizer; everything works, slowly"),
                    match os {
                        "linux" => {
                            "install your GPU's Vulkan driver (Mesa: vulkan-radeon / vulkan-intel; NVIDIA: the proprietary driver)"
                        }
                        "freebsd" => FREEBSD_GPU_DRIVER,
                        _ => "install or update your GPU's driver",
                    },
                )
            } else if adapters.engine_pick == Some(i) && a.class == DeviceClass::Integrated && discrete {
                Check::problem(
                    s,
                    "gpu",
                    CheckStatus::Warn,
                    "gpu_discrete_unused",
                    format!("{detail}, although this machine has a discrete GPU"),
                    discrete_gpu_fix(os),
                )
            } else {
                Check::ok(s, "gpu", detail)
            }
        })
        .collect()
}

/// Which of Vulkan, Direct3D 12 and Metal an adapter was created with.
fn check_graphics_api(os: &str, adapters: &[AdapterProfile]) -> Check {
    let s = "host";
    let mut apis: Vec<&str> = Vec::new();
    for a in adapters {
        if !a.backend.is_empty() && !apis.contains(&a.backend.as_str()) {
            apis.push(&a.backend);
        }
    }
    let has = |b: &str| apis.iter().any(|a| a.eq_ignore_ascii_case(b));
    let detail = if apis.is_empty() {
        "no adapter, so no graphics API".to_string()
    } else {
        apis.join(", ")
    };
    match os {
        "windows" if !has("dx12") => Check::problem(
            s,
            "graphics_api",
            CheckStatus::Warn,
            "dx12_missing",
            format!("{detail}: no Direct3D 12 adapter, the fallback when Vulkan fails"),
            "update Windows and the GPU driver (Direct3D 12 needs Windows 10 or 11 and a feature level 11 GPU)",
        ),
        "windows" if !has("vulkan") => Check::problem(
            s,
            "graphics_api",
            CheckStatus::Warn,
            "vulkan_missing",
            format!("{detail}: no Vulkan adapter; Regia Engine runs on Direct3D 12 (ADR-201)"),
            "update the GPU driver (it installs the Vulkan driver and loader)",
        ),
        "macos" | "windows" => Check::ok(s, "graphics_api", detail),
        _ if !has("vulkan") => Check::problem(
            s,
            "graphics_api",
            CheckStatus::Fail,
            "vulkan_missing",
            format!("{detail}: Regia Engine renders through Vulkan here"),
            if os == "freebsd" {
                FREEBSD_ANY_VULKAN
            } else {
                "install your GPU's Vulkan driver (Mesa: vulkan-radeon / vulkan-intel; NVIDIA: the proprietary driver), or Mesa's lavapipe (vulkan-swrast)"
            },
        ),
        _ => Check::ok(s, "graphics_api", detail),
    }
}

/// A display server or window system (Linux: `WAYLAND_DISPLAY` or `DISPLAY`; others: always).
fn check_display(probe: &dyn Probe) -> Check {
    let s = "host";
    if matches!(probe.host_os(), "windows" | "macos") {
        return Check::ok(s, "display", "the OS window system");
    }
    if let Some(w) = probe.env("WAYLAND_DISPLAY") {
        Check::ok(s, "display", format!("Wayland ({w})"))
    } else if let Some(x) = probe.env("DISPLAY") {
        Check::ok(s, "display", format!("X11 ({x})"))
    } else {
        Check::problem(
            s,
            "display",
            CheckStatus::Warn,
            "display_none",
            "no WAYLAND_DISPLAY or DISPLAY: a headless machine",
            "the editor window needs a desktop session; `regia editor --headless` and games under `xvfb-run` still work",
        )
    }
}

/// `--redact`: the home directory becomes `~`, the user name `<user>` (where it stands alone, not
/// inside a longer word), and UUIDs `<uuid>`.
#[derive(Debug, Clone)]
struct Redactor {
    home: Option<String>,
    user: Option<String>,
}

impl Redactor {
    fn of(probe: &dyn Probe) -> Self {
        let home = probe
            .env("HOME")
            .or_else(|| probe.env("USERPROFILE"))
            .map(|h| h.trim_end_matches(['/', '\\']).to_string())
            .filter(|h| h.len() > 1);
        let user = probe
            .env("USER")
            .or_else(|| probe.env("USERNAME"))
            .filter(|u| !u.is_empty());
        Self { home, user }
    }

    fn apply(&self, text: &str) -> String {
        let mut out = match &self.home {
            Some(home) => replace_ignoring_case(text, home, "~", false),
            None => text.to_string(),
        };
        if let Some(user) = &self.user {
            out = replace_word(&out, user, "<user>");
        }
        replace_uuids(&out)
    }
}

/// `text` with every `word` that has no letter or digit right before or after it replaced,
/// ignoring ASCII case (a distribution named after the user, `Zed Linux` for user `zed`).
fn replace_word(text: &str, word: &str, with: &str) -> String {
    replace_ignoring_case(text, word, with, true)
}

/// `text` with every occurrence of `needle` replaced by `with`, ignoring ASCII case; with
/// `whole_word`, only occurrences with no letter or digit right before or after them.
fn replace_ignoring_case(text: &str, needle: &str, with: &str, whole_word: bool) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    // ASCII lowercasing keeps every byte offset, so positions found in `lower` index `text`.
    let lower = text.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    while let Some(found) = lower[from..].find(&needle) {
        let at = from + found;
        let end = at + needle.len();
        let before = text[..at].chars().next_back();
        let after = text[end..].chars().next();
        let alone = !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric);
        out.push_str(&text[from..at]);
        out.push_str(if alone || !whole_word {
            with
        } else {
            &text[at..end]
        });
        from = end;
    }
    out.push_str(&text[from..]);
    out
}

/// `text` with every 8-4-4-4-12 hex UUID replaced by `<uuid>`.
fn replace_uuids(text: &str) -> String {
    static UUID: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").ok()
    });
    match UUID.as_ref() {
        Some(re) => re.replace_all(text, "<uuid>").into_owned(),
        None => text.to_string(),
    }
}

/// [`Redactor::apply`] on every detail and fix, and on `recommended`'s free text.
fn redact_all(redactor: &Redactor, checks: &mut [Check], recommended: Option<&mut Recommended>) {
    for c in checks {
        c.detail = redactor.apply(&c.detail);
        c.fix = c.fix.as_deref().map(|f| redactor.apply(f));
    }
    if let Some(r) = recommended {
        r.adapter = redactor.apply(&r.adapter);
        r.reason = redactor.apply(&r.reason);
    }
}

/// Below this many free bytes a build is likely to fail part way (`disk_full`).
const DISK_FAIL_BYTES: u64 = 2 << 30;
/// Below this many free bytes a cold build or an Android package may not fit (`disk_low`).
const DISK_WARN_BYTES: u64 = 15 << 30;
/// The oldest NDK major version Android builds accept (`AGENTS.md` § 5: r27+).
const MIN_NDK_MAJOR: u32 = 27;

/// Free disk space where builds write (`dir`, the project): a cold build of the engine and an
/// Android package take many GiB.
fn check_disk(probe: &dyn Probe, section: &'static str, dir: &Path) -> Check {
    let gib = |b: u64| format!("{:.1} GiB", b as f64 / f64::from(1u32 << 30));
    match probe.free_bytes(dir) {
        None => Check::incomplete(
            section,
            "disk",
            "disk_unreadable",
            format!("free space of {} could not be read on this host", dir.display()),
            "check that --project is an existing directory, or compare its free space with 15 GiB by hand",
        ),
        Some(b) if b < DISK_FAIL_BYTES => Check::problem(
            section,
            "disk",
            CheckStatus::Fail,
            "disk_full",
            format!("only {} free where {} builds", gib(b), dir.display()),
            "free space: `cargo clean`, or set CARGO_TARGET_DIR to a larger volume (need 15 GiB or more)",
        ),
        Some(b) if b < DISK_WARN_BYTES => Check::problem(
            section,
            "disk",
            CheckStatus::Warn,
            "disk_low",
            format!(
                "{} free where {} builds; a cold build wants 15 GiB",
                gib(b),
                dir.display()
            ),
            "free space with `cargo clean`, or set CARGO_TARGET_DIR to a larger volume",
        ),
        Some(b) => Check::ok(section, "disk", format!("{} free", gib(b))),
    }
}

/// The major version of an NDK revision string (`28.0.13004108` → 28).
fn ndk_major(version: &str) -> Option<u32> {
    version.split('.').next()?.trim().parse().ok()
}

/// The SDK parts `sdkmanager` installs next to the NDK: a platform and build tools.
fn check_android_sdk_parts(probe: &dyn Probe, sdk: &Path) -> Vec<Check> {
    let s = "android";
    let mut out = Vec::new();
    for (dir, name, code, package) in [
        (
            "platforms",
            "sdk-platform",
            "android_platform_missing",
            "platforms;android-35",
        ),
        (
            "build-tools",
            "sdk-build-tools",
            "android_build_tools_missing",
            "build-tools;35.0.0",
        ),
    ] {
        let path = sdk.join(dir);
        out.push(if probe.non_empty_dir(&path) {
            Check::ok(s, name, path.display().to_string())
        } else {
            Check::problem(
                s,
                name,
                CheckStatus::Fail,
                code,
                format!("{} is missing or empty", path.display()),
                format!("sdkmanager \"{package}\""),
            )
        });
    }
    out
}

/// A section of the report, in print order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Section {
    Host,
    Rust,
    Linux,
    Windows,
    Deck,
    Macos,
    Ios,
    Android,
    Gpu,
    Project,
}

impl Section {
    fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Rust => "rust",
            Self::Linux => "linux",
            Self::Windows => "windows",
            Self::Deck => "deck",
            Self::Macos => "macos",
            Self::Ios => "ios",
            Self::Android => "android",
            Self::Gpu => "gpu",
            Self::Project => "project",
        }
    }

    /// The heading in the text report. The `linux` section holds the Vulkan desktop checks FreeBSD hosts
    /// run too, so its heading names the host.
    fn title(self, host_os: &str) -> &'static str {
        match self {
            Self::Host => "This machine",
            Self::Rust => "Rust",
            Self::Linux if host_os == "freebsd" => "FreeBSD desktop (Vulkan)",
            Self::Linux => "Linux desktop (Vulkan)",
            Self::Windows => "Windows",
            Self::Deck => "Steam Deck bundle",
            Self::Macos => "macOS (Apple Silicon)",
            Self::Ios => "iOS (iPhone and iPad)",
            Self::Android => "Android",
            Self::Gpu => "GPU ray tracing",
            Self::Project => "Game project root settings",
        }
    }
}

/// The sections `--platform` selects on a `host_os` machine. `host` is always among them.
///
/// # Errors
/// An unknown platform name: the message lists the valid ones.
fn sections_for(platform: Option<&str>, host_os: &str) -> Result<Vec<Section>> {
    let host_desktop = match host_os {
        "windows" => Section::Windows,
        "macos" => Section::Macos,
        _ => Section::Linux,
    };
    let mut sections = match platform {
        None => vec![Section::Rust, host_desktop, Section::Gpu, Section::Android],
        Some("linux") => vec![Section::Rust, Section::Linux, Section::Gpu],
        Some("windows") => vec![Section::Rust, Section::Windows, Section::Gpu],
        Some("macos") => vec![Section::Rust, Section::Macos, Section::Gpu],
        Some("ios") => vec![Section::Rust, Section::Ios],
        Some("deck") => vec![Section::Rust, Section::Deck],
        Some("android") => vec![Section::Rust, Section::Android],
        Some("gpu") => vec![Section::Gpu],
        Some("project") => vec![Section::Project],
        Some("all") => vec![
            Section::Rust,
            host_desktop,
            Section::Windows,
            Section::Deck,
            Section::Macos,
            Section::Ios,
            Section::Android,
            Section::Gpu,
        ],
        Some(other) => {
            return Err(crate::commands::assets_validate::UsageError(format!(
                "unknown --platform {other:?}: expected one of {}",
                PLATFORMS.join(", ")
            ))
            .into());
        }
    };
    sections.push(Section::Host);
    sections.sort();
    sections.dedup();
    Ok(sections)
}

/// Run `regia doctor`.
///
/// # Errors
/// An unknown `--platform`, any failed check, or [`DoctorIncomplete`] (the last two after the report
/// is printed).
pub fn run(args: &DoctorArgs) -> Result<()> {
    let probe = System {
        cwd: Some(args.project.clone()).filter(|p| p.is_dir()),
    };
    run_with(args, &probe, check_ray_tracing)
}

/// [`run`] with the machine probe and the GPU checks injected, so the wiring is tested
/// hermetically (the tests use a fake probe; the old smoke test paid for real subprocesses and
/// a Vulkan instance in every `cargo test` run, and asserted nothing on its real-machine half).
fn run_with(args: &DoctorArgs, probe: &dyn Probe, gpu_checks: fn() -> Vec<Check>) -> Result<()> {
    if let Some(dir) = &args.verify_paks {
        return verify_paks(dir, args.json);
    }
    let sections = sections_of(args, probe.host_os())?;
    let host = HostScan::of(probe);
    let mut checks = collect_checks(args, probe, gpu_checks, &sections, &host);
    let mut recommended = Recommended::of(&host.facts, &host.adapters);
    if args.redact {
        redact_all(&Redactor::of(probe), &mut checks, recommended.as_mut());
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&report_json(
                &checks,
                probe.host_os(),
                &sections,
                recommended.as_ref()
            ))?
        );
    } else {
        print!(
            "{}",
            report_text(&checks, probe.host_os(), &sections, recommended.as_ref())
        );
    }
    finish(&checks)
}

/// The sections of a run: [`sections_for`] its `--platform`, plus `project` when no platform (or
/// `all`) is given and `--project` is a game project.
///
/// # Errors
/// An unknown platform name.
fn sections_of(args: &DoctorArgs, host_os: &str) -> Result<Vec<Section>> {
    let mut sections = sections_for(args.platform.as_deref(), host_os)?;
    if matches!(args.platform.as_deref(), None | Some("all")) && is_game_project(&args.project) {
        sections.push(Section::Project);
        sections.sort();
        sections.dedup();
    }
    Ok(sections)
}

/// Whether `project` is a game project (it holds a `Regia.toml`), so a plain `regia doctor` there
/// checks its root settings too.
fn is_game_project(project: &Path) -> bool {
    project.join("Regia.toml").is_file()
}

/// The Cargo home whose `config.toml` a build reads last: `CARGO_HOME`, else `~/.cargo`.
fn cargo_home(probe: &dyn Probe) -> Option<PathBuf> {
    probe
        .env("CARGO_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            probe
                .env("HOME")
                .or_else(|| probe.env("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".cargo"))
        })
}

/// The host facts and adapters of one run, probed once for the `host` section and `recommended`.
struct HostScan {
    facts: HostFacts,
    adapters: HostAdapters,
}

impl HostScan {
    fn of(probe: &dyn Probe) -> Self {
        Self {
            facts: probe.host_facts(),
            adapters: probe.adapters(),
        }
    }
}

/// The checks of one run: one batch per section — the disk check is added to Rust and the GPU
/// probe injected — with Android failures softened to warnings when no `--platform` was given.
fn collect_checks(
    args: &DoctorArgs,
    probe: &dyn Probe,
    gpu_checks: fn() -> Vec<Check>,
    sections: &[Section],
    host: &HostScan,
) -> Vec<Check> {
    let mut checks = Vec::new();
    for section in sections {
        checks.extend(match section {
            Section::Host => check_host(probe, &host.facts, &host.adapters),
            Section::Android => {
                let mut android = check_android(probe);
                android.extend(check_android_signing(
                    probe,
                    android_manifest_text(&args.project).as_deref(),
                ));
                android
            }
            Section::Gpu => gpu_checks(),
            Section::Macos => check_macos(probe, project_notarizes(&args.project)),
            Section::Ios => ios::check_ios(probe, ios::project(&args.project).as_ref(), now_unix()),
            Section::Project => project::check_project(
                probe,
                &project::ProjectFiles::load(&args.project, cargo_home(probe).as_deref()),
            ),
            Section::Rust => {
                let mut rust = checks_for(Section::Rust, probe);
                rust.push(check_disk(probe, "rust", &args.project));
                rust
            }
            other => checks_for(*other, probe),
        });
    }
    if args.platform.is_none() {
        soften_android(&mut checks);
    }
    if sections.contains(&Section::Host) {
        checks.push(check_log_sharing(probe));
    }
    checks
}

/// The `log sharing` row (spec 28 § 10.7, ADR-10631): the user's answer to "Send crash and error
/// logs to the Regia team?", read from the user config the probe's environment names. Off unless
/// the saved answer is yes; information only, never a warning.
fn check_log_sharing(probe: &dyn Probe) -> Check {
    use regia_crash::relay::consent::{self, Answer};
    let s = "host";
    if !regia_crash::relay::supported() {
        return Check::info(
            s,
            "log sharing",
            "ok",
            "not offered on this platform; nothing is sent",
        );
    }
    let windows = probe.host_os() == "windows";
    let config = regia_crash::relay::paths::config_dir_from(
        |key| probe.env(key).map(std::ffi::OsString::from),
        windows,
    );
    let answer = config.map_or(Answer::NotAnswered, |dir| {
        consent::load(&consent::path_in(&dir)).answer
    });
    let detail = match answer {
        Answer::Yes => "on: crash and error logs are sent to the Regia team (`regia logs off` stops it)",
        Answer::No => "off: nothing is sent (`regia logs on` to share crash and error logs)",
        Answer::NotAnswered => {
            "off (never asked; the default is no): nothing is sent (`regia logs ask` to choose)"
        }
    };
    Check::info(s, "log sharing", "ok", detail)
}

/// The `regia doctor --redact` text of this host without the GPU ray-tracing probe: what a shared
/// log report carries as `doctor.txt` (`regia logs send`, ADR-10631).
pub(crate) fn redacted_report_text() -> String {
    let args = DoctorArgs {
        platform: None,
        project: PathBuf::from("."),
        verify_paks: None,
        json: false,
        redact: true,
    };
    let probe = System { cwd: None };
    let Ok(sections) = sections_for(None, probe.host_os()) else {
        return String::new();
    };
    let host = HostScan::of(&probe);
    let mut checks = collect_checks(&args, &probe, Vec::new, &sections, &host);
    let mut recommended = Recommended::of(&host.facts, &host.adapters);
    redact_all(&Redactor::of(&probe), &mut checks, recommended.as_mut());
    report_text(&checks, probe.host_os(), &sections, recommended.as_ref())
}

/// With no `--platform`, Android is checked as a courtesy, not a gate: its failures become
/// warnings (codes and fixes unchanged) so `regia doctor && regia package` still works for a
/// desktop game on a machine without the Android SDK. `--platform android` or `all` keeps them
/// as failures. A check that could not run stays incomplete in the report, but does not decide the
/// outcome.
fn soften_android(checks: &mut [Check]) {
    for c in checks.iter_mut().filter(|c| c.section == "android") {
        if c.status == CheckStatus::Fail {
            c.status = CheckStatus::Warn;
        }
        c.required = false;
    }
}

/// The codes of the checks with `status`, in report order.
fn codes_with(checks: &[Check], status: CheckStatus) -> Vec<&'static str> {
    checks
        .iter()
        .filter(|c| c.status == status)
        .map(|c| c.code)
        .collect()
}

/// The `--json` document. `recommended` is `null` with no adapter.
fn report_json(
    checks: &[Check],
    host_os: &str,
    sections: &[Section],
    recommended: Option<&Recommended>,
) -> Value {
    let failed = codes_with(checks, CheckStatus::Fail);
    json!({
        "schema": DOCTOR_SCHEMA,
        "kind": "regia_doctor",
        "host": host_os,
        "ok": failed.is_empty() && !checks.iter().any(Check::blocks_as_incomplete),
        "sections": sections.iter().map(|s| s.name()).collect::<Vec<_>>(),
        "failed": failed,
        "incomplete": codes_with(checks, CheckStatus::Incomplete),
        "warnings": checks.iter().filter(|c| c.status == CheckStatus::Warn).count(),
        "checks": checks.iter().map(Check::to_json).collect::<Vec<_>>(),
        "recommended": recommended.map(Recommended::to_json),
    })
}

/// The text report: one block per section, one line per check, the fix under each problem, the
/// summary, then the `recommended` block last.
fn report_text(
    checks: &[Check],
    host_os: &str,
    sections: &[Section],
    recommended: Option<&Recommended>,
) -> String {
    let mut out = String::from("Regia Engine Doctor\n==============\n");
    for section in sections {
        out.push_str(&format!("\n[{}]\n", section.title(host_os)));
        for c in checks.iter().filter(|c| c.section == section.name()) {
            let tag = match c.status {
                CheckStatus::Ok => "ok  ",
                CheckStatus::Warn => "WARN",
                CheckStatus::Fail => "FAIL",
                CheckStatus::Incomplete => "????",
                CheckStatus::Info => "    ",
            };
            out.push_str(&format!("  {tag} {}: {}\n", c.name, c.detail));
            if let Some(fix) = &c.fix {
                out.push_str(&format!("       fix: {fix}\n"));
            }
        }
    }
    out.push('\n');
    let failed = checks.iter().filter(|c| c.status == CheckStatus::Fail).count();
    let warned = checks.iter().filter(|c| c.status == CheckStatus::Warn).count();
    let incomplete = codes_with(checks, CheckStatus::Incomplete).len();
    out.push_str(&match (failed, incomplete) {
        (0, 0) => format!("All checks passed ({warned} warning(s)).\n"),
        (0, _) => format!(
            "No check failed, but {incomplete} check(s) could not run (????), {warned} warning(s). \
             What they check is not known: see the `fix:` lines above, then run `regia doctor` again.\n"
        ),
        (_, 0) => format!(
            "{failed} check(s) failed, {warned} warning(s). Run the `fix:` commands above, then `regia doctor` again.\n"
        ),
        _ => format!(
            "{failed} check(s) failed, {incomplete} could not run, {warned} warning(s). Run the `fix:` commands above, \
             then `regia doctor` again.\n"
        ),
    });
    if sections.contains(&Section::Host) {
        match recommended {
            Some(r) => out.push_str(&r.text()),
            None => out.push_str("\n[Recommended]\n  none: no GPU adapter, so no quality tier\n"),
        }
    }
    out
}

/// No check failed, but at least one that was asked for could not run: `regia` exits with
/// [`DoctorIncomplete::EXIT_CODE`], not with a failure's 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorIncomplete {
    /// The codes of the checks that could not run, in report order.
    pub codes: Vec<&'static str>,
}

impl DoctorIncomplete {
    /// The exit code of a run without failures whose checks did not all run (`book/agents/doctor.md`).
    pub const EXIT_CODE: u8 = 3;
}

impl std::fmt::Display for DoctorIncomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} doctor check(s) could not run: {}",
            self.codes.len(),
            self.codes.join(", ")
        )
    }
}

impl std::error::Error for DoctorIncomplete {}

/// A failed check is an error so `regia doctor && regia package` stops; the error names the codes.
/// Without a failure, a required check that could not run is [`DoctorIncomplete`].
fn finish(checks: &[Check]) -> Result<()> {
    let failed = codes_with(checks, CheckStatus::Fail);
    if !failed.is_empty() {
        bail!("{} doctor check(s) failed: {}", failed.len(), failed.join(", "));
    }
    let codes: Vec<&'static str> = checks
        .iter()
        .filter(|c| c.blocks_as_incomplete())
        .map(|c| c.code)
        .collect();
    if codes.is_empty() {
        Ok(())
    } else {
        Err(DoctorIncomplete { codes }.into())
    }
}

/// One pak's outcome in `--verify-paks`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PakRow {
    path: PathBuf,
    /// `ok`, `unhashed` or `corrupt`.
    status: &'static str,
    detail: Option<String>,
}

impl PakRow {
    fn to_json(&self) -> Value {
        json!({
            "path": self.path.display().to_string(),
            "status": self.status,
            "detail": self.detail,
        })
    }
}

/// Hash every `.fpak` in `dir` (sorted by path).
fn pak_rows(dir: &Path) -> Result<Vec<PakRow>> {
    let mut paks: Vec<PathBuf> = std::fs::read_dir(dir)
        .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "fpak"))
        .collect();
    paks.sort();
    if paks.is_empty() {
        bail!("no .fpak files in {}", dir.display());
    }
    Ok(paks
        .into_iter()
        .map(|path| match regia_asset::verify_pak_file(&path) {
            Ok(regia_asset::PakIntegrity::Ok) => PakRow {
                path,
                status: "ok",
                detail: None,
            },
            Ok(regia_asset::PakIntegrity::Unhashed) => PakRow {
                path,
                status: "unhashed",
                detail: Some("no content hash to check".to_string()),
            },
            Ok(regia_asset::PakIntegrity::Mismatch { expected, actual }) => PakRow {
                path,
                status: "corrupt",
                detail: Some(format!("expected {expected}, got {actual}")),
            },
            Err(e) => PakRow {
                path,
                status: "corrupt",
                detail: Some(e.to_string()),
            },
        })
        .collect())
}

/// The `--verify-paks --json` document.
fn pak_report_json(rows: &[PakRow]) -> Value {
    let corrupt = rows.iter().filter(|r| r.status == "corrupt").count();
    json!({
        "schema": DOCTOR_SCHEMA,
        "kind": "regia_doctor_paks",
        "ok": corrupt == 0,
        "corrupt": corrupt,
        "paks": rows.iter().map(PakRow::to_json).collect::<Vec<_>>(),
    })
}

/// The `--verify-paks` text report.
fn pak_report_text(rows: &[PakRow]) -> String {
    let mut out = String::new();
    for r in rows {
        let line = match (r.status, &r.detail) {
            ("ok", _) => format!("  [ok]   {}\n", r.path.display()),
            ("unhashed", _) => format!("  [--]   {} (no content hash to check)\n", r.path.display()),
            (_, detail) => format!(
                "  [FAIL] {}: {}\n",
                r.path.display(),
                detail.as_deref().unwrap_or("corrupt")
            ),
        };
        out.push_str(&line);
    }
    out
}

/// `regia doctor --verify-paks DIR`: hashes every pak in `dir`; an error when one is corrupt.
fn verify_paks(dir: &Path, json_out: bool) -> Result<()> {
    let rows = pak_rows(dir)?;
    let bad = rows.iter().filter(|r| r.status == "corrupt").count();
    if json_out {
        println!("{}", serde_json::to_string_pretty(&pak_report_json(&rows))?);
    } else {
        print!("{}", pak_report_text(&rows));
    }
    if bad > 0 {
        bail!(
            "{bad} of {} pak(s) failed the integrity check: verify the game files or reinstall",
            rows.len()
        );
    }
    if !json_out {
        println!("All {} pak(s) intact.", rows.len());
    }
    Ok(())
}

/// The checks of a section that only run commands and read files (every section but Android and
/// the GPU probe).
fn checks_for(section: Section, probe: &dyn Probe) -> Vec<Check> {
    match section {
        Section::Rust => check_rust(probe),
        Section::Linux => check_linux(probe),
        Section::Windows => check_windows(probe),
        Section::Deck => check_deck(probe),
        Section::Macos => check_macos(probe, false),
        Section::Ios => ios::check_ios(probe, None, now_unix()),
        Section::Host | Section::Android | Section::Gpu | Section::Project => Vec::new(),
    }
}

/// Seconds since the Unix epoch (0 when the clock is before it): dates profile expiry.
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// The first line of a tool's version output.
fn first_line(text: &str) -> String {
    text.lines().next().unwrap_or_default().trim().to_string()
}

fn check_rust(probe: &dyn Probe) -> Vec<Check> {
    let s = "rust";
    let mut out = Vec::new();
    for tool in ["rustc", "cargo"] {
        out.push(match probe.output(tool, &["--version"]) {
            Some(v) => Check::ok(s, tool, first_line(&v)),
            None => Check::problem(
                s,
                tool,
                CheckStatus::Fail,
                if tool == "rustc" {
                    "rustc_missing"
                } else {
                    "cargo_missing"
                },
                format!("`{tool} --version` did not run"),
                "install Rust from https://rustup.rs (a distro rust package works for desktop builds)",
            ),
        });
    }
    out.push(match probe.output("rustup", &["--version"]) {
        Some(v) => Check::ok(s, "rustup", first_line(&v)),
        None => Check::problem(
            s,
            "rustup",
            CheckStatus::Warn,
            "rustup_missing",
            "not found; distro rustc builds the desktop targets, but Android and Windows cross builds need rustup-managed targets",
            "install rustup from https://rustup.rs",
        ),
    });
    out
}

/// `spirv-val`, which the shader validation tests use (`regia_matgraph`, `shader_check`).
fn check_spirv_val(section: &'static str, probe: &dyn Probe) -> Check {
    match probe.output("spirv-val", &["--version"]) {
        Some(v) => Check::ok(section, "spirv-val", first_line(&v)),
        None => Check::problem(
            section,
            "spirv-val",
            CheckStatus::Warn,
            "spirv_val_missing",
            "not found; the SPIR-V validation tests (regia_matgraph, shader_check) fail without it",
            match (section, probe.host_os()) {
                ("macos", _) => "brew install spirv-tools",
                (_, "freebsd") => "pkg install spirv-tools",
                _ => "install spirv-tools (Arch: spirv-tools, Debian/Ubuntu: spirv-tools)",
            },
        ),
    }
}

/// The directories Vulkan driver manifests are installed in: the system prefixes, and before them the
/// package prefix on FreeBSD, where drivers come from packages under `/usr/local` (ADR-15360).
fn vulkan_icd_dirs(host_os: &str) -> &'static [&'static str] {
    if host_os == "freebsd" {
        &[
            "/usr/local/share/vulkan/icd.d",
            "/usr/local/etc/vulkan/icd.d",
            "/usr/share/vulkan/icd.d",
            "/etc/vulkan/icd.d",
        ]
    } else {
        &["/usr/share/vulkan/icd.d", "/etc/vulkan/icd.d"]
    }
}

/// The Vulkan desktop checks of a Linux or FreeBSD host.
fn check_linux(probe: &dyn Probe) -> Vec<Check> {
    let s = "linux";
    let freebsd = probe.host_os() == "freebsd";
    let vulkan = match probe.output("vulkaninfo", &["--summary"]) {
        Some(out) => {
            let devices: Vec<String> = out
                .lines()
                .filter(|l| l.contains("deviceName"))
                .map(|l| l.split('=').nth(1).unwrap_or(l).trim().to_string())
                .collect();
            if devices.is_empty() {
                Check::problem(
                    s,
                    "vulkan",
                    CheckStatus::Fail,
                    "vulkan_no_device",
                    "vulkaninfo ran but lists no device",
                    if freebsd {
                        FREEBSD_ANY_VULKAN
                    } else {
                        "install your GPU's Vulkan driver (Mesa: vulkan-radeon / vulkan-intel; NVIDIA: the proprietary driver); for tests, mesa's lavapipe (vulkan-swrast) also works"
                    },
                )
            } else {
                Check::ok(s, "vulkan", devices.join(", "))
            }
        }
        None => {
            let dirs = vulkan_icd_dirs(probe.host_os());
            let icd = dirs.iter().any(|d| probe.non_empty_dir(Path::new(d)));
            if icd {
                // Not required: the `gpu` rows of the host section ask the driver for its adapters.
                Check::incomplete(
                    s,
                    "vulkan",
                    "vulkaninfo_missing",
                    "a Vulkan driver manifest is installed, but vulkaninfo is not, so the device cannot be listed",
                    if freebsd {
                        "`pkg install vulkan-tools` to see the devices"
                    } else {
                        "install vulkan-tools to see the devices"
                    },
                )
                .optional()
            } else {
                Check::problem(
                    s,
                    "vulkan",
                    CheckStatus::Fail,
                    "vulkan_missing",
                    format!("no vulkaninfo and no driver manifest in {}", dirs.join(" or ")),
                    if freebsd {
                        "`pkg install mesa-dri vulkan-tools` (and drm-kmod for an AMD or Intel GPU; nvidia-driver for NVIDIA)"
                    } else {
                        "install your GPU's Vulkan driver and vulkan-tools"
                    },
                )
            }
        }
    };
    let mut out = vec![vulkan, check_spirv_val(s, probe)];
    out.extend(check_editor_launcher(s, "linux", probe));
    out
}

/// The Regia Editor's entry in this host's app launcher (ADR-20000), on the host's own section
/// only. A missing launcher is a fact (`info`), never a problem; `None` when the per-user
/// directory is unknown.
fn check_editor_launcher(section: &'static str, host: &str, probe: &dyn Probe) -> Option<Check> {
    use super::editor_launcher::{Desktop, UserDirs, entry_path};
    if probe.host_os() != host {
        return None;
    }
    let desktop = match host {
        "linux" => Desktop::Linux,
        "windows" => Desktop::Windows,
        "macos" => Desktop::Mac,
        _ => return None,
    };
    let entry = entry_path(desktop, &UserDirs::from_env(|key| probe.env(key)))?;
    let marker = if desktop == Desktop::Mac {
        entry.join("Contents").join("Info.plist")
    } else {
        entry.clone()
    };
    Some(if probe.is_file(&marker) {
        Check::ok(section, "editor-launcher", entry.display().to_string())
    } else {
        Check::info(
            section,
            "editor-launcher",
            "editor_launcher_missing",
            format!(
                "{} not found: the Regia Editor is not in this desktop's app launcher; add it with `regia editor install-launcher`",
                entry.display()
            ),
        )
    })
}

fn check_windows(probe: &dyn Probe) -> Vec<Check> {
    let s = "windows";
    if probe.host_os() == "windows" {
        let system = probe
            .env("SystemRoot")
            .unwrap_or_else(|| r"C:\Windows".to_string());
        let dll = Path::new(&system).join("System32").join("vulkan-1.dll");
        let loader = if probe.is_file(&dll) {
            Check::ok(s, "vulkan", format!("Vulkan loader {}", dll.display()))
        } else {
            Check::problem(
                s,
                "vulkan",
                CheckStatus::Warn,
                "vulkan_loader_missing",
                format!(
                    "{} not found: Regia Engine falls back to Direct3D 12 (ADR-201)",
                    dll.display()
                ),
                "update the GPU driver (it installs the Vulkan loader)",
            )
        };
        let mut out = vec![
            loader,
            Check::info(
                s,
                "direct3d12",
                "ok",
                "part of Windows 10 and 11; the fallback backend",
            ),
            check_dxc_pair(probe),
        ];
        out.extend(check_editor_launcher(s, "windows", probe));
        return out;
    }
    // Cross builds from Linux or macOS: cargo-xwin, the MSVC target, clang-cl for the C deps.
    let mut out = Vec::new();
    out.push(match probe.output("cargo", &["xwin", "--version"]) {
        Some(v) => Check::ok(s, "cargo-xwin", first_line(&v)),
        None => Check::problem(
            s,
            "cargo-xwin",
            CheckStatus::Fail,
            "cargo_xwin_missing",
            "not found; Windows packages and bundles cross-build with it (`regia package --platform windows`, `cargo xtask dist --target windows`)",
            "cargo install cargo-xwin --locked",
        ),
    });
    out.push(rustup_target(
        s,
        probe,
        "x86_64-pc-windows-msvc",
        "windows_target_missing",
    ));
    let clang = ["clang-cl", "lld-link"]
        .into_iter()
        .filter(|tool| probe.output(tool, &["--version"]).is_none())
        .collect::<Vec<_>>();
    out.push(if clang.is_empty() {
        Check::ok(s, "clang-cl", "clang-cl and lld-link found")
    } else {
        Check::problem(
            s,
            "clang-cl",
            CheckStatus::Warn,
            "clang_cl_missing",
            format!(
                "{} not found; cargo-xwin compiles the C and C++ dependencies (astcenc, ISPC kernels) with them",
                clang.join(" and ")
            ),
            "install clang, lld and llvm",
        )
    });
    out.push(check_dxc_pair(probe));
    out
}

/// The DXC pair Windows packages ship (ADR-10121): `REGIA_DXC_DIR` (or its `bin/x64`), then the
/// Windows SDK on a Windows host. Missing or half a pair only warns: the package still builds and
/// Direct3D 12 falls back to FXC.
fn check_dxc_pair(probe: &dyn Probe) -> Check {
    use crate::commands::package::package_dxc::{self, PairLookup};
    let s = "windows";
    let env_dir = probe.env(package_dxc::DXC_DIR_ENV).map(PathBuf::from);
    let candidates = package_dxc::candidate_dirs(env_dir.as_deref(), probe.host_os() == "windows");
    match package_dxc::find_pair(&candidates, |path| probe.is_file(path)) {
        PairLookup::Found { dir, source } => Check::ok(
            s,
            "dxc",
            format!(
                "dxcompiler.dll and dxil.dll in {} ({}): Windows packages ship them and Direct3D 12 compiles with DXC",
                dir.display(),
                source.as_str()
            ),
        ),
        PairLookup::Incomplete { dir, missing, .. } => Check::problem(
            s,
            "dxc",
            CheckStatus::Warn,
            "dxc_pair_incomplete",
            format!(
                "{} holds one file of the DXC pair but not {missing}; packages ship both or neither",
                dir.display()
            ),
            package_dxc::MISSING_FIX,
        ),
        PairLookup::Missing { .. } => Check::problem(
            s,
            "dxc",
            CheckStatus::Warn,
            "dxc_pair_missing",
            "no dxcompiler.dll with dxil.dll (REGIA_DXC_DIR, the Windows SDK): Windows packages ship without them \
             and Direct3D 12 falls back to FXC (Shader Model 5.1; slow cold shader compilation, ADR-14544)",
            package_dxc::MISSING_FIX,
        ),
    }
}

/// A `rustup target list --installed` check for `triple`.
fn rustup_target(section: &'static str, probe: &dyn Probe, triple: &str, code: &'static str) -> Check {
    match probe.output("rustup", &["target", "list", "--installed"]) {
        Some(installed) if installed.lines().any(|l| l.trim() == triple) => {
            Check::ok(section, triple, "rustup target installed")
        }
        Some(_) => Check::problem(
            section,
            triple,
            CheckStatus::Fail,
            code,
            "rustup target not installed",
            format!("rustup target add {triple}"),
        ),
        None => Check::incomplete(
            section,
            triple,
            "rustup_missing",
            "cannot check the target without rustup",
            format!("install rustup from https://rustup.rs, then `rustup target add {triple}`"),
        ),
    }
}

/// Parses the leading `major.minor` of a version string (`0.14.1` → `[0, 14]`).
fn major_minor(text: &str) -> Option<[u32; 2]> {
    let mut parts = text.trim().split(['.', '-', ' ']);
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some([major, minor])
}

fn check_deck(probe: &dyn Probe) -> Vec<Check> {
    let s = "deck";
    if probe.host_os() != "linux" {
        return vec![Check::problem(
            s,
            "host",
            CheckStatus::Fail,
            "deck_needs_linux",
            format!(
                "the Deck bundle builds on Linux (cargo-zigbuild against glibc 2.31); this host is {}",
                probe.host_os()
            ),
            "build on a Linux machine, or bundle prebuilt binaries with `cargo xtask dist --target deck --from <dir>`",
        )];
    }
    let mut out = Vec::new();
    out.push(match probe.output("cargo", &["zigbuild", "--version"]) {
        Some(v) => Check::ok(s, "cargo-zigbuild", first_line(&v)),
        None => Check::problem(
            s,
            "cargo-zigbuild",
            CheckStatus::Fail,
            "cargo_zigbuild_missing",
            "not found; Deck and Steam Linux Runtime builds link against glibc 2.31 with it",
            "cargo install cargo-zigbuild --locked",
        ),
    });
    let want = format!("{}.{}", MIN_ZIG[0], MIN_ZIG[1]);
    out.push(match probe.output("zig", &["version"]) {
        Some(v) => match major_minor(&v) {
            Some(found) if found >= MIN_ZIG => Check::ok(s, "zig", first_line(&v)),
            _ => Check::problem(
                s,
                "zig",
                CheckStatus::Fail,
                "zig_too_old",
                format!("zig {} is older than {want}", first_line(&v)),
                format!("install zig {want} or newer (https://ziglang.org/download)"),
            ),
        },
        None => Check::problem(
            s,
            "zig",
            CheckStatus::Fail,
            "zig_missing",
            "not found on PATH; cargo-zigbuild needs it",
            format!("install zig {want} or newer (https://ziglang.org/download)"),
        ),
    });
    out
}

/// Whether the project's `Regia.toml` sets `[platforms.macos] notarize = true` (then `xcrun
/// notarytool` is checked too). A missing or unreadable manifest counts as off.
fn project_notarizes(project: &Path) -> bool {
    crate::manifest::Manifest::load(project).is_ok_and(|m| m.platforms.macos.notarize)
}

/// The macOS section (ADR-8821 item 3b, ADR-8827): what `regia package --platform macos` needs on
/// the Mac. Off the Mac it is one incomplete row: the Apple SDK build runs on a Mac only.
fn check_macos(probe: &dyn Probe, notarize: bool) -> Vec<Check> {
    let s = "macos";
    if probe.host_os() != "macos" {
        return vec![Check::incomplete(
            s,
            "host",
            "macos_needs_mac",
            "macOS packages build on a Mac (Apple Silicon, ADR-8821); this host cannot check one",
            "run `regia doctor --platform macos` on the Mac",
        )];
    }
    let mut out = Vec::new();
    out.push(match probe.output("xcode-select", &["-p"]) {
        Some(path) => Check::ok(s, "xcode-command-line-tools", first_line(&path)),
        None => Check::problem(
            s,
            "xcode-command-line-tools",
            CheckStatus::Fail,
            "xcode_clt_missing",
            "not installed; rustc links with the Apple linker they provide, and codesign, dsymutil and strip come with them",
            "xcode-select --install",
        ),
    });
    // The pinned toolchain (rust-toolchain.toml) through rustup, with the Apple Silicon target.
    out.push(match probe.output("rustup", &["--version"]) {
        Some(_) => rustup_target(s, probe, MACOS_TARGET, "macos_target_missing"),
        None => {
            let found = probe
                .output("rustc", &["--version"])
                .map_or_else(|| "no rustc".to_string(), |v| first_line(&v));
            Check::problem(
                s,
                MACOS_TARGET,
                CheckStatus::Warn,
                "macos_rustup_missing",
                format!(
                    "{found} without rustup: the version pinned by rust-toolchain.toml is not used, so a \
                     package may build with another compiler than the gate's"
                ),
                format!(
                    "install rustup (https://rustup.rs), then in the project `rustup show` installs the pinned \
                     toolchain; `rustup target add {MACOS_TARGET}` if it is missing (a Homebrew rust stays on PATH \
                     after ~/.cargo/bin: put ~/.cargo/bin first)"
                ),
            )
        }
    });
    for (tool, code, detail) in [
        (
            "/usr/bin/codesign",
            "codesign_missing",
            "not found; every arm64 executable needs a signature to run (the package signs ad-hoc)",
        ),
        (
            "/usr/bin/hdiutil",
            "hdiutil_missing",
            "not found; `regia package --platform macos` makes the .dmg with it",
        ),
    ] {
        let name = Path::new(tool)
            .file_name()
            .map_or_else(|| tool.to_string(), |n| n.to_string_lossy().into_owned());
        out.push(if probe.is_file(Path::new(tool)) {
            Check::ok(s, &name, tool)
        } else {
            Check::problem(
                s,
                &name,
                CheckStatus::Fail,
                code,
                detail,
                "part of macOS: reinstall the Xcode command-line tools (`xcode-select --install`)",
            )
        });
    }
    if notarize {
        out.push(match probe.output("xcrun", &["notarytool", "--version"]) {
            Some(v) => Check::ok(s, "notarytool", first_line(&v)),
            None => Check::problem(
                s,
                "notarytool",
                CheckStatus::Fail,
                "notarytool_missing",
                "`xcrun notarytool` did not run; [platforms.macos] notarize = true submits the .dmg with it",
                "install Xcode 13 or newer (or its command-line tools) and `xcode-select --switch` to it",
            ),
        });
    }
    out.push(Check::info(
        s,
        "metal",
        "ok",
        "part of macOS; Regia Engine renders through wgpu's Metal backend",
    ));
    out.push(check_spirv_val(s, probe));
    out.extend(check_editor_launcher(s, "macos", probe));
    out
}

/// The project's `Regia.toml` text, when `project` holds one and it reads.
fn android_manifest_text(project: &Path) -> Option<String> {
    let path = regia_core::brand::project_manifest(project)?;
    std::fs::read_to_string(path).ok()
}

/// The fix line of the Android signing rows: the four keys `regia new` writes commented out, and
/// where they are documented.
const ANDROID_SIGNING_FIX: &str = "uncomment the signing lines under [platforms.android] in Regia.toml \
     (keystore = \"env:REGIA_ANDROID_KEYSTORE\", keystore_password = \"env:REGIA_ANDROID_KEYSTORE_PASSWORD\", \
     key_alias = \"env:REGIA_ANDROID_KEY_ALIAS\", key_password = \"env:REGIA_ANDROID_KEY_PASSWORD\") and set \
     those variables; book: user-guide/packaging.md, Android release signing";

/// The `release signing` row of the Android section, for a project whose `Regia.toml` (`manifest`)
/// has a `[platforms.android]` table: a release package (`regia package --platform android
/// --profile shipping`) needs a keystore, and AGP 8 never falls back to the debug key, so a project
/// set up for Android without one fails only at its first release build. Warnings, not failures:
/// dev packages sign with the debug key and need none.
///
/// - `android_keystore_missing`: no `keystore` key (or an empty one).
/// - `android_keystore_env_unset`: `keystore = "env:VAR"` with `VAR` unset or empty.
/// - `android_keystore_not_found`: the keystore path (literal, or the value of `env:VAR`) is
///   relative or not a file.
///
/// No rows without a manifest or without the table (a project that does not ship on Android).
fn check_android_signing(probe: &dyn Probe, manifest: Option<&str>) -> Vec<Check> {
    let s = "android";
    let name = "release signing";
    let Some(table) = manifest.and_then(|text| toml::from_str::<toml::Table>(text).ok()) else {
        return Vec::new();
    };
    let Some(android) = table
        .get("platforms")
        .and_then(|p| p.get("android"))
        .and_then(toml::Value::as_table)
    else {
        return Vec::new();
    };
    let keystore = android
        .get("keystore")
        .and_then(toml::Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if keystore.is_empty() {
        return vec![Check::problem(
            s,
            name,
            CheckStatus::Warn,
            "android_keystore_missing",
            "[platforms.android] sets no keystore: `regia package --platform android --profile shipping` \
             fails (release builds are never debug-signed)",
            ANDROID_SIGNING_FIX,
        )];
    }
    let (path, source) = match keystore.strip_prefix("env:") {
        Some(var) => {
            let var = var.trim();
            match probe.env(var) {
                Some(value) => (value.trim().to_owned(), format!(" (from env:{var})")),
                None => {
                    return vec![Check::problem(
                        s,
                        name,
                        CheckStatus::Warn,
                        "android_keystore_env_unset",
                        format!("keystore = \"env:{var}\" but {var} is not set: a release package fails"),
                        format!("set {var} to the keystore path before `regia package --profile shipping`"),
                    )];
                }
            }
        }
        None => (keystore.to_owned(), String::new()),
    };
    // The packager writes the resolved path verbatim into the generated Gradle project's
    // `storeFile = file(...)`, and Gradle resolves a relative path against that module directory,
    // so only a rooted path names the same file here and at signing time.
    let rooted = Path::new(&path).has_root();
    vec![if rooted && probe.is_file(Path::new(&path)) {
        Check::ok(s, name, format!("keystore {path}{source}"))
    } else {
        let why = if rooted {
            "is not a file"
        } else {
            "is relative (Gradle resolves it inside the generated project)"
        };
        Check::problem(
            s,
            name,
            CheckStatus::Warn,
            "android_keystore_not_found",
            format!("keystore {path}{source} {why}: a release package fails"),
            "point [platforms.android] keystore (or its env:VAR) at the absolute path of the .jks/.keystore file",
        )
    }]
}

/// The Android section: SDK, NDK, JDK, Gradle, adb, cargo-ndk and the Rust targets. Reads the real
/// environment through `android::toolchain`; the rustup and cargo-ndk parts go through `probe`.
fn check_android(probe: &dyn Probe) -> Vec<Check> {
    let s = "android";
    let mut out = Vec::new();
    let sdk = match toolchain::find_sdk() {
        Ok(sdk) => {
            out.push(Check::ok(s, "sdk", sdk.display().to_string()));
            Some(sdk)
        }
        Err(e) => {
            out.push(Check::problem(
                s,
                "sdk",
                CheckStatus::Fail,
                "android_sdk_missing",
                format!("{e:#}"),
                "install the Android SDK (Android Studio, or the command-line tools) and `export ANDROID_HOME=$HOME/Android/Sdk` (Windows: `setx ANDROID_HOME \"%LOCALAPPDATA%\\Android\\Sdk\"`)",
            ));
            None
        }
    };
    if let Some(sdk) = &sdk {
        out.extend(check_android_sdk_parts(probe, sdk));
        out.push(match toolchain::find_ndk(sdk) {
            Some(ndk) => {
                let version = toolchain::ndk_version(&ndk);
                let detail = match &version {
                    Some(v) => format!("{} (version {v})", ndk.display()),
                    None => ndk.display().to_string(),
                };
                match version.as_deref().and_then(ndk_major) {
                    Some(major) if major < MIN_NDK_MAJOR => Check::problem(
                        s,
                        "ndk",
                        CheckStatus::Fail,
                        "android_ndk_too_old",
                        format!("{detail}: r{MIN_NDK_MAJOR} or newer is required"),
                        "sdkmanager \"ndk;28.0.13004108\", or point ANDROID_NDK_HOME at an r27+ NDK",
                    ),
                    _ => Check::ok(s, "ndk", detail),
                }
            }
            None => Check::problem(
                s,
                "ndk",
                CheckStatus::Fail,
                "android_ndk_missing",
                "no NDK in the SDK and no ANDROID_NDK_HOME",
                "sdkmanager \"ndk;28.0.13004108\" (r27 or newer), or set ANDROID_NDK_HOME",
            ),
        });
    }
    out.push(match toolchain::check_java() {
        Ok(()) => Check::ok(
            s,
            "jdk",
            match regia_core::brand::env_var_os("JAVA_HOME") {
                Some(home) => format!("17+ at {}", PathBuf::from(home).display()),
                None => "17+ (from PATH)".to_string(),
            },
        ),
        Err(e) => Check::problem(
            s,
            "jdk",
            CheckStatus::Fail,
            "jdk_missing",
            format!("{e:#}"),
            "install a JDK 17 or newer and set JAVA_HOME",
        ),
    });
    out.push(match toolchain::find_gradle() {
        Ok(gradle) => Check::ok(s, "gradle", gradle.display().to_string()),
        Err(e) => Check::problem(
            s,
            "gradle",
            CheckStatus::Fail,
            "gradle_missing",
            format!("{e:#}"),
            "install Gradle 8 or newer, or let Android Studio download it once",
        ),
    });
    out.push(match toolchain::find_adb(sdk.as_deref()) {
        Ok(adb) => {
            let devices = process::try_output(Command::new(&adb).arg("devices"))
                .map_or(0, |list| list.lines().filter(|l| l.ends_with("device")).count());
            Check::ok(
                s,
                "adb",
                format!("{} ({devices} device(s) attached)", adb.display()),
            )
        }
        Err(e) => Check::problem(
            s,
            "adb",
            CheckStatus::Fail,
            "adb_missing",
            format!("{e:#}"),
            "install the SDK platform-tools (sdkmanager platform-tools)",
        ),
    });
    out.extend(check_android_rust(probe));
    out
}

/// cargo-ndk and the two Android Rust targets.
fn check_android_rust(probe: &dyn Probe) -> Vec<Check> {
    let s = "android";
    let mut out = vec![match probe.output("cargo", &["ndk", "--version"]) {
        Some(v) => Check::ok(s, "cargo-ndk", first_line(&v)),
        None => Check::problem(
            s,
            "cargo-ndk",
            CheckStatus::Fail,
            "cargo_ndk_missing",
            "not found; Android builds run through it",
            "cargo install cargo-ndk --locked",
        ),
    }];
    for triple in ["aarch64-linux-android", "x86_64-linux-android"] {
        out.push(rustup_target(s, probe, triple, "android_target_missing"));
    }
    out
}

/// One adapter as `regia doctor` prints it ([`ray_tracing_lines`]).
#[derive(Debug, Clone, PartialEq, Eq)]
struct RtAdapterRow {
    index: usize,
    name: String,
    device_type: &'static str,
    backend: &'static str,
    ray_query: bool,
    vertex_return: bool,
    limits: AccelLimits,
    /// What a device on this adapter would get from a profile that asks for ray queries.
    if_requested: HwrtReason,
}

/// Probes every adapter (no device is created) and reports what hardware ray tracing each one
/// offers. Ray tracing is optional, so every check here is `info`.
fn check_ray_tracing() -> Vec<Check> {
    let rows: Vec<RtAdapterRow> = regia_render::hwrt::probe_adapters()
        .iter()
        .map(|a| RtAdapterRow {
            index: a.index,
            name: a.name.clone(),
            device_type: a.device_type_str(),
            backend: a.probe.backend.to_str(),
            ray_query: a.probe.ray_query,
            vertex_return: a.probe.vertex_return,
            limits: a.probe.limits,
            if_requested: a.decide(HwrtRequest::On).reason,
        })
        .collect();
    ray_tracing_checks(&rows)
}

/// One row per [`ray_tracing_lines`] line; without an adapter the probe line is incomplete.
fn ray_tracing_checks(rows: &[RtAdapterRow]) -> Vec<Check> {
    const NAME: &str = "ray tracing";
    let mut lines = ray_tracing_lines(rows);
    let not_probed = if rows.is_empty() { lines.pop() } else { None };
    let mut checks: Vec<Check> = lines
        .into_iter()
        .map(|line| Check::info("gpu", NAME, "ok", line))
        .collect();
    checks.extend(not_probed.map(|line| {
        Check::incomplete(
            "gpu",
            NAME,
            "ray_tracing_no_adapter",
            line,
            "install the GPU's driver, then run `regia doctor --platform gpu` again",
        )
    }));
    checks
}

/// The `[GPU ray tracing]` section for `rows`.
fn ray_tracing_lines(rows: &[RtAdapterRow]) -> Vec<String> {
    let mut lines = vec![
        "RenderProfile::sun_shadow_trace asks for ray-traced sun shadows, off in every preset (off = shadow map, on = ray queries or the screen trace, compute = compute fallback, screen = screen trace)"
            .to_string(),
    ];
    if rows.is_empty() {
        lines.push(
            "no adapter found: ray tracing cannot be probed (`regia doctor --platform linux` checks Vulkan)"
                .into(),
        );
        return lines;
    }
    for row in rows {
        lines.push(format!(
            "#{} {} ({}, {}): ray queries {}, vertex return {}",
            row.index,
            row.name,
            row.backend,
            row.device_type,
            if row.ray_query { "yes" } else { "no" },
            if row.vertex_return { "yes" } else { "no" },
        ));
        if row.ray_query {
            lines.push(format!(
                "    limits: {} BLAS primitives, {} BLAS geometries, {} TLAS instances, {} per stage",
                row.limits.max_blas_primitive_count,
                row.limits.max_blas_geometry_count,
                row.limits.max_tlas_instance_count,
                row.limits.max_acceleration_structures_per_shader_stage,
            ));
        }
        let outcome = if row.if_requested == HwrtReason::Enabled {
            "ray-traced sun shadows can use ray queries"
        } else {
            "the sun takes the screen-space trace"
        };
        lines.push(format!(
            "    with sun_shadow_trace on: {} ({outcome})",
            row.if_requested.code(),
        ));
    }
    if !rows.iter().any(|r| r.if_requested == HwrtReason::Enabled) {
        lines.push(
            "no adapter offers hardware ray queries (wgpu 30: Vulkan with VK_KHR_ray_query, or Metal on \
             macOS 15 and later, ADR-8896); this is optional"
                .into(),
        );
    }
    lines
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: DoctorArgs,
    }

    /// A machine with exactly the tools in `tools` (`"program arg..."` → stdout).
    struct Fake {
        os: &'static str,
        tools: BTreeMap<String, String>,
        files: Vec<PathBuf>,
        dirs: Vec<PathBuf>,
        free: Option<u64>,
        vars: BTreeMap<String, String>,
        facts: HostFacts,
        gpus: HostAdapters,
        /// `list_dir` answers.
        listings: BTreeMap<PathBuf, Vec<PathBuf>>,
        /// `output_via_file` answers, keyed like `tools` (with the `{json}` placeholder).
        file_outputs: BTreeMap<String, String>,
    }

    impl Fake {
        fn new(os: &'static str, tools: &[(&str, &str)]) -> Self {
            Self {
                os,
                tools: tools
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                    .collect(),
                files: Vec::new(),
                dirs: Vec::new(),
                free: None,
                vars: BTreeMap::new(),
                facts: HostFacts {
                    os_version: "Test Linux (kernel 7.0.0)".into(),
                    arch: "x86_64".into(),
                    cpu_model: "Test CPU 8-Core".into(),
                    physical_cores: Some(8),
                    threads: 16,
                    ram_total: Some(32 * GIB),
                    ram_available: Some(24 * GIB),
                },
                gpus: HostAdapters::default(),
                listings: BTreeMap::new(),
                file_outputs: BTreeMap::new(),
            }
        }

        fn with_gpus(mut self, adapters: Vec<AdapterProfile>, engine_pick: Option<usize>) -> Self {
            self.gpus = HostAdapters {
                adapters,
                engine_pick,
            };
            self
        }

        fn var(mut self, key: &str, value: &str) -> Self {
            self.vars.insert(key.into(), value.into());
            self
        }
    }

    impl Probe for Fake {
        fn output(&self, program: &str, args: &[&str]) -> Option<String> {
            let mut key = program.to_string();
            for a in args {
                key.push(' ');
                key.push_str(a);
            }
            if let Some(hit) = self.tools.get(&key) {
                return Some(hit.clone());
            }
            // Path arguments constructed via `Path::join` use `\` on Windows while fake
            // macOS/Linux fixtures key command lines with `/`. Match after normalizing separators.
            let norm = key.replace('\\', "/");
            self.tools
                .iter()
                .find(|(k, _)| k.replace('\\', "/") == norm)
                .map(|(_, v)| v.clone())
        }
        fn host_os(&self) -> &str {
            self.os
        }
        fn is_file(&self, path: &Path) -> bool {
            self.files.iter().any(|f| f == path)
        }
        fn non_empty_dir(&self, path: &Path) -> bool {
            self.dirs.iter().any(|d| d == path)
        }
        fn env(&self, key: &str) -> Option<String> {
            self.vars.get(key).cloned()
        }
        fn free_bytes(&self, _path: &Path) -> Option<u64> {
            self.free
        }
        fn host_facts(&self) -> HostFacts {
            self.facts.clone()
        }
        fn adapters(&self) -> HostAdapters {
            self.gpus.clone()
        }
        fn list_dir(&self, path: &Path) -> Vec<PathBuf> {
            self.listings.get(path).cloned().unwrap_or_default()
        }
        fn output_via_file(&self, program: &str, args: &[&str]) -> Option<String> {
            let key = std::iter::once(program)
                .chain(args.iter().copied())
                .collect::<Vec<_>>()
                .join(" ");
            self.file_outputs.get(&key).cloned()
        }
    }

    mod incomplete;

    /// `regia` maps the typed error to its own exit code; a failure keeps the plain one.
    #[test]
    fn an_incomplete_run_is_a_typed_error_and_a_failure_is_not() {
        let gap = Check::incomplete("host", "memory", "ram_unreadable", "x", "y");
        let failed = Check::problem("rust", "rustc", CheckStatus::Fail, "rustc_missing", "x", "y");
        let error = finish(std::slice::from_ref(&gap)).expect_err("incomplete");
        assert_eq!(
            error.downcast_ref::<DoctorIncomplete>(),
            Some(&DoctorIncomplete {
                codes: vec!["ram_unreadable"]
            })
        );
        assert!(
            finish(&[gap, failed])
                .expect_err("failed")
                .downcast_ref::<DoctorIncomplete>()
                .is_none()
        );
    }

    fn codes(checks: &[Check]) -> Vec<&'static str> {
        checks.iter().map(|c| c.code).collect()
    }

    #[test]
    fn args_parse() {
        let args = Wrapper::try_parse_from(["x"]).expect("parse").args;
        assert_eq!(args.platform, None);
        assert_eq!(args.project, PathBuf::from("."));
        assert!(!args.json);

        let args = Wrapper::try_parse_from(["x", "--platform", "android", "--project", "/p", "--json"])
            .expect("parse")
            .args;
        assert_eq!(args.platform.as_deref(), Some("android"));
        assert_eq!(args.project, PathBuf::from("/p"));
        assert!(args.json);
    }

    #[test]
    fn an_unknown_platform_is_an_error_that_lists_the_valid_ones() {
        let err = sections_for(Some("tvos"), "linux").expect_err("unknown platform");
        let text = err.to_string();
        assert!(text.contains("\"tvos\""), "{text}");
        for p in PLATFORMS {
            assert!(text.contains(p), "{text}");
        }
    }

    #[test]
    fn platforms_select_their_sections() -> Result<()> {
        let names = |p: Option<&str>, os: &str| -> Result<Vec<&'static str>> {
            Ok(sections_for(p, os)?.into_iter().map(Section::name).collect())
        };
        // `host` comes first everywhere (spec 125 § 6.2: always run).
        assert_eq!(names(None, "linux")?, ["host", "rust", "linux", "android", "gpu"]);
        assert_eq!(
            names(None, "windows")?,
            ["host", "rust", "windows", "android", "gpu"]
        );
        assert_eq!(names(None, "macos")?, ["host", "rust", "macos", "android", "gpu"]);
        assert_eq!(
            names(Some("windows"), "linux")?,
            ["host", "rust", "windows", "gpu"]
        );
        assert_eq!(names(Some("deck"), "linux")?, ["host", "rust", "deck"]);
        assert_eq!(names(Some("gpu"), "linux")?, ["host", "gpu"]);
        // `all` used to run only the Rust section and the GPU probe.
        assert_eq!(
            names(Some("all"), "linux")?,
            [
                "host", "rust", "linux", "windows", "deck", "macos", "ios", "android", "gpu"
            ]
        );
        assert_eq!(names(Some("ios"), "macos")?, ["host", "rust", "ios"]);
        Ok(())
    }

    #[test]
    fn default_run_softens_android_failures_only() {
        let mk = |section: &'static str, status| Check {
            section,
            name: "x".into(),
            status,
            code: "x_missing",
            detail: String::new(),
            fix: None,
            required: true,
        };
        let mut checks = vec![
            mk("android", CheckStatus::Fail),
            mk("rust", CheckStatus::Fail),
            mk("android", CheckStatus::Ok),
        ];
        soften_android(&mut checks);
        assert_eq!(checks[0].status, CheckStatus::Warn);
        assert_eq!(checks[1].status, CheckStatus::Fail);
        assert_eq!(checks[2].status, CheckStatus::Ok);
        assert!(finish(&checks).is_err(), "a real failure still fails");
        checks[1].status = CheckStatus::Ok;
        assert!(finish(&checks).is_ok());
    }

    #[test]
    fn missing_rust_tools_fail_and_rustup_only_warns() {
        let none = Fake::new("linux", &[]);
        let checks = check_rust(&none);
        assert_eq!(
            codes(&checks),
            ["rustc_missing", "cargo_missing", "rustup_missing"]
        );
        assert_eq!(checks[0].status, CheckStatus::Fail);
        assert_eq!(checks[2].status, CheckStatus::Warn);
        assert!(checks.iter().all(|c| c.fix.is_some()));
        let all = Fake::new(
            "linux",
            &[
                ("rustc --version", "rustc 1.99.0 (abc 2026-10-01)\n"),
                ("cargo --version", "cargo 1.99.0"),
                ("rustup --version", "rustup 1.29.0"),
            ],
        );
        let checks = check_rust(&all);
        assert!(checks.iter().all(|c| c.status == CheckStatus::Ok), "{checks:?}");
        assert_eq!(checks[0].detail, "rustc 1.99.0 (abc 2026-10-01)");
    }

    #[test]
    fn windows_cross_builds_need_cargo_xwin_the_msvc_target_and_clang_cl() {
        let bare = Fake::new(
            "linux",
            &[("rustup target list --installed", "x86_64-unknown-linux-gnu\n")],
        );
        let checks = check_windows(&bare);
        assert_eq!(
            codes(&checks),
            [
                "cargo_xwin_missing",
                "windows_target_missing",
                "clang_cl_missing",
                "dxc_pair_missing"
            ]
        );
        assert_eq!(
            checks[1].fix.as_deref(),
            Some("rustup target add x86_64-pc-windows-msvc")
        );
        assert_eq!(checks[2].status, CheckStatus::Warn);
        let mut ready = Fake::new(
            "linux",
            &[
                ("cargo xwin --version", "cargo-xwin 0.23.1"),
                (
                    "rustup target list --installed",
                    "x86_64-unknown-linux-gnu\nx86_64-pc-windows-msvc\n",
                ),
                ("clang-cl --version", "clang version 21"),
                ("lld-link --version", "LLD 21"),
            ],
        );
        // The DXC pair the package ships (ADR-10121), from an unzipped release.
        ready.vars.insert("REGIA_DXC_DIR".into(), "/opt/dxc".into());
        for name in ["dxcompiler.dll", "dxil.dll"] {
            ready.files.push(Path::new("/opt/dxc/bin/x64").join(name));
        }
        assert!(check_windows(&ready).iter().all(|c| c.status == CheckStatus::Ok));
        // Without rustup the target cannot be checked: a failure that says so.
        let no_rustup = Fake::new("linux", &[("cargo xwin --version", "cargo-xwin 0.23.1")]);
        assert_eq!(check_windows(&no_rustup)[1].code, "rustup_missing");
    }

    #[test]
    fn on_windows_the_vulkan_loader_is_looked_up_and_its_absence_only_warns() {
        let mut host = Fake::new("windows", &[]);
        let checks = check_windows(&host);
        assert_eq!(
            codes(&checks),
            ["vulkan_loader_missing", "ok", "dxc_pair_missing"]
        );
        assert_eq!(checks[0].status, CheckStatus::Warn);
        host.files
            .push(Path::new(r"C:\Windows").join("System32").join("vulkan-1.dll"));
        assert_eq!(check_windows(&host)[0].status, CheckStatus::Ok);
    }

    #[test]
    fn the_deck_needs_linux_cargo_zigbuild_and_a_recent_zig() {
        let mac = Fake::new("macos", &[]);
        assert_eq!(codes(&check_deck(&mac)), ["deck_needs_linux"]);
        let old = Fake::new(
            "linux",
            &[
                ("cargo zigbuild --version", "cargo-zigbuild 0.20.1"),
                ("zig version", "0.13.0"),
            ],
        );
        assert_eq!(codes(&check_deck(&old)), ["ok", "zig_too_old"]);
        let ok = Fake::new(
            "linux",
            &[
                ("cargo zigbuild --version", "cargo-zigbuild 0.20.1"),
                ("zig version", "0.14.1"),
            ],
        );
        assert_eq!(codes(&check_deck(&ok)), ["ok", "ok"]);
        let dev = Fake::new(
            "linux",
            &[
                ("cargo zigbuild --version", "x"),
                ("zig version", "0.15.0-dev.1+abc"),
            ],
        );
        assert_eq!(codes(&check_deck(&dev)), ["ok", "ok"]);
        assert_eq!(
            codes(&check_deck(&Fake::new("linux", &[]))),
            ["cargo_zigbuild_missing", "zig_missing"]
        );
        assert_eq!(major_minor("0.14.1"), Some([0, 14]));
        assert_eq!(major_minor("garbage"), None);
    }

    #[test]
    fn macos_is_incomplete_off_the_mac_and_checks_the_toolchain_on_it() {
        let linux = check_macos(&Fake::new("linux", &[]), false);
        assert_eq!(codes(&linux), ["macos_needs_mac"]);
        assert_eq!(linux[0].status, CheckStatus::Incomplete);
        assert!(!linux[0].detail.contains("testing"), "{}", linux[0].detail);
        // A bare Mac: no command-line tools, no rustup, no codesign or hdiutil.
        let mac = check_macos(&Fake::new("macos", &[]), false);
        assert_eq!(
            codes(&mac),
            [
                "xcode_clt_missing",
                "macos_rustup_missing",
                "codesign_missing",
                "hdiutil_missing",
                "ok",
                "spirv_val_missing"
            ]
        );
        assert_eq!(mac[5].fix.as_deref(), Some("brew install spirv-tools"));
        // The owner's M5 today: Homebrew rustc, no rustup: a warning that names the compiler and the fix.
        let homebrew = check_macos(
            &Fake::new("macos", &[("rustc --version", "rustc 1.99.1 (Homebrew)")]),
            false,
        );
        assert_eq!(homebrew[1].status, CheckStatus::Warn);
        assert!(
            homebrew[1].detail.contains("rustc 1.99.1 (Homebrew)"),
            "{}",
            homebrew[1].detail
        );
        assert!(homebrew[1].fix.as_deref().is_some_and(|f| f.contains("rustup")));
        // rustup without the target fails with its code; notarize adds notarytool.
        let mut ready = Fake::new(
            "macos",
            &[
                ("xcode-select -p", "/Library/Developer/CommandLineTools"),
                ("rustup --version", "rustup 1.29.0"),
                ("rustup target list --installed", "aarch64-apple-darwin\n"),
                ("spirv-val --version", "SPIRV-Tools v2025.4"),
                ("xcrun notarytool --version", "1.1.0"),
            ],
        );
        ready.files.push(PathBuf::from("/usr/bin/codesign"));
        ready.files.push(PathBuf::from("/usr/bin/hdiutil"));
        let checks = check_macos(&ready, true);
        assert!(
            checks
                .iter()
                .all(|c| c.status != CheckStatus::Fail && c.status != CheckStatus::Warn),
            "{checks:?}"
        );
        assert!(checks.iter().any(|c| c.name == "notarytool"));
        assert!(!check_macos(&ready, false).iter().any(|c| c.name == "notarytool"));
        ready.tools.remove("xcrun notarytool --version");
        ready.tools.insert(
            "rustup target list --installed".into(),
            "x86_64-apple-darwin\n".into(),
        );
        let checks = check_macos(&ready, true);
        assert!(codes(&checks).contains(&"macos_target_missing"), "{checks:?}");
        assert!(codes(&checks).contains(&"notarytool_missing"), "{checks:?}");
    }

    #[test]
    fn the_macos_section_reads_notarize_from_the_project() {
        let dir = regia_test_utils::unique_temp_dir("doctor-notarize");
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert!(!project_notarizes(&dir), "no manifest: off");
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"x\"\nid = \"a.b\"\n[platforms.macos]\nnotarize = true\n",
        )
        .expect("write");
        assert!(project_notarizes(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A development profile as `security cms -D` prints it: team `QW12ER34TY`, bundle id
    /// `com.example.game`, the iPhone of `ios::DEVICES_JSON`, expiring 2026-12-01 20:53 UTC. The
    /// team name is a person's name, which the report must never show.
    const PROFILE_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>AppIDName</key>
	<string>XC com example game</string>
	<key>ApplicationIdentifierPrefix</key>
	<array>
		<string>QW12ER34TY</string>
	</array>
	<key>CreationDate</key>
	<date>2026-11-24T20:53:00Z</date>
	<key>Platform</key>
	<array>
		<string>iOS</string>
	</array>
	<key>Entitlements</key>
	<dict>
		<key>application-identifier</key>
		<string>QW12ER34TY.com.example.game</string>
		<key>com.apple.developer.team-identifier</key>
		<string>QW12ER34TY</string>
		<key>get-task-allow</key>
		<true/>
		<key>keychain-access-groups</key>
		<array>
			<string>QW12ER34TY.*</string>
		</array>
	</dict>
	<key>ExpirationDate</key>
	<date>2026-12-01T20:53:00Z</date>
	<key>Name</key>
	<string>iOS Team Provisioning Profile: com.example.game</string>
	<key>ProvisionedDevices</key>
	<array>
		<string>00008150-000000000000A001</string>
	</array>
	<key>TeamIdentifier</key>
	<array>
		<string>QW12ER34TY</string>
	</array>
	<key>TeamName</key>
	<string>Jane Q Doe</string>
	<key>UUID</key>
	<string>2b1c0e8a-0000-4000-8000-000000000001</string>
	<key>Version</key>
	<integer>1</integer>
</dict>
</plist>
"#;

    /// 2026-11-25 00:00 UTC: the profile above is valid.
    const NOV_25: i64 = 1_795_564_800;
    /// 2026-12-02 00:00 UTC: it has expired.
    const DEC_02: i64 = 1_796_169_600;

    /// A Mac with full Xcode, an iOS runtime, rustup and both targets, two Apple Development
    /// identities (named after a person, one by e-mail), one development profile and the two
    /// `ios::DEVICES_JSON` devices.
    fn ios_ready_mac() -> Fake {
        let profile_dir = PathBuf::from("/Users/jane").join(ios::PROFILE_DIRS[0]);
        let profile = profile_dir.join("2b1c0e8a.mobileprovision");
        let cms = format!("security cms -D -i {}", profile.display());
        let mut mac = Fake::new(
            "macos",
            &[
                ("xcode-select -p", "/Applications/Xcode.app/Contents/Developer"),
                ("xcodebuild -version", "Xcode 27.2\nBuild version 27B52"),
                (
                    "xcrun simctl list runtimes --json",
                    r#"{"runtimes": [{"name": "iOS 27.2", "platform": "iOS", "isAvailable": true}]}"#,
                ),
                ("rustup --version", "rustup 1.29.0"),
                (
                    "rustup target list --installed",
                    "aarch64-apple-darwin\naarch64-apple-ios\naarch64-apple-ios-sim",
                ),
                (
                    "security find-identity -v -p codesigning",
                    "  1) 3F2A9C10D4E5F60718293A4B5C6D7E8F90A1B2C3 \"Apple Development: Jane Q Doe (AB12CD34EF)\"\n  \
                     2) 0011223344556677889900AABBCCDDEEFF001122 \"Apple Development: jane.doe@example.com (ZZ99YY88XX)\"\n     \
                     2 valid identities found",
                ),
                (cms.as_str(), PROFILE_XML),
            ],
        )
        .var("HOME", "/Users/jane");
        mac.listings
            .insert(profile_dir.clone(), vec![profile, profile_dir.join("notes.txt")]);
        mac.file_outputs.insert(
            format!("xcrun devicectl list devices --json-output {}", ios::JSON_FILE),
            ios::DEVICES_JSON.to_owned(),
        );
        mac
    }

    fn game_project() -> ios::IosProject {
        ios::IosProject {
            dir: PathBuf::from("/games/demo"),
            bundle_id: "com.example.game".into(),
            ios: crate::manifest::IosPlatform::default(),
        }
    }

    #[test]
    fn ios_is_incomplete_off_the_mac() {
        for os in ["linux", "windows"] {
            let checks = ios::check_ios(&Fake::new(os, &[]), Some(&game_project()), NOV_25);
            assert_eq!(codes(&checks), ["ios_needs_macos"]);
            assert_eq!(checks[0].status, CheckStatus::Incomplete);
        }
    }

    /// IOS-16: on a bare Mac every spec 140 § 5.3 item is a row with its owner action.
    #[test]
    fn a_bare_mac_names_the_owner_action_for_every_ios_item() {
        let bare = Fake::new("macos", &[]).var("HOME", "/Users/jane");
        let checks = ios::check_ios(&bare, Some(&game_project()), NOV_25);
        assert_eq!(
            codes(&checks),
            [
                "xcode_missing",
                "ios_runtime_missing",
                "ios_rustup_missing",
                "ios_identity_missing",
                "ios_profile_missing",
                "ios_devicectl_failed",
            ]
        );
        assert!(
            checks.iter().all(|c| c.fix.is_some() && c.section == "ios"),
            "{checks:?}"
        );
        assert_eq!(checks[0].status, CheckStatus::Fail, "no Xcode: nothing builds");
        assert_eq!(
            checks[1].status,
            CheckStatus::Incomplete,
            "simctl did not run, so the runtimes are not known"
        );
        assert!(
            checks[4]
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("com.example.game")),
            "the profile action names the bundle id: {checks:?}"
        );
        // Command-line tools only is not Xcode.
        let clt = Fake::new(
            "macos",
            &[
                ("xcode-select -p", "/Library/Developer/CommandLineTools"),
                ("xcodebuild -version", "Xcode 27.2"),
            ],
        );
        let clt_checks = ios::check_ios(&clt, None, NOV_25);
        let row = &clt_checks[0];
        assert_eq!(row.code, "xcode_missing");
        assert!(row.detail.contains("CommandLineTools"), "{row:?}");
    }

    #[test]
    fn a_ready_mac_reports_every_ios_item_without_names_or_e_mails() -> Result<()> {
        let mac = ios_ready_mac();
        let checks = ios::check_ios(&mac, Some(&game_project()), NOV_25);
        let by_name = |name: &str| checks.iter().find(|c| c.name == name);
        assert_eq!(
            by_name("xcode").map(|c| c.detail.as_str()),
            Some("Xcode 27.2 Build version 27B52")
        );
        assert_eq!(
            by_name("simulator-runtimes").map(|c| c.detail.as_str()),
            Some("iOS 27.2")
        );
        for target in ios::IOS_TARGETS {
            assert_eq!(by_name(target).map(|c| c.code), Some("ok"), "{checks:?}");
        }
        let identity = by_name("signing-identity").expect("identity row");
        assert_eq!(identity.code, "ok");
        assert!(
            identity
                .detail
                .starts_with("2 identities: Apple Development: <name> (SHA-1 3f2a9c10")
        );
        let profile = by_name("profile com.example.game").expect("profile row");
        assert_eq!(profile.code, "ok", "{profile:?}");
        assert_eq!(
            profile.detail,
            "bundle id com.example.game, team QW12ER34TY, expires 2026-12-01, 1 device(s), get-task-allow true"
        );
        assert_eq!(
            by_name("device 00008150-000000000000A001").map(|c| c.code),
            Some("ok")
        );
        assert_eq!(
            by_name("device 00008030-000000000000A002").map(|c| c.code),
            Some("ios_device_not_ready")
        );
        // Nothing personal reaches either report.
        let text = report_text(&checks, "macos", &[Section::Ios], None);
        let json = serde_json::to_string(&report_json(&checks, "macos", &[Section::Ios], None))?;
        for secret in [
            "Jane",
            "Doe",
            "jane.doe",
            "@example.com",
            "AB12CD34EF",
            "ZZ99YY88XX",
        ] {
            assert!(!text.contains(secret), "{secret} in the text report:\n{text}");
            assert!(!json.contains(secret), "{secret} in the JSON report");
        }
        Ok(())
    }

    #[test]
    fn ios_profiles_are_checked_against_the_project_and_the_paired_devices() {
        let mac = ios_ready_mac();
        let code_of = |checks: &[Check], name: &str| checks.iter().find(|c| c.name == name).map(|c| c.code);
        // Expired.
        let checks = ios::check_ios(&mac, Some(&game_project()), DEC_02);
        assert_eq!(
            code_of(&checks, "profile com.example.game"),
            Some("ios_profile_expired")
        );
        // Another bundle id: no matching profile, and the action names this project's id.
        let other = ios::IosProject {
            bundle_id: "com.example.other".into(),
            ..game_project()
        };
        let checks = ios::check_ios(&mac, Some(&other), NOV_25);
        let missing = checks
            .iter()
            .find(|c| c.code == "ios_profile_missing")
            .expect("missing row");
        assert!(
            missing
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("com.example.other"))
        );
        // A ready device the profile does not list.
        let mut both_ready = ios_ready_mac();
        for json in both_ready.file_outputs.values_mut() {
            *json = json.replace("\"disabled\"", "\"enabled\"");
        }
        let checks = ios::check_ios(&both_ready, Some(&game_project()), NOV_25);
        let row = checks
            .iter()
            .find(|c| c.name == "profile com.example.game")
            .expect("profile row");
        assert_eq!(row.code, "ios_profile_missing_device");
        assert!(
            row.detail.ends_with("not in it: 00008030-000000000000A002"),
            "{row:?}"
        );
        // Without a project every readable profile is listed.
        let checks = ios::check_ios(&mac, None, NOV_25);
        assert_eq!(code_of(&checks, "profile com.example.game"), Some("ok"));
    }

    /// Review ios-packaging-review-x: the profile package actually uses must be checked,
    /// even when a valid auto-discovered profile exists for the same bundle identifier.
    #[test]
    fn review_ios_doctor_checks_expiry_of_the_explicit_profile() {
        let mut mac = ios_ready_mac();
        let configured = PathBuf::from("/signing/explicit.mobileprovision");
        mac.files.push(configured.clone());
        mac.tools.insert(
            format!("security cms -D -i {}", configured.display()),
            PROFILE_XML
                .replace("2026-11-24T20:53:00Z", "2026-11-11T20:53:00Z")
                .replace("2026-12-01T20:53:00Z", "2026-11-18T20:53:00Z"),
        );
        let project = ios::IosProject {
            ios: crate::manifest::IosPlatform {
                profile: Some(configured.display().to_string()),
                ..crate::manifest::IosPlatform::default()
            },
            ..game_project()
        };
        let checks = ios::check_ios(&mac, Some(&project), NOV_25);
        assert!(
            checks.iter().any(|row| row.code == "ios_profile_expired"),
            "doctor must diagnose the expired configured profile instead of the unused auto-discovered one: {checks:?}"
        );
    }

    /// The configured profile (a path relative to the project, or `env:VAR`) is the only one
    /// checked, with the refusals `regia package` would stop on; discovery is skipped.
    #[test]
    fn ios_doctor_checks_the_configured_profile_instead_of_discovering() {
        const ROW: &str = "profile ([platforms.ios] profile)";
        let code_of = |checks: &[Check], name: &str| checks.iter().find(|c| c.name == name).map(|c| c.code);
        let configured = PathBuf::from("/games/demo/signing/dev.mobileprovision");
        let cms = format!("security cms -D -i {}", configured.display());
        let mac_with = |xml: String| {
            let mut mac = ios_ready_mac();
            mac.files.push(configured.clone());
            mac.tools.insert(cms.clone(), xml);
            mac
        };
        let with_profile = |profile: &str| ios::IosProject {
            ios: crate::manifest::IosPlatform {
                profile: Some(profile.into()),
                ..crate::manifest::IosPlatform::default()
            },
            ..game_project()
        };
        let checks = ios::check_ios(
            &mac_with(PROFILE_XML.to_owned()),
            Some(&with_profile("signing/dev.mobileprovision")),
            NOV_25,
        );
        assert_eq!(code_of(&checks, ROW), Some("ok"), "{checks:?}");
        assert_eq!(code_of(&checks, "profile com.example.game"), None, "no discovery");
        assert_eq!(code_of(&checks, "[platforms.ios] profile"), Some("ok"));

        let env =
            mac_with(PROFILE_XML.to_owned()).var("REGIA_IOS_PROFILE", &configured.display().to_string());
        let checks = ios::check_ios(&env, Some(&with_profile("env:REGIA_IOS_PROFILE")), NOV_25);
        assert_eq!(code_of(&checks, ROW), Some("ok"), "{checks:?}");
        assert_eq!(code_of(&checks, "[platforms.ios] profile"), Some("ok"));

        let elsewhere =
            mac_with(PROFILE_XML.to_owned()).var("REGIA_IOS_PROFILE", "/nowhere/dev.mobileprovision");
        let checks = ios::check_ios(&elsewhere, Some(&with_profile("env:REGIA_IOS_PROFILE")), NOV_25);
        assert_eq!(
            code_of(&checks, ROW),
            None,
            "no file: only the settings row reports it"
        );
        assert_eq!(
            code_of(&checks, "[platforms.ios] profile"),
            Some("ios_profile_path_missing")
        );

        let other = mac_with(PROFILE_XML.replace("com.example.game", "com.example.other"));
        let checks = ios::check_ios(&other, Some(&with_profile("signing/dev.mobileprovision")), NOV_25);
        assert_eq!(
            code_of(&checks, ROW),
            Some("ios_profile_bundle_mismatch"),
            "{checks:?}"
        );
    }

    #[test]
    fn ios_signing_settings_report_env_vars_without_their_values() {
        let mac = ios_ready_mac().var("REGIA_IOS_IDENTITY", "Apple Development: Jane Q Doe");
        let project = ios::IosProject {
            ios: crate::manifest::IosPlatform {
                team_id: Some("env:REGIA_IOS_TEAM_ID".into()),
                sign_identity: Some("env:REGIA_IOS_IDENTITY".into()),
                profile: Some("signing/missing.mobileprovision".into()),
                ..crate::manifest::IosPlatform::default()
            },
            ..game_project()
        };
        let checks = ios::check_ios(&mac, Some(&project), NOV_25);
        let row = |name: &str| checks.iter().find(|c| c.name == name).expect(name);
        assert_eq!(row("[platforms.ios] team_id").code, "ios_signing_env_unset");
        let identity = row("[platforms.ios] sign_identity");
        assert_eq!(
            (identity.code, identity.detail.as_str()),
            ("ok", "env:REGIA_IOS_IDENTITY is set")
        );
        assert_eq!(row("[platforms.ios] profile").code, "ios_profile_path_missing");
        assert!(checks.iter().all(|c| !c.detail.contains("Jane")), "{checks:?}");
        // A literal identity is reported as set, never quoted.
        let literal = ios::IosProject {
            ios: crate::manifest::IosPlatform {
                sign_identity: Some("Apple Development: Jane Q Doe".into()),
                ..crate::manifest::IosPlatform::default()
            },
            ..game_project()
        };
        let checks = ios::check_ios(&mac, Some(&literal), NOV_25);
        assert_eq!(
            row_detail(&checks, "[platforms.ios] sign_identity"),
            Some("set in Regia.toml")
        );
    }

    fn row_detail<'a>(checks: &'a [Check], name: &str) -> Option<&'a str> {
        checks.iter().find(|c| c.name == name).map(|c| c.detail.as_str())
    }

    #[test]
    fn the_ios_section_reads_the_project_bundle_id_and_table() {
        let dir = regia_test_utils::unique_temp_dir("doctor-ios-project");
        std::fs::create_dir_all(&dir).expect("mkdir");
        assert!(ios::project(&dir).is_none(), "no manifest: no project rows");
        std::fs::write(
            dir.join("Regia.toml"),
            "[project]\nname = \"x\"\nid = \"com.example.my_game\"\n[platforms.ios]\nteam_id = \"env:T\"\n",
        )
        .expect("write");
        let project = ios::project(&dir).expect("project");
        assert_eq!(
            project.bundle_id, "com.example.my-game",
            "`_` is not a bundle id character"
        );
        assert_eq!(project.ios.team_id.as_deref(), Some("env:T"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn linux_vulkan_lists_devices_and_tells_a_missing_tool_from_a_missing_driver() {
        let ok = Fake::new(
            "linux",
            &[(
                "vulkaninfo --summary",
                "GPU0:\n\tdeviceName = NVIDIA GeForce RTX 5080\nGPU1:\n\tdeviceName = llvmpipe\n",
            )],
        );
        let checks = check_linux(&ok);
        assert_eq!(checks[0].detail, "NVIDIA GeForce RTX 5080, llvmpipe");
        let mut driver_only = Fake::new("linux", &[]);
        driver_only.dirs.push(PathBuf::from("/usr/share/vulkan/icd.d"));
        assert_eq!(check_linux(&driver_only)[0].code, "vulkaninfo_missing");
        let none = check_linux(&Fake::new("linux", &[]));
        assert_eq!(none[0].code, "vulkan_missing");
        assert_eq!(
            none[0].detail,
            "no vulkaninfo and no driver manifest in /usr/share/vulkan/icd.d or /etc/vulkan/icd.d"
        );
        assert_eq!(none[1].code, "spirv_val_missing");
    }

    #[test]
    fn freebsd_vulkan_manifests_are_found_under_the_package_prefix() {
        // A driver package installs its manifest under /usr/local on FreeBSD (ADR-15360).
        let mut packaged = Fake::new("freebsd", &[]);
        packaged.dirs.push(PathBuf::from("/usr/local/share/vulkan/icd.d"));
        assert_eq!(check_linux(&packaged)[0].code, "vulkaninfo_missing");
        // The same directory is not searched on Linux.
        let mut linux = Fake::new("linux", &[]);
        linux.dirs.push(PathBuf::from("/usr/local/share/vulkan/icd.d"));
        assert_eq!(check_linux(&linux)[0].code, "vulkan_missing");
        let none = check_linux(&Fake::new("freebsd", &[]));
        assert_eq!(none[0].code, "vulkan_missing");
        assert!(
            none[0].detail.contains("/usr/local/share/vulkan/icd.d"),
            "{:?}",
            none[0]
        );
    }

    #[test]
    fn freebsd_rows_name_freebsd_packages_and_no_linux_distribution() {
        let no_driver = Fake::new("freebsd", &[]).with_gpus(Vec::new(), None);
        let no_device = Fake::new("freebsd", &[("vulkaninfo --summary", "no devices here")]);
        let mut driver_only = Fake::new("freebsd", &[]);
        driver_only
            .dirs
            .push(PathBuf::from("/usr/local/share/vulkan/icd.d"));
        let scan = HostAdapters {
            adapters: vec![lavapipe()],
            engine_pick: None,
        };
        let mut rows = check_linux(&no_driver);
        rows.extend(check_linux(&no_device));
        rows.extend(check_linux(&driver_only));
        rows.extend(check_gpus("freebsd", &no_driver.adapters()));
        rows.extend(check_gpus("freebsd", &scan));
        rows.push(check_graphics_api("freebsd", &[]));
        for code in [
            "vulkan_missing",
            "vulkan_no_device",
            "vulkaninfo_missing",
            "spirv_val_missing",
            "gpu_none",
            "gpu_software_only",
        ] {
            assert!(rows.iter().any(|c| c.code == code), "{code}: {rows:?}");
        }
        for row in rows.iter().filter(|c| c.fix.is_some()) {
            let fix = row.fix.as_deref().unwrap_or_default();
            assert!(fix.contains("pkg install"), "{row:?}");
            for linux_only in ["vulkan-radeon", "vulkan-swrast", "Arch", "Debian"] {
                assert!(!fix.contains(linux_only), "{linux_only}: {row:?}");
            }
        }
    }

    #[test]
    fn the_vulkan_desktop_heading_names_the_host() {
        let heading = |os: &str| report_text(&[], os, &[Section::Linux], None);
        assert!(heading("linux").contains("[Linux desktop (Vulkan)]"));
        assert!(heading("freebsd").contains("[FreeBSD desktop (Vulkan)]"));
    }

    #[test]
    fn android_release_signing_warns_without_a_keystore() {
        let fake = Fake::new("linux", &[]);
        let codes_of = |probe: &Fake, manifest: Option<&str>| {
            check_android_signing(probe, manifest)
                .iter()
                .map(|c| (c.code, c.status))
                .collect::<Vec<_>>()
        };
        assert!(codes_of(&fake, None).is_empty(), "no manifest, no row");
        assert!(
            codes_of(&fake, Some("[project]\nname = \"partner-game\"\n")).is_empty(),
            "no [platforms.android], no row"
        );
        let commented = "[project]\nname = \"partner-game\"\n\n[platforms.android]\nmin_sdk = 29\n\
                         # keystore = \"env:REGIA_ANDROID_KEYSTORE\"\n";
        assert_eq!(
            codes_of(&fake, Some(commented)),
            [("android_keystore_missing", CheckStatus::Warn)]
        );
        let rows = check_android_signing(&fake, Some(commented));
        assert!(
            rows[0]
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("REGIA_ANDROID_KEY_ALIAS")),
            "{:?}",
            rows[0].fix
        );
        let env = "[platforms.android]\nkeystore = \"env:REGIA_ANDROID_KEYSTORE\"\n";
        assert_eq!(
            codes_of(&fake, Some(env)),
            [("android_keystore_env_unset", CheckStatus::Warn)]
        );
        let mut set = Fake::new("linux", &[]).var("REGIA_ANDROID_KEYSTORE", "/keys/upload.jks");
        set.files.push(PathBuf::from("/keys/upload.jks"));
        assert_eq!(codes_of(&set, Some(env)), [("ok", CheckStatus::Ok)]);
        let literal = "[platforms.android]\nkeystore = \"/keys/upload.jks\"\n";
        assert_eq!(
            codes_of(&fake, Some(literal)),
            [("android_keystore_not_found", CheckStatus::Warn)]
        );
        let mut present = Fake::new("linux", &[]);
        present.files.push(PathBuf::from("/keys/upload.jks"));
        assert_eq!(codes_of(&present, Some(literal)), [("ok", CheckStatus::Ok)]);
    }

    #[test]
    fn android_release_signing_checks_the_resolved_keystore_file() {
        let codes_of = |probe: &Fake, manifest: &str| {
            check_android_signing(probe, Some(manifest))
                .iter()
                .map(|c| (c.code, c.status))
                .collect::<Vec<_>>()
        };
        let env = "[platforms.android]\nkeystore = \"env:REGIA_ANDROID_KEYSTORE\"\n";
        let dangling = Fake::new("linux", &[]).var("REGIA_ANDROID_KEYSTORE", "/keys/upload.jks");
        assert_eq!(
            codes_of(&dangling, env),
            [("android_keystore_not_found", CheckStatus::Warn)],
            "an env:VAR naming a missing file fails Gradle's signing step"
        );
        let mut relative = Fake::new("linux", &[]).var("REGIA_ANDROID_KEYSTORE", "keys/upload.jks");
        relative.files.push(PathBuf::from("keys/upload.jks"));
        assert_eq!(
            codes_of(&relative, env),
            [("android_keystore_not_found", CheckStatus::Warn)],
            "Gradle resolves a relative storeFile inside the generated project, not the doctor's cwd"
        );
        let literal = "[platforms.android]\nkeystore = \"keys/upload.jks\"\n";
        let rows = check_android_signing(&relative, Some(literal));
        assert_eq!(rows[0].code, "android_keystore_not_found");
        assert!(rows[0].detail.contains("relative"), "{:?}", rows[0].detail);
    }

    #[test]
    fn android_rust_checks_name_the_missing_targets() {
        let half = Fake::new(
            "linux",
            &[
                ("cargo ndk --version", "cargo-ndk 4.1.2"),
                ("rustup target list --installed", "aarch64-linux-android\n"),
            ],
        );
        let checks = check_android_rust(&half);
        assert_eq!(codes(&checks), ["ok", "ok", "android_target_missing"]);
        assert_eq!(
            checks[2].fix.as_deref(),
            Some("rustup target add x86_64-linux-android")
        );
    }

    /// ADR-10121: the windows section has a row for the DXC pair Windows packages ship.
    #[test]
    fn doctor_windows_reports_the_dxc_pair() {
        let dxc = |checks: Vec<Check>| checks.into_iter().find(|c| c.name == "dxc").expect("dxc row");
        // Cross host without REGIA_DXC_DIR: a warning with the exact fix.
        let row = dxc(check_windows(&Fake::new("linux", &[])));
        assert_eq!((row.code, row.status), ("dxc_pair_missing", CheckStatus::Warn));
        assert!(
            row.fix
                .as_deref()
                .is_some_and(|fix| fix.contains("set REGIA_DXC_DIR")),
            "{row:?}"
        );
        // Windows host: the SDK's Redist folder is found.
        let mut host = Fake::new("windows", &[]);
        let sdk = Path::new(r"C:\Program Files (x86)\Windows Kits\10\Redist\D3D\x64");
        host.files.push(sdk.join("dxil.dll"));
        let row = dxc(check_windows(&host));
        assert_eq!((row.code, row.status), ("dxc_pair_incomplete", CheckStatus::Warn));
        assert!(row.detail.contains("dxcompiler.dll"), "{row:?}");
        host.files.push(sdk.join("dxcompiler.dll"));
        let row = dxc(check_windows(&host));
        assert_eq!(row.status, CheckStatus::Ok);
        assert!(row.detail.contains("windows_sdk"), "{row:?}");
        // REGIA_DXC_DIR wins over the SDK.
        host.vars.insert("REGIA_DXC_DIR".into(), r"D:\dxc".into());
        for name in ["dxcompiler.dll", "dxil.dll"] {
            host.files.push(Path::new(r"D:\dxc").join(name));
        }
        let row = dxc(check_windows(&host));
        assert!(row.detail.contains("regia_dxc_dir"), "{row:?}");
    }

    #[test]
    fn every_code_is_lowercase_snake_case() {
        let fakes = [
            Fake::new("linux", &[]),
            Fake::new("macos", &[]),
            Fake::new("windows", &[]),
        ];
        for fake in &fakes {
            for section in [
                Section::Rust,
                Section::Linux,
                Section::Windows,
                Section::Deck,
                Section::Macos,
                Section::Ios,
            ] {
                for c in checks_for(section, fake) {
                    assert!(
                        !c.code.is_empty()
                            && c.code
                                .chars()
                                .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'),
                        "{c:?}"
                    );
                    assert_eq!(c.section, section.name());
                    // Every problem says how to fix it.
                    if matches!(
                        c.status,
                        CheckStatus::Warn | CheckStatus::Fail | CheckStatus::Incomplete
                    ) {
                        assert!(c.fix.is_some(), "{c:?}");
                    }
                }
            }
        }
    }

    #[test]
    fn the_json_report_lists_the_checks_and_the_failed_codes() {
        let checks = vec![
            Check::ok("rust", "rustc", "rustc 1.99.0"),
            Check::problem(
                "windows",
                "cargo-xwin",
                CheckStatus::Fail,
                "cargo_xwin_missing",
                "x",
                "y",
            ),
            Check::problem("rust", "rustup", CheckStatus::Warn, "rustup_missing", "x", "y"),
        ];
        let report = report_json(&checks, "linux", &[Section::Rust, Section::Windows], None);
        assert_eq!(report["schema"], DOCTOR_SCHEMA);
        assert_eq!(report["kind"], "regia_doctor");
        assert_eq!(report["ok"], false);
        assert_eq!(report["failed"], json!(["cargo_xwin_missing"]));
        assert_eq!(report["warnings"], 1);
        assert_eq!(report["sections"], json!(["rust", "windows"]));
        assert_eq!(report["checks"][1]["status"], "fail");
        assert_eq!(report["checks"][0]["fix"], Value::Null);
        let text = report_text(&checks, "linux", &[Section::Rust, Section::Windows], None);
        assert!(
            text.contains("[Windows]\n  FAIL cargo-xwin: x\n       fix: y"),
            "{text}"
        );
        assert!(text.contains("1 check(s) failed, 1 warning(s)"), "{text}");
        let err = finish(&checks).expect_err("a failed check is an error");
        assert_eq!(err.to_string(), "1 doctor check(s) failed: cargo_xwin_missing");
        assert!(finish(&checks[..1]).is_ok());
    }

    fn rt_row(index: usize, ray_query: bool, if_requested: HwrtReason) -> RtAdapterRow {
        RtAdapterRow {
            index,
            name: format!("gpu {index}"),
            device_type: "discrete",
            backend: "vulkan",
            ray_query,
            vertex_return: false,
            limits: AccelLimits {
                max_blas_primitive_count: 1 << 20,
                max_blas_geometry_count: 64,
                max_tlas_instance_count: 1 << 16,
                max_acceleration_structures_per_shader_stage: 8,
            },
            if_requested,
        }
    }

    #[test]
    fn gpu_platform_parses() {
        let args = Wrapper::try_parse_from(["x", "--platform", "gpu"])
            .expect("parse")
            .args;
        assert_eq!(args.platform.as_deref(), Some("gpu"));
    }

    #[test]
    fn ray_tracing_lines_name_each_adapter_and_its_outcome() {
        let rows = [
            rt_row(0, true, HwrtReason::Enabled),
            rt_row(1, false, HwrtReason::NoAdapterRayQuery),
        ];
        let lines = ray_tracing_lines(&rows);
        let text = lines.join("\n");
        assert!(lines[0].starts_with("RenderProfile::sun_shadow_trace"), "{text}");
        assert!(
            text.contains("#0 gpu 0 (vulkan, discrete): ray queries yes"),
            "{text}"
        );
        assert!(text.contains("1048576 BLAS primitives"), "{text}");
        assert!(
            text.contains("#1 gpu 1 (vulkan, discrete): ray queries no"),
            "{text}"
        );
        assert!(text.contains("with sun_shadow_trace on: hwrt_enabled"), "{text}");
        assert!(
            text.contains("with sun_shadow_trace on: hwrt_no_adapter_ray_query"),
            "{text}"
        );
        // Limits are printed only for adapters that offer ray queries.
        assert_eq!(
            lines.iter().filter(|l| l.contains("limits:")).count(),
            1,
            "{text}"
        );
        assert!(!text.contains("no adapter offers"), "{text}");
    }

    #[test]
    fn ray_tracing_lines_say_when_nothing_offers_ray_queries() {
        let rows = [rt_row(0, false, HwrtReason::NoAdapterRayQuery)];
        let lines = ray_tracing_lines(&rows);
        let text = lines.join("\n");
        assert!(text.contains("screen-space trace"), "{text}");
        assert!(text.contains("no adapter offers hardware ray queries"), "{text}");
        let none = ray_tracing_lines(&[]);
        assert_eq!(none.len(), 2);
        assert!(none[1].starts_with("no adapter found"));
    }

    #[test]
    fn df_output_is_parsed_to_free_bytes() {
        let df = "Filesystem 1024-blocks Used Available Capacity Mounted on\n/dev/sda1 1000 400 600 40% /\n";
        assert_eq!(parse_df_free_bytes(df), Some(600 * 1024));
        assert_eq!(parse_df_free_bytes("garbage"), None);
        assert_eq!(parse_df_free_bytes(""), None);
    }

    #[test]
    fn disk_space_is_a_failure_a_warning_or_fine() {
        let mut fake = Fake::new("linux", &[]);
        let dir = Path::new("/p");
        fake.free = Some(1 << 30);
        let c = check_disk(&fake, "rust", dir);
        assert_eq!((c.status, c.code), (CheckStatus::Fail, "disk_full"));
        assert!(c.fix.is_some());
        fake.free = Some(10 << 30);
        let c = check_disk(&fake, "rust", dir);
        assert_eq!((c.status, c.code), (CheckStatus::Warn, "disk_low"));
        assert!(c.fix.is_some());
        fake.free = Some(100 << 30);
        let c = check_disk(&fake, "rust", dir);
        assert_eq!((c.status, c.code), (CheckStatus::Ok, "ok"));
        assert!(c.detail.contains("100.0 GiB"), "{}", c.detail);
        fake.free = None;
        assert_eq!(check_disk(&fake, "rust", dir).status, CheckStatus::Incomplete);
    }

    #[test]
    fn ndk_versions_are_compared_by_major() {
        assert_eq!(ndk_major("28.0.13004108"), Some(28));
        assert_eq!(ndk_major("26.1.10909125"), Some(26));
        assert_eq!(ndk_major("r27"), None);
        assert_eq!(ndk_major(""), None);
    }

    #[test]
    fn the_sdk_needs_a_platform_and_build_tools() {
        let sdk = Path::new("/sdk");
        let mut fake = Fake::new("linux", &[]);
        let checks = check_android_sdk_parts(&fake, sdk);
        assert_eq!(
            codes(&checks),
            ["android_platform_missing", "android_build_tools_missing"]
        );
        assert!(checks.iter().all(|c| c.status == CheckStatus::Fail));
        assert!(
            checks[0]
                .fix
                .as_deref()
                .is_some_and(|f| f.starts_with("sdkmanager"))
        );
        fake.dirs = vec![sdk.join("platforms"), sdk.join("build-tools")];
        assert_eq!(codes(&check_android_sdk_parts(&fake, sdk)), ["ok", "ok"]);
    }

    #[test]
    fn an_unknown_platform_is_a_usage_error_with_exit_code_two() {
        let err = sections_for(Some("tvos"), "linux").expect_err("unknown platform");
        assert!(err.is::<crate::commands::assets_validate::UsageError>());
    }

    #[test]
    fn pak_verification_reports_json_and_text() {
        let dir = regia_test_utils::unique_temp_dir("doctor_paks");
        let missing = pak_rows(&dir);
        assert!(missing.is_err(), "an empty directory is an error");
        let rows = vec![
            PakRow {
                path: PathBuf::from("a.fpak"),
                status: "ok",
                detail: None,
            },
            PakRow {
                path: PathBuf::from("b.fpak"),
                status: "corrupt",
                detail: Some("expected 1, got 2".into()),
            },
        ];
        let report = pak_report_json(&rows);
        assert_eq!(report["kind"], "regia_doctor_paks");
        assert_eq!(report["ok"], false);
        assert_eq!(report["corrupt"], 1);
        assert_eq!(report["paks"][1]["status"], "corrupt");
        assert_eq!(report["paks"][0]["detail"], Value::Null);
        let text = pak_report_text(&rows);
        assert!(text.contains("[ok]   a.fpak"), "{text}");
        assert!(text.contains("[FAIL] b.fpak: expected 1, got 2"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The wiring of `regia doctor` runs against an injected probe, not the real machine: a smoke
    /// test on the real machine would spawn `rustc`, `cargo`, `rustup`, `vulkaninfo`, `df` and
    /// `adb devices` and create a Vulkan instance in every `cargo test` run. On a bare linux machine with no
    /// tools the report keeps its documented shape (`book/agents/doctor.md`), Android failures
    /// are warnings, and the run fails naming the missing tools.
    #[test]
    fn a_bare_machine_report_fails_with_its_sections() {
        let args = DoctorArgs {
            platform: None,
            project: PathBuf::from("/p"),
            verify_paks: None,
            json: true,
            redact: false,
        };
        let probe = Fake::new("linux", &[]);
        let gpu = || {
            vec![Check::info(
                "gpu",
                "ray tracing",
                "hwrt_unsupported",
                "stubbed: no adapter probe in tests",
            )]
        };
        let sections = sections_for(None, probe.host_os()).expect("sections");
        let checks = collect_checks(&args, &probe, gpu, &sections, &HostScan::of(&probe));
        let report = report_json(&checks, probe.host_os(), &sections, None);
        assert_eq!(report["schema"], DOCTOR_SCHEMA);
        assert_eq!(report["kind"], "regia_doctor");
        assert_eq!(report["host"], "linux");
        assert_eq!(
            report["sections"],
            json!(["host", "rust", "linux", "android", "gpu"])
        );
        assert_eq!(report["ok"], false, "a machine without rustc fails");
        let failed = report["failed"].as_array().expect("failed codes");
        assert!(
            failed.iter().any(|c| c.as_str() == Some("rustc_missing")),
            "the missing tool is named: {failed:?}"
        );
        assert!(
            report["warnings"].as_u64().is_some_and(|w| w > 0),
            "the softened android failures are warnings"
        );
        assert!(
            checks
                .iter()
                .filter(|c| c.section == "android")
                .all(|c| c.status != CheckStatus::Fail),
            "without --platform android is a courtesy, not a gate"
        );
        assert!(finish(&checks).is_err(), "the run fails on the rust section");
        let err = run_with(&args, &probe, gpu).expect_err("failed checks");
        assert!(err.to_string().contains("rustc_missing"), "{err}");
    }

    #[test]
    fn doctor_runs_without_panicking() {
        // The cheap real-`run` arm: an unknown platform is refused before any probing.
        let args = DoctorArgs {
            platform: None,
            project: PathBuf::from("."),
            verify_paks: None,
            json: true,
            redact: false,
        };
        let bad = DoctorArgs {
            platform: Some("nope".into()),
            ..args
        };
        assert!(run(&bad).is_err());
    }

    /// A host with a home directory and the given files (ADR-20000's launcher check).
    struct HomeProbe {
        os: &'static str,
        files: Vec<PathBuf>,
    }

    impl Probe for HomeProbe {
        fn output(&self, _program: &str, _args: &[&str]) -> Option<String> {
            None
        }
        fn host_os(&self) -> &str {
            self.os
        }
        fn is_file(&self, path: &Path) -> bool {
            self.files.iter().any(|f| f == path)
        }
        fn non_empty_dir(&self, _path: &Path) -> bool {
            false
        }
        fn env(&self, key: &str) -> Option<String> {
            match key {
                "HOME" => Some("/home/dev".to_owned()),
                "APPDATA" => Some("/AppData/Roaming".to_owned()),
                _ => None,
            }
        }
        fn free_bytes(&self, _path: &Path) -> Option<u64> {
            None
        }
        fn host_facts(&self) -> HostFacts {
            HostFacts::default()
        }
        fn adapters(&self) -> HostAdapters {
            HostAdapters::default()
        }
    }

    #[test]
    fn a_missing_editor_launcher_is_info_and_an_installed_one_ok() {
        let desktop = PathBuf::from("/home/dev/.local/share/applications/regia.editor.desktop");
        let mut probe = HomeProbe {
            os: "linux",
            files: Vec::new(),
        };
        let check = check_editor_launcher("linux", "linux", &probe).expect("checked");
        assert_eq!(
            (check.status, check.code),
            (CheckStatus::Info, "editor_launcher_missing")
        );
        assert!(
            check.detail.contains("regia editor install-launcher"),
            "{}",
            check.detail
        );
        probe.files.push(desktop);
        let check = check_editor_launcher("linux", "linux", &probe).expect("checked");
        assert_eq!((check.status, check.code), (CheckStatus::Ok, "ok"));
        // Only on the host's own section.
        assert!(check_editor_launcher("windows", "windows", &probe).is_none());
        let mac = HomeProbe {
            os: "macos",
            files: vec![PathBuf::from(
                "/home/dev/Applications/Regia Editor.app/Contents/Info.plist",
            )],
        };
        assert_eq!(
            check_editor_launcher("macos", "macos", &mac)
                .expect("checked")
                .code,
            "ok"
        );
        let windows = HomeProbe {
            os: "windows",
            files: Vec::new(),
        };
        let check = check_editor_launcher("windows", "windows", &windows).expect("checked");
        assert!(check.detail.contains("Regia Editor.lnk"), "{}", check.detail);
        // No home directory (the other tests' probe): no check at all.
        assert!(check_editor_launcher("linux", "linux", &Fake::new("linux", &[])).is_none());
    }

    // ---- `host` section and `recommended` (spec 125 § 6.2, ADR-10134) ----

    fn rtx_4070() -> AdapterProfile {
        let mut a = AdapterProfile::named("NVIDIA GeForce RTX 4070", 0x10de, Some(12_282));
        a.device = 0x2786;
        a.backend = "Vulkan".into();
        a.driver = "NVIDIA 620.70.06".into();
        a
    }

    fn lavapipe() -> AdapterProfile {
        let mut a = AdapterProfile::named("llvmpipe (LLVM 19.1.7, 256 bits)", 0x10005, Some(64_000));
        a.class = DeviceClass::Cpu;
        a.backend = "Vulkan".into();
        a.driver = "llvmpipe Mesa 25.2.0".into();
        a
    }

    fn intel_igpu() -> AdapterProfile {
        let mut a = AdapterProfile::named("Intel(R) Graphics (RPL-P)", 0x8086, Some(15_000));
        a.class = DeviceClass::Integrated;
        a.backend = "Vulkan".into();
        a
    }

    fn json_args(platform: Option<&str>) -> DoctorArgs {
        DoctorArgs {
            platform: platform.map(str::to_string),
            project: PathBuf::from("/p"),
            verify_paks: None,
            json: true,
            redact: false,
        }
    }

    fn stub_gpu() -> Vec<Check> {
        vec![Check::info("gpu", "ray tracing", "ok", "stubbed")]
    }

    /// The whole report for `fake` (checks, JSON, text) as `run_with` builds it.
    fn report_of(fake: &Fake, args: &DoctorArgs) -> (Vec<Check>, Value, String) {
        let sections = sections_of(args, fake.host_os()).expect("sections");
        let host = HostScan::of(fake);
        let mut checks = collect_checks(args, fake, stub_gpu, &sections, &host);
        let mut rec = Recommended::of(&host.facts, &host.adapters);
        if args.redact {
            redact_all(&Redactor::of(fake), &mut checks, rec.as_mut());
        }
        let json = report_json(&checks, fake.host_os(), &sections, rec.as_ref());
        let text = report_text(&checks, fake.host_os(), &sections, rec.as_ref());
        (checks, json, text)
    }

    fn host_checks(fake: &Fake) -> Vec<Check> {
        let host = HostScan::of(fake);
        check_host(fake, &host.facts, &host.adapters)
    }

    fn host_code(fake: &Fake, name: &str) -> (&'static str, CheckStatus) {
        let c = host_checks(fake)
            .into_iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no host check {name}"));
        (c.code, c.status)
    }

    #[test]
    fn an_rtx_4070_host_recommends_the_tier_the_game_detects() {
        let fake = Fake::new("linux", &[]).with_gpus(vec![rtx_4070()], None);
        let direct = detect(&rtx_4070(), &GpuTierTable::builtin());
        let (_, report, text) = report_of(&fake, &json_args(None));
        let rec = &report["recommended"];
        // The doctor and the game agree: the same function and table on the same adapter.
        assert_eq!(rec["quality_tier"], direct.tier.name(), "{rec}");
        assert_eq!(rec["quality_tier"], "High", "{rec}");
        assert_eq!(rec["rule"], direct.rule.as_str());
        assert_eq!(rec["evidence"], direct.evidence.as_str());
        assert_eq!(rec["reason"], direct.reason.as_str());
        assert_eq!(rec["install_tier"], "high");
        assert_eq!(rec["adapter"], "NVIDIA GeForce RTX 4070 (Vulkan)");
        assert_eq!(rec["vendor_id"], 0x10de);
        assert_eq!(rec["device_id"], 0x2786);
        // 16 threads, 24 GiB available: 12 jobs of 2 GiB.
        assert_eq!(rec["build_jobs"], 12);
        assert_eq!(rec["cold_build_minutes"], json!([25, 45]));
        // The text report prints the block last.
        let at = text.find("[Recommended]").expect("recommended block");
        assert!(text[at..].contains("quality tier: High"), "{text}");
        assert!(
            text.find("check(s)")
                .or(text.find("All checks"))
                .is_some_and(|s| s < at),
            "{text}"
        );
    }

    #[test]
    fn a_software_only_host_warns_and_recommends_the_software_adapter() {
        let fake = Fake::new("linux", &[]).with_gpus(vec![lavapipe()], None);
        let gpu = host_checks(&fake)
            .into_iter()
            .find(|c| c.name == "gpu")
            .expect("gpu row");
        assert_eq!((gpu.code, gpu.status), ("gpu_software_only", CheckStatus::Warn));
        assert!(gpu.detail.contains("software"), "{}", gpu.detail);
        assert!(gpu.fix.is_some());
        let (_, report, _) = report_of(&fake, &json_args(None));
        let adapter = report["recommended"]["adapter"].as_str().expect("adapter");
        assert!(adapter.starts_with("llvmpipe"), "{adapter}");
        // A software adapter next to a real GPU is fine, and the GPU is recommended.
        let both = Fake::new("linux", &[]).with_gpus(vec![lavapipe(), rtx_4070()], None);
        assert!(
            host_checks(&both)
                .iter()
                .filter(|c| c.name == "gpu")
                .all(|c| c.code == "ok")
        );
        let (_, report, _) = report_of(&both, &json_args(None));
        assert_eq!(
            report["recommended"]["adapter"],
            "NVIDIA GeForce RTX 4070 (Vulkan)"
        );
    }

    #[test]
    fn no_adapter_fails_with_gpu_none_and_a_null_recommendation() {
        let fake = Fake::new(
            "linux",
            &[
                ("rustc --version", "rustc 1.99.0"),
                ("cargo --version", "cargo 1.99.0"),
                ("rustup --version", "rustup 1.29.0"),
            ],
        );
        let (checks, report, text) = report_of(&fake, &json_args(Some("gpu")));
        assert_eq!(report["recommended"], Value::Null);
        assert_eq!(report["ok"], false);
        let failed = report["failed"].as_array().expect("failed");
        assert!(failed.iter().any(|c| c == "gpu_none"), "{failed:?}");
        assert!(text.contains("[Recommended]\n  none:"), "{text}");
        // A failed host check exits 1 (an error that is not a usage error).
        let err = finish(&checks).expect_err("gpu_none fails");
        assert!(!err.is::<crate::commands::assets_validate::UsageError>());
        let err = run_with(&json_args(Some("gpu")), &fake, stub_gpu).expect_err("fails");
        assert!(err.to_string().contains("gpu_none"), "{err}");
    }

    #[test]
    fn memory_thresholds_give_ram_too_low_and_ram_low() {
        let mut fake = Fake::new("linux", &[]);
        fake.facts.ram_total = Some(6 * GIB);
        assert_eq!(host_code(&fake, "memory"), ("ram_too_low", CheckStatus::Fail));
        fake.facts.ram_total = Some(12 * GIB);
        assert_eq!(host_code(&fake, "memory"), ("ram_low", CheckStatus::Warn));
        // A nominal 16 GB machine reports a little under 16 GiB and is fine.
        fake.facts.ram_total = Some(15 * GIB + GIB / 2);
        assert_eq!(host_code(&fake, "memory"), ("ok", CheckStatus::Ok));
        fake.facts.ram_total = None;
        assert_eq!(
            host_code(&fake, "memory"),
            ("ram_unreadable", CheckStatus::Incomplete)
        );
    }

    #[test]
    fn two_threads_warn_cpu_few_threads() {
        let mut fake = Fake::new("linux", &[]);
        fake.facts.threads = 2;
        assert_eq!(host_code(&fake, "cpu"), ("cpu_few_threads", CheckStatus::Warn));
        fake.facts.threads = 4;
        assert_eq!(host_code(&fake, "cpu"), ("ok", CheckStatus::Ok));
        let detail = host_checks(&fake)
            .into_iter()
            .find(|c| c.name == "cpu")
            .expect("cpu")
            .detail;
        assert_eq!(detail, "Test CPU 8-Core, 8 cores, 4 threads");
    }

    #[test]
    fn redact_hides_the_home_directory_the_user_name_and_uuids() {
        let mut gpu = rtx_4070();
        gpu.driver = "NVIDIA 620.70.06 GPU-551a5545-dccc-f510-ce21-9e4a928d7d58".into();
        let mut fake = Fake::new(
            "linux",
            &[
                (
                    "rustc --version",
                    "rustc 1.99.0 (/home/zedfake/.rustup/toolchains/x)",
                ),
                ("cargo --version", "cargo 1.99.0"),
            ],
        )
        .with_gpus(vec![gpu], None)
        .var("HOME", "/home/zedfake")
        .var("USER", "zedfake")
        .var("DISPLAY", ":0");
        fake.free = Some(100 * GIB);
        fake.facts.os_version = "ZedFake Linux on zedfake-laptop".into();
        let mut args = json_args(None);
        args.project = PathBuf::from("/home/zedfake/games/arena");
        let (_, plain, _) = report_of(&fake, &args);
        let plain = plain.to_string();
        assert!(
            plain.contains("/home/zedfake"),
            "the fixture has something to hide: {plain}"
        );
        args.redact = true;
        let (_, report, text) = report_of(&fake, &args);
        for out in [report.to_string(), text] {
            assert!(!out.contains("/home/zedfake"), "{out}");
            assert!(!out.to_lowercase().contains("zedfake"), "{out}");
            assert!(
                out.contains("<user> Linux"),
                "a distribution named after the user: {out}"
            );
            assert!(!out.contains("551a5545-dccc"), "{out}");
            assert!(out.contains("~/.rustup") || out.contains("~/games"), "{out}");
            assert!(out.contains("<user>-laptop"), "{out}");
            assert!(out.contains("<uuid>"), "{out}");
        }
        // A user name inside a longer word is left alone.
        assert_eq!(
            replace_word("spirv pi pi-hole", "pi", "<user>"),
            "spirv <user> <user>-hole"
        );
        assert_eq!(replace_word("Pi PI", "pi", "<user>"), "<user> <user>");
        assert_eq!(
            replace_ignoring_case(r"C:\users\Zed\game", r"C:\Users\Zed", "~", false),
            r"~\game"
        );
    }

    #[test]
    fn the_host_section_is_in_every_platform_run() {
        let fake = Fake::new("linux", &[]).with_gpus(vec![rtx_4070()], None);
        for platform in [
            None,
            Some("gpu"),
            Some("android"),
            Some("linux"),
            Some("deck"),
            Some("all"),
        ] {
            let (checks, report, _) = report_of(&fake, &json_args(platform));
            assert_eq!(report["sections"][0], "host", "{platform:?}");
            for name in ["os", "cpu", "memory", "gpu", "graphics_api", "display"] {
                assert!(
                    checks.iter().any(|c| c.section == "host" && c.name == name),
                    "{platform:?}: {name}"
                );
            }
            assert!(report["recommended"].is_object(), "{platform:?}");
        }
    }

    #[test]
    fn an_old_consumers_keys_are_unchanged() {
        let checks = vec![
            Check::ok("rust", "rustc", "rustc 1.99.0"),
            Check::problem("rust", "rustup", CheckStatus::Warn, "rustup_missing", "x", "y"),
        ];
        let rec = Recommended::of(
            &Fake::new("linux", &[]).facts,
            &HostAdapters {
                adapters: vec![rtx_4070()],
                engine_pick: None,
            },
        );
        let report = report_json(&checks, "linux", &[Section::Host, Section::Rust], rec.as_ref());
        // Schema 1, additive keys only: every key an old consumer reads keeps its name and type.
        assert_eq!(report["schema"], 1);
        assert_eq!(report["kind"], "regia_doctor");
        assert_eq!(report["host"], "linux");
        assert_eq!(report["ok"], true);
        assert_eq!(report["sections"], json!(["host", "rust"]));
        assert_eq!(report["failed"], json!([]));
        assert_eq!(report["warnings"], 1);
        assert_eq!(
            report["checks"][1],
            json!({"section": "rust", "name": "rustup", "status": "warn", "code": "rustup_missing", "detail": "x", "fix": "y"})
        );
        let mut keys: Vec<&String> = report.as_object().expect("object").keys().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "checks",
                "failed",
                "host",
                "incomplete",
                "kind",
                "ok",
                "recommended",
                "schema",
                "sections",
                "warnings"
            ]
        );
        assert_eq!(report["recommended"]["quality_tier"], "High");
    }

    #[test]
    fn install_tiers_map_from_quality_tiers() {
        let table = [
            (QualityTier::VeryLow, "minimal"),
            (QualityTier::Low, "minimal"),
            (QualityTier::Medium, "low"),
            (QualityTier::High, "high"),
            (QualityTier::Ultra, "ultra"),
            (QualityTier::MobileLow, "minimal"),
            (QualityTier::MobileHigh, "low"),
            (QualityTier::Deck, "low"),
        ];
        for (tier, id) in table {
            assert_eq!(install_tier_for(tier), id, "{tier}");
        }
    }

    #[test]
    fn a_hybrid_laptop_on_its_integrated_gpu_warns_gpu_discrete_unused() {
        let fake = Fake::new("windows", &[]).with_gpus(vec![intel_igpu(), rtx_4070()], Some(0));
        let rows: Vec<Check> = host_checks(&fake)
            .into_iter()
            .filter(|c| c.name == "gpu")
            .collect();
        assert_eq!(
            (rows[0].code, rows[0].status),
            ("gpu_discrete_unused", CheckStatus::Warn)
        );
        assert!(
            rows[0]
                .fix
                .as_deref()
                .is_some_and(|f| f.contains("High performance"))
        );
        assert_eq!(rows[1].code, "ok");
        // `recommended` names the adapter the editor will really use.
        let (_, report, _) = report_of(&fake, &json_args(None));
        assert_eq!(
            report["recommended"]["adapter"],
            "Intel(R) Graphics (RPL-P) (Vulkan)"
        );
        // When the device takes the discrete GPU there is nothing to say.
        let fine = Fake::new("windows", &[]).with_gpus(vec![intel_igpu(), rtx_4070()], Some(1));
        assert!(
            host_checks(&fine)
                .iter()
                .filter(|c| c.name == "gpu")
                .all(|c| c.code == "ok")
        );
        // With no engine pick the best adapter is the discrete one.
        assert_eq!(best_adapter(&[intel_igpu(), lavapipe(), rtx_4070()]), Some(2));
        assert_eq!(best_adapter(&[]), None);
    }

    /// The `os` row for `os` on `arch` reporting `version`, as `check_os` gives it.
    fn os_row(os: &str, arch: &str, version: &str) -> Check {
        let facts = HostFacts {
            os_version: version.into(),
            arch: arch.into(),
            ..HostFacts::default()
        };
        check_os(os, &facts)
    }

    #[test]
    fn macos_hosts_follow_adr_8821() {
        // The M5 of PO-379: Apple Silicon on macOS 26 is a supported host, no warning.
        let m5 = os_row("macos", "aarch64", "macOS 26.6");
        assert_eq!((m5.code, m5.status), ("ok", CheckStatus::Ok), "{m5:?}");
        assert!(m5.fix.is_none(), "{m5:?}");
        assert!(!m5.detail.contains("testing"), "{m5:?}");
        assert!(m5.detail.starts_with("macOS 26.6, aarch64 (macos)"), "{m5:?}");
        // The floor itself, and a patch release above it.
        for version in ["macOS 13.0", "macOS 13", "macOS 14.7.1", "macOS 15.4"] {
            let row = os_row("macos", "aarch64", version);
            assert_eq!(
                (row.code, row.status),
                ("ok", CheckStatus::Ok),
                "{version}: {row:?}"
            );
        }
        // Under macOS 13 Ventura (ADR-8821 item 2).
        for version in ["macOS 12.7.4", "macOS 11.0", "macOS 10.15.7"] {
            let row = os_row("macos", "aarch64", version);
            assert_eq!(
                (row.code, row.status),
                ("os_too_old", CheckStatus::Fail),
                "{version}: {row:?}"
            );
            assert!(row.detail.contains("macOS 13"), "{row:?}");
            assert!(row.fix.as_deref().is_some_and(|f| f.contains("13")), "{row:?}");
        }
        // An Intel Mac (or a Rosetta-translated x86_64 build): no Intel build ships (ADR-8821 item 1).
        for version in ["macOS 14.5", "macOS 12.7.4", "macOS"] {
            let row = os_row("macos", "x86_64", version);
            assert_eq!(
                (row.code, row.status),
                ("os_arch_unsupported", CheckStatus::Fail),
                "{version}: {row:?}"
            );
            assert!(row.detail.contains("Apple Silicon"), "{row:?}");
            assert!(
                row.fix
                    .as_deref()
                    .is_some_and(|f| f.contains("aarch64-apple-darwin")),
                "{row:?}"
            );
        }
        // A version that is not a number is not read as old, and `sw_vers` may not answer: the
        // minimum is not checked, and the row says so.
        for version in ["macOS beta", "macOS", ""] {
            let row = os_row("macos", "aarch64", version);
            assert_eq!(
                (row.code, row.status),
                ("os_version_unknown", CheckStatus::Incomplete),
                "{version}: {row:?}"
            );
        }
        // Another architecture on macOS is still not a Regia host at all.
        assert_eq!(os_row("macos", "riscv64", "macOS 26.6").code, "os_unsupported");
    }

    #[test]
    fn linux_and_windows_os_rows_are_unchanged() {
        for (os, arch, version) in [
            ("linux", "x86_64", "Arch Linux (kernel 7.3.5)"),
            ("linux", "aarch64", "Debian 13 (kernel 6.12)"),
            ("windows", "x86_64", "Windows 11 Pro 26100"),
            ("windows", "aarch64", "Windows 11 Home 26100"),
        ] {
            let row = os_row(os, arch, version);
            assert_eq!((row.code, row.status), ("ok", CheckStatus::Ok), "{row:?}");
            assert_eq!(row.detail, format!("{version}, {arch} ({os})"));
        }
        let riscv = os_row("linux", "riscv64", "Test Linux");
        assert_eq!((riscv.code, riscv.status), ("os_unsupported", CheckStatus::Fail));
        // An OS outside the supported list is refused, and the sentence names every supported host.
        let other = os_row("netbsd", "x86_64", "");
        assert_eq!((other.code, other.status), ("os_unsupported", CheckStatus::Fail));
        assert_eq!(
            other.detail,
            "netbsd, x86_64 (netbsd): Regia Engine's tools run on Linux and Windows (x86_64 or aarch64), FreeBSD (x86_64) and macOS (Apple Silicon)"
        );
        assert_eq!(
            other.fix.as_deref(),
            Some(
                "use a Linux or Windows machine on x86_64 or aarch64, a FreeBSD machine on x86_64, or an Apple Silicon Mac"
            )
        );
    }

    #[test]
    fn freebsd_hosts_follow_adr_15360() {
        // FreeBSD 14 or later on x86_64 is a supported host, no warning.
        for version in [
            "FreeBSD 14.4-RELEASE (kernel 14.4-RELEASE)",
            "FreeBSD 14.5-RELEASE-p1 (kernel 14.5-RELEASE-p1)",
            "FreeBSD 15.2-RELEASE (kernel 15.2-RELEASE)",
            "FreeBSD 16.0-CURRENT (kernel 16.0-CURRENT)",
        ] {
            let row = os_row("freebsd", "x86_64", version);
            assert_eq!(
                (row.code, row.status),
                ("ok", CheckStatus::Ok),
                "{version}: {row:?}"
            );
            assert!(row.fix.is_none(), "{row:?}");
            assert_eq!(row.detail, format!("{version}, x86_64 (freebsd)"));
        }
        // Under FreeBSD 14: the lower of the userland and kernel releases decides.
        for version in [
            "FreeBSD 13.5-RELEASE (kernel 13.5-RELEASE)",
            "FreeBSD 14.4-RELEASE (kernel 13.5-RELEASE)",
            "FreeBSD 13.5-RELEASE (kernel 14.4-RELEASE)",
            "FreeBSD (kernel 12.4-RELEASE)",
        ] {
            let row = os_row("freebsd", "x86_64", version);
            assert_eq!(
                (row.code, row.status),
                ("os_too_old", CheckStatus::Fail),
                "{version}: {row:?}"
            );
            assert!(row.detail.contains("FreeBSD 14"), "{row:?}");
            assert!(row.fix.as_deref().is_some_and(|f| f.contains("14")), "{row:?}");
        }
        // A system built on FreeBSD names its own release; the kernel's is the FreeBSD one.
        assert_eq!(
            os_row("freebsd", "x86_64", "GhostBSD 25.01 (kernel 14.2-STABLE)").code,
            "ok"
        );
        // A version without a number is not read as old.
        for version in ["", "FreeBSD", "FreeBSD (kernel unknown)"] {
            assert_eq!(os_row("freebsd", "x86_64", version).code, "ok", "{version}");
        }
        // There is no aarch64 build (ADR-15360).
        let arm = os_row("freebsd", "aarch64", "FreeBSD 15.2-RELEASE (kernel 15.2-RELEASE)");
        assert_eq!(
            (arm.code, arm.status),
            ("os_arch_unsupported", CheckStatus::Fail),
            "{arm:?}"
        );
        assert!(arm.detail.contains("x86_64 (amd64) only"), "{arm:?}");
        assert!(
            arm.fix
                .as_deref()
                .is_some_and(|f| f.contains("x86_64-unknown-freebsd")),
            "{arm:?}"
        );
        // Another architecture on FreeBSD is not a Regia host at all.
        assert_eq!(
            os_row("freebsd", "riscv64", "FreeBSD 15.2-RELEASE").code,
            "os_unsupported"
        );
        assert_eq!(
            freebsd_major("FreeBSD 14.4-RELEASE (kernel 15.0-RELEASE)"),
            Some(14)
        );
        assert_eq!(freebsd_major("FreeBSD 15.0-RELEASE"), Some(15));
        assert_eq!(freebsd_major("Test Linux (kernel 7.0.0)"), Some(7));
        assert_eq!(freebsd_major("FreeBSD"), None);
    }

    #[test]
    fn os_graphics_api_and_display_codes() {
        let mut odd = Fake::new("netbsd", &[]);
        odd.facts.arch = "x86_64".into();
        assert_eq!(host_code(&odd, "os"), ("os_unsupported", CheckStatus::Fail));
        // FreeBSD on x86_64 is a supported host (ADR-15360).
        let mut bsd = Fake::new("freebsd", &[]);
        bsd.facts.os_version = "FreeBSD 14.4-RELEASE (kernel 14.4-RELEASE)".into();
        assert_eq!(host_code(&bsd, "os"), ("ok", CheckStatus::Ok));
        bsd.facts.os_version = "FreeBSD 13.5-RELEASE (kernel 13.5-RELEASE)".into();
        assert_eq!(host_code(&bsd, "os"), ("os_too_old", CheckStatus::Fail));
        let mut riscv = Fake::new("linux", &[]);
        riscv.facts.arch = "riscv64".into();
        assert_eq!(host_code(&riscv, "os").0, "os_unsupported");
        // The fake's default architecture is x86_64: an Intel Mac, which ADR-8821 does not ship.
        assert_eq!(
            host_code(&Fake::new("macos", &[]), "os"),
            ("os_arch_unsupported", CheckStatus::Fail)
        );
        assert_eq!(host_code(&Fake::new("linux", &[]), "os"), ("ok", CheckStatus::Ok));

        let vk_only = Fake::new("windows", &[]).with_gpus(vec![rtx_4070()], None);
        assert_eq!(
            host_code(&vk_only, "graphics_api"),
            ("dx12_missing", CheckStatus::Warn)
        );
        let mut dx = rtx_4070();
        dx.backend = "Dx12".into();
        let dx_only = Fake::new("windows", &[]).with_gpus(vec![dx.clone()], None);
        assert_eq!(
            host_code(&dx_only, "graphics_api"),
            ("vulkan_missing", CheckStatus::Warn)
        );
        let both = Fake::new("windows", &[]).with_gpus(vec![rtx_4070(), dx], None);
        assert_eq!(host_code(&both, "graphics_api"), ("ok", CheckStatus::Ok));
        assert_eq!(
            host_code(&Fake::new("linux", &[]), "graphics_api"),
            ("vulkan_missing", CheckStatus::Fail)
        );

        let headless = Fake::new("linux", &[]);
        assert_eq!(
            host_code(&headless, "display"),
            ("display_none", CheckStatus::Warn)
        );
        let wayland = Fake::new("linux", &[]).var("WAYLAND_DISPLAY", "wayland-1");
        assert_eq!(host_code(&wayland, "display"), ("ok", CheckStatus::Ok));
        assert_eq!(host_code(&Fake::new("windows", &[]), "display").0, "ok");
    }

    #[test]
    fn every_host_code_is_snake_case_and_every_problem_has_a_fix() {
        let mut fakes = vec![
            Fake::new("linux", &[]),
            Fake::new("windows", &[]).with_gpus(vec![intel_igpu(), rtx_4070()], Some(0)),
            Fake::new("macos", &[]).with_gpus(vec![lavapipe()], None),
            Fake::new("haiku", &[]),
            Fake::new("macos", &[]),
            Fake::new("macos", &[]),
        ];
        fakes[0].facts.threads = 1;
        fakes[0].facts.ram_total = Some(GIB);
        // An Apple Silicon Mac under the macOS 13 floor, and one on it.
        fakes[4].facts.arch = "aarch64".into();
        fakes[4].facts.os_version = "macOS 12.7.4".into();
        fakes[5].facts.arch = "aarch64".into();
        fakes[5].facts.os_version = "macOS 26.6".into();
        for fake in &fakes {
            for c in host_checks(fake) {
                assert_eq!(c.section, "host");
                assert!(
                    c.code
                        .chars()
                        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_'),
                    "{c:?}"
                );
                if matches!(
                    c.status,
                    CheckStatus::Warn | CheckStatus::Fail | CheckStatus::Incomplete
                ) {
                    assert!(c.fix.is_some(), "{c:?}");
                }
            }
        }
    }

    #[test]
    fn build_jobs_and_the_cold_build_table() {
        let mut facts = Fake::new("linux", &[]).facts;
        facts.threads = 32;
        facts.ram_available = Some(16 * GIB);
        assert_eq!(build_jobs(&facts), 8, "capped at 2 GiB per job");
        facts.ram_available = None;
        facts.ram_total = Some(128 * GIB);
        assert_eq!(build_jobs(&facts), 32, "total RAM when available RAM is unknown");
        facts.ram_total = Some(GIB);
        assert_eq!(build_jobs(&facts), 1, "never zero");
        facts.ram_total = None;
        assert_eq!(build_jobs(&facts), 32);
        // More jobs never estimate a longer build, and every job count has a row.
        let mut last = [u32::MAX, u32::MAX];
        for jobs in 1..=64 {
            let range = cold_build_minutes(jobs);
            assert!(range[0] < range[1], "{jobs}: {range:?}");
            assert!(range[0] <= last[0] && range[1] <= last[1], "{jobs}: {range:?}");
            last = range;
        }
        assert_eq!(cold_build_minutes(12), [25, 45]);
        assert_eq!(cold_build_minutes(0), [150, 300]);
    }

    #[test]
    fn proc_files_are_parsed_for_cores_and_available_memory() {
        let cpuinfo = "processor\t: 0\nphysical id\t: 0\ncore id\t: 0\n\nprocessor\t: 1\nphysical id\t: 0\ncore id\t: 0\n\nprocessor\t: 2\nphysical id\t: 0\ncore id\t: 1\n\n";
        assert_eq!(cpuinfo_physical_cores(cpuinfo), Some(2));
        assert_eq!(cpuinfo_physical_cores("processor\t: 0\nBogoMIPS\t: 50\n"), None);
        let meminfo = "MemTotal:       32617040 kB\nMemFree:  1 kB\nMemAvailable:   20000000 kB\n";
        assert_eq!(meminfo_available_bytes(meminfo), Some(20_000_000 * 1024));
        assert_eq!(meminfo_available_bytes("MemTotal: 1 kB\n"), None);
    }

    #[test]
    fn redact_parses() {
        let args = Wrapper::try_parse_from(["x", "--json", "--redact"])
            .expect("parse")
            .args;
        assert!(args.redact);
        assert!(!Wrapper::try_parse_from(["x"]).expect("parse").args.redact);
    }

    /// Partner-game fixture trees for the `project` section (ADR-14773), built in a fresh temp
    /// directory: `<dir>/engine` (a path engine with `vendor/naga` and `vendor/wgpu-hal`) beside
    /// `<dir>/<name>`, the game.
    mod partner_game {
        use std::path::{Path, PathBuf};

        use regia_templates::{ENGINE_CXXFLAGS, engine_cxxflags_line};

        /// Writes `text` at `dir/rel`, making the directories.
        pub(super) fn put(dir: &Path, rel: &str, text: &str) {
            let path = dir.join(rel);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
            std::fs::write(path, text).expect("write fixture");
        }

        /// A fresh fixture root holding the path engine.
        pub(super) fn root(tag: &str) -> PathBuf {
            let dir = regia_test_utils::unique_temp_dir(tag);
            for krate in ["regia", "regia_steam"] {
                put(
                    &dir,
                    &format!("engine/crates/{krate}/Cargo.toml"),
                    &format!("[package]\nname = \"{krate}\"\n"),
                );
            }
            for krate in ["naga", "wgpu-hal"] {
                put(
                    &dir,
                    &format!("engine/vendor/{krate}/Cargo.toml"),
                    &format!("[package]\nname = \"{krate}\"\n"),
                );
            }
            dir
        }

        /// The bare game: one binary depending on the path engine, nothing at the root.
        pub(super) fn bare(dir: &Path, deps: &str) -> PathBuf {
            let game = dir.join("partner-game-bare");
            put(&game, "Regia.toml", "[project]\nname = \"partner-game\"\n");
            put(
                &game,
                "Cargo.toml",
                &format!(
                    "[package]\nname = \"partner-game\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n[dependencies]\n{deps}"
                ),
            );
            put(&game, "src/main.rs", "fn main() {}\n");
            game
        }

        /// The engine CXXFLAGS `[env]` table.
        pub(super) fn env_table() -> String {
            let mut out = String::from("[env]\n");
            for (triple, value) in ENGINE_CXXFLAGS {
                out.push_str(&engine_cxxflags_line(triple, value));
                out.push('\n');
            }
            out
        }

        /// A config with every engine root setting.
        pub(super) fn full_config() -> String {
            format!(
                "{}\n[target.x86_64-unknown-linux-gnu]\nrustflags = [\"--remap-path-prefix=/home=/builder\"]\n",
                env_table()
            )
        }

        /// The game every check passes on: `<dir>/partner-game-path`.
        pub(super) fn path_game(dir: &Path) -> PathBuf {
            let game = dir.join("partner-game-path");
            put(&game, "Regia.toml", "[project]\nname = \"partner-game\"\n");
            put(
                &game,
                "Cargo.toml",
                "[package]\nname = \"partner-game\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                 [dependencies]\nregia = { path = \"../engine/crates/regia\" }\n\n\
                 [patch.crates-io]\nnaga = { path = \"../engine/vendor/naga\" }\n\
                 wgpu-hal = { path = \"../engine/vendor/wgpu-hal\" }\n\n\
                 [profile.dev.package.\"*\"]\nopt-level = 2\n",
            );
            put(&game, "src/main.rs", "fn main() {}\n");
            put(
                &game,
                "build.rs",
                "fn main() {\n    println!(\"cargo:rustc-link-arg-bins={}\", main_stack_link_arg(\"msvc\"));\n}\n",
            );
            put(&game, ".cargo/config.toml", &full_config());
            game
        }

        /// A git-engine game whose patch lines name `patch_ref`, the dependency `tag = "v0.9.0"`.
        pub(super) fn git_game(dir: &Path, patch_ref: &str) -> PathBuf {
            let game = dir.join("partner-game-git");
            let url = "https://example.invalid/regia.git";
            put(&game, "Regia.toml", "[project]\nname = \"partner-game\"\n");
            let patches: String = regia_project_upgrade::distribution::ENGINE_PATCHES
                .iter()
                .map(|krate| format!("{krate} = {{ git = \"{url}\", {patch_ref} }}\n"))
                .collect();
            put(
                &game,
                "Cargo.toml",
                &format!(
                    "[package]\nname = \"partner-game\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\n\
                     [dependencies]\nregia = {{ git = \"{url}\", tag = \"v0.9.0\" }}\n\n\
                     [patch.crates-io]\n{patches}"
                ),
            );
            put(&game, "src/main.rs", "fn main() {}\n");
            game
        }
    }

    /// The `project` rows of `--platform project` on `game` (no CARGO_HOME config) as
    /// `name → (status, code, fix)`.
    fn project_rows(
        fake: &Fake,
        game: &Path,
    ) -> BTreeMap<String, (&'static str, &'static str, Option<String>)> {
        let mut args = json_args(Some("project"));
        args.project = game.to_path_buf();
        let (checks, json, _) = report_of(fake, &args);
        assert_eq!(json["sections"], json!(["host", "project"]), "{json:#}");
        checks
            .into_iter()
            .filter(|c| c.section == "project")
            .map(|c| (c.name.clone(), (c.status.label(), c.code, c.fix)))
            .collect()
    }

    /// A probe with no Cargo home (so no user config joins the chain).
    fn project_fake() -> Fake {
        Fake::new("linux", &[]).var("CARGO_HOME", "/nonexistent-regia-cargo-home")
    }

    #[test]
    fn project_is_a_platform_with_host() -> Result<()> {
        let names: Vec<_> = sections_for(Some("project"), "linux")?
            .into_iter()
            .map(Section::name)
            .collect();
        assert_eq!(names, ["host", "project"]);
        assert!(PLATFORMS.contains(&"project"));
        Ok(())
    }

    #[test]
    fn the_project_section_joins_a_plain_run_only_in_a_game_project() -> Result<()> {
        let dir = partner_game::root("doctor-project-default");
        let game = partner_game::bare(&dir, "regia = { path = \"../engine/crates/regia\" }\n");
        let mut args = json_args(None);
        args.project = game.clone();
        assert!(sections_of(&args, "linux")?.contains(&Section::Project));
        args.platform = Some("all".into());
        assert!(sections_of(&args, "linux")?.contains(&Section::Project));
        args.platform = Some("linux".into());
        assert!(!sections_of(&args, "linux")?.contains(&Section::Project));
        args.platform = None;
        args.project = dir.join("engine");
        assert!(!sections_of(&args, "linux")?.contains(&Section::Project));
        Ok(())
    }

    #[test]
    fn a_bare_partner_game_fails_the_patch_table_and_warns_on_the_rest() {
        let dir = partner_game::root("doctor-project-bare");
        let game = partner_game::bare(&dir, "regia = { path = \"../engine/crates/regia\" }\n");
        let rows = project_rows(&project_fake(), &game);
        assert_eq!(rows["patch_table"].0, "fail", "{rows:?}");
        assert_eq!(rows["patch_table"].1, "patch_table_missing");
        let fix = rows["patch_table"].2.clone().unwrap_or_default();
        assert!(fix.starts_with("regia upgrade-project --write"), "{fix}");
        assert!(
            fix.contains("naga = { path = \"../engine/vendor/naga\" }"),
            "{fix}"
        );
        assert_eq!(
            (rows["cxxflags_env"].0, rows["cxxflags_env"].1),
            ("warn", "cxxflags_missing")
        );
        assert!(
            rows["cxxflags_env"].2.as_deref().is_some_and(
                |fix| fix.contains("CXXFLAGS_x86_64_pc_windows_msvc = \"/UASTCENC_NO_INVARIANCE\"")
            ),
            "{rows:?}"
        );
        assert_eq!(
            (rows["path_remap"].0, rows["path_remap"].1),
            ("warn", "path_remap_missing")
        );
        assert_eq!(
            (rows["windows_stack"].0, rows["windows_stack"].1),
            ("warn", "windows_stack_missing")
        );
        assert!(
            rows["windows_stack"].2.as_deref().is_some_and(|fix| fix.contains(
                "        Ok(\"msvc\") => println!(\"cargo:rustc-link-arg-bins=/STACK:8388608\"),\n"
            ) && fix.contains("CARGO_CFG_TARGET_OS")),
            "{rows:?}"
        );
        assert_eq!((rows["feature_sdks"].0, rows["feature_sdks"].1), ("ok", "ok"));
        assert_eq!(
            (rows["dev_opt_level"].0, rows["dev_opt_level"].1),
            ("info", "dev_opt_level_unset")
        );
        // Every problem row names its fix.
        for (name, (status, _, fix)) in &rows {
            if matches!(*status, "warn" | "fail") {
                assert!(fix.is_some(), "{name}");
            }
        }
    }

    #[test]
    fn a_path_partner_game_with_every_root_setting_passes() {
        let dir = partner_game::root("doctor-project-path");
        let game = partner_game::path_game(&dir);
        let rows = project_rows(&project_fake(), &game);
        for name in [
            "patch_table",
            "cxxflags_env",
            "path_remap",
            "windows_stack",
            "feature_sdks",
            "dev_opt_level",
        ] {
            assert_eq!(rows[name].0, "ok", "{name}: {rows:?}");
        }
    }

    #[test]
    fn a_patch_line_off_the_engine_path_fails_with_the_exact_line() {
        let dir = partner_game::root("doctor-project-path-off");
        let game = partner_game::path_game(&dir);
        let manifest = std::fs::read_to_string(game.join("Cargo.toml")).expect("read");
        let manifest = manifest.replace("../engine/vendor/naga", "../elsewhere/naga");
        partner_game::put(&game, "Cargo.toml", &manifest);
        let rows = project_rows(&project_fake(), &game);
        assert_eq!(
            (rows["patch_table"].0, rows["patch_table"].1),
            ("fail", "patch_table_mismatch"),
            "{rows:?}"
        );
        let fix = rows["patch_table"].2.clone().unwrap_or_default();
        assert!(
            fix.contains("naga = { path = \"../engine/vendor/naga\" }"),
            "{fix}"
        );
        assert!(!fix.contains("wgpu-hal"), "only the wrong line is named: {fix}");
    }

    #[test]
    fn a_git_partner_game_passes_on_the_same_tag_and_fails_on_another_rev() {
        let dir = partner_game::root("doctor-project-git");
        let game = partner_game::git_game(&dir, "tag = \"v0.9.0\"");
        let rows = project_rows(&project_fake(), &game);
        assert_eq!(rows["patch_table"].0, "ok", "{rows:?}");

        let dir = partner_game::root("doctor-project-git-rev");
        let game = partner_game::git_game(&dir, "rev = \"0123abcd\"");
        let rows = project_rows(&project_fake(), &game);
        assert_eq!(
            (rows["patch_table"].0, rows["patch_table"].1),
            ("fail", "patch_table_mismatch"),
            "{rows:?}"
        );
        let fix = rows["patch_table"].2.clone().unwrap_or_default();
        assert!(
            fix.contains("naga = { git = \"https://example.invalid/regia.git\", tag = \"v0.9.0\" }"),
            "{fix}"
        );
    }

    #[test]
    fn a_parent_directory_cargo_config_counts() {
        let dir = partner_game::root("doctor-project-parent");
        // The game sits one level down in a workspace directory whose `.cargo/config.toml` holds
        // the settings; Cargo reads it for builds in every directory under it.
        let ws = dir.join("ws");
        partner_game::put(&ws, ".cargo/config.toml", &partner_game::full_config());
        let game = partner_game::bare(&ws, "regia = { path = \"../../engine/crates/regia\" }\n");
        let rows = project_rows(&project_fake(), &game);
        assert_eq!(rows["cxxflags_env"].0, "ok", "{rows:?}");
        assert_eq!(rows["path_remap"].0, "ok", "{rows:?}");
        // A nearer config with another value overrides the parent's, and fails.
        partner_game::put(
            &game,
            ".cargo/config.toml",
            "[env]\nCXXFLAGS_x86_64_unknown_linux_gnu = \"-O2\"\n",
        );
        let rows = project_rows(&project_fake(), &game);
        assert_eq!(
            (rows["cxxflags_env"].0, rows["cxxflags_env"].1),
            ("fail", "cxxflags_differs"),
            "{rows:?}"
        );
        assert_eq!(
            rows["cxxflags_env"].2.as_deref().map(|fix| fix.lines().last()),
            Some(Some(
                "CXXFLAGS_x86_64_unknown_linux_gnu = \"-ffp-contract=off -UASTCENC_NO_INVARIANCE\""
            ))
        );
    }

    #[test]
    fn a_cargo_home_config_counts_after_the_project_chain() {
        let dir = partner_game::root("doctor-project-home");
        let game = partner_game::bare(&dir, "regia = { path = \"../engine/crates/regia\" }\n");
        let home = dir.join("cargo-home");
        partner_game::put(
            &home,
            "config.toml",
            "[build]\nrustflags = [\"--remap-path-prefix=/home/me=~\"]\n",
        );
        let fake = Fake::new("linux", &[]).var("CARGO_HOME", &home.to_string_lossy());
        assert_eq!(project_rows(&fake, &game)["path_remap"].0, "ok");
    }

    #[test]
    fn steamworks_without_its_sdk_fails_naming_the_variable() {
        let dir = partner_game::root("doctor-project-steam");
        let game = partner_game::bare(
            &dir,
            "regia = { path = \"../engine/crates/regia\" }\n\
             regia_steam = { path = \"../engine/crates/regia_steam\", features = [\"steamworks\"] }\n",
        );
        let rows = project_rows(&project_fake(), &game);
        assert_eq!(
            (rows["feature_sdks"].0, rows["feature_sdks"].1),
            ("fail", "feature_sdk_missing"),
            "{rows:?}"
        );
        let mut args = json_args(Some("project"));
        args.project = game.clone();
        let (checks, _, _) = report_of(&project_fake(), &args);
        let row = checks.iter().find(|c| c.name == "feature_sdks").expect("row");
        assert!(row.detail.contains("STEAM_SDK_LOCATION"), "{row:?}");
        // With the variable set it passes.
        let fake = project_fake().var("STEAM_SDK_LOCATION", "/sdk/steamworks");
        assert_eq!(project_rows(&fake, &game)["feature_sdks"].0, "ok");
    }

    /// The facade's `steamworks` feature turns the same backend on, so it needs the same SDK.
    #[test]
    fn the_facade_steamworks_feature_needs_the_sdk() {
        let dir = partner_game::root("doctor-project-steam-facade");
        let game = partner_game::bare(
            &dir,
            "regia = { path = \"../engine/crates/regia\", features = [\"steamworks\"] }\n",
        );
        let rows = project_rows(&project_fake(), &game);
        assert_eq!(
            (rows["feature_sdks"].0, rows["feature_sdks"].1),
            ("fail", "feature_sdk_missing"),
            "{rows:?}"
        );
    }

    #[test]
    fn feature_sdks_read_dependency_and_own_feature_lists() {
        let dir = partner_game::root("doctor-project-features");
        let game = partner_game::bare(
            &dir,
            "regia = { path = \"../engine/crates/regia\", features = [\"dlss\", \"media-codecs-asm\"] }\n\n\
             [features]\nupscale = [\"regia/xess\"]\n",
        );
        let rows = project_rows(&project_fake(), &game);
        // nasm missing fails; the upscalers without SDKs only warn (they build a stub).
        assert_eq!(rows["feature_sdks"].0, "fail", "{rows:?}");
        let fake = Fake::new("linux", &[("nasm --version", "NASM version 2.16.03")])
            .var("CARGO_HOME", "/nonexistent-regia-cargo-home");
        let mut args = json_args(Some("project"));
        args.project = game.clone();
        let (checks, _, _) = report_of(&fake, &args);
        let row = checks.iter().find(|c| c.name == "feature_sdks").expect("row");
        assert_eq!(row.status, CheckStatus::Warn, "{row:?}");
        for key in ["DLSS_SDK", "VULKAN_SDK", "XESS_SDK"] {
            assert!(row.detail.contains(key), "{key}: {row:?}");
        }
        let fake = fake
            .var("DLSS_SDK", "/sdk/dlss")
            .var("VULKAN_SDK", "/sdk/vulkan")
            .var("XESS_SDK", "/sdk/xess");
        assert_eq!(project_rows(&fake, &game)["feature_sdks"].0, "ok");
    }

    #[test]
    fn a_differing_cxxflags_line_fixes_only_that_triple() {
        // `CXXFLAGS_aarch64_apple_ios` is a prefix of `CXXFLAGS_aarch64_apple_ios_sim`: the fix
        // names the line that differs and no other.
        let mut env = String::from("[env]\n");
        for (triple, value) in regia_templates::ENGINE_CXXFLAGS {
            let value = if *triple == "aarch64-apple-ios-sim" {
                "-O2"
            } else {
                *value
            };
            env.push_str(&regia_templates::engine_cxxflags_line(triple, value));
            env.push('\n');
        }
        let config = project::ConfigFile {
            path: PathBuf::from("/game/.cargo/config.toml"),
            table: env.parse().unwrap_or_default(),
        };
        let row = project::check_cxxflags_env(&[config]);
        assert_eq!(row.code, "cxxflags_differs", "{row:?}");
        let fix = row.fix.unwrap_or_default();
        let lines: Vec<&str> = fix.lines().skip(1).collect();
        assert_eq!(
            lines,
            ["CXXFLAGS_aarch64_apple_ios_sim = \"-ffp-contract=off -UASTCENC_NO_INVARIANCE\""],
            "{fix}"
        );
    }

    #[test]
    fn project_codes_are_snake_case_and_problems_name_a_fix() {
        let dir = partner_game::root("doctor-project-codes");
        let games = [
            partner_game::bare(
                &dir,
                "regia_steam = { path = \"../engine/crates/regia_steam\", features = [\"steamworks\"] }\n",
            ),
            partner_game::path_game(&dir),
            partner_game::git_game(&dir, "branch = \"main\""),
        ];
        for game in &games {
            let mut args = json_args(Some("project"));
            args.project = game.clone();
            let (checks, _, _) = report_of(&project_fake(), &args);
            for c in checks.iter().filter(|c| c.section == "project") {
                assert!(
                    c.code.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_'),
                    "{c:?}"
                );
                if matches!(
                    c.status,
                    CheckStatus::Warn | CheckStatus::Fail | CheckStatus::Incomplete
                ) {
                    assert!(c.fix.is_some(), "{c:?}");
                }
            }
        }
    }
}
