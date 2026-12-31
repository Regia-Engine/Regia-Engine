// SPDX-License-Identifier: MPL-2.0
//! The device limits the web visibility path needs (spec 147 § 5.2), the gate over them, and the
//! device request at those limits.
//!
//! The numbers are the WebGPU core minimums (W3C WebGPU, "Limits"), so any browser with WebGPU
//! grants them; the product viewer's own device asks for WebGL2's limits (no storage buffer, no
//! compute) and never passes this gate.

use super::super::webvg_stream::WEBVG_CODE_LIMITS;

/// Storage buffers per shader stage. The software raster's compute stage binds 7
/// (`vis_software.wgsl`), the hardware raster's vertex stage 4 (`vis_raster.wgsl`).
pub const WEBVG_STORAGE_BUFFERS: u32 = 8;
/// Bytes of one storage-buffer binding (128 MiB).
pub const WEBVG_STORAGE_BINDING_BYTES: u64 = 134_217_728;
/// Bytes of one buffer (256 MiB).
pub const WEBVG_BUFFER_BYTES: u64 = 268_435_456;
/// Bytes of workgroup storage in a compute stage.
pub const WEBVG_WORKGROUP_STORAGE_BYTES: u32 = 16_384;
/// Invocations in one compute workgroup.
pub const WEBVG_WORKGROUP_INVOCATIONS: u32 = 256;

/// One requirement of the web visibility path.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WebvgLimit {
    /// Compute shaders with indirect dispatch (absent on WebGL2).
    Compute,
    /// [`WEBVG_STORAGE_BUFFERS`].
    StorageBuffers,
    /// [`WEBVG_STORAGE_BINDING_BYTES`].
    StorageBindingBytes,
    /// [`WEBVG_BUFFER_BYTES`].
    BufferBytes,
    /// [`WEBVG_WORKGROUP_STORAGE_BYTES`].
    WorkgroupStorageBytes,
    /// [`WEBVG_WORKGROUP_INVOCATIONS`].
    WorkgroupInvocations,
}

impl WebvgLimit {
    /// The stable name (lowercase, digits, underscore).
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Compute => "compute",
            Self::StorageBuffers => "storage_buffers_per_stage",
            Self::StorageBindingBytes => "storage_buffer_binding_bytes",
            Self::BufferBytes => "buffer_bytes",
            Self::WorkgroupStorageBytes => "compute_workgroup_storage_bytes",
            Self::WorkgroupInvocations => "compute_invocations_per_workgroup",
        }
    }
}

/// A requirement the device does not meet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WebvgLimitShortfall {
    /// Which requirement.
    pub limit: WebvgLimit,
    /// What the path needs (1 for [`WebvgLimit::Compute`]).
    pub required: u64,
    /// What the device has (0 for a missing [`WebvgLimit::Compute`]).
    pub found: u64,
}

/// The gate's answer for one device or adapter.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebvgLimitsReport {
    /// Every unmet requirement, in [`WebvgLimit`] order. Empty when the path can run.
    pub shortfalls: Vec<WebvgLimitShortfall>,
}

impl WebvgLimitsReport {
    /// Whether every requirement is met.
    #[must_use]
    pub fn limits_ok(&self) -> bool {
        self.shortfalls.is_empty()
    }

    /// `webvg_limits` when a requirement is unmet.
    #[must_use]
    pub fn code(&self) -> Option<&'static str> {
        (!self.limits_ok()).then_some(WEBVG_CODE_LIMITS)
    }

    /// One line for a log: `storage_buffers_per_stage 0 < 8, compute 0 < 1`. Empty when the gate
    /// passes.
    #[must_use]
    pub fn describe(&self) -> String {
        let parts: Vec<String> = self
            .shortfalls
            .iter()
            .map(|s| format!("{} {} < {}", s.limit.name(), s.found, s.required))
            .collect();
        parts.join(", ")
    }
}

/// Whether `limits` allow a compute dispatch at all. WebGL2's limits have zero workgroups.
#[must_use]
pub fn limits_have_compute(limits: &wgpu::Limits) -> bool {
    limits.max_compute_workgroups_per_dimension > 0 && limits.max_compute_invocations_per_workgroup > 0
}

/// Checks `limits` against spec 147 § 5.2. `compute` says whether the backend has compute shaders
/// and indirect execution.
#[must_use]
pub fn check_webvg_limits(limits: &wgpu::Limits, compute: bool) -> WebvgLimitsReport {
    let mut shortfalls = Vec::new();
    let mut need = |limit: WebvgLimit, required: u64, found: u64| {
        if found < required {
            shortfalls.push(WebvgLimitShortfall {
                limit,
                required,
                found,
            });
        }
    };
    need(
        WebvgLimit::Compute,
        1,
        u64::from(compute && limits_have_compute(limits)),
    );
    need(
        WebvgLimit::StorageBuffers,
        u64::from(WEBVG_STORAGE_BUFFERS),
        u64::from(limits.max_storage_buffers_per_shader_stage),
    );
    need(
        WebvgLimit::StorageBindingBytes,
        WEBVG_STORAGE_BINDING_BYTES,
        limits.max_storage_buffer_binding_size,
    );
    need(
        WebvgLimit::BufferBytes,
        WEBVG_BUFFER_BYTES,
        limits.max_buffer_size,
    );
    need(
        WebvgLimit::WorkgroupStorageBytes,
        u64::from(WEBVG_WORKGROUP_STORAGE_BYTES),
        u64::from(limits.max_compute_workgroup_storage_size),
    );
    need(
        WebvgLimit::WorkgroupInvocations,
        u64::from(WEBVG_WORKGROUP_INVOCATIONS),
        u64::from(limits.max_compute_invocations_per_workgroup),
    );
    WebvgLimitsReport { shortfalls }
}

/// The gate for an adapter, before a device is requested from it: its limits, and compute with
/// indirect execution and vertex-stage storage in its downlevel flags.
#[must_use]
pub fn check_webvg_adapter(adapter: &wgpu::Adapter) -> WebvgLimitsReport {
    let needed = wgpu::DownlevelFlags::COMPUTE_SHADERS
        | wgpu::DownlevelFlags::INDIRECT_EXECUTION
        | wgpu::DownlevelFlags::VERTEX_STORAGE;
    let compute = adapter.get_downlevel_capabilities().flags.contains(needed);
    check_webvg_limits(&adapter.limits(), compute)
}

/// The gate for a device that already exists: the limits it was created with. A device created
/// with WebGL2's limits fails here on every backend.
#[must_use]
pub fn check_webvg_device(device: &wgpu::Device) -> WebvgLimitsReport {
    let limits = device.limits();
    check_webvg_limits(&limits, limits_have_compute(&limits))
}

/// The limits the web visibility device asks for: the WebGPU core defaults with the adapter's
/// texture sizes. No more than core, so a pass that needs a ninth storage buffer fails in a
/// native test as it would in a browser.
#[must_use]
pub fn webvg_required_limits(adapter_limits: wgpu::Limits) -> wgpu::Limits {
    wgpu::Limits::defaults().using_resolution(adapter_limits)
}

/// The descriptor of the web visibility device: [`webvg_required_limits`] and no optional feature
/// (no timestamp query, no `shader-f16`, no subgroups, no 64-bit atomics).
#[must_use]
pub fn webvg_device_descriptor(adapter: &wgpu::Adapter) -> wgpu::DeviceDescriptor<'static> {
    wgpu::DeviceDescriptor {
        label: Some("regia webvg"),
        required_features: wgpu::Features::empty(),
        required_limits: webvg_required_limits(adapter.limits()),
        experimental_features: wgpu::ExperimentalFeatures::disabled(),
        memory_hints: wgpu::MemoryHints::MemoryUsage,
        trace: wgpu::Trace::Off,
    }
}

/// Requests the web visibility device on `adapter`. Call it only after [`check_webvg_adapter`]
/// passed: a browser adapter serves one device request, so a refusal here costs the adapter.
///
/// # Errors
///
/// wgpu's refusal (a limit the adapter withdrew, a lost adapter).
pub async fn request_webvg_device(
    adapter: &wgpu::Adapter,
) -> Result<(wgpu::Device, wgpu::Queue), wgpu::RequestDeviceError> {
    let descriptor = webvg_device_descriptor(adapter);
    crate::device::request_device_async(adapter, &descriptor).await
}
