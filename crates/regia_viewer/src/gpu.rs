// SPDX-License-Identifier: MPL-2.0
//! Device set-up shared by the hosts: the limits that hold everywhere the viewer runs, and the MSAA
//! choice.

use crate::ViewerError;

/// The limits a viewer device asks for: WebGL2's, with the adapter's texture size. Requesting them on
/// every backend means a storage buffer, a compute pass or an extra binding fails in native tests, not
/// only on a phone browser.
#[must_use]
pub fn viewer_limits(adapter: &wgpu::Adapter) -> wgpu::Limits {
    wgpu::Limits::downlevel_webgl2_defaults().using_resolution(adapter.limits())
}

/// Requests a device with [`viewer_limits`] and no optional features.
///
/// # Errors
/// [`ViewerError::Device`] when the adapter refuses.
pub async fn request_viewer_device(
    adapter: &wgpu::Adapter,
) -> Result<(wgpu::Device, wgpu::Queue), ViewerError> {
    request_device_with(adapter, wgpu::Features::empty()).await
}

/// [`request_viewer_device`], plus `PIPELINE_CACHE` where the adapter has it, for a host that keeps compiled
/// pipelines between runs (`ViewerConfig::pipeline_cache`).
///
/// # Errors
/// [`ViewerError::Device`] when the adapter refuses.
pub async fn request_viewer_device_with_cache(
    adapter: &wgpu::Adapter,
) -> Result<(wgpu::Device, wgpu::Queue), ViewerError> {
    request_device_with(adapter, adapter.features() & wgpu::Features::PIPELINE_CACHE).await
}

async fn request_device_with(
    adapter: &wgpu::Adapter,
    features: wgpu::Features,
) -> Result<(wgpu::Device, wgpu::Queue), ViewerError> {
    #[cfg(not(target_arch = "wasm32"))]
    check_required_adapter(adapter);
    adapter
        .request_device(&wgpu::DeviceDescriptor {
            label: Some("regia viewer"),
            required_features: features,
            required_limits: viewer_limits(adapter),
            experimental_features: wgpu::ExperimentalFeatures::disabled(),
            memory_hints: wgpu::MemoryHints::MemoryUsage,
            trace: wgpu::Trace::Off,
        })
        .await
        .map_err(|e| ViewerError::Device(e.to_string()))
}

/// 4 when the adapter can multisample this format and depth at 4x, else 1.
#[must_use]
pub fn sample_count_for(adapter: &wgpu::Adapter, format: wgpu::TextureFormat) -> u32 {
    let color = adapter.get_texture_format_features(format).flags;
    if color.sample_count_supported(4) && color.contains(wgpu::TextureFormatFeatureFlags::MULTISAMPLE_RESOLVE)
    {
        4
    } else {
        1
    }
}

/// The surface format to render to from a surface's list: an sRGB one when there is one, because the
/// hardware then encodes after the MSAA resolve; otherwise the first, and the shader encodes.
#[must_use]
pub fn preferred_surface_format(formats: &[wgpu::TextureFormat]) -> Option<wgpu::TextureFormat> {
    formats
        .iter()
        .find(|f| f.is_srgb())
        .or_else(|| formats.first())
        .copied()
}

/// Drives a future to completion on the calling thread. Native only: wgpu's device requests and a mapped
/// buffer after a blocking poll resolve without a reactor.
#[cfg(not(target_arch = "wasm32"))]
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let mut context = std::task::Context::from_waker(std::task::Waker::noop());
    loop {
        if let std::task::Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        std::thread::yield_now();
    }
}

/// A headless device for tests, stills and the bench, on the native backends (or `WGPU_BACKEND`): the
/// lavapipe driver on the build machines. GL is left out: it is the browser's path here, and a headless GL context
/// fails where Vulkan works.
///
/// A cargo test process (`cfg(test)`, a binary under a `deps` directory, or a cargo hash suffix)
/// reuses one device for the process. A failed open is not cached. Any other process opens a new
/// device on every call (ADR-8618).
///
/// # Errors
/// [`ViewerError::NoAdapter`] when the machine has no adapter, [`ViewerError::Device`] when one refuses.
#[cfg(not(target_arch = "wasm32"))]
pub fn headless_device() -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue), ViewerError> {
    if cfg!(test) || process_is_cargo_test_binary() {
        shared_test_headless()
    } else {
        open_headless_device()
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequireAdapterMode {
    Off,
    Any,
    Hardware,
}

#[cfg(not(target_arch = "wasm32"))]
fn parse_require_adapter(
    regia: Option<&std::ffi::OsStr>,
    viewer: Option<&std::ffi::OsStr>,
) -> RequireAdapterMode {
    if let Some(value) = regia
        && !value.is_empty()
        && value != "0"
    {
        if value
            .to_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("any") || s.eq_ignore_ascii_case("software"))
        {
            return RequireAdapterMode::Any;
        }
        return RequireAdapterMode::Hardware;
    }
    if viewer.is_some_and(|v| !v.is_empty() && v != "0") {
        return RequireAdapterMode::Any;
    }
    RequireAdapterMode::Off
}

#[cfg(not(target_arch = "wasm32"))]
fn require_adapter_mode() -> RequireAdapterMode {
    let regia =
        std::env::var_os("REGIA_REQUIRE_ADAPTER").or_else(|| std::env::var_os("FERRITE_REQUIRE_ADAPTER")); // rename-keep: legacy env var
    let viewer = std::env::var_os("REGIA_VIEWER_REQUIRE_ADAPTER");
    parse_require_adapter(regia.as_deref(), viewer.as_deref())
}

#[cfg(not(target_arch = "wasm32"))]
fn gpu_name_requests_software(name: Option<&str>) -> bool {
    let Some(name) = name else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    ["llvmpipe", "lavapipe", "swiftshader", "software", "basic render"]
        .iter()
        .any(|needle| lower.contains(needle))
}

#[cfg(not(target_arch = "wasm32"))]
fn check_required_adapter_with(
    mode: RequireAdapterMode,
    requested_name: Option<&str>,
    info: &wgpu::AdapterInfo,
) {
    if mode == RequireAdapterMode::Hardware
        && info.device_type == wgpu::DeviceType::Cpu
        && !gpu_name_requests_software(requested_name)
    {
        panic!(
            "REGIA_REQUIRE_ADAPTER is set (this run expects a hardware GPU) but regia_viewer \
             adapter selection fell back to CPU/software adapter `{}` ({:?}, driver {} {}). \
             Set REGIA_REQUIRE_ADAPTER=any to allow software adapters such as lavapipe.",
            info.name, info.backend, info.driver, info.driver_info
        );
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn check_required_adapter(adapter: &wgpu::Adapter) {
    let requested_name = std::env::var("REGIA_GPU_NAME")
        .or_else(|_| std::env::var("FERRITE_GPU_NAME")) // rename-keep: legacy env var
        .ok();
    check_required_adapter_with(
        require_adapter_mode(),
        requested_name.as_deref(),
        &adapter.get_info(),
    );
}

#[cfg(not(target_arch = "wasm32"))]
fn open_headless_device() -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue), ViewerError> {
    let mut descriptor = wgpu::InstanceDescriptor::new_without_display_handle();
    descriptor.backends = wgpu::Backends::from_env()
        .unwrap_or(wgpu::Backends::VULKAN | wgpu::Backends::METAL | wgpu::Backends::DX12);
    let instance = wgpu::Instance::new(descriptor);
    let adapter = block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::LowPower,
        force_fallback_adapter: false,
        compatible_surface: None,
        apply_limit_buckets: false,
    }))
    .map_err(|e| {
        if require_adapter_mode() != RequireAdapterMode::Off {
            panic!(
                "REGIA_REQUIRE_ADAPTER is set (this run expects a GPU) and regia_viewer could \
                 not open an adapter: {e}"
            );
        }
        ViewerError::NoAdapter(e.to_string())
    })?;
    check_required_adapter(&adapter);
    let (device, queue) = block_on(request_viewer_device(&adapter))?;
    Ok((adapter, device, queue))
}

#[cfg(not(target_arch = "wasm32"))]
fn shared_test_headless() -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue), ViewerError> {
    static SHARED: std::sync::Mutex<Option<(wgpu::Adapter, wgpu::Device, wgpu::Queue)>> =
        std::sync::Mutex::new(None);
    let mut slot = SHARED.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(cached) = slot.as_ref().cloned() {
        return Ok(cached);
    }
    let created = open_headless_device()?;
    *slot = Some(created.clone());
    Ok(created)
}

/// `current_exe` failing is a shipped process: a fresh device, never a shared one.
#[cfg(not(target_arch = "wasm32"))]
fn process_is_cargo_test_binary() -> bool {
    let Ok(path) = std::env::current_exe() else {
        return false;
    };
    if path.components().any(|component| component.as_os_str() == "deps") {
        return true;
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(stem_is_cargo_test_hash)
}

#[cfg(any(test, not(target_arch = "wasm32")))]
fn stem_is_cargo_test_hash(stem: &str) -> bool {
    let Some((name, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    !name.is_empty() && hash.len() == 16 && hash.bytes().all(|byte| byte.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    #[test]
    fn cargo_test_hash_stem_is_sixteen_hex_after_a_dash() {
        assert!(super::stem_is_cargo_test_hash("render-0123456789abcdef"));
        assert!(!super::stem_is_cargo_test_hash("regia-viewer"));
        assert!(!super::stem_is_cargo_test_hash("render-0123456789abcdeg"));
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn viewer_require_adapter_policy_rejects_cpu_fallback_when_hardware_requested() {
        use std::ffi::OsStr;

        use super::{RequireAdapterMode, check_required_adapter_with, parse_require_adapter};

        assert_eq!(parse_require_adapter(None, None), RequireAdapterMode::Off);
        assert_eq!(
            parse_require_adapter(Some(OsStr::new("0")), None),
            RequireAdapterMode::Off
        );
        assert_eq!(
            parse_require_adapter(Some(OsStr::new("any")), None),
            RequireAdapterMode::Any
        );
        assert_eq!(
            parse_require_adapter(None, Some(OsStr::new("1"))),
            RequireAdapterMode::Any
        );
        assert_eq!(
            parse_require_adapter(Some(OsStr::new("1")), None),
            RequireAdapterMode::Hardware
        );

        let cpu = wgpu::AdapterInfo {
            name: "llvmpipe".into(),
            device_type: wgpu::DeviceType::Cpu,
            ..wgpu::AdapterInfo::new(wgpu::DeviceType::Cpu, wgpu::Backend::Vulkan)
        };
        let gpu = wgpu::AdapterInfo {
            name: "RTX 5080".into(),
            device_type: wgpu::DeviceType::DiscreteGpu,
            ..wgpu::AdapterInfo::new(wgpu::DeviceType::DiscreteGpu, wgpu::Backend::Vulkan)
        };
        check_required_adapter_with(RequireAdapterMode::Hardware, None, &gpu);
        check_required_adapter_with(RequireAdapterMode::Any, None, &cpu);
        check_required_adapter_with(RequireAdapterMode::Off, None, &cpu);
        assert!(
            std::panic::catch_unwind(|| {
                check_required_adapter_with(RequireAdapterMode::Hardware, None, &cpu);
            })
            .is_err(),
            "regia_viewer must reject CPU fallback under RequireAdapterMode::Hardware"
        );
    }
}
