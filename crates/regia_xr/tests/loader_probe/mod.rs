// SPDX-License-Identifier: MPL-2.0
//! Which OpenXR install this host has, found the way the product finds it, so a loader test can
//! assert the outcome spec 58 gives that install instead of assuming the loader is missing.
//!
//! - No loader library: `xr_no_loader` (spec 58 § 2.3 step 1).
//! - A loader and no active runtime (no `active_runtime.json`): `xr_no_runtime` (spec 58 § 5.3);
//!   the loader answers `ERROR_RUNTIME_UNAVAILABLE` to the first call that needs a runtime.
//! - A loader and an active runtime: neither case can be observed here; the headset work item owns it.
//!
//! The probe drops its loader handle before it returns, so the plugin under test loads the library
//! on its own, exactly as it does without the probe.

/// The OpenXR install the probe found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoaderHost {
    /// The dynamic loader library is not found.
    Absent,
    /// The loader is found and reports `ERROR_RUNTIME_UNAVAILABLE`.
    NoRuntime,
    /// The loader is found and an active runtime answered, or failed some other way (the result).
    RuntimeAnswered(String),
}

impl LoaderHost {
    /// The code `last_error` and `set_option` must carry on this host, or `Err` with the reason the
    /// two no-session cases cannot be observed here.
    pub fn expected_code(&self) -> Result<&'static str, String> {
        match self {
            LoaderHost::Absent => Ok("xr_no_loader"),
            LoaderHost::NoRuntime => Ok("xr_no_runtime"),
            LoaderHost::RuntimeAnswered(result) => Err(format!(
                "this host has an OpenXR loader and its runtime answered ({result}); the no-loader and \
                 no-runtime cases cannot be observed here (a real runtime is the headset lane's run)"
            )),
        }
    }
}

/// Loads the dynamic OpenXR loader as `openxr_backend::open` does, asks it for its instance
/// extensions (the product's first call that needs a runtime), and drops it.
#[expect(
    unsafe_code,
    reason = "test probe: the same `Entry::load` the product calls, to tell a loader-present host from a \
              loader-absent one (docs/06-testing-and-ci.md § 14, regia_xr test-code row)"
)]
pub fn probe() -> LoaderHost {
    // SAFETY: as in `openxr_backend::open`: `Entry::load` dlopens the platform loader
    // (`libopenxr_loader.so.1`, `openxr_loader.dll`) and requires that library, if found, to export
    // the OpenXR core entry points, which every conformant loader does. A missing library is `Err`.
    let entry = match unsafe { openxr::Entry::load(&()) } {
        Ok(entry) => entry,
        Err(_) => return LoaderHost::Absent,
    };
    match entry.enumerate_extensions() {
        Err(err) if err == openxr::sys::Result::ERROR_RUNTIME_UNAVAILABLE => LoaderHost::NoRuntime,
        Err(other) => LoaderHost::RuntimeAnswered(other.to_string()),
        Ok(_) => LoaderHost::RuntimeAnswered("extensions enumerated".to_string()),
    }
}
