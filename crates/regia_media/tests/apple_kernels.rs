// SPDX-License-Identifier: MPL-2.0
//! Apple Silicon: the AV1 kernels `rav1d` picks match what the CPU reports (ADR-10232, ADR-1869 § 2).
//!
//! macOS lists the CPU's Arm features under `hw.optional.arm.FEAT_*` (sysctl). Every M-series chip has
//! DotProd; I8MM arrived after the M1; no current Apple chip has non-streaming SVE or SVE2 (the M4 and M5
//! report SME, whose streaming SVE mode is not what `rav1d`'s SVE2 kernels need). So the 8-bit 8-tap
//! filters run `neon_i8mm` or `neon_dotprod`, and the 10/12-bit ones stay on NEON: an SVE2 instruction
//! outside streaming mode would trap. The 10- and 12-bit fixture tests in `codecs.rs` decode through
//! that 16-bit path and match the reference hashes on the same run.
#![cfg(all(feature = "av1", target_os = "macos", target_arch = "aarch64"))]

use regia_media::codec;

/// A `hw.optional.arm.*` sysctl as 0/1; a name the kernel does not know is 0 (the feature is absent).
fn sysctl_feature(name: &str) -> u32 {
    std::process::Command::new("/usr/sbin/sysctl")
        .arg("-n")
        .arg(format!("hw.optional.arm.{name}"))
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

#[test]
fn m_series_kernels_match_the_cpu() {
    let k = codec::av1_kernels();
    let has = |f: &str| k.runtime_flags.iter().any(|x| x == f);
    let (dotprod, i8mm, sve, sve2) = (
        sysctl_feature("FEAT_DotProd"),
        sysctl_feature("FEAT_I8MM"),
        sysctl_feature("FEAT_SVE"),
        sysctl_feature("FEAT_SVE2"),
    );
    eprintln!("sysctl dotprod={dotprod} i8mm={i8mm} sve={sve} sve2={sve2}; rav1d {k:?}");
    assert!(k.assembly, "aarch64 builds rav1d with its arm64 assembly: {k:?}");
    assert_eq!(k.dsp.as_deref(), Some("neon"));
    assert!(has("neon"));
    assert_eq!(dotprod, 1, "every M-series chip has DotProd");
    assert!(has("dotprod"), "{k:?}");
    assert_eq!(has("i8mm"), i8mm == 1, "I8MM only where the CPU has it: {k:?}");
    assert_eq!(has("sve"), sve == 1, "{k:?}");
    assert_eq!(has("sve2"), sve2 == 1, "{k:?}");
    assert!(
        !k.compile_flags.iter().any(|f| f == "sve" || f == "sve2"),
        "the macOS target baseline has no SVE: {k:?}"
    );
    let want_8 = if i8mm == 1 { "neon_i8mm" } else { "neon_dotprod" };
    assert_eq!(k.mc_8bpc.as_deref(), Some(want_8));
    let want_16 = if sve2 == 1 { "sve2" } else { "neon" };
    assert_eq!(k.mc_16bpc.as_deref(), Some(want_16));
}

#[test]
fn no_current_apple_chip_gets_the_sve2_kernel() {
    // The chip names that shipped without SVE2 (M1 through M5, every variant). A future chip whose
    // kernel reports FEAT_SVE2 would rightly get the kernel; this pins today's machines.
    let brand = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "machdep.cpu.brand_string"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    let current = ["Apple M1", "Apple M2", "Apple M3", "Apple M4", "Apple M5"]
        .iter()
        .any(|m| brand.trim().starts_with(m));
    eprintln!("cpu: {}", brand.trim());
    if current {
        let k = codec::av1_kernels();
        assert!(!k.runtime_flags.iter().any(|f| f == "sve2"), "{k:?}");
        assert_eq!(k.mc_16bpc.as_deref(), Some("neon"), "{k:?}");
    }
}
