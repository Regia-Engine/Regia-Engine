//! Optional observation of pipeline creation and its dependencies.
//!
//! Resource identities are valid only within a live device. Consumers resolve the
//! references at creation time, before an object can be dropped and its address reused.

use crate::{
    BindGroupLayoutDescriptor, ComputePipelineDescriptor, DynBindGroupLayout, DynPipelineCache,
    DynPipelineLayout, DynShaderModule, PipelineLayoutDescriptor, RenderPipelineDescriptor, ShaderInput,
    ShaderModuleDescriptor,
};

/// Lifetime-bound identities for the layouts, modules and device in an observation.
pub fn identity<T: ?Sized>(value: &T) -> usize {
    core::ptr::from_ref(value).cast::<()>().addr()
}

/// Observes only pipeline descriptors. Buffer and texture data never pass through this interface.
pub trait Observer: Sync + Send {
    /// Whether a packaging session is collecting descriptors.
    fn active(&self) -> bool;
    /// Associates the returned layout with its entries.
    fn group(&self, device: usize, id: usize, desc: &BindGroupLayoutDescriptor<'_>);
    /// Associates the returned pipeline layout with its groups.
    fn layout(&self, device: usize, id: usize, desc: &PipelineLayoutDescriptor<'_, dyn DynBindGroupLayout>);
    /// Saves the input before the backend consumes it. The token is passed to `module` on success.
    fn shader(&self, device: usize, desc: &ShaderModuleDescriptor<'_>, input: &ShaderInput<'_>) -> u64;
    /// Associates a successfully created module with its saved input.
    fn module(&self, device: usize, id: usize, token: u64);
    /// Observes a successful render pipeline creation.
    fn render(
        &self,
        device: usize,
        desc: &RenderPipelineDescriptor<'_, dyn DynPipelineLayout, dyn DynShaderModule, dyn DynPipelineCache>,
    );
    /// Observes a successful compute pipeline creation.
    fn compute(
        &self,
        device: usize,
        desc: &ComputePipelineDescriptor<
            '_,
            dyn DynPipelineLayout,
            dyn DynShaderModule,
            dyn DynPipelineCache,
        >,
    );
    /// The capture includes a pipeline family outside the render/compute descriptor set.
    fn unsupported(&self, device: usize, family: &'static str);
}

#[cfg(any(dx12, gles_with_std, metal, vulkan))]
static OBSERVER: std::sync::OnceLock<&'static dyn Observer> = std::sync::OnceLock::new();

/// Installs the process's observer before a capture device is created.
#[cfg(any(dx12, gles_with_std, metal, vulkan))]
pub fn install(observer: &'static dyn Observer) {
    let _ = OBSERVER.set(observer);
}

pub(crate) fn active() -> Option<&'static dyn Observer> {
    #[cfg(any(dx12, gles_with_std, metal, vulkan))]
    {
        OBSERVER.get().copied().filter(|observer| observer.active())
    }
    #[cfg(not(any(dx12, gles_with_std, metal, vulkan)))]
    None
}
