// SPDX-License-Identifier: MPL-2.0
//! The two artifacts' build recipe (spec 141 § 2.1, § 4; ADR-11413).
//!
//! One target directory, two Cargo profiles: `web-release` (single) and `web-release-threaded` (threaded).
//! The profile names put the outputs in different directories, and the threaded build's flags and rebuilt
//! standard library give it its own fingerprints, so neither build can overwrite or reuse the other's
//! artifacts. The packager (spec 141 § 2, package phase) runs these steps; the browser tests run them by hand
//! on the build host.
//!
//! The threaded standard library is rebuilt from the pinned toolchain's own `rust-src` component
//! (`-Z build-std`), which a stable toolchain accepts only with `RUSTC_BOOTSTRAP=1`. That is a nightly
//! feature on the pinned stable compiler: ADR-11413 records it for review, and [`Recipe::needs_review`] marks
//! the step so shipping packaging can refuse it until the review accepts it.

use serde::{Deserialize, Serialize};

use crate::variant::Variant;

/// The wasm target triple.
pub const TARGET: &str = "wasm32-unknown-unknown";
/// The spec's linear-memory maximum in bytes (512 MiB).
pub const MAX_MEMORY_BYTES: u64 = 512 * 1024 * 1024;
/// The wasm-bindgen CLI version the workspace's `wasm-bindgen` crate pins.
pub const WASM_BINDGEN_VERSION: &str = "0.2.129";
/// The Binaryen release the recipe was proven with.
pub const BINARYEN_VERSION: &str = "version_133";

/// One artifact's steps.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    /// Which artifact.
    pub variant: Variant,
    /// The Cargo profile (also its output directory name).
    pub profile: String,
    /// Environment for the cargo step.
    pub env: Vec<(String, String)>,
    /// `cargo` arguments.
    pub cargo: Vec<String>,
    /// Extra rustflags, appended to the workspace's target rustflags through `--config`.
    pub rustflags: Vec<String>,
    /// `wasm-bindgen` arguments after the input path.
    pub bindgen: Vec<String>,
    /// `wasm-opt` arguments after the input path.
    pub wasm_opt: Vec<String>,
    /// True when the step uses a nightly feature of the pinned stable compiler (ADR-11413 review).
    pub needs_review: bool,
}

impl Recipe {
    /// The cargo output, relative to the target directory.
    pub fn cargo_output(&self, artifact: &str) -> String {
        format!("{TARGET}/{}/{artifact}.wasm", self.profile)
    }

    /// The `--config` value carrying [`Recipe::rustflags`].
    pub fn rustflags_config(&self) -> String {
        let quoted: Vec<String> = self.rustflags.iter().map(|f| format!("\"{f}\"")).collect();
        format!("target.{TARGET}.rustflags=[{}]", quoted.join(","))
    }

    /// The full cargo argument list, `--config` included.
    pub fn cargo_args(&self) -> Vec<String> {
        let mut a = self.cargo.clone();
        a.push("--config".to_owned());
        a.push(self.rustflags_config());
        a
    }
}

/// The recipe for `package` (and an example cdylib inside it, if given).
pub fn recipe(variant: Variant, package: &str, example: Option<&str>) -> Recipe {
    let profile = match variant {
        Variant::Single => "web-release",
        Variant::Threaded => "web-release-threaded",
    };
    let mut cargo: Vec<String> = [
        "build",
        "--locked",
        "--profile",
        profile,
        "--target",
        TARGET,
        "-p",
        package,
    ]
    .map(String::from)
    .to_vec();
    if let Some(e) = example {
        cargo.push("--example".to_owned());
        cargo.push(e.to_owned());
    }
    let mut rustflags = vec![format!("-Clink-arg=--max-memory={MAX_MEMORY_BYTES}")];
    let mut env = Vec::new();
    let mut wasm_opt: Vec<String> = ["-Oz", "--strip-debug"].map(String::from).to_vec();
    let needs_review = variant == Variant::Threaded;
    if variant == Variant::Threaded {
        env.push(("RUSTC_BOOTSTRAP".to_owned(), "1".to_owned()));
        cargo.push("-Zbuild-std=std,panic_abort".to_owned());
        rustflags.extend(
            [
                "-Ctarget-feature=+atomics,+bulk-memory,+mutable-globals",
                "-Clink-arg=--shared-memory",
                "-Clink-arg=--import-memory",
                "-Clink-arg=--export=__wasm_init_tls",
                "-Clink-arg=--export=__tls_size",
                "-Clink-arg=--export=__tls_align",
                "-Clink-arg=--export=__tls_base",
            ]
            .map(String::from),
        );
        wasm_opt.extend(["--enable-threads", "--enable-bulk-memory"].map(String::from));
    }
    let bindgen = [
        "--target",
        "web",
        "--out-name",
        "game",
        "--out-dir",
        variant.dir(),
    ]
    .map(String::from)
    .to_vec();
    Recipe {
        variant,
        profile: profile.to_owned(),
        env,
        cargo,
        rustflags,
        bindgen,
        wasm_opt,
        needs_review,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn variants_never_share_a_profile_directory_or_flags() {
        let s = recipe(Variant::Single, "regia_web_jobs", Some("web_threads_fixture"));
        let t = recipe(Variant::Threaded, "regia_web_jobs", Some("web_threads_fixture"));
        assert_ne!(s.profile, t.profile);
        assert_ne!(s.cargo_output("x"), t.cargo_output("x"));
        assert_ne!(s.rustflags_config(), t.rustflags_config());
        assert_ne!(s.bindgen, t.bindgen);
    }

    #[test]
    fn single_has_no_atomics_or_nightly_feature() {
        let s = recipe(Variant::Single, "p", None);
        assert!(!s.needs_review);
        assert!(s.env.is_empty());
        assert!(!s.cargo.iter().any(|a| a.starts_with("-Z")));
        assert!(
            !s.rustflags
                .iter()
                .any(|f| f.contains("atomics") || f.contains("shared-memory"))
        );
        assert!(s.rustflags.iter().any(|f| f.ends_with("--max-memory=536870912")));
    }

    #[test]
    fn threaded_rebuilds_std_with_shared_memory_and_the_same_maximum() {
        let t = recipe(Variant::Threaded, "p", None);
        assert!(t.needs_review);
        assert!(t.cargo.iter().any(|a| a == "-Zbuild-std=std,panic_abort"));
        for f in [
            "+atomics",
            "--shared-memory",
            "--import-memory",
            "--max-memory=536870912",
            "__tls_base",
        ] {
            assert!(t.rustflags.iter().any(|x| x.contains(f)), "{f}");
        }
        assert!(t.wasm_opt.iter().any(|a| a == "--enable-threads"));
        assert!(
            t.cargo_args()
                .iter()
                .any(|a| a.starts_with("target.wasm32-unknown-unknown.rustflags=["))
        );
    }
}
