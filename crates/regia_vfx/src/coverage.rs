// SPDX-License-Identifier: MPL-2.0
//! What the GPU effects context needs from a device, checked before anything is built.
//!
//! [`VfxGpu`](crate::gpu::VfxGpu) binds its whole particle pool in one compute stage and sizes
//! its buffers from the [`VfxProfile`]. A device that lacks one of the limits, downlevel
//! capabilities or target formats fails at the first pipeline or bind group, which leaves the
//! effects off. [`shortfalls`] lists every missing item instead; the runtime then declines the
//! GPU path as a whole and runs the effects on the CPU ([`crate::cpu_fallback`]).

use regia_render::RenderDevice;

use crate::gpu::{MAX_EMITTERS, MAX_SPAWN_JOBS, VfxProfile, layout, sort_list_size};

/// Storage buffers the simulation's bind group puts in one compute stage.
pub const SIM_STORAGE_BUFFERS: u32 = 14;

/// Threads of the largest compute workgroup (the radix sort's and the gather's).
pub const WORKGROUP_THREADS: u32 = 256;

/// Workgroup memory of the radix histogram: 2048 counters and two scalars, in bytes.
pub const WORKGROUP_BYTES: u32 = (2048 + 2) * 4;

/// One thing the GPU effects context needs and the device does not give.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VfxShortfall {
    /// The limit, downlevel capability or format, as `wgpu` names it.
    pub name: String,
    /// What the context needs (`1` for a capability or format).
    pub need: u64,
    /// What the device has (`0` for a missing capability or format).
    pub have: u64,
}

impl std::fmt::Display for VfxShortfall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.need == 1 && self.have == 0 {
            write!(f, "{} is missing", self.name)
        } else {
            write!(f, "{} is {}, needs {}", self.name, self.have, self.need)
        }
    }
}

/// What a device offers, as far as the effects context cares.
#[derive(Debug, Clone)]
pub struct VfxDeviceOffer {
    /// The device's limits (the ones it was created with, not the adapter's).
    pub limits: wgpu::Limits,
    /// The adapter's downlevel capabilities.
    pub downlevel: wgpu::DownlevelFlags,
    /// The colour formats effects draw into, and whether each can be a blended render target.
    pub formats: Vec<(wgpu::TextureFormat, bool)>,
}

impl VfxDeviceOffer {
    /// Reads the offer of `device` for drawing into `formats`.
    #[must_use]
    pub fn of(device: &RenderDevice, formats: &[wgpu::TextureFormat]) -> Self {
        Self {
            limits: device.device.limits(),
            downlevel: device.adapter.get_downlevel_capabilities().flags,
            formats: formats
                .iter()
                .map(|&format| (format, blends(&device.adapter, format)))
                .collect(),
        }
    }
}

/// Whether `format` can be a blended render target on `adapter`.
pub(crate) fn blends(adapter: &wgpu::Adapter, format: wgpu::TextureFormat) -> bool {
    let features = adapter.get_texture_format_features(format);
    features
        .allowed_usages
        .contains(wgpu::TextureUsages::RENDER_ATTACHMENT)
        && features
            .flags
            .contains(wgpu::TextureFormatFeatureFlags::BLENDABLE)
}

/// The size of the largest storage buffer the context creates for `profile`, in bytes.
#[must_use]
pub fn largest_buffer_bytes(profile: &VfxProfile) -> u64 {
    let capacity = u64::from(profile.particle_capacity) + u64::from(profile.child_capacity.clamp(16, 65_536));
    let slots = u32::try_from(capacity).unwrap_or(u32::MAX);
    [
        capacity * 16,
        // Three staged events per particle.
        3 * capacity * size_of::<layout::EventGpu>() as u64,
        4 * u64::from(sort_list_size(slots)) * 8,
        u64::from(MAX_EMITTERS) * size_of::<layout::EmitterGpu>() as u64,
        u64::from(MAX_SPAWN_JOBS) * size_of::<layout::SpawnJobGpu>() as u64,
    ]
    .into_iter()
    .max()
    .unwrap_or(0)
}

/// Everything `profile`'s GPU context needs that `offer` does not cover; empty when it can be
/// built. All of it is listed, not the first miss, so one log line names the whole gap.
#[must_use]
pub fn shortfalls(profile: &VfxProfile, offer: &VfxDeviceOffer) -> Vec<VfxShortfall> {
    let limits = &offer.limits;
    let largest = largest_buffer_bytes(profile);
    let sized = [
        (
            "max_storage_buffers_per_shader_stage",
            u64::from(SIM_STORAGE_BUFFERS),
            u64::from(limits.max_storage_buffers_per_shader_stage),
        ),
        (
            "max_storage_buffer_binding_size",
            largest,
            limits.max_storage_buffer_binding_size,
        ),
        ("max_buffer_size", largest, limits.max_buffer_size),
        (
            "max_compute_invocations_per_workgroup",
            u64::from(WORKGROUP_THREADS),
            u64::from(limits.max_compute_invocations_per_workgroup),
        ),
        (
            "max_compute_workgroup_size_x",
            u64::from(WORKGROUP_THREADS),
            u64::from(limits.max_compute_workgroup_size_x),
        ),
        (
            "max_compute_workgroup_storage_size",
            u64::from(WORKGROUP_BYTES),
            u64::from(limits.max_compute_workgroup_storage_size),
        ),
        (
            "max_texture_dimension_2d",
            u64::from(crate::atlas::FIREBALL_SHEET_WIDTH),
            u64::from(limits.max_texture_dimension_2d),
        ),
    ];
    let flags = [
        ("COMPUTE_SHADERS", wgpu::DownlevelFlags::COMPUTE_SHADERS),
        ("INDIRECT_EXECUTION", wgpu::DownlevelFlags::INDIRECT_EXECUTION),
        ("VERTEX_STORAGE", wgpu::DownlevelFlags::VERTEX_STORAGE),
    ];
    let missing = |name: String| VfxShortfall {
        name,
        need: 1,
        have: 0,
    };
    sized
        .into_iter()
        .filter(|&(_, need, have)| have < need)
        .map(|(name, need, have)| VfxShortfall {
            name: name.to_owned(),
            need,
            have,
        })
        .chain(
            flags
                .into_iter()
                .filter(|&(_, flag)| !offer.downlevel.contains(flag))
                .map(|(name, _)| missing(name.to_owned())),
        )
        .chain(
            offer
                .formats
                .iter()
                .filter(|&&(_, usable)| !usable)
                .map(|(format, _)| missing(format!("blending into {format:?}"))),
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn exact(profile: &VfxProfile) -> VfxDeviceOffer {
        let largest = largest_buffer_bytes(profile);
        VfxDeviceOffer {
            limits: wgpu::Limits {
                max_storage_buffers_per_shader_stage: SIM_STORAGE_BUFFERS,
                max_storage_buffer_binding_size: largest,
                max_buffer_size: largest,
                max_compute_invocations_per_workgroup: WORKGROUP_THREADS,
                max_compute_workgroup_size_x: WORKGROUP_THREADS,
                max_compute_workgroup_storage_size: WORKGROUP_BYTES,
                max_texture_dimension_2d: crate::atlas::FIREBALL_SHEET_WIDTH,
                ..wgpu::Limits::default()
            },
            downlevel: wgpu::DownlevelFlags::all(),
            formats: vec![(wgpu::TextureFormat::Rgba16Float, true)],
        }
    }

    #[test]
    fn a_device_with_exactly_the_needs_is_covered() {
        let profile = VfxProfile::default();
        assert_eq!(shortfalls(&profile, &exact(&profile)), Vec::new());
    }

    #[test]
    fn every_missing_item_is_listed_with_its_numbers() {
        let profile = VfxProfile::default();
        let mut offer = exact(&profile);
        offer.limits.max_storage_buffers_per_shader_stage -= 1;
        offer.limits.max_buffer_size -= 1;
        offer.downlevel.remove(wgpu::DownlevelFlags::VERTEX_STORAGE);
        offer.formats.push((wgpu::TextureFormat::Rgba32Float, false));
        let missing = shortfalls(&profile, &offer);
        let names: Vec<&str> = missing.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "max_storage_buffers_per_shader_stage",
                "max_buffer_size",
                "VERTEX_STORAGE",
                "blending into Rgba32Float",
            ]
        );
        assert_eq!(
            missing[0].to_string(),
            "max_storage_buffers_per_shader_stage is 13, needs 14"
        );
        assert_eq!(missing[2].to_string(), "VERTEX_STORAGE is missing");
    }

    #[test]
    fn a_smaller_pool_needs_a_smaller_buffer() {
        let big = VfxProfile::default();
        let small = VfxProfile {
            particle_capacity: 1024,
            child_capacity: 64,
            ..big
        };
        assert!(largest_buffer_bytes(&small) < largest_buffer_bytes(&big));
        assert_eq!(shortfalls(&small, &exact(&big)), Vec::new());
    }
}
