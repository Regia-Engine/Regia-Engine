// SPDX-License-Identifier: MPL-2.0
//! Every decision the renderer makes from the graphics backend, as pure functions (ADR-326).
//!
//! The renderer is feature-driven almost everywhere: timestamps, indirect counts, block
//! compression, early depth, storage limits and the HDR swapchain formats are read from what the
//! adapter and the surface report (`RenderCapabilities`, `output::select_surface_format`), so the
//! same code runs on every backend. The few choices that really depend on the backend (which
//! backends an instance opens, the adapter order, the persistent pipeline cache, the D3D12 binding
//! tier, the FXC shader rules) live here, so a new backend or a DX12 change is one file and one
//! table of tests instead of a search through the renderer.
//!
//! Each function takes the backend (or the backend set) and nothing else; none reads the
//! environment, the OS or a device.

/// The backends Regia Engine opens on `os` (spelled as [`std::env::consts::OS`]): Vulkan and DX12 on
/// Windows (Vulkan is preferred, [`default_pick_rank`]), Metal on macOS and iOS, Vulkan everywhere else
/// (Linux, Android). The explicit `"web"` target opens browser WebGPU plus WebGL2 (ADR-11302).
/// Native targets never open GL (`specs/13` § 2: its EGL probe also enumerates every DRM
/// device at instance creation, which hangs on a dead GPU).
#[must_use]
pub fn instance_backends_for_os(os: &str) -> wgpu::Backends {
    match os {
        "windows" => wgpu::Backends::DX12 | wgpu::Backends::VULKAN,
        // iOS too (spec 140 § 8.3, ADR-10443): Metal is the only GPU API there.
        "macos" | "ios" => wgpu::Backends::METAL,
        "web" => wgpu::Backends::BROWSER_WEBGPU | wgpu::Backends::GL,
        _ => wgpu::Backends::VULKAN,
    }
}

/// Whether the persistent pipeline cache (`pipeline_cache`, a `wgpu::PipelineCache` saved as
/// `.fpc`) applies on `backend`. wgpu 30 implements `PipelineCache` on Vulkan only; DX12 and Metal
/// rely on the driver's own disk cache, and GL is never opened.
#[must_use]
pub fn uses_pipeline_cache(backend: wgpu::Backend) -> bool {
    backend == wgpu::Backend::Vulkan
}

/// Sort key of `backend` in the adapter list (`list_adapters`, `REGIA_GPU_INDEX`): lower comes
/// first. Vulkan adapters keep the indices they have always had; DX12 adapters follow them on
/// Windows, so `REGIA_GPU_INDEX` or `REGIA_GPU_NAME` can force DX12 (ADR-201, ADR-296).
#[must_use]
pub fn listing_rank(backend: wgpu::Backend) -> u8 {
    match backend {
        wgpu::Backend::Vulkan => 0,
        wgpu::Backend::Dx12 => 1,
        wgpu::Backend::Metal => 2,
        wgpu::Backend::Gl => 3,
        _ => 4,
    }
}

/// Preference of `backend` in the engine's own default adapter pick (no `REGIA_GPU_*`
/// variable): lower wins, `None` means the pick never takes it. Vulkan first, DX12 only when Vulkan
/// has no hardware adapter (ADR-201). Metal and GL are not candidates: on macOS the instance opens
/// Metal alone and wgpu's `request_adapter` chooses ([`needs_own_default_pick`] is `false`).
#[must_use]
pub fn default_pick_rank(backend: wgpu::Backend) -> Option<u8> {
    match backend {
        wgpu::Backend::Vulkan => Some(0),
        wgpu::Backend::Dx12 => Some(1),
        _ => None,
    }
}

/// Whether an instance opening `backends` needs the engine's own default pick instead of wgpu's
/// `request_adapter`: only when Vulkan and DX12 are both open (Windows), because wgpu's
/// high-performance pick could otherwise land on a DX12 adapter while a Vulkan one works.
#[must_use]
pub fn needs_own_default_pick(backends: wgpu::Backends) -> bool {
    backends.contains(wgpu::Backends::VULKAN | wgpu::Backends::DX12)
}

/// Whether adapters on `backend` have a D3D12 Resource Binding Tier
/// ([`crate::ResourceBindingTier`]). DX12 only.
#[must_use]
pub fn has_resource_binding_tier(backend: wgpu::Backend) -> bool {
    backend == wgpu::Backend::Dx12
}

/// Whether FXC (Shader Model 5.1) can compile this backend's shaders. On DX12 wgpu uses DXC
/// (Shader Model 6) when the `static-dxc` feature is on or `dxcompiler.dll` is found, and FXC
/// otherwise; FXC must unroll a loop that contains a gradient operation, so the shaders keep the
/// fixed-trip loops ADR-201 wrote, and `shader_hlsl_check` writes every shader at Shader Model 5.1
/// as well as 6.0. No other backend goes through FXC.
#[must_use]
pub fn fxc_may_compile(backend: wgpu::Backend) -> bool {
    backend == wgpu::Backend::Dx12
}

/// Whether a render pass's `LoadOp::Clear` stores a large value exactly in an integer color
/// target. wgpu-hal's DX12 backend clears every color attachment with `ClearRenderTargetView`,
/// which takes `f32` values, so a `u32` clear above 2^24 reaches the driver rounded (`u32::MAX`
/// becomes 2^32, outside the format's range) and what the target holds is the driver's
/// conversion of it: the Intel N150 does not store `u32::MAX` (ADR-5807). Vulkan and Metal clear
/// integer formats with integer values. A pass that needs an exact sentinel on DX12 writes it
/// with a draw instead.
#[must_use]
pub fn clears_integer_targets_exactly(backend: wgpu::Backend) -> bool {
    backend != wgpu::Backend::Dx12
}

/// The shader compiler wgpu's DX12 backend compiles with (ADR-10121), as `render.get_capabilities`
/// reports it in `dx12_compiler`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Dx12ShaderCompiler {
    /// DXC, Shader Model 6: the statically linked one (`static-dxc`) or `dxcompiler.dll` with
    /// `dxil.dll` (the pair `regia package --platform windows` ships beside the executable).
    Dxc,
    /// FXC (`d3dcompiler_47.dll`, Shader Model 5.1): the fallback when no DXC is there.
    Fxc,
}

impl Dx12ShaderCompiler {
    /// The protocol spelling: `dxc` or `fxc`.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dxc => "dxc",
            Self::Fxc => "fxc",
        }
    }
}

/// Which compiler wgpu's default `Dx12Compiler::Auto` takes on `backend`: `None` off DX12; DXC
/// when the build links it (`static_dxc`) or the process loaded `dxcompiler.dll`
/// (`dynamic_dxc_loaded`: `Auto` loads it from the executable's folder or `PATH` when it creates
/// the DX12 instance and keeps it loaded while the device lives); FXC otherwise.
#[must_use]
pub fn dx12_compiler(
    backend: wgpu::Backend,
    static_dxc: bool,
    dynamic_dxc_loaded: bool,
) -> Option<Dx12ShaderCompiler> {
    (backend == wgpu::Backend::Dx12).then_some(if static_dxc || dynamic_dxc_loaded {
        Dx12ShaderCompiler::Dxc
    } else {
        Dx12ShaderCompiler::Fxc
    })
}

/// Whether wgpu 30 can configure an engine HDR swapchain (HDR10 PQ `Rgb10a2Unorm` or scRGB
/// `Rgba16Float` linear) on `backend` at all (ADR-10221). Read from the pinned wgpu-hal 30.0.1:
/// - **DX12** lists `Rgb10a2Unorm` with BT.2100 PQ and `Rgba16Float` with extended linear sRGB on
///   every surface (`dx12/adapter.rs`) and applies them with `IDXGISwapChain3::SetColorSpace1`.
/// - **Vulkan** maps `VK_COLOR_SPACE_HDR10_ST2084_EXT` and `EXTENDED_SRGB_LINEAR_EXT` through
///   `VK_EXT_swapchain_colorspace`; whether a surface lists them is the driver's call.
/// - **Metal** lists PQ and extended linear on HDR-capable formats.
/// - **GL** lists sRGB only (`gles/adapter.rs`), and the browser backend has no PQ and no linear
///   extended space (sRGB, Display P3 and their extended forms). Both stay SDR with
///   `hdr_unsupported_on_backend`.
#[must_use]
pub fn hdr_output_on_backend(backend: wgpu::Backend) -> bool {
    matches!(
        backend,
        wgpu::Backend::Dx12 | wgpu::Backend::Vulkan | wgpu::Backend::Metal
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::Backend::{Dx12, Gl, Metal, Vulkan};

    #[test]
    fn instance_backends_per_os_never_open_gl() {
        assert_eq!(
            instance_backends_for_os("windows"),
            wgpu::Backends::DX12 | wgpu::Backends::VULKAN
        );
        assert_eq!(instance_backends_for_os("macos"), wgpu::Backends::METAL);
        assert_eq!(instance_backends_for_os("linux"), wgpu::Backends::VULKAN);
        assert_eq!(instance_backends_for_os("android"), wgpu::Backends::VULKAN);
        // iOS opens Metal, not Vulkan (no MoltenVK; spec 140 § 8.3, ADR-10443).
        assert_eq!(instance_backends_for_os("ios"), wgpu::Backends::METAL);
        for os in ["windows", "macos", "ios", "linux", "android", "freebsd"] {
            assert!(!instance_backends_for_os(os).contains(wgpu::Backends::GL), "{os}");
        }
        // The host's own answer is what `instance_backends` opens.
        assert_eq!(
            instance_backends_for_os(if cfg!(target_arch = "wasm32") {
                "web"
            } else {
                std::env::consts::OS
            }),
            crate::instance_backends()
        );
    }

    #[test]
    fn browser_backends_exclude_native_drivers_and_native_adapter_ranking() {
        let web = instance_backends_for_os("web");
        assert_eq!(web, wgpu::Backends::BROWSER_WEBGPU | wgpu::Backends::GL);
        assert!(!web.intersects(wgpu::Backends::VULKAN | wgpu::Backends::DX12 | wgpu::Backends::METAL));
        assert!(!needs_own_default_pick(web));
        assert!(!uses_pipeline_cache(wgpu::Backend::BrowserWebGpu));
    }

    #[test]
    fn the_pipeline_cache_is_vulkan_only() {
        assert!(uses_pipeline_cache(Vulkan));
        assert!(!uses_pipeline_cache(Dx12));
        assert!(!uses_pipeline_cache(Metal));
        assert!(!uses_pipeline_cache(Gl));
    }

    #[test]
    fn the_listing_puts_vulkan_first_then_dx12() {
        assert!(listing_rank(Vulkan) < listing_rank(Dx12));
        assert!(listing_rank(Dx12) < listing_rank(Metal));
        assert!(listing_rank(Metal) < listing_rank(Gl));
        assert!(listing_rank(Gl) < listing_rank(wgpu::Backend::Noop));
    }

    #[test]
    fn the_default_pick_prefers_vulkan_and_falls_back_to_dx12_only() {
        assert_eq!(default_pick_rank(Vulkan), Some(0));
        assert_eq!(default_pick_rank(Dx12), Some(1));
        assert_eq!(default_pick_rank(Metal), None);
        assert_eq!(default_pick_rank(Gl), None);
    }

    #[test]
    fn only_a_vulkan_plus_dx12_instance_needs_the_own_pick() {
        assert!(needs_own_default_pick(
            wgpu::Backends::VULKAN | wgpu::Backends::DX12
        ));
        assert!(!needs_own_default_pick(wgpu::Backends::VULKAN));
        assert!(!needs_own_default_pick(wgpu::Backends::DX12));
        assert!(!needs_own_default_pick(wgpu::Backends::METAL));
        assert!(!needs_own_default_pick(wgpu::Backends::GL));
        // Matches what each OS opens.
        assert!(needs_own_default_pick(instance_backends_for_os("windows")));
        assert!(!needs_own_default_pick(instance_backends_for_os("macos")));
        assert!(!needs_own_default_pick(instance_backends_for_os("linux")));
    }

    #[test]
    fn binding_tier_and_fxc_are_dx12_only() {
        assert!(has_resource_binding_tier(Dx12));
        assert!(fxc_may_compile(Dx12));
        for backend in [Vulkan, Metal, Gl] {
            assert!(!has_resource_binding_tier(backend), "{backend:?}");
            assert!(!fxc_may_compile(backend), "{backend:?}");
        }
    }

    /// ADR-5807: only DX12 clears integer targets through floats, and `u32::MAX` (the
    /// visibility buffer's empty ID) is not an `f32`, so the clear cannot hold it there.
    #[test]
    fn only_dx12_clears_integer_targets_through_floats() {
        assert!(!clears_integer_targets_exactly(Dx12));
        for backend in [Vulkan, Metal] {
            assert!(clears_integer_targets_exactly(backend), "{backend:?}");
        }
        // What wgpu-hal's DX12 clear hands the driver for the empty ID.
        assert_eq!(u32::MAX as f32 as u64, 1u64 << 32);
    }

    /// ADR-10121: the backend info names the DX12 shader compiler wgpu took (`dxc` when the exe
    /// links DXC or the process loaded `dxcompiler.dll`, `fxc` otherwise) and `null` off DX12.
    #[test]
    fn backend_info_reports_dx12_compiler() {
        let info = |backend| wgpu::AdapterInfo {
            name: "fake".into(),
            vendor: 0x10de,
            device: 0x2208,
            device_type: wgpu::DeviceType::DiscreteGpu,
            device_pci_bus_id: String::new(),
            driver: "fake".into(),
            driver_info: "1".into(),
            backend,
            subgroup_min_size: 32,
            subgroup_max_size: 32,
            transient_saves_memory: None,
            limit_bucket: None,
        };
        let dx12 = info(Dx12);
        // The bundled pair beside the exe (or on PATH): wgpu's `Auto` loads it.
        assert_eq!(
            dx12_compiler(dx12.backend, false, true),
            Some(Dx12ShaderCompiler::Dxc)
        );
        // `static-dxc`: the linked DXC wins whatever is on disk.
        assert_eq!(
            dx12_compiler(dx12.backend, true, false),
            Some(Dx12ShaderCompiler::Dxc)
        );
        assert_eq!(
            dx12_compiler(dx12.backend, true, true),
            Some(Dx12ShaderCompiler::Dxc)
        );
        // Neither: the FXC fallback.
        assert_eq!(
            dx12_compiler(dx12.backend, false, false),
            Some(Dx12ShaderCompiler::Fxc)
        );
        for backend in [Vulkan, Metal, Gl] {
            for (linked, loaded) in [(false, false), (true, true)] {
                assert_eq!(
                    dx12_compiler(info(backend).backend, linked, loaded),
                    None,
                    "{backend:?}"
                );
            }
        }
        // The protocol spellings (`render.get_capabilities` `dx12_compiler`).
        assert_eq!(Dx12ShaderCompiler::Dxc.as_str(), "dxc");
        assert_eq!(Dx12ShaderCompiler::Fxc.as_str(), "fxc");
    }

    #[test]
    fn hdr_output_is_dx12_vulkan_and_metal_only() {
        for backend in [Dx12, Vulkan, Metal] {
            assert!(hdr_output_on_backend(backend), "{backend:?}");
        }
        for backend in [Gl, wgpu::Backend::BrowserWebGpu, wgpu::Backend::Noop] {
            assert!(!hdr_output_on_backend(backend), "{backend:?}");
        }
    }
}
