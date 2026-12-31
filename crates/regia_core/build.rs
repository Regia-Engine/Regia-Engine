// SPDX-License-Identifier: MPL-2.0
//! Builds the release tag into the engine (ADR-16875).
//!
//! The packaging step sets `REGIA_SNAPSHOT_TAG` to the tag the release gets. The build fails on a value that is not
//! a release tag, so a typing error cannot reach the manifests of new projects. Unset or empty means a build that is
//! not a release.

#[path = "src/release_tag.rs"]
mod release_tag;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/release_tag.rs");
    println!("cargo:rerun-if-env-changed={}", release_tag::VARIABLE);
    let tag = match std::env::var(release_tag::VARIABLE) {
        Ok(tag) => tag,
        Err(std::env::VarError::NotPresent) => String::new(),
        Err(err) => fail(&format!("{}: {err}", release_tag::VARIABLE)),
    };
    if !tag.is_empty()
        && let Err(message) = release_tag::check(&tag)
    {
        fail(&message);
    }
    let suffix = if tag.is_empty() {
        String::new()
    } else {
        format!(" ({tag})")
    };
    // Always set, so that a variable of the same name in the caller's environment is never read instead.
    println!("cargo:rustc-env=REGIA_CORE_RELEASE_TAG={tag}");
    println!("cargo:rustc-env=REGIA_CORE_RELEASE_TAG_SUFFIX={suffix}");
}

/// Stops the build with `message` as its error line.
fn fail(message: &str) -> ! {
    println!("cargo::error={message}");
    std::process::exit(1)
}
