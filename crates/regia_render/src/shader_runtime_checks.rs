// SPDX-License-Identifier: MPL-2.0
//! A/B knob for wgpu's shader runtime checks on the forward modules (ADR-10866).
//!
//! wgpu's checked `create_shader_module` has naga add an explicit bounds check to every buffer
//! and array access (`bounds_checks`) and a 64-bit counter to every loop (`force_loop_bounding`).
//! On DX12 naga writes a bounds-checked runtime-sized storage access as a `GetDimensions` plus a
//! clamp; on Vulkan it is an `OpArrayLength`. The forward pass costs 2.3x more GPU time on DX12
//! than on Vulkan on the Intel N150, with the same scene and bindless tier.
//! [`SHADER_RUNTIME_CHECKS_ENV`] creates the forward modules (`lab_forward.wgsl`, the
//! GPU-driven forward, and the other modules the frame renderer composes: shadow, depth,
//! transmit) with fewer checks, so one binary measures what the checks cost on each backend. **Measurement only:** a shader with an out-of-range index is undefined behaviour
//! without the checks. Unset (the default), every module keeps wgpu's full checks.

/// The environment variable: `bounds_off` (no added bounds checks), `loops_off` (no loop
/// counters) or `off` (neither). Anything else, or unset, keeps every check.
pub const SHADER_RUNTIME_CHECKS_ENV: &str = "REGIA_SHADER_RUNTIME_CHECKS";

/// Which checks a [`SHADER_RUNTIME_CHECKS_ENV`] value turns off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuntimeChecksOverride {
    /// `bounds_off`: no bounds checks added by naga; loop counters stay.
    BoundsOff,
    /// `loops_off`: no loop counters; bounds checks stay.
    LoopsOff,
    /// `off`: neither.
    Off,
}

impl RuntimeChecksOverride {
    /// The value's name, as the variable spells it and the log reports it.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::BoundsOff => "bounds_off",
            Self::LoopsOff => "loops_off",
            Self::Off => "off",
        }
    }

    /// wgpu's runtime checks for this override: every check of `checked()` except the ones the
    /// value names.
    #[must_use]
    pub fn checks(self) -> wgpu::ShaderRuntimeChecks {
        let mut checks = wgpu::ShaderRuntimeChecks::checked();
        if matches!(self, Self::BoundsOff | Self::Off) {
            checks.bounds_checks = false;
        }
        if matches!(self, Self::LoopsOff | Self::Off) {
            checks.force_loop_bounding = false;
        }
        checks
    }
}

/// Parses a [`SHADER_RUNTIME_CHECKS_ENV`] value (trimmed, ASCII case-insensitive); `None` keeps
/// every check.
#[must_use]
pub fn parse_runtime_checks(value: Option<&str>) -> Option<RuntimeChecksOverride> {
    let value = value?.trim();
    [
        RuntimeChecksOverride::BoundsOff,
        RuntimeChecksOverride::LoopsOff,
        RuntimeChecksOverride::Off,
    ]
    .into_iter()
    .find(|o| o.name().eq_ignore_ascii_case(value))
}

/// The process's override, read once.
#[must_use]
pub fn process_runtime_checks() -> Option<RuntimeChecksOverride> {
    static ONCE: std::sync::OnceLock<Option<RuntimeChecksOverride>> = std::sync::OnceLock::new();
    *ONCE.get_or_init(|| {
        let value = regia_core::brand::env_var(SHADER_RUNTIME_CHECKS_ENV).ok();
        let parsed = parse_runtime_checks(value.as_deref());
        if let Some(o) = parsed {
            tracing::warn!(
                target: "regia_render",
                "{SHADER_RUNTIME_CHECKS_ENV}={}: forward shaders without some wgpu runtime checks (measurement only)",
                o.name()
            );
        }
        parsed
    })
}

/// Creates a forward module: wgpu's checked `create_shader_module` unless
/// [`process_runtime_checks`] names an override.
#[allow(unsafe_code)] // ADR-10866: the opt-in A/B of wgpu's runtime checks needs the trusted entry point.
pub(crate) fn create_forward_module(
    device: &wgpu::Device,
    desc: wgpu::ShaderModuleDescriptor<'_>,
) -> wgpu::ShaderModule {
    crate::compile_budget::with_compile_slot(|| match process_runtime_checks() {
        None => device.create_shader_module(desc),
        // SAFETY: only reached when the user set `REGIA_SHADER_RUNTIME_CHECKS` for a measurement
        // run. The forward modules index their buffers within the sizes the renderer uploads, so
        // the checks removed here guard no access the engine makes; a bug that indexed out of
        // range would be undefined behaviour on the GPU for that run only.
        Some(o) => unsafe { device.create_shader_module_trusted(desc, o.checks()) },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_three_names_turn_checks_off() {
        assert_eq!(parse_runtime_checks(None), None);
        assert_eq!(parse_runtime_checks(Some("")), None);
        assert_eq!(parse_runtime_checks(Some("on")), None);
        assert_eq!(parse_runtime_checks(Some("1")), None);
        assert_eq!(
            parse_runtime_checks(Some(" Off ")),
            Some(RuntimeChecksOverride::Off)
        );
        assert_eq!(
            parse_runtime_checks(Some("bounds_off")),
            Some(RuntimeChecksOverride::BoundsOff)
        );
        assert_eq!(
            parse_runtime_checks(Some("LOOPS_OFF")),
            Some(RuntimeChecksOverride::LoopsOff)
        );
    }

    #[test]
    fn each_override_turns_off_only_what_it_names() {
        let full = wgpu::ShaderRuntimeChecks::checked();
        assert!(full.bounds_checks && full.force_loop_bounding);
        let b = RuntimeChecksOverride::BoundsOff.checks();
        assert!(!b.bounds_checks && b.force_loop_bounding);
        let l = RuntimeChecksOverride::LoopsOff.checks();
        assert!(l.bounds_checks && !l.force_loop_bounding);
        let o = RuntimeChecksOverride::Off.checks();
        assert!(!o.bounds_checks && !o.force_loop_bounding);
        for c in [b, l, o] {
            assert_eq!(c.int_div_checks, full.int_div_checks, "other checks stay");
            assert_eq!(
                c.ray_query_initialization_tracking,
                full.ray_query_initialization_tracking
            );
        }
        for o in [
            RuntimeChecksOverride::BoundsOff,
            RuntimeChecksOverride::LoopsOff,
            RuntimeChecksOverride::Off,
        ] {
            assert_eq!(parse_runtime_checks(Some(o.name())), Some(o));
        }
    }
}
