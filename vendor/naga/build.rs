fn main() {
    // Regia patch (ADR-14772): the `links = "regia_naga"` key hands this value to direct
    // dependents as DEP_REGIA_NAGA_API. Upstream naga has no `links` key, so the variable is
    // absent there, and `regia_render`'s build script stops a native build that lacks this copy.
    // 1: the SPIR-V explicit-layout fix (ADR-10117).
    println!("cargo:api=1");
    cfg_aliases::cfg_aliases! {
        dot_out: { feature = "dot-out" },
        glsl_out: { feature = "glsl-out" },
        hlsl_out: { any(feature = "hlsl-out", all(target_os = "windows", feature = "hlsl-out-if-target-windows")) },
        msl_out: { any(feature = "msl-out", all(target_vendor = "apple", feature = "msl-out-if-target-apple")) },
        spv_out: { feature = "spv-out" },
        wgsl_out: { feature = "wgsl-out" },
        std: { any(test, feature = "stderr", feature = "fs") },
        no_std: { not(std) },
    }
}
