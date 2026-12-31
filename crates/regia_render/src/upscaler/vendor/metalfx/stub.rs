// SPDX-License-Identifier: MPL-2.0
//! The MetalFX calls of a build without the binding: no device supports a scaler, so none of these
//! types ever has a value.
use super::{SpatialDesc, Support, TemporalDesc, TemporalInputs};

pub(super) fn support(_device: &wgpu::Device) -> Option<Support> {
    None
}

pub(super) enum TemporalScaler {}

impl TemporalScaler {
    pub(super) fn create(_device: &wgpu::Device, desc: &TemporalDesc) -> Result<Self, String> {
        Err(format!("not in this build ({desc:?})"))
    }

    pub(super) fn encode(
        &self,
        _device: &wgpu::Device,
        _inputs: &TemporalInputs<'_>,
    ) -> Result<wgpu::CommandBuffer, String> {
        match *self {}
    }
}

pub(super) enum SpatialScaler {}

impl SpatialScaler {
    pub(super) fn create(_device: &wgpu::Device, desc: &SpatialDesc) -> Result<Self, String> {
        Err(format!("not in this build ({desc:?})"))
    }

    pub(super) fn encode(
        &self,
        _device: &wgpu::Device,
        _color: &wgpu::Texture,
        _output: &wgpu::Texture,
    ) -> Result<wgpu::CommandBuffer, String> {
        match *self {}
    }
}
