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

use regia_app::prelude::*;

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

/// Whether `wgpu-hal` links `mach-dxcompiler-rs` for `static-dxc` on this target
/// (`vendor/wgpu-hal/build.rs`: Windows MSVC on non-aarch64 only).
#[must_use]
pub(crate) fn static_dxc_linked(feature_enabled: bool, os: &str, arch: &str, env: &str) -> bool {
    feature_enabled && os == "windows" && arch != "aarch64" && env == "msvc"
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

/// Measured cold first-load estimate (seconds) for Direct3D 12 with DXC when no warm DXIL disk
/// cache exists (ADR-14544: desktop RTX 3080 Ti measured 17.7-26.1 s with an empty cache and
/// 17.8-44.3 s with the cache off; warm launches took 5.3-10.2 s).
pub const DX12_COLD_CACHE_DXC_ESTIMATE_SECS: u32 = 30;

/// Measured cold first-load estimate (seconds) for Direct3D 12 with the FXC fallback when no warm
/// shader disk cache exists (ADR-14544: desktop RTX 3080 Ti measured 93.5-125.5 s with an empty
/// cache and 93.9-150.1 s with the cache off; warm launches took 5.6-10.5 s).
pub const DX12_COLD_CACHE_FXC_ESTIMATE_SECS: u32 = 125;

/// Categories of startup renderer notices surfaced by [`RenderNotices`] and
/// `render.get_capabilities` (ADR-14544).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RenderNoticeKind {
    /// Direct3D 12 is compiling shaders with the Shader Model 5.1 FXC fallback
    /// (`d3dcompiler_47.dll`) because neither `static-dxc` nor a bundled `dxcompiler.dll` +
    /// `dxil.dll` pair is active.
    Dx12Fxc,
    /// Direct3D 12 started without a warm DXIL disk cache (either upstream `wgpu-hal` lacks the
    /// cache or the cache directory was empty at startup).
    Dx12ColdShaderCache,
    /// Native build is using upstream `wgpu-hal` instead of the engine's vendored copy.
    UpstreamWgpuHal,
}

impl RenderNoticeKind {
    /// Stable snake-case code used in `render.get_capabilities` and logs.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::Dx12Fxc => "dx12_fxc",
            Self::Dx12ColdShaderCache => "dx12_cold_shader_cache",
            Self::UpstreamWgpuHal => "upstream_wgpu_hal",
        }
    }
}

/// One startup notice produced by the renderer for a game's loading screen or diagnostics
/// (ADR-14544).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RenderNotice {
    /// Notice category.
    pub kind: RenderNoticeKind,
    /// Stable snake-case code (matches [`RenderNoticeKind::code`]).
    pub code: &'static str,
    /// Human-readable message suitable for a loading screen or log.
    pub message: String,
    /// Estimated cold first-load duration in seconds when applicable (measured on desktop DX12,
    /// ADR-14544).
    pub estimated_first_load_secs: Option<u32>,
}

impl RenderNotice {
    /// Builds a notice with `kind`, `message`, and optional `estimated_first_load_secs`.
    #[must_use]
    pub fn new(
        kind: RenderNoticeKind,
        message: impl Into<String>,
        estimated_first_load_secs: Option<u32>,
    ) -> Self {
        Self {
            kind,
            code: kind.code(),
            message: message.into(),
            estimated_first_load_secs,
        }
    }
}

/// Selects the active startup renderer notices for a device configuration (ADR-14544).
///
/// Pure function of `(backend, compiler, hal_vendored, dxil_cache_warm)`:
/// - `dx12_fxc`: Direct3D 12 running with [`Dx12ShaderCompiler::Fxc`].
/// - `dx12_cold_shader_cache`: Direct3D 12 when the vendored DXIL disk cache is absent
///   (`!hal_vendored`) or started empty (`!dxil_cache_warm`).
/// - `upstream_wgpu_hal`: any native backend (`Vulkan`, `Dx12`, `Metal`) built without the
///   engine's vendored `wgpu-hal`.
#[must_use]
pub fn select_render_notices(
    backend: wgpu::Backend,
    compiler: Option<Dx12ShaderCompiler>,
    hal_vendored: bool,
    dxil_cache_warm: bool,
) -> Vec<RenderNotice> {
    let mut notices = Vec::new();
    if backend == wgpu::Backend::Dx12 {
        if compiler == Some(Dx12ShaderCompiler::Fxc) {
            notices.push(RenderNotice::new(
                RenderNoticeKind::Dx12Fxc,
                "Direct3D 12 is using the Shader Model 5.1 FXC fallback (no dxcompiler.dll + \
                 dxil.dll pair or static-dxc); cold shader compilation is significantly slower \
                 than DXC.",
                None,
            ));
        }
        if !hal_vendored || !dxil_cache_warm {
            let (estimate, message) = if compiler == Some(Dx12ShaderCompiler::Fxc) {
                (
                    DX12_COLD_CACHE_FXC_ESTIMATE_SECS,
                    if hal_vendored {
                        "First launch on Direct3D 12 with the FXC fallback is compiling shaders \
                         (about 90-150 s on a desktop GPU; later launches reuse the disk cache in \
                         about 5-10 s)."
                    } else {
                        "Direct3D 12 is compiling shaders with FXC and has no vendored shader \
                         disk cache (about 90-150 s per launch on a desktop GPU)."
                    },
                )
            } else {
                (
                    DX12_COLD_CACHE_DXC_ESTIMATE_SECS,
                    if hal_vendored {
                        "First launch on Direct3D 12 is compiling shaders to the disk cache \
                         (about 20-45 s on a desktop GPU; later launches reuse the cache in about \
                         5-10 s)."
                    } else {
                        "Direct3D 12 has no vendored shader disk cache (about 20-45 s per launch \
                         on a desktop GPU)."
                    },
                )
            };
            notices.push(RenderNotice::new(
                RenderNoticeKind::Dx12ColdShaderCache,
                message,
                Some(estimate),
            ));
        }
    }
    if !hal_vendored
        && matches!(
            backend,
            wgpu::Backend::Vulkan | wgpu::Backend::Dx12 | wgpu::Backend::Metal
        )
    {
        notices.push(RenderNotice::new(
            RenderNoticeKind::UpstreamWgpuHal,
            "Running on upstream wgpu-hal instead of the engine's vendored copy: the Direct3D 12 \
             shader disk cache and vendored backend fixes are unavailable (copy the engine's \
             [patch.crates-io] entries into the root Cargo.toml).",
            None,
        ));
    }
    notices
}

/// One-shot renderer startup notices that a game or loading screen can display (ADR-14544).
///
/// [`crate::RenderPlugin`] initializes this resource and fills it from the created
/// [`crate::RenderDevice`]. Active notices stay readable via [`Self::active`] (reported by
/// `render.get_capabilities`); one-shot display helpers ([`Self::unshown`], [`Self::take_unshown`],
/// [`Self::mark_shown`]) ensure a loading screen presents each notice once per session.
#[derive(Resource, Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderNotices {
    entries: Vec<RenderNotice>,
    shown: Vec<RenderNoticeKind>,
}

impl RenderNotices {
    /// Creates a notice resource with `entries` active and none shown yet.
    #[must_use]
    pub fn new(entries: Vec<RenderNotice>) -> Self {
        Self {
            entries,
            shown: Vec::new(),
        }
    }

    /// Creates a notice resource from [`select_render_notices`].
    #[must_use]
    pub fn from_selection(
        backend: wgpu::Backend,
        compiler: Option<Dx12ShaderCompiler>,
        hal_vendored: bool,
        dxil_cache_warm: bool,
    ) -> Self {
        Self::new(select_render_notices(
            backend,
            compiler,
            hal_vendored,
            dxil_cache_warm,
        ))
    }

    /// Replaces the active notices (for example after device creation or recovery), preserving
    /// which kinds were already shown in this session.
    pub fn set_active(&mut self, entries: Vec<RenderNotice>) {
        self.entries = entries;
    }

    /// All active notices for the current render device, whether or not already shown.
    #[must_use]
    pub fn active(&self) -> &[RenderNotice] {
        &self.entries
    }

    /// Returns `true` when there are no active notices.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Active notices that have not yet been marked shown.
    pub fn unshown(&self) -> impl Iterator<Item = &RenderNotice> {
        self.entries
            .iter()
            .filter(|entry| !self.shown.contains(&entry.kind))
    }

    /// Marks `kind` as shown so [`Self::unshown`] and [`Self::take_unshown`] omit it afterwards.
    pub fn mark_shown(&mut self, kind: RenderNoticeKind) {
        if !self.shown.contains(&kind) {
            self.shown.push(kind);
        }
    }

    /// Returns every active notice not yet shown and marks them shown (one-shot consumption).
    pub fn take_unshown(&mut self) -> Vec<RenderNotice> {
        let mut out = Vec::new();
        for entry in &self.entries {
            if !self.shown.contains(&entry.kind) {
                self.shown.push(entry.kind);
                out.push(entry.clone());
            }
        }
        out
    }

    /// Combined display text of all currently unshown notices, or `None` when none remain.
    #[must_use]
    pub fn unshown_display_text(&self) -> Option<String> {
        let lines: Vec<&str> = self.unshown().map(|n| n.message.as_str()).collect();
        if lines.is_empty() {
            None
        } else {
            Some(lines.join("\n"))
        }
    }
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

    /// `wgpu-hal` only links `mach-dxcompiler-rs` on Windows MSVC (non-aarch64); a `windows-gnu`
    /// build with `static-dxc` enabled and no `dxcompiler.dll` runs FXC.
    #[test]
    fn static_dxc_requires_windows_msvc_non_aarch64() {
        assert!(static_dxc_linked(true, "windows", "x86_64", "msvc"));
        assert!(!static_dxc_linked(false, "windows", "x86_64", "msvc"));
        assert!(!static_dxc_linked(true, "windows", "x86_64", "gnu"));
        assert!(!static_dxc_linked(true, "windows", "aarch64", "msvc"));
        assert!(!static_dxc_linked(true, "linux", "x86_64", "gnu"));
        assert_eq!(
            dx12_compiler(Dx12, static_dxc_linked(true, "windows", "x86_64", "gnu"), false),
            Some(Dx12ShaderCompiler::Fxc)
        );
        assert_eq!(
            dx12_compiler(Dx12, static_dxc_linked(true, "windows", "x86_64", "gnu"), true),
            Some(Dx12ShaderCompiler::Dxc)
        );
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

    /// ADR-14544: pure notice selection table over `(backend, compiler, hal_vendored, dxil_cache_warm)`.
    #[test]
    fn render_notices_follow_the_backend_compiler_hal_and_cache_table() {
        let codes = |backend, compiler, vendored, warm| -> Vec<&'static str> {
            select_render_notices(backend, compiler, vendored, warm)
                .into_iter()
                .map(|n| n.code)
                .collect()
        };

        // DX12 + DXC + vendored HAL + empty cache -> dx12_cold_shader_cache with DXC estimate.
        let cold_dxc = select_render_notices(Dx12, Some(Dx12ShaderCompiler::Dxc), true, false);
        assert_eq!(cold_dxc.len(), 1);
        assert_eq!(cold_dxc[0].kind, RenderNoticeKind::Dx12ColdShaderCache);
        assert_eq!(cold_dxc[0].code, "dx12_cold_shader_cache");
        assert_eq!(
            cold_dxc[0].estimated_first_load_secs,
            Some(DX12_COLD_CACHE_DXC_ESTIMATE_SECS)
        );
        assert!(!cold_dxc[0].message.is_empty());

        // DX12 + DXC + vendored HAL + warm cache -> no notices.
        assert!(codes(Dx12, Some(Dx12ShaderCompiler::Dxc), true, true).is_empty());

        // DX12 + FXC + vendored HAL + warm cache -> dx12_fxc only.
        assert_eq!(
            codes(Dx12, Some(Dx12ShaderCompiler::Fxc), true, true),
            vec!["dx12_fxc"]
        );

        // DX12 + FXC + vendored HAL + empty cache -> dx12_fxc + dx12_cold_shader_cache (FXC estimate).
        let cold_fxc = select_render_notices(Dx12, Some(Dx12ShaderCompiler::Fxc), true, false);
        assert_eq!(
            cold_fxc.iter().map(|n| n.code).collect::<Vec<_>>(),
            vec!["dx12_fxc", "dx12_cold_shader_cache"]
        );
        assert_eq!(cold_fxc[0].estimated_first_load_secs, None);
        assert_eq!(
            cold_fxc[1].estimated_first_load_secs,
            Some(DX12_COLD_CACHE_FXC_ESTIMATE_SECS)
        );

        // DX12 + DXC + upstream HAL -> dx12_cold_shader_cache (missing cache) + upstream_wgpu_hal,
        // regardless of dxil_cache_warm.
        assert_eq!(
            codes(Dx12, Some(Dx12ShaderCompiler::Dxc), false, false),
            vec!["dx12_cold_shader_cache", "upstream_wgpu_hal"]
        );
        assert_eq!(
            codes(Dx12, Some(Dx12ShaderCompiler::Dxc), false, true),
            vec!["dx12_cold_shader_cache", "upstream_wgpu_hal"]
        );

        // DX12 + FXC + upstream HAL -> all three notices.
        assert_eq!(
            codes(Dx12, Some(Dx12ShaderCompiler::Fxc), false, false),
            vec!["dx12_fxc", "dx12_cold_shader_cache", "upstream_wgpu_hal"]
        );

        // Vulkan and Metal: only upstream_wgpu_hal when !hal_vendored; never DX12 notices.
        for backend in [Vulkan, Metal] {
            assert!(codes(backend, None, true, false).is_empty(), "{backend:?}");
            assert!(codes(backend, None, true, true).is_empty(), "{backend:?}");
            assert_eq!(
                codes(backend, None, false, false),
                vec!["upstream_wgpu_hal"],
                "{backend:?}"
            );
        }

        // Web backends do not use native wgpu-hal.
        assert!(codes(wgpu::Backend::BrowserWebGpu, None, false, false).is_empty());
        assert!(codes(Gl, None, false, false).is_empty());
    }

    #[test]
    fn render_notices_resource_is_one_shot_and_preserves_active_list() {
        let mut notices = RenderNotices::from_selection(Dx12, Some(Dx12ShaderCompiler::Fxc), true, false);
        assert_eq!(notices.active().len(), 2);
        assert!(!notices.is_empty());
        assert!(notices.unshown_display_text().is_some());

        let first_take = notices.take_unshown();
        assert_eq!(first_take.len(), 2);
        assert_eq!(first_take[0].code, "dx12_fxc");
        assert_eq!(first_take[1].code, "dx12_cold_shader_cache");

        // Second take is empty (one-shot), while active() still reports them for inspection.
        assert!(notices.take_unshown().is_empty());
        assert_eq!(notices.unshown_display_text(), None);
        assert_eq!(notices.active().len(), 2);

        // Updating active notices after recovery keeps previously shown kinds suppressed, while
        // surfacing any newly introduced notice kind.
        notices.set_active(select_render_notices(
            Dx12,
            Some(Dx12ShaderCompiler::Fxc),
            false,
            false,
        ));
        let new_only = notices.take_unshown();
        assert_eq!(new_only.len(), 1);
        assert_eq!(new_only[0].kind, RenderNoticeKind::UpstreamWgpuHal);
    }
}
