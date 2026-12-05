// SPDX-License-Identifier: MPL-2.0
//! OpenXR Vulkan interop (spec 58 § 3.4, ADR-10502).
//!
//! The runtime must see the same `VkInstance` and `VkDevice` wgpu renders with
//! (`XR_KHR_vulkan_enable2`), and a runtime swapchain `VkImage` must become a wgpu texture.
//! wgpu 30.0.1 exposes that through wgpu-hal: `Instance::init_with_callback`,
//! `Adapter::open_with_callback`, `Device::texture_from_raw` and
//! `Device::create_texture_from_hal`.
//!
//! This module does not open an OpenXR session. The headset work item adopts
//! [`SharedVulkanSession`] as the render device.

use std::ffi::{CStr, CString};
use std::sync::Mutex;

use crate::RenderError;

/// One `VkInstance` and `VkDevice` for wgpu and an OpenXR runtime.
///
/// `instance_extensions` is the list the instance actually enabled (wgpu's names first).
/// `device_extensions` is the list handed to device creation: wgpu's required device
/// extensions, then each runtime name that was not already there. A successful open means
/// Vulkan accepted that device list. wgpu-hal does not expose the enabled device-extension
/// list after creation.
///
/// Create this session under the loader-list lock and use it as the render device
/// ([`SharedVulkanSession::into_render_device`]). A second device beside the window device
/// walks the Vulkan loader's lists from two places (ADR-2113).
#[derive(Debug)]
pub struct SharedVulkanSession {
    /// The wgpu instance wrapped around the shared Vulkan instance.
    pub instance: wgpu::Instance,
    /// The adapter the device was opened on.
    pub adapter: wgpu::Adapter,
    /// The logical device.
    pub device: wgpu::Device,
    /// The device's queue.
    pub queue: wgpu::Queue,
    /// Instance extensions actually enabled, wgpu's names first.
    pub instance_extensions: Vec<String>,
    /// Device extensions requested at `vkCreateDevice` (wgpu's required set, then the runtime's
    /// additions). Success of the open means the driver accepted them.
    pub device_extensions: Vec<String>,
}

impl SharedVulkanSession {
    /// Turns this session into the engine's render device.
    ///
    /// The headset path should render with this device. Capabilities are read from the adapter
    /// and device this session already opened.
    #[must_use]
    pub fn into_render_device(self) -> crate::RenderDevice {
        let capabilities = crate::RenderCapabilities::from_adapter(&self.adapter, &self.device);
        crate::RenderDevice::from_parts(self.instance, self.adapter, self.device, self.queue, capabilities)
    }
}

/// Extension names leaked once so a wgpu-hal callback can hold `&'static CStr`.
///
/// wgpu-hal's create callbacks only accept `'static` name pointers, and they may only add
/// names. Each distinct name is leaked for the process; a repeated name returns the same
/// pointer.
static LEAKED_EXTENSIONS: Mutex<Vec<(&'static str, &'static CStr)>> = Mutex::new(Vec::new());

fn leak_extension_name(name: &str) -> Result<&'static CStr, RenderError> {
    if name.is_empty() {
        return Err(RenderError::Readback("a Vulkan extension name is empty".into()));
    }
    if name.as_bytes().contains(&0) {
        return Err(RenderError::Readback(
            "a Vulkan extension name contains a nul".into(),
        ));
    }
    let mut cache = LEAKED_EXTENSIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((_, leaked)) = cache.iter().find(|(stored, _)| *stored == name) {
        return Ok(*leaked);
    }
    let stored: &'static str = Box::leak(name.to_owned().into_boxed_str());
    let cstring = match CString::new(stored) {
        Ok(value) => value,
        Err(_) => {
            return Err(RenderError::Readback(
                "a Vulkan extension name contains a nul".into(),
            ));
        }
    };
    let leaked: &'static CStr = Box::leak(cstring.into_boxed_c_str());
    cache.push((stored, leaked));
    Ok(leaked)
}

fn leak_names(names: &[&str]) -> Result<Vec<&'static CStr>, RenderError> {
    let mut leaked = Vec::with_capacity(names.len());
    for name in names {
        leaked.push(leak_extension_name(name)?);
    }
    Ok(leaked)
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
fn push_if_absent(list: &mut Vec<&'static CStr>, name: &'static CStr) {
    if !list.contains(&name) {
        list.push(name);
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
fn owned_names(names: &[&CStr]) -> Vec<String> {
    names
        .iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

/// Opens a Vulkan instance and device with the runtime's extension names added to wgpu's.
///
/// wgpu's names stay. Each runtime name is appended when it is not already in that list.
/// An unsupported name fails the create. The call takes the process loader-list lock for
/// the instance and the device (ADR-2113).
///
/// The device requests [`crate::baseline_optional_features`] of what the adapter offers, and
/// the adapter's limits, so [`SharedVulkanSession::into_render_device`] can render. Bindless,
/// pipeline-cache and ray-query extras stay on the window path until the headset work item folds
/// them into this open.
///
/// # Errors
///
/// An empty name or a name with an interior nul, no Vulkan adapter, a refused instance or
/// device, or a target that has no Vulkan backend.
pub fn open_vulkan_device_with_runtime_extensions(
    instance_extensions: &[&str],
    device_extensions: &[&str],
) -> Result<SharedVulkanSession, RenderError> {
    let instance_exts = leak_names(instance_extensions)?;
    let device_exts = leak_names(device_extensions)?;
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
    {
        crate::device::with_loader_list_lock(|| open_locked(instance_exts, device_exts))
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "android")))]
    {
        let _ = (instance_exts, device_exts);
        Err(RenderError::Readback(
            "vulkan interop is not built for this target".into(),
        ))
    }
}

/// Wraps a runtime swapchain `VkImage` as a wgpu texture.
///
/// `image_handle` is `VkImage::as_raw`. The image is `R8G8B8A8_UNORM`, one 2D mip, one layer,
/// one sample, and usable as a color attachment and a copy source. Memory stays external:
/// wgpu does not free the image. `drop_image` runs when the returned texture is dropped, and
/// that is when the caller may destroy the image and its memory.
///
/// The texture's initial state is uninitialized. A clear or a render pass must write it
/// before a read.
///
/// # Errors
///
/// A zero handle, a zero extent, a device that is not Vulkan, or a target with no Vulkan backend.
pub fn wrap_external_vk_image(
    device: &wgpu::Device,
    image_handle: u64,
    extent: (u32, u32),
    drop_image: Box<dyn FnOnce() + Send + Sync + 'static>,
) -> Result<wgpu::Texture, RenderError> {
    if image_handle == 0 || extent.0 == 0 || extent.1 == 0 {
        return Err(RenderError::Readback(
            "an external VkImage needs a non-zero handle and extent".into(),
        ));
    }
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
    {
        wrap_vulkan(device, image_handle, extent, drop_image)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "android")))]
    {
        let _ = (device, drop_image);
        Err(RenderError::Readback(
            "vulkan interop is not built for this target".into(),
        ))
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
#[allow(unsafe_code)]
fn open_locked(
    instance_exts: Vec<&'static CStr>,
    device_exts: Vec<&'static CStr>,
) -> Result<SharedVulkanSession, RenderError> {
    let wgpu_desc = wgpu::InstanceDescriptor {
        flags: crate::device::instance_flags(),
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    };
    let hal_desc = wgpu::hal::InstanceDescriptor {
        name: "regia-xr",
        flags: wgpu_desc.flags,
        memory_budget_thresholds: wgpu_desc.memory_budget_thresholds,
        backend_options: wgpu_desc.backend_options,
        telemetry: None,
        display: None,
    };
    // SAFETY: the callback only appends `'static` extension names and removes nothing.
    // `init_with_callback` starts from wgpu's own set. `from_hal` takes ownership of that
    // instance. The adapter guard is dropped before `create_device_from_hal`. The device is
    // opened with the engine's baseline features and the adapter's limits, which are a subset
    // of what `open_with_callback` enabled. The loader-list lock is held by the caller.
    unsafe {
        let instance_callback: Box<wgpu::hal::vulkan::CreateInstanceCallback<'static>> =
            Box::new(move |args| {
                for name in &instance_exts {
                    push_if_absent(args.extensions, name);
                }
            });
        let hal_instance =
            wgpu::hal::vulkan::Instance::init_with_callback(&hal_desc, Some(instance_callback))
                .map_err(|err| RenderError::Readback(format!("vulkan instance: {err}")))?;
        let instance = wgpu::Instance::from_hal::<wgpu::hal::api::Vulkan>(hal_instance);
        let instance_extensions = {
            let Some(hal) = instance.as_hal::<wgpu::hal::api::Vulkan>() else {
                return Err(RenderError::Readback("the new instance is not Vulkan".into()));
            };
            owned_names(hal.shared_instance().extensions())
        };
        let adapters = regia_core::tasks::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN));
        let Some(adapter) = adapters.into_iter().next() else {
            return Err(RenderError::Readback("no Vulkan adapter".into()));
        };
        let features = crate::baseline_optional_features(adapter.features());
        let limits = adapter.limits();
        let memory_hints = crate::device::device_memory_hints(&adapter.get_info());
        let Some(hal_adapter) = adapter.as_hal::<wgpu::hal::api::Vulkan>() else {
            return Err(RenderError::Readback("the adapter is not Vulkan".into()));
        };
        let mut device_extensions = owned_names(&hal_adapter.required_device_extensions(features));
        for name in &device_exts {
            let text = name.to_string_lossy();
            if !device_extensions.iter().any(|have| have == text.as_ref()) {
                device_extensions.push(text.into_owned());
            }
        }
        let device_callback: Box<wgpu::hal::vulkan::CreateDeviceCallback<'static>> = Box::new(move |args| {
            for name in &device_exts {
                push_if_absent(args.extensions, name);
            }
        });
        let open = hal_adapter
            .open_with_callback(features, &limits, &memory_hints, Some(device_callback))
            .map_err(|err| RenderError::Readback(format!("vulkan device: {err}")))?;
        drop(hal_adapter);
        let descriptor = wgpu::DeviceDescriptor {
            label: Some("regia-xr-vulkan"),
            required_features: features,
            required_limits: limits,
            memory_hints,
            ..Default::default()
        };
        let (device, queue) = adapter
            .create_device_from_hal::<wgpu::hal::api::Vulkan>(open, &descriptor)
            .map_err(RenderError::RequestDevice)?;
        Ok(SharedVulkanSession {
            instance,
            adapter,
            device,
            queue,
            instance_extensions,
            device_extensions,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
#[allow(unsafe_code)]
fn wrap_vulkan(
    device: &wgpu::Device,
    image_handle: u64,
    extent: (u32, u32),
    drop_image: Box<dyn FnOnce() + Send + Sync + 'static>,
) -> Result<wgpu::Texture, RenderError> {
    use ash::vk::{self, Handle};

    let size = wgpu::Extent3d {
        width: extent.0,
        height: extent.1,
        depth_or_array_layers: 1,
    };
    let hal_desc = wgpu::hal::TextureDescriptor {
        label: Some("xr swapchain image"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUses::COLOR_TARGET | wgpu::TextureUses::COPY_SRC,
        memory_flags: wgpu::hal::MemoryFlags::empty(),
        view_formats: Vec::new(),
    };
    let wgpu_desc = wgpu::TextureDescriptor {
        label: Some("xr swapchain image"),
        size,
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rgba8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
        view_formats: &[],
    };
    // SAFETY: `image_handle` is a VkImage of this device. `TextureMemory::External` and
    // `drop_image` keep wgpu from destroying it; the callback runs when the wgpu texture
    // drops, and the image stays valid until then. The hal guard is dropped before
    // `create_texture_from_hal`. The layout is undefined, so the initial state is
    // uninitialized and the first use must overwrite the image.
    let texture = unsafe {
        let Some(hal) = device.as_hal::<wgpu::hal::api::Vulkan>() else {
            return Err(RenderError::Readback("the device is not a Vulkan device".into()));
        };
        let image = vk::Image::from_raw(image_handle);
        let hal_texture = hal.texture_from_raw(
            image,
            &hal_desc,
            Some(drop_image),
            wgpu::hal::vulkan::TextureMemory::External,
        );
        drop(hal);
        device.create_texture_from_hal::<wgpu::hal::api::Vulkan>(
            hal_texture,
            &wgpu_desc,
            wgpu::TextureUses::UNINITIALIZED,
        )
    };
    Ok(texture)
}

#[cfg(test)]
mod tests {
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
    #[test]
    fn wrap_external_vkimage_as_wgpu_texture() {
        let gpu = match crate::RenderDevice::headless() {
            Ok(device) => device,
            Err(error) => {
                eprintln!("wrap_external_vkimage_as_wgpu_texture: no adapter ({error})");
                return;
            }
        };
        assert_eq!(
            gpu.adapter.get_info().backend,
            wgpu::Backend::Vulkan,
            "the wrap test needs a Vulkan adapter"
        );
        let (handle, drop_image) = allocate_color_image(&gpu.device, 4, 4);
        let texture = super::wrap_external_vk_image(&gpu.device, handle, (4, 4), drop_image)
            .expect("wrap the external VkImage");
        clear_green(&gpu.device, &gpu.queue, &texture);
        let pixels = crate::frame::read_rgba8(&gpu.device, &gpu.queue, &texture, 4, 4)
            .expect("read the wrapped image back");
        let (texels, rest) = pixels.as_chunks::<4>();
        assert!(rest.is_empty(), "readback length is not a multiple of 4");
        assert_eq!(texels.len(), 16);
        assert!(
            texels.iter().all(|texel| *texel == [0, 255, 0, 255]),
            "clear of the wrapped image did not read back green: {texels:?}"
        );
    }

    /// A device-local `R8G8B8A8_UNORM` image created on `device`'s Vulkan device.
    /// The callback destroys it. wgpu must not.
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
    #[allow(unsafe_code)]
    fn allocate_color_image(
        device: &wgpu::Device,
        width: u32,
        height: u32,
    ) -> (u64, Box<dyn FnOnce() + Send + Sync>) {
        use ash::vk::{self, Handle};

        // SAFETY: the guard is only used to create one image on this live device and to clone
        // the raw device handle into the drop callback. The guard drops before the image is
        // wrapped, and the image stays valid until that callback runs.
        let hal = unsafe { device.as_hal::<wgpu::hal::api::Vulkan>() }.expect("Vulkan device for the image");
        let raw = hal.raw_device().clone();
        let physical = hal.raw_physical_device();
        let instance = hal.shared_instance().raw_instance().clone();
        let info = vk::ImageCreateInfo::default()
            .image_type(vk::ImageType::TYPE_2D)
            .format(vk::Format::R8G8B8A8_UNORM)
            .extent(vk::Extent3D {
                width,
                height,
                depth: 1,
            })
            .mip_levels(1)
            .array_layers(1)
            .samples(vk::SampleCountFlags::TYPE_1)
            .tiling(vk::ImageTiling::OPTIMAL)
            .usage(vk::ImageUsageFlags::COLOR_ATTACHMENT | vk::ImageUsageFlags::TRANSFER_SRC)
            .sharing_mode(vk::SharingMode::EXCLUSIVE)
            .initial_layout(vk::ImageLayout::UNDEFINED);
        // SAFETY: `raw` is the device the guard borrowed, and `info` is a complete 2D image
        // create-info with no external pointer.
        let image = unsafe { raw.create_image(&info, None) }.expect("vkCreateImage");
        // SAFETY: `image` was just created on `raw` and has not been destroyed.
        let requirements = unsafe { raw.get_image_memory_requirements(image) };
        // SAFETY: `physical` belongs to `instance`, which owns this device.
        let properties = unsafe { instance.get_physical_device_memory_properties(physical) };
        let type_index = (0..properties.memory_type_count)
            .find(|index| {
                let bit = 1u32 << index;
                requirements.memory_type_bits & bit != 0
                    && properties.memory_types[*index as usize]
                        .property_flags
                        .contains(vk::MemoryPropertyFlags::DEVICE_LOCAL)
            })
            .expect("a device-local memory type for the image");
        let alloc = vk::MemoryAllocateInfo::default()
            .allocation_size(requirements.size)
            .memory_type_index(type_index);
        // SAFETY: `alloc` names a memory type from this device's properties and a size from
        // this image's requirements.
        let memory = unsafe { raw.allocate_memory(&alloc, None) }.expect("vkAllocateMemory");
        // SAFETY: `memory` is device-local and large enough; `image` is not bound yet.
        unsafe { raw.bind_image_memory(image, memory, 0) }.expect("vkBindImageMemory");
        let handle = image.as_raw();
        let drop_image: Box<dyn FnOnce() + Send + Sync> = Box::new(move || {
            // SAFETY: the wgpu texture that wrapped `image` has been dropped, so the device
            // no longer uses it. `memory` is the allocation bound to that image.
            unsafe {
                raw.destroy_image(image, None);
                raw.free_memory(memory, None);
            }
        });
        (handle, drop_image)
    }

    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
    fn clear_green(device: &wgpu::Device, queue: &wgpu::Queue, texture: &wgpu::Texture) {
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("xr wrap clear"),
        });
        {
            let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("xr wrap clear"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.0,
                            g: 1.0,
                            b: 0.0,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
        }
        queue.submit([encoder.finish()]);
    }

    #[test]
    fn an_empty_extension_name_is_refused() {
        let err = super::open_vulkan_device_with_runtime_extensions(&[""], &[])
            .expect_err("an empty name is not an extension");
        assert!(err.to_string().contains("empty"), "{err}");
        let err = super::open_vulkan_device_with_runtime_extensions(&["VK_KHR_\0nope"], &[])
            .expect_err("a nul in a name is not an extension");
        assert!(err.to_string().contains("nul"), "{err}");
    }

    /// The runtime's instance extension is enabled beside wgpu's, and wgpu's name stays earlier.
    #[cfg(any(target_os = "linux", target_os = "windows", target_os = "android"))]
    #[test]
    fn open_keeps_wgpu_extensions_and_appends_the_runtime_name() {
        let session = match super::open_vulkan_device_with_runtime_extensions(
            &["VK_KHR_external_memory_capabilities"],
            &[],
        ) {
            Ok(session) => session,
            Err(error) => {
                let text = error.to_string();
                if text.contains("no Vulkan adapter") || text.contains("missing Vulkan") {
                    eprintln!("open_keeps_wgpu_extensions: {error}");
                    return;
                }
                panic!("open failed: {error}");
            }
        };
        let ext = &session.instance_extensions;
        let wgpu_at = ext
            .iter()
            .position(|name| name == "VK_KHR_get_physical_device_properties2");
        let runtime_at = ext
            .iter()
            .position(|name| name == "VK_KHR_external_memory_capabilities");
        assert!(wgpu_at.is_some(), "wgpu instance extension missing: {ext:?}");
        assert!(
            runtime_at.is_some(),
            "runtime instance extension missing: {ext:?}"
        );
        assert!(
            wgpu_at.is_some_and(|wgpu| runtime_at.is_some_and(|runtime| wgpu < runtime)),
            "wgpu's name is not before the runtime's: {ext:?}"
        );
    }
}
