// SPDX-License-Identifier: MPL-2.0
//! Whether a `regia_render` build has the engine's vendored `wgpu-hal` and `naga` (ADR-12561,
//! ADR-14772), and the build error when it does not.
//!
//! Each vendored copy has a `links` key and prints `cargo:api=N` from its build script, so Cargo
//! hands this crate's build script `DEP_REGIA_WGPU_HAL_API` and `DEP_REGIA_NAGA_API`. The upstream
//! crates have no such key and the variables are missing (read as 0). Cargo applies `[patch]` only
//! from the root manifest of a build, so a game whose root `Cargo.toml` lacks the engine's patch
//! table gets the upstream crates; Cargo also hides build-script warnings of git and registry
//! dependencies, so the only notice that reaches such a game is a failed build.
//!
//! `build.rs` includes this file with `#[path]`; the library includes it under `cfg(test)` for the
//! decision-table tests. The functions are pure: the build script reads the environment.

/// The marker every failure message starts with, for scripts and the troubleshooting page.
pub const MISSING_PATCH_CODE: &str = "engine_patch_table_missing";

/// The `regia_render` feature that turns the failure into a build on the upstream crates.
pub const OPT_OUT_FEATURE: &str = "upstream-wgpu-hal";

/// The engine's public repository: the git source of the fix in the failure message.
pub const ENGINE_REPOSITORY: &str = "https://github.com/Regia-Engine/Regia-Engine";

/// Which vendored crate carries a loss.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Crate {
    /// `vendor/wgpu-hal`.
    WgpuHal,
    /// `vendor/naga`.
    Naga,
}

/// What the vendored copies carry and a build on the upstream crates loses, one line each, with the
/// crate that carries it.
pub const LOSSES: &[(Crate, &str)] = &[
    (Crate::WgpuHal, "DX12 DXIL disk cache (ADR-10973, ADR-11044)"),
    (Crate::WgpuHal, "Metal hidden-drawable fix (ADR-11342, ADR-11635)"),
    (Crate::WgpuHal, "Vulkan swapchain panic fix (ADR-12288)"),
    (Crate::WgpuHal, "Metal sublayer IOSurface leak fix (ADR-12302)"),
    (
        Crate::WgpuHal,
        "pipeline observer used by packaging capture (ADR-13206)",
    ),
    (Crate::WgpuHal, "Vulkan STORE_OP_NONE (ADR-13716)"),
    (Crate::Naga, "naga ray-query SPIR-V fix (ADR-10117)"),
];

/// The outcome of the check for one build.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// The build goes on; each flag is `true` when that crate is the vendored copy.
    Build {
        /// `wgpu-hal` is the vendored copy (`DEP_REGIA_WGPU_HAL_API` >= 1).
        wgpu_hal: bool,
        /// `naga` is the vendored copy (`DEP_REGIA_NAGA_API` >= 1).
        naga: bool,
    },
    /// The build stops; each flag is `true` when that crate came from crates.io.
    Fail {
        /// `wgpu-hal` is the upstream crate.
        wgpu_hal: bool,
        /// `naga` is the upstream crate.
        naga: bool,
    },
}

/// Decides from the target architecture (`CARGO_CFG_TARGET_ARCH`), the two API levels (0 when the
/// variable is missing) and the opt-out feature.
///
/// wasm32 never fails: `wgpu-hal` is not a dependency there (wgpu drives the browser's WebGPU), and
/// the vendored `naga` patch is a SPIR-V writer fix that a WebGPU build does not use.
pub fn decide(target_arch: &str, hal_api: u32, naga_api: u32, opt_out: bool) -> Decision {
    let wgpu_hal = hal_api >= 1;
    let naga = naga_api >= 1;
    if target_arch == "wasm32" || opt_out || (wgpu_hal && naga) {
        Decision::Build { wgpu_hal, naga }
    } else {
        Decision::Fail {
            wgpu_hal: !wgpu_hal,
            naga: !naga,
        }
    }
}

/// The build-script panic text for a [`Decision::Fail`]: what is upstream, what the game loses, the
/// one-command fix, the table to paste in both source forms (`version` is the engine version,
/// `CARGO_PKG_VERSION`) and the opt-out.
pub fn failure_message(version: &str, upstream_wgpu_hal: bool, upstream_naga: bool) -> String {
    let upstream = match (upstream_wgpu_hal, upstream_naga) {
        (true, true) => "wgpu-hal and naga",
        (true, false) => "wgpu-hal",
        _ => "naga",
    };
    let mut text = format!(
        "{MISSING_PATCH_CODE}: this build takes {upstream} from crates.io instead of the Regia engine's vendored \
         copies.\nCargo applies [patch.crates-io] only from the root Cargo.toml of a build, so the engine's own \
         patch table never reaches a game: the game's root Cargo.toml needs the same table.\n\n\
         On the crates.io copies the game loses:\n"
    );
    // Only the losses of the crates that are upstream in this build.
    let upstream_crate = |c: &Crate| match c {
        Crate::WgpuHal => upstream_wgpu_hal,
        Crate::Naga => upstream_naga,
    };
    for (_, loss) in LOSSES.iter().filter(|(c, _)| upstream_crate(c)) {
        text.push_str("  - ");
        text.push_str(loss);
        text.push('\n');
    }
    text.push_str(&format!(
        "\nFix, from the game's directory:\n  regia upgrade-project --write\n\n\
         Or add the table to the game's root Cargo.toml by hand. With the engine as a path dependency \
         (the directory that holds the engine's vendor/ folder):\n\n\
         [patch.crates-io]\n\
         naga = {{ path = \"../regia-engine-{version}/vendor/naga\" }}\n\
         wgpu-hal = {{ path = \"../regia-engine-{version}/vendor/wgpu-hal\" }}\n\n\
         With the engine as a git dependency (the git form uses the same URL and the same tag or rev as the \
         game's regia dependency):\n\n\
         [patch.crates-io]\n\
         naga = {{ git = \"{ENGINE_REPOSITORY}\", tag = \"v{version}\" }}\n\
         wgpu-hal = {{ git = \"{ENGINE_REPOSITORY}\", tag = \"v{version}\" }}\n\n\
         To build on the crates.io copies anyway (every loss above stays, and the renderer logs a warning at \
         device creation), turn on the opt-out feature:\n\n\
         regia = {{ version = \"{version}\", features = [\"{OPT_OUT_FEATURE}\"] }}\n\n\
         (regia_render's feature of the same name; ADR-12561, ADR-14772.)\n"
    ));
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_decision_table_covers_wasm_missing_crates_both_present_and_the_opt_out() {
        let build = |wgpu_hal, naga| Decision::Build { wgpu_hal, naga };
        let fail = |wgpu_hal, naga| Decision::Fail { wgpu_hal, naga };
        let rows = [
            // (arch, hal api, naga api, opt-out, decision)
            ("x86_64", 2, 1, false, build(true, true)),
            ("aarch64", 2, 1, false, build(true, true)),
            ("x86_64", 0, 1, false, fail(true, false)),
            ("aarch64", 2, 0, false, fail(false, true)),
            ("x86_64", 0, 0, false, fail(true, true)),
            ("x86_64", 0, 0, true, build(false, false)),
            ("aarch64", 2, 0, true, build(true, false)),
            ("wasm32", 0, 0, false, build(false, false)),
            ("wasm32", 0, 1, false, build(false, true)),
            ("wasm32", 0, 0, true, build(false, false)),
        ];
        for (arch, hal, naga, opt_out, want) in rows {
            assert_eq!(
                decide(arch, hal, naga, opt_out),
                want,
                "{arch} hal {hal} naga {naga} opt-out {opt_out}"
            );
        }
    }

    #[test]
    fn the_message_names_every_loss_both_fix_forms_and_the_opt_out() {
        let text = failure_message("0.8.3", true, true);
        assert!(text.starts_with(MISSING_PATCH_CODE), "{text}");
        assert!(text.contains("wgpu-hal and naga from crates.io"), "{text}");
        for (_, loss) in LOSSES {
            assert!(
                text.contains(&format!("  - {loss}\n")),
                "missing loss line {loss}:\n{text}"
            );
        }
        assert_eq!(LOSSES.len(), 7);
        assert!(text.contains("regia upgrade-project --write"), "{text}");
        assert!(
            text.contains("naga = { path = \"../regia-engine-0.8.3/vendor/naga\" }"),
            "{text}"
        );
        assert!(
            text.contains("wgpu-hal = { path = \"../regia-engine-0.8.3/vendor/wgpu-hal\" }"),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "naga = {{ git = \"{ENGINE_REPOSITORY}\", tag = \"v0.8.3\" }}"
            )),
            "{text}"
        );
        assert!(
            text.contains(&format!(
                "wgpu-hal = {{ git = \"{ENGINE_REPOSITORY}\", tag = \"v0.8.3\" }}"
            )),
            "{text}"
        );
        assert!(
            text.contains("the same URL and the same tag or rev as the game's regia dependency"),
            "{text}"
        );
        assert!(text.contains("features = [\"upstream-wgpu-hal\"]"), "{text}");
    }

    /// KIF-0147: both git lines name a URL and a tag a game can paste as they are.
    #[test]
    fn kib_project_generated_build_the_git_fix_names_a_real_source() {
        let text = failure_message("0.8.3", true, true);
        assert!(
            !text.contains('<') && !text.contains('>'),
            "a placeholder: {text}"
        );
        for krate in ["naga", "wgpu-hal"] {
            let line = format!(
                "{krate} = {{ git = \"https://github.com/Regia-Engine/Regia-Engine\", tag = \"v0.8.3\" }}"
            );
            assert!(text.contains(&line), "{line}:\n{text}");
        }
    }

    #[test]
    fn the_message_names_only_the_upstream_crate() {
        assert!(failure_message("1.0.0", true, false).contains("takes wgpu-hal from crates.io"));
        assert!(failure_message("1.0.0", false, true).contains("takes naga from crates.io"));
    }

    #[test]
    fn the_message_lists_only_the_upstream_crates_losses() {
        for (hal, naga) in [(true, false), (false, true)] {
            let text = failure_message("1.0.0", hal, naga);
            for (c, loss) in LOSSES {
                let upstream = match c {
                    Crate::WgpuHal => hal,
                    Crate::Naga => naga,
                };
                assert_eq!(
                    text.contains(&format!("  - {loss}\n")),
                    upstream,
                    "hal {hal} naga {naga}, {loss}:\n{text}"
                );
            }
        }
        assert_eq!(LOSSES.iter().filter(|(c, _)| *c == Crate::Naga).count(), 1);
    }
}
