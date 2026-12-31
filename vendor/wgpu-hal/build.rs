fn main() {
    // Regia patch (ADR-12561): the host API level of this vendored copy, read by direct
    // dependents as DEP_REGIA_WGPU_HAL_API. A game whose root Cargo.toml lacks the engine's
    // `[patch.crates-io] wgpu-hal` builds upstream wgpu-hal, which has no `links` key, so the
    // variable is absent and `regia_render` compiles without the calls into this copy.
    // 1: `dx12::{set_dxil_disk_cache_dir, dxil_disk_cache_dir, dxil_disk_cache_stats,
    //    dxil_disk_cache_limit, set_dxil_disk_cache_limit}` (ADR-10973, ADR-11044).
    // 2: pipeline creation observation for scene prepare recording.
    // 3: `vulkan::{set_present_wait_wanted, present_wait_wanted, PresentWaitPoll}` and
    //    `vulkan::Surface::{regia_set_next_present_id, regia_present_wait_enabled,
    //    regia_wait_for_present}` (ADR-14604).
    // 4: the Linux Vulkan surface can poll its next acquire (ADR-15942).
    // 5: `submit_observer::install`, called for every queue submission.
    println!("cargo:api=5");
    cfg_aliases::cfg_aliases! {
        native: { not(target_arch = "wasm32") },
        send_sync: { any(
            not(target_arch = "wasm32"),
            all(feature = "fragile-send-sync-non-atomic-wasm", not(target_feature = "atomics"))
        ) },
        webgl: { all(target_arch = "wasm32", not(target_os = "emscripten"), gles) },
        Emscripten: { all(target_os = "emscripten", gles) },
        dx12: { all(target_os = "windows", feature = "dx12") },
        gles: { all(feature = "gles") },
        // Within the GL ES backend, use `std` and be Send + Sync only if we are using a target
        // that, among the ones where the GL ES backend is supported, has `std`.
        gles_with_std: { all(
            feature = "gles",
            any(
                not(target_arch = "wasm32"),
                // Accept wasm32-unknown-unknown, which uniquely has a stub `std`
                all(target_vendor = "unknown", target_os = "unknown"),
                // Accept wasm32-unknown-emscripten and similar, which has a real `std`
                target_os = "emscripten"
            )
        ) },
        metal: { all(target_vendor = "apple", feature = "metal") },
        vulkan: { all(not(target_arch = "wasm32"), feature = "vulkan") },
        drm: { all(
            feature = "drm",
            any(target_os = "linux", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd")
        ) },
        any_backend: { any(dx12, metal, vulkan, gles) },
        // ⚠️ Keep in sync with target.cfg() definition in Cargo.toml and cfg_alias in `wgpu` crate ⚠️
        static_dxc: { all(target_os = "windows", feature = "static-dxc", not(target_arch = "aarch64"), target_env = "msvc") },
        supports_64bit_atomics: { target_has_atomic = "64" },
        supports_ptr_atomics: { target_has_atomic = "ptr" }
    }
}
