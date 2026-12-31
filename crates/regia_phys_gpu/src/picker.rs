// SPDX-License-Identifier: MPL-2.0
//! Per-platform capability probe, measured platform table, configuration overrides, and
//! optional subgroup gate for tier-1 GPU physics (`docs/specs/146-gpu-physics.md` § 1, § 7.1, § 9;
//! ADR-15690, ADR-15780, ADR-16948).
//!
//! `auto` selects the GPU path only for an adapter with a recorded full-frame time that holds the
//! platform's budget. Every other adapter stays on the CPU fallback.

use std::borrow::Cow;

use serde::{Deserialize, Serialize};

use crate::error::GpuPhysicsError;
use crate::guard::{
    GpuPhysicsMode, PickerConfig, REASON_COMPUTE_UNAVAILABLE, REASON_FORCED, REASON_LOCKSTEP_REFUSED,
    REASON_OVER_BUDGET, REASON_PLATFORM_DEFAULT, RequestedMode, WorldAuthority,
};
use crate::layout::DYNAMICS_STRIDE;
use crate::narrow_solve::CONTACT_MANIFOLD_STRIDE;

/// Minimum `max_storage_buffers_per_shader_stage` required by the tier-1 integrate shader.
pub const BASELINE_MIN_STORAGE_BUFFERS: u32 = 8;
/// Minimum `max_compute_invocations_per_workgroup` required by tier-1 shaders (`@workgroup_size(64)`).
pub const BASELINE_MIN_WORKGROUP_INVOCATIONS: u32 = 64;
/// Largest per-body storage buffer stride (`GpuDynamics`, 48 bytes).
const MAX_PER_BODY_STORAGE_STRIDE: u64 = DYNAMICS_STRIDE as u64;
/// Contact manifolds the full frame allocates per body: 16 dynamic pairs and 16 static pairs, the
/// default pair capacities of [`crate::broadphase::BroadphaseConfig`].
const FULL_FRAME_MANIFOLDS_PER_BODY: u64 = 32;
/// Bytes per body in the largest single storage buffer of the full frame (the contact manifolds).
const FULL_FRAME_STORAGE_STRIDE: u64 = FULL_FRAME_MANIFOLDS_PER_BODY * CONTACT_MANIFOLD_STRIDE as u64;

/// Host operating system family for platform classification.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostOs {
    /// Linux desktop or handheld (including SteamOS).
    Linux,
    /// Windows desktop.
    Windows,
    /// macOS (Apple Silicon).
    MacOs,
    /// iOS / iPadOS.
    Ios,
    /// Android.
    Android,
    /// Any other operating system.
    Other,
}

impl HostOs {
    /// Returns the compile-time target OS family.
    #[must_use]
    pub const fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(windows) {
            Self::Windows
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else if cfg!(target_os = "ios") {
            Self::Ios
        } else if cfg!(target_os = "android") {
            Self::Android
        } else {
            Self::Other
        }
    }
}

/// Graphics API backend reported by wgpu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterBackend {
    /// Vulkan.
    Vulkan,
    /// Direct3D 12.
    Dx12,
    /// Apple Metal.
    Metal,
    /// OpenGL / GLES.
    Gl,
    /// Browser WebGPU.
    WebGpu,
    /// Any other or unknown backend.
    Other,
}

/// Device class reported by wgpu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdapterDeviceType {
    /// Discrete GPU.
    DiscreteGpu,
    /// Integrated GPU.
    IntegratedGpu,
    /// Virtual or paravirtualized GPU.
    VirtualGpu,
    /// CPU software rasterizer (such as lavapipe / llvmpipe).
    Cpu,
    /// Any other device type.
    Other,
}

/// Distinct platform rows in the tier-1 GPU physics picker table (spec 146 § 7.1).
///
/// Android Mali and Android Adreno are strictly separate rows and never inherit each other.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GpuPhysicsPlatform {
    /// Linux discrete Vulkan GPU.
    LinuxDiscrete,
    /// Windows discrete Vulkan or DX12 GPU.
    WindowsDiscrete,
    /// Steam Deck handheld APU.
    SteamDeck,
    /// macOS Apple Silicon Metal GPU.
    MacOsMetal,
    /// iOS / iPadOS Metal GPU.
    IosMetal,
    /// Android ARM Mali / Immortalis GPU.
    AndroidMali,
    /// Android Qualcomm Adreno GPU.
    AndroidAdreno,
    /// Software Vulkan (lavapipe / llvmpipe) or CPU adapter.
    Lavapipe,
    /// Unclassified adapter.
    Unknown,
}

/// Every distinct platform row stored in [`PlatformPickerTable`].
pub const ALL_PLATFORMS: [GpuPhysicsPlatform; 9] = [
    GpuPhysicsPlatform::LinuxDiscrete,
    GpuPhysicsPlatform::WindowsDiscrete,
    GpuPhysicsPlatform::SteamDeck,
    GpuPhysicsPlatform::MacOsMetal,
    GpuPhysicsPlatform::IosMetal,
    GpuPhysicsPlatform::AndroidMali,
    GpuPhysicsPlatform::AndroidAdreno,
    GpuPhysicsPlatform::Lavapipe,
    GpuPhysicsPlatform::Unknown,
];

impl GpuPhysicsPlatform {
    /// Returns the stable snake_case identifier for agent reports and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LinuxDiscrete => "linux_discrete",
            Self::WindowsDiscrete => "windows_discrete",
            Self::SteamDeck => "steam_deck",
            Self::MacOsMetal => "macos_metal",
            Self::IosMetal => "ios_metal",
            Self::AndroidMali => "android_mali",
            Self::AndroidAdreno => "android_adreno",
            Self::Lavapipe => "lavapipe",
            Self::Unknown => "unknown",
        }
    }
}

/// Selected shader pipeline permutation for tier-1 GPU physics (spec 146 § 1 item 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShaderPipelineVariant {
    /// WebGPU baseline limits only (`f32`/`u32`, no 64-bit atomics, no subgroups).
    Baseline,
    /// Optional subgroup-accelerated permutation (only when advertised, allowed, and compiled).
    Subgroup,
}

impl ShaderPipelineVariant {
    /// Returns the wire identifier (`"baseline"` or `"subgroup"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Baseline => "baseline",
            Self::Subgroup => "subgroup",
        }
    }
}

/// Measured hardware and driver capability snapshot read from a wgpu adapter/device or constructed
/// synthetically in unit tests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterProbe {
    /// Operating system family.
    pub os: HostOs,
    /// Graphics backend.
    pub backend: AdapterBackend,
    /// Adapter device class.
    pub device_type: AdapterDeviceType,
    /// Adapter marketing or driver name.
    pub adapter_name: String,
    /// PCI / vendor identifier (`0` when unavailable).
    pub vendor_id: u32,
    /// Driver identifier string.
    pub driver: String,
    /// Explicit Steam Deck host flag.
    pub is_steam_deck: bool,
    /// Whether compute shaders are supported by the backend/device.
    pub has_compute: bool,
    /// Whether `TIMESTAMP_QUERY` is enabled on the device.
    pub has_timestamp_query: bool,
    /// Whether pass-scoped timestamp queries are available and reliable.
    pub has_timestamp_inside_passes: bool,
    /// Whether the device advertises and enables `wgpu::Features::SUBGROUP`.
    pub has_subgroups: bool,
    /// Device limit `max_storage_buffers_per_shader_stage`.
    pub max_storage_buffers_per_shader_stage: u32,
    /// Device limit `max_compute_invocations_per_workgroup`.
    pub max_compute_invocations_per_workgroup: u32,
    /// Device limit `max_compute_workgroups_per_dimension`.
    pub max_compute_workgroups_per_dimension: u32,
    /// Device limit `max_storage_buffer_binding_size` in bytes.
    pub max_storage_buffer_binding_size: u64,
    /// Device limit `max_buffer_size` in bytes.
    pub max_buffer_size: u64,
}

impl AdapterProbe {
    /// Constructs a probe from a live wgpu adapter and opened logical device.
    #[cfg(feature = "experimental_gpu_physics")]
    #[must_use]
    pub fn from_wgpu(adapter: &wgpu::Adapter, device: &wgpu::Device) -> Self {
        let info = adapter.get_info();
        let limits = device.limits();
        let features = device.features();
        let backend = match info.backend {
            wgpu::Backend::Vulkan => AdapterBackend::Vulkan,
            wgpu::Backend::Dx12 => AdapterBackend::Dx12,
            wgpu::Backend::Metal => AdapterBackend::Metal,
            wgpu::Backend::Gl => AdapterBackend::Gl,
            wgpu::Backend::BrowserWebGpu => AdapterBackend::WebGpu,
            _ => AdapterBackend::Other,
        };
        let device_type = match info.device_type {
            wgpu::DeviceType::DiscreteGpu => AdapterDeviceType::DiscreteGpu,
            wgpu::DeviceType::IntegratedGpu => AdapterDeviceType::IntegratedGpu,
            wgpu::DeviceType::VirtualGpu => AdapterDeviceType::VirtualGpu,
            wgpu::DeviceType::Cpu => AdapterDeviceType::Cpu,
            _ => AdapterDeviceType::Other,
        };
        let has_timestamp_query = features.contains(wgpu::Features::TIMESTAMP_QUERY);
        let has_timestamp_inside_passes =
            has_timestamp_query && backend != AdapterBackend::Metal && backend != AdapterBackend::Gl;
        let has_compute = backend != AdapterBackend::Gl
            && limits.max_storage_buffers_per_shader_stage >= BASELINE_MIN_STORAGE_BUFFERS
            && limits.max_compute_invocations_per_workgroup >= BASELINE_MIN_WORKGROUP_INVOCATIONS
            && limits.max_compute_workgroups_per_dimension > 0;
        let name_lower = info.name.to_ascii_lowercase();
        let is_steam_deck = regia_render::is_steam_deck_model(&info.name)
            || name_lower.contains("vangogh")
            || name_lower.contains("van gogh")
            || name_lower.contains("sephiroth")
            || name_lower.contains("amd custom gpu 0405");
        Self {
            os: HostOs::current(),
            backend,
            device_type,
            adapter_name: info.name,
            vendor_id: info.vendor,
            driver: info.driver,
            is_steam_deck,
            has_compute,
            has_timestamp_query,
            has_timestamp_inside_passes,
            has_subgroups: features.contains(wgpu::Features::SUBGROUP),
            max_storage_buffers_per_shader_stage: limits.max_storage_buffers_per_shader_stage,
            max_compute_invocations_per_workgroup: limits.max_compute_invocations_per_workgroup,
            max_compute_workgroups_per_dimension: limits.max_compute_workgroups_per_dimension,
            max_storage_buffer_binding_size: limits.max_storage_buffer_binding_size,
            max_buffer_size: limits.max_buffer_size,
        }
    }

    /// Returns `true` when the adapter meets WebGPU baseline compute requirements.
    #[must_use]
    pub const fn supports_baseline_compute(&self) -> bool {
        self.has_compute
            && self.max_storage_buffers_per_shader_stage >= BASELINE_MIN_STORAGE_BUFFERS
            && self.max_compute_invocations_per_workgroup >= BASELINE_MIN_WORKGROUP_INVOCATIONS
            && self.max_compute_workgroups_per_dimension > 0
    }

    /// Maximum body count that fits inside the adapter's single storage-buffer binding limit.
    #[must_use]
    pub fn max_bodies_by_storage(&self) -> u32 {
        self.max_bodies_for_stride(MAX_PER_BODY_STORAGE_STRIDE)
    }

    /// Maximum body count whose contact manifolds fit one storage-buffer binding.
    ///
    /// The full frame (broadphase, narrowphase and solve) keeps 4096 bytes of manifolds per body
    /// in one buffer, so this is far below [`Self::max_bodies_by_storage`], which counts body
    /// state alone.
    #[must_use]
    pub fn max_bodies_for_full_frame(&self) -> u32 {
        self.max_bodies_for_stride(FULL_FRAME_STORAGE_STRIDE)
    }

    fn max_bodies_for_stride(&self, bytes_per_body: u64) -> u32 {
        let limit = self.max_storage_buffer_binding_size.min(self.max_buffer_size);
        let by_storage = u32::try_from(limit / bytes_per_body).unwrap_or(u32::MAX);
        let by_dispatch = self
            .max_compute_workgroups_per_dimension
            .saturating_mul(BASELINE_MIN_WORKGROUP_INVOCATIONS);
        by_storage.min(by_dispatch)
    }

    /// Synthetic probe representing a Linux discrete Vulkan RTX 5080 adapter.
    #[must_use]
    pub fn rtx_5080_linux() -> Self {
        Self {
            os: HostOs::Linux,
            backend: AdapterBackend::Vulkan,
            device_type: AdapterDeviceType::DiscreteGpu,
            adapter_name: "NVIDIA GeForce RTX 5080".to_string(),
            vendor_id: 0x10de,
            driver: "NVIDIA".to_string(),
            is_steam_deck: false,
            has_compute: true,
            has_timestamp_query: true,
            has_timestamp_inside_passes: true,
            has_subgroups: true,
            max_storage_buffers_per_shader_stage: 16,
            max_compute_invocations_per_workgroup: 1024,
            max_compute_workgroups_per_dimension: 65_535,
            max_storage_buffer_binding_size: 256 * 1024 * 1024,
            max_buffer_size: 1024 * 1024 * 1024,
        }
    }

    /// Synthetic probe representing a Windows discrete Vulkan/DX12 GPU.
    #[must_use]
    pub fn windows_discrete() -> Self {
        Self {
            os: HostOs::Windows,
            backend: AdapterBackend::Dx12,
            device_type: AdapterDeviceType::DiscreteGpu,
            adapter_name: "NVIDIA GeForce RTX 3080".to_string(),
            vendor_id: 0x10de,
            driver: "NVIDIA".to_string(),
            is_steam_deck: false,
            has_compute: true,
            has_timestamp_query: true,
            has_timestamp_inside_passes: true,
            has_subgroups: true,
            max_storage_buffers_per_shader_stage: 16,
            max_compute_invocations_per_workgroup: 1024,
            max_compute_workgroups_per_dimension: 65_535,
            max_storage_buffer_binding_size: 128 * 1024 * 1024,
            max_buffer_size: 1024 * 1024 * 1024,
        }
    }

    /// Synthetic probe representing a Steam Deck handheld GPU.
    #[must_use]
    pub fn steam_deck() -> Self {
        Self {
            os: HostOs::Linux,
            backend: AdapterBackend::Vulkan,
            device_type: AdapterDeviceType::IntegratedGpu,
            adapter_name: "AMD Custom GPU 0405 (RADV VANGOGH)".to_string(),
            vendor_id: 0x1002,
            driver: "radv".to_string(),
            is_steam_deck: true,
            has_compute: true,
            has_timestamp_query: true,
            has_timestamp_inside_passes: true,
            has_subgroups: true,
            max_storage_buffers_per_shader_stage: 16,
            max_compute_invocations_per_workgroup: 1024,
            max_compute_workgroups_per_dimension: 65_535,
            max_storage_buffer_binding_size: 128 * 1024 * 1024,
            max_buffer_size: 512 * 1024 * 1024,
        }
    }

    /// Synthetic probe representing an Apple Silicon macOS Metal adapter.
    #[must_use]
    pub fn macos_metal() -> Self {
        Self {
            os: HostOs::MacOs,
            backend: AdapterBackend::Metal,
            device_type: AdapterDeviceType::IntegratedGpu,
            adapter_name: "Apple M5".to_string(),
            vendor_id: 0x106b,
            driver: "Metal".to_string(),
            is_steam_deck: false,
            has_compute: true,
            has_timestamp_query: false,
            has_timestamp_inside_passes: false,
            has_subgroups: false,
            max_storage_buffers_per_shader_stage: 8,
            max_compute_invocations_per_workgroup: 256,
            max_compute_workgroups_per_dimension: 65_535,
            max_storage_buffer_binding_size: 128 * 1024 * 1024,
            max_buffer_size: 256 * 1024 * 1024,
        }
    }

    /// Synthetic probe representing an iOS Metal adapter.
    #[must_use]
    pub fn ios_metal() -> Self {
        Self {
            os: HostOs::Ios,
            backend: AdapterBackend::Metal,
            device_type: AdapterDeviceType::IntegratedGpu,
            adapter_name: "Apple A19 Pro GPU".to_string(),
            vendor_id: 0x106b,
            driver: "Metal".to_string(),
            is_steam_deck: false,
            has_compute: true,
            has_timestamp_query: false,
            has_timestamp_inside_passes: false,
            has_subgroups: false,
            max_storage_buffers_per_shader_stage: 8,
            max_compute_invocations_per_workgroup: 256,
            max_compute_workgroups_per_dimension: 65_535,
            max_storage_buffer_binding_size: 128 * 1024 * 1024,
            max_buffer_size: 256 * 1024 * 1024,
        }
    }

    /// Synthetic probe representing an Android Mali / Immortalis Vulkan adapter.
    #[must_use]
    pub fn android_mali() -> Self {
        Self {
            os: HostOs::Android,
            backend: AdapterBackend::Vulkan,
            device_type: AdapterDeviceType::IntegratedGpu,
            adapter_name: "Mali-G715".to_string(),
            vendor_id: 0x13b5,
            driver: "ARM".to_string(),
            is_steam_deck: false,
            has_compute: true,
            has_timestamp_query: true,
            has_timestamp_inside_passes: true,
            has_subgroups: false,
            max_storage_buffers_per_shader_stage: 8,
            max_compute_invocations_per_workgroup: 256,
            max_compute_workgroups_per_dimension: 65_535,
            max_storage_buffer_binding_size: 128 * 1024 * 1024,
            max_buffer_size: 256 * 1024 * 1024,
        }
    }

    /// Synthetic probe representing an Android Qualcomm Adreno Vulkan adapter.
    #[must_use]
    pub fn android_adreno() -> Self {
        Self {
            os: HostOs::Android,
            backend: AdapterBackend::Vulkan,
            device_type: AdapterDeviceType::IntegratedGpu,
            adapter_name: "Adreno (TM) 643".to_string(),
            vendor_id: 0x5143,
            driver: "Qualcomm".to_string(),
            is_steam_deck: false,
            has_compute: true,
            has_timestamp_query: true,
            has_timestamp_inside_passes: true,
            has_subgroups: false,
            max_storage_buffers_per_shader_stage: 8,
            max_compute_invocations_per_workgroup: 256,
            max_compute_workgroups_per_dimension: 65_535,
            max_storage_buffer_binding_size: 128 * 1024 * 1024,
            max_buffer_size: 256 * 1024 * 1024,
        }
    }

    /// Synthetic probe representing Mesa lavapipe / llvmpipe software Vulkan.
    #[must_use]
    pub fn lavapipe() -> Self {
        Self {
            os: HostOs::Linux,
            backend: AdapterBackend::Vulkan,
            device_type: AdapterDeviceType::Cpu,
            adapter_name: "llvmpipe (LLVM 23.1.5, 256 bits)".to_string(),
            vendor_id: 0x10005,
            driver: "llvmpipe".to_string(),
            is_steam_deck: false,
            has_compute: true,
            has_timestamp_query: true,
            has_timestamp_inside_passes: true,
            has_subgroups: false,
            max_storage_buffers_per_shader_stage: 16,
            max_compute_invocations_per_workgroup: 1024,
            max_compute_workgroups_per_dimension: 65_535,
            max_storage_buffer_binding_size: 128 * 1024 * 1024,
            max_buffer_size: 256 * 1024 * 1024,
        }
    }

    /// Synthetic probe representing a device with no baseline compute support.
    #[must_use]
    pub fn no_compute() -> Self {
        Self {
            os: HostOs::Linux,
            backend: AdapterBackend::Gl,
            device_type: AdapterDeviceType::IntegratedGpu,
            adapter_name: "Legacy GLES2".to_string(),
            vendor_id: 0,
            driver: "gles".to_string(),
            is_steam_deck: false,
            has_compute: false,
            has_timestamp_query: false,
            has_timestamp_inside_passes: false,
            has_subgroups: false,
            max_storage_buffers_per_shader_stage: 0,
            max_compute_invocations_per_workgroup: 0,
            max_compute_workgroups_per_dimension: 0,
            max_storage_buffer_binding_size: 0,
            max_buffer_size: 0,
        }
    }
}

/// Classify a probed adapter into one of the distinct platform picker rows.
#[must_use]
pub fn classify_platform(probe: &AdapterProbe) -> GpuPhysicsPlatform {
    let name_lower = probe.adapter_name.to_ascii_lowercase();
    let driver_lower = probe.driver.to_ascii_lowercase();
    if probe.device_type == AdapterDeviceType::Cpu
        || name_lower.contains("llvmpipe")
        || name_lower.contains("lavapipe")
        || name_lower.contains("swiftshader")
        || driver_lower.contains("llvmpipe")
    {
        return GpuPhysicsPlatform::Lavapipe;
    }

    match probe.os {
        HostOs::MacOs => {
            if probe.backend == AdapterBackend::Metal {
                GpuPhysicsPlatform::MacOsMetal
            } else {
                GpuPhysicsPlatform::Unknown
            }
        }
        HostOs::Ios => {
            if probe.backend == AdapterBackend::Metal {
                GpuPhysicsPlatform::IosMetal
            } else {
                GpuPhysicsPlatform::Unknown
            }
        }
        HostOs::Android => {
            if name_lower.contains("adreno")
                || driver_lower.contains("qualcomm")
                || driver_lower.contains("turnip")
                || probe.vendor_id == 0x5143
            {
                GpuPhysicsPlatform::AndroidAdreno
            } else if name_lower.contains("mali")
                || name_lower.contains("immortalis")
                || driver_lower.contains("arm")
                || driver_lower.contains("panfrost")
                || driver_lower.contains("panvk")
                || probe.vendor_id == 0x13b5
            {
                GpuPhysicsPlatform::AndroidMali
            } else {
                GpuPhysicsPlatform::Unknown
            }
        }
        HostOs::Linux => {
            if probe.is_steam_deck
                || name_lower.contains("vangogh")
                || name_lower.contains("van gogh")
                || name_lower.contains("sephiroth")
                || name_lower.contains("amd custom gpu 0405")
            {
                GpuPhysicsPlatform::SteamDeck
            } else if probe.device_type == AdapterDeviceType::DiscreteGpu {
                GpuPhysicsPlatform::LinuxDiscrete
            } else {
                GpuPhysicsPlatform::Unknown
            }
        }
        HostOs::Windows => {
            if probe.device_type == AdapterDeviceType::DiscreteGpu {
                GpuPhysicsPlatform::WindowsDiscrete
            } else {
                GpuPhysicsPlatform::Unknown
            }
        }
        HostOs::Other => GpuPhysicsPlatform::Unknown,
    }
}

/// One row of the compiled per-platform picker table (spec 146 § 7.1, § 9).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PlatformRow {
    /// Platform this row governs.
    pub platform: GpuPhysicsPlatform,
    /// Default mode when no measurement is recorded (`Cpu` until full-frame bars are verified).
    pub default_mode: GpuPhysicsMode,
    /// Default substeps per frame (`2` discrete, `1` mobile).
    pub substeps: u32,
    /// Maximum colored Gauss-Seidel dispatches (`32` discrete, `8` mobile).
    pub max_gs_colors: u32,
    /// Default body cap for this platform, which is also the body count of its speed bar.
    pub body_cap: u32,
    /// Smallest measured body count that lets `auto` select the GPU path. The handheld and phone
    /// rows require their whole bar; the other rows accept a lower count and lower the default cap.
    pub min_bodies: u32,
    /// Frame-time budget in milliseconds (`16.6` for 60 Hz, `33.3` for 30 Hz mobile, `0.0` for lavapipe).
    pub frame_budget_ms: f32,
    /// Recorded full-frame GPU time in milliseconds (`None` until measured).
    pub measured_frame_ms: Option<f32>,
    /// Body count at which [`Self::measured_frame_ms`] was recorded (`None` until measured).
    pub measured_body_count: Option<u32>,
    /// Whether this platform permits the optional subgroup permutation (always `false` on Mali,
    /// Adreno, Metal, iOS, and lavapipe).
    pub allow_subgroups: bool,
}

/// One full-frame GPU time recorded on one named adapter.
///
/// `phys_gpu_frame_bench` prints a line in this shape. One adapter may have several entries at
/// different body counts; the picker uses the largest count that holds the budget.
#[derive(Clone, Debug, PartialEq)]
pub struct DeviceMeasurement {
    /// Platform row that supplies the budget and the smallest accepted body count.
    pub platform: GpuPhysicsPlatform,
    /// Adapter name exactly as wgpu reports it. Matching ignores letter case and nothing else, so
    /// a laptop part never reads the entry of the desktop part.
    pub adapter: Cow<'static, str>,
    /// Driver name and version during the run (recorded for reference, not matched).
    pub driver: Cow<'static, str>,
    /// Bodies in the measured scene.
    pub body_count: u32,
    /// Median GPU time of one full frame in milliseconds.
    pub frame_ms: f32,
    /// Substeps per frame during the run.
    pub substeps: u32,
    /// `max_gs_colors` during the run.
    pub max_gs_colors: u32,
    /// Shader permutation that ran.
    pub pipeline: ShaderPipelineVariant,
    /// Source revision of the measured binary.
    pub revision: Cow<'static, str>,
}

/// Measurements compiled into the default table.
///
/// An entry belongs here once `phys_gpu_frame_bench` has timed the current solver on that adapter.
/// The list is empty while those runs are outstanding, so `auto` selects the CPU path everywhere.
/// `docs/perf-log.md` holds the times recorded on earlier solver revisions and the command per
/// device.
pub const MEASURED_DEVICES: &[DeviceMeasurement] = &[];

/// What the recorded times say about one adapter at the requested settings.
enum Evidence {
    /// No recorded time covers this adapter and these settings.
    Unmeasured,
    /// The largest recorded body count that holds the budget.
    Holds(u32),
    /// Times are recorded, but none holds the budget.
    Misses,
}

/// Compiled table of per-platform GPU physics defaults and recorded measurements.
#[derive(Clone, Debug, PartialEq)]
pub struct PlatformPickerTable {
    rows: [PlatformRow; 9],
    devices: Cow<'static, [DeviceMeasurement]>,
}

impl Default for PlatformPickerTable {
    fn default() -> Self {
        Self::default_table()
    }
}

impl PlatformPickerTable {
    /// Compiled platform table with the entries of [`MEASURED_DEVICES`]. Every adapter without an
    /// entry defaults to `cpu`.
    #[must_use]
    pub const fn default_table() -> Self {
        Self {
            rows: [
                PlatformRow {
                    platform: GpuPhysicsPlatform::LinuxDiscrete,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 2,
                    max_gs_colors: 32,
                    body_cap: 100_000,
                    min_bodies: 2_000,
                    frame_budget_ms: 16.6,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: true,
                },
                PlatformRow {
                    platform: GpuPhysicsPlatform::WindowsDiscrete,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 2,
                    max_gs_colors: 32,
                    body_cap: 100_000,
                    min_bodies: 2_000,
                    frame_budget_ms: 16.6,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: true,
                },
                PlatformRow {
                    platform: GpuPhysicsPlatform::SteamDeck,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 2,
                    max_gs_colors: 32,
                    body_cap: 8_000,
                    min_bodies: 8_000,
                    frame_budget_ms: 16.6,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: true,
                },
                PlatformRow {
                    platform: GpuPhysicsPlatform::MacOsMetal,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 2,
                    max_gs_colors: 32,
                    body_cap: 100_000,
                    min_bodies: 2_000,
                    frame_budget_ms: 16.6,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: false,
                },
                PlatformRow {
                    platform: GpuPhysicsPlatform::IosMetal,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 1,
                    max_gs_colors: 8,
                    body_cap: 2_000,
                    min_bodies: 2_000,
                    frame_budget_ms: 33.3,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: false,
                },
                PlatformRow {
                    platform: GpuPhysicsPlatform::AndroidMali,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 1,
                    max_gs_colors: 8,
                    body_cap: 2_000,
                    min_bodies: 2_000,
                    frame_budget_ms: 33.3,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: false,
                },
                PlatformRow {
                    platform: GpuPhysicsPlatform::AndroidAdreno,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 1,
                    max_gs_colors: 8,
                    body_cap: 2_000,
                    min_bodies: 2_000,
                    frame_budget_ms: 33.3,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: false,
                },
                PlatformRow {
                    platform: GpuPhysicsPlatform::Lavapipe,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 1,
                    max_gs_colors: 8,
                    body_cap: 100_000,
                    min_bodies: 2_000,
                    frame_budget_ms: 0.0,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: false,
                },
                PlatformRow {
                    platform: GpuPhysicsPlatform::Unknown,
                    default_mode: GpuPhysicsMode::Cpu,
                    substeps: 1,
                    max_gs_colors: 8,
                    body_cap: 2_000,
                    min_bodies: 2_000,
                    frame_budget_ms: 16.6,
                    measured_frame_ms: None,
                    measured_body_count: None,
                    allow_subgroups: false,
                },
            ],
            devices: Cow::Borrowed(MEASURED_DEVICES),
        }
    }

    const fn index_of(platform: GpuPhysicsPlatform) -> usize {
        match platform {
            GpuPhysicsPlatform::LinuxDiscrete => 0,
            GpuPhysicsPlatform::WindowsDiscrete => 1,
            GpuPhysicsPlatform::SteamDeck => 2,
            GpuPhysicsPlatform::MacOsMetal => 3,
            GpuPhysicsPlatform::IosMetal => 4,
            GpuPhysicsPlatform::AndroidMali => 5,
            GpuPhysicsPlatform::AndroidAdreno => 6,
            GpuPhysicsPlatform::Lavapipe => 7,
            GpuPhysicsPlatform::Unknown => 8,
        }
    }

    /// Returns the row for `platform`.
    #[must_use]
    pub const fn row(&self, platform: GpuPhysicsPlatform) -> PlatformRow {
        self.rows[Self::index_of(platform)]
    }

    /// Returns every row in table order.
    #[must_use]
    pub const fn rows(&self) -> &[PlatformRow; 9] {
        &self.rows
    }

    /// Returns every per-adapter measurement in the table.
    #[must_use]
    pub fn devices(&self) -> &[DeviceMeasurement] {
        &self.devices
    }

    /// Adds a measurement for one named adapter. It takes precedence over a platform-wide time from
    /// [`Self::set_measurement`] on that adapter and is never read by any other adapter.
    pub fn record_device(&mut self, measurement: DeviceMeasurement) {
        self.devices.to_mut().push(measurement);
    }

    /// Reads the recorded times for `probe` at `substeps` and `max_gs_colors`.
    fn evidence(
        &self,
        platform: GpuPhysicsPlatform,
        probe: &AdapterProbe,
        substeps: u32,
        max_gs_colors: u32,
        budget_ms: f32,
    ) -> Evidence {
        let holds = |ms: f32| ms.is_finite() && ms > 0.0 && budget_ms.is_finite() && ms <= budget_ms;
        let mut named = false;
        let mut covered = false;
        let mut best: Option<u32> = None;
        for m in self.devices.iter() {
            if m.platform != platform || !m.adapter.eq_ignore_ascii_case(&probe.adapter_name) {
                continue;
            }
            named = true;
            // A time taken with fewer substeps or colors says nothing about a dearer frame.
            if substeps > m.substeps || max_gs_colors > m.max_gs_colors {
                continue;
            }
            covered = true;
            if holds(m.frame_ms) {
                best = best.max(Some(m.body_count));
            }
        }
        if named {
            return match best {
                Some(bodies) => Evidence::Holds(bodies),
                None if covered => Evidence::Misses,
                None => Evidence::Unmeasured,
            };
        }
        let row = self.row(platform);
        match (row.measured_frame_ms, row.measured_body_count) {
            (Some(ms), Some(bodies)) if holds(ms) => Evidence::Holds(bodies),
            (Some(_), _) => Evidence::Misses,
            (None, _) => Evidence::Unmeasured,
        }
    }

    /// Records a measured full-frame time for `platform` alone (never copies between platforms).
    pub fn set_measurement(&mut self, platform: GpuPhysicsPlatform, body_count: u32, frame_ms: f32) {
        let row = &mut self.rows[Self::index_of(platform)];
        row.measured_body_count = Some(body_count);
        row.measured_frame_ms = Some(frame_ms);
    }

    /// Clears every recorded measurement for `platform`, including its per-adapter entries, and
    /// reverts it to its unmeasured default.
    pub fn clear_measurement(&mut self, platform: GpuPhysicsPlatform) {
        if self.devices.iter().any(|m| m.platform == platform) {
            self.devices.to_mut().retain(|m| m.platform != platform);
        }
        let row = &mut self.rows[Self::index_of(platform)];
        row.measured_body_count = None;
        row.measured_frame_ms = None;
    }

    /// Overrides the unmeasured default mode for `platform` (`Lavapipe` and `Unknown` remain `Cpu`
    /// under `auto`).
    pub fn set_default_mode(&mut self, platform: GpuPhysicsPlatform, mode: GpuPhysicsMode) {
        let row = &mut self.rows[Self::index_of(platform)];
        row.default_mode = mode;
    }
}

/// User or game configuration overrides for the tier-1 GPU physics picker.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct GpuPhysicsConfig {
    /// Mode selection (`auto`, `gpu`, or `cpu`).
    pub mode: RequestedMode,
    /// Optional explicit body-count cap override. Under `auto` on the GPU path it can lower the
    /// measured count but not raise it; a forced `gpu` mode accepts a higher value.
    pub body_cap_override: Option<u32>,
    /// Optional explicit substep count override.
    pub substeps_override: Option<u32>,
    /// Optional explicit `max_gs_colors` override.
    pub max_gs_colors_override: Option<u32>,
    /// Disables the optional subgroup fast path even on discrete adapters that advertise it.
    pub disable_subgroups: bool,
    /// Optional frame-time budget override in milliseconds.
    pub frame_budget_ms_override: Option<f32>,
    /// Whether an optional subgroup shader permutation is compiled in this build (`false` for
    /// baseline-only tier-1 shaders).
    pub subgroup_shader_compiled: bool,
}

impl Default for GpuPhysicsConfig {
    fn default() -> Self {
        Self {
            mode: RequestedMode::Auto,
            body_cap_override: None,
            substeps_override: None,
            max_gs_colors_override: None,
            disable_subgroups: false,
            frame_budget_ms_override: None,
            subgroup_shader_compiled: false,
        }
    }
}

/// Complete picker evaluation outcome for one world and device.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PickerDecision {
    /// Classified platform row.
    pub platform: GpuPhysicsPlatform,
    /// Selected execution mode (`gpu`, `cpu`, or `off`).
    pub mode: GpuPhysicsMode,
    /// Stable reason string (`lockstep_refused`, `compute_unavailable`, `over_budget`,
    /// `platform_default`, or `forced`).
    pub reason: &'static str,
    /// Effective `PickerConfig` after row defaults, config overrides, and device storage clamp.
    pub picker_config: PickerConfig,
    /// Pipeline permutation bound by the device.
    pub pipeline_variant: ShaderPipelineVariant,
    /// Whether the adapter + platform + config allow an optional subgroup permutation when one is
    /// compiled.
    pub subgroup_fast_path_eligible: bool,
}

/// Evaluates the per-platform picker given world authority, optional device probe, compiled
/// platform table, and user configuration overrides.
///
/// # Errors
///
/// Returns [`GpuPhysicsError::LockstepRefused`] when forcing `gpu` on a lockstep world, or
/// [`GpuPhysicsError::ComputeUnavailable`] when forcing `gpu` without a baseline compute device.
pub fn evaluate_picker(
    authority: WorldAuthority,
    probe: Option<&AdapterProbe>,
    table: &PlatformPickerTable,
    config: &GpuPhysicsConfig,
) -> Result<PickerDecision, GpuPhysicsError> {
    let platform = probe.map_or(GpuPhysicsPlatform::Unknown, classify_platform);
    let row = table.row(platform);

    if authority.is_lockstep() {
        if config.mode == RequestedMode::Gpu {
            return Err(GpuPhysicsError::LockstepRefused);
        }
        return Ok(PickerDecision {
            platform,
            mode: GpuPhysicsMode::Off,
            reason: REASON_LOCKSTEP_REFUSED,
            picker_config: PickerConfig {
                substeps: row.substeps,
                max_gs_colors: row.max_gs_colors,
                body_cap: 0,
            },
            pipeline_variant: ShaderPipelineVariant::Baseline,
            subgroup_fast_path_eligible: false,
        });
    }

    let storage_cap = probe.map_or(0, AdapterProbe::max_bodies_by_storage);
    let compute_ok = probe.is_some_and(|p| p.supports_baseline_compute() && storage_cap > 0);

    let raw_cap = config.body_cap_override.unwrap_or(row.body_cap);
    let mut body_cap = if compute_ok {
        raw_cap.min(storage_cap)
    } else {
        raw_cap
    };
    let substeps = config.substeps_override.unwrap_or(row.substeps).max(1);
    let max_gs_colors = config.max_gs_colors_override.unwrap_or(row.max_gs_colors).max(1);

    let subgroup_fast_path_eligible = compute_ok
        && probe.is_some_and(|p| p.has_subgroups)
        && row.allow_subgroups
        && !config.disable_subgroups
        && platform != GpuPhysicsPlatform::Lavapipe;
    let pipeline_variant = if subgroup_fast_path_eligible && config.subgroup_shader_compiled {
        ShaderPipelineVariant::Subgroup
    } else {
        ShaderPipelineVariant::Baseline
    };

    let (mode, reason) = match config.mode {
        RequestedMode::Cpu => (GpuPhysicsMode::Cpu, REASON_FORCED),
        RequestedMode::Gpu => {
            if !compute_ok {
                return Err(GpuPhysicsError::ComputeUnavailable);
            }
            (GpuPhysicsMode::Gpu, REASON_FORCED)
        }
        RequestedMode::Auto => match probe {
            Some(probe) if compute_ok => {
                let budget_ms = config.frame_budget_ms_override.unwrap_or(row.frame_budget_ms);
                let evidence = match platform {
                    // A software rasterizer and an unclassified adapter never read a recorded time.
                    GpuPhysicsPlatform::Lavapipe | GpuPhysicsPlatform::Unknown => Evidence::Unmeasured,
                    _ => match table.evidence(platform, probe, substeps, max_gs_colors, budget_ms) {
                        Evidence::Unmeasured if row.default_mode == GpuPhysicsMode::Gpu => {
                            Evidence::Holds(row.body_cap)
                        }
                        evidence => evidence,
                    },
                };
                match evidence {
                    Evidence::Unmeasured => (GpuPhysicsMode::Cpu, REASON_PLATFORM_DEFAULT),
                    Evidence::Misses => (GpuPhysicsMode::Cpu, REASON_OVER_BUDGET),
                    Evidence::Holds(bodies) => {
                        let usable = bodies.min(probe.max_bodies_for_full_frame());
                        if usable >= row.min_bodies {
                            body_cap = raw_cap.min(usable);
                            (GpuPhysicsMode::Gpu, REASON_PLATFORM_DEFAULT)
                        } else {
                            (GpuPhysicsMode::Cpu, REASON_OVER_BUDGET)
                        }
                    }
                }
            }
            _ => (GpuPhysicsMode::Cpu, REASON_COMPUTE_UNAVAILABLE),
        },
    };

    Ok(PickerDecision {
        platform,
        mode,
        reason,
        picker_config: PickerConfig {
            substeps,
            max_gs_colors,
            body_cap,
        },
        pipeline_variant,
        subgroup_fast_path_eligible,
    })
}
