// SPDX-License-Identifier: MPL-2.0
//! iOS (spec 140): the Metal device's allocated size, as on macOS (ADR-5860, ADR-10913); no
//! thread-priority control, process start time or exit hook yet (UIKit ends the process itself).

/// No-op here (`false`): the sky worker keeps the default priority.
pub(crate) fn lower_current_thread_priority() -> bool {
    false
}

/// Not available here: the boot timeline counts from the renderer plugin's build instead.
pub(crate) fn process_age() -> Option<std::time::Duration> {
    None
}

/// Not registered here (`false`): the iOS clean exit runs from the runner's exit path
/// (ADR-10753), not from `atexit`.
pub(crate) fn at_exit(_hook: extern "C" fn()) -> bool {
    false
}

/// Whether the renderer keeps its first Vulkan instance until the process ends (ADR-5794):
/// `false` here: the renderer runs on Metal, which has no loader that unloads a driver.
pub(crate) fn keeps_vulkan_drivers_loaded() -> bool {
    false
}

/// `MTLDevice.currentAllocatedSize` of a Metal device: the bytes of every resource and heap the
/// device has allocated, driver-internal ones included (ADR-5860). On iOS this is the GPU part of
/// the process's memory footprint, the figure the jetsam limit counts (ADR-10913). `None` on
/// another backend.
#[allow(unsafe_code)]
pub(crate) fn device_allocated_bytes(device: &wgpu::Device) -> Option<u64> {
    use objc2_metal::MTLDevice as _;
    // SAFETY: the hal device guard is only read: one `currentAllocatedSize` property query on the
    // `MTLDevice` wgpu keeps alive (no object is created or released), and the guard is dropped
    // before this function returns.
    unsafe {
        let hal = device.as_hal::<wgpu::hal::api::Metal>()?;
        u64::try_from(hal.raw_device().currentAllocatedSize()).ok()
    }
}

/// Not macOS: the Metal ray-tracing rule reads the macOS version only (ADR-8896).
pub(crate) fn macos_system_version_plist() -> Option<String> {
    None
}

// The Objective-C runtime (every iOS process links it through UIKit).
// SAFETY: the declarations match `<objc/runtime.h>` and `<objc/message.h>`; `objc_msgSend` is only
// called after a transmute to the exact signature of the message sent.
#[allow(unsafe_code)]
#[link(name = "objc", kind = "dylib")]
unsafe extern "C" {
    fn objc_getClass(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn sel_registerName(name: *const std::ffi::c_char) -> *mut std::ffi::c_void;
    fn objc_msgSend();
}

/// Removes the `CAMetalLayer`s that earlier surfaces left in `window`'s view and returns how many
/// (ADR-10913). winit's iOS view is a plain `UIView`, so every `create_surface` adds a new
/// `CAMetalLayer` sublayer to the view's layer (raw-window-metal), and dropping the surface does
/// not remove it: the view kept every old layer and its drawables, about 27 MiB per suspend and
/// resume on an iPad (the device pass's 795 MiB to 1.43 GiB over a 25-cycle lifecycle drill).
/// Call it on the main thread right before a new surface is created for the window, when no
/// surface of the window is alive.
#[allow(unsafe_code)]
pub(crate) fn release_stale_metal_layers(window: &regia_platform::OsWindow) -> usize {
    use wgpu::rwh::{HasWindowHandle as _, RawWindowHandle};
    let Ok(handle) = window.window_handle() else {
        return 0;
    };
    let RawWindowHandle::UiKit(ui) = handle.as_raw() else {
        return 0;
    };
    // SAFETY: `ui_view` is the live `UIView` of a window this process owns, and the caller is on
    // the main thread (surface creation on iOS already requires it).
    unsafe { remove_metal_sublayers(ui.ui_view.as_ptr()) }
}

/// `removeFromSuperlayer` on every `CAMetalLayer` among `view.layer.sublayers`.
///
/// # Safety
/// `view` is a valid `UIView`, and the call is on the main thread (UIKit and the layer tree).
#[allow(unsafe_code)]
unsafe fn remove_metal_sublayers(view: *mut std::ffi::c_void) -> usize {
    type Object = *mut std::ffi::c_void;
    type Send0 = unsafe extern "C" fn(Object, Object) -> Object;
    type SendCount = unsafe extern "C" fn(Object, Object) -> usize;
    type SendIndex = unsafe extern "C" fn(Object, Object, usize) -> Object;
    type SendIsKind = unsafe extern "C" fn(Object, Object, Object) -> bool;
    type SendVoid = unsafe extern "C" fn(Object, Object);
    // SAFETY: the class and selector names are NUL-terminated; `objc_msgSend` is called through
    // the exact signatures of `-[UIView layer]` and `-[CALayer sublayers]` (no arguments, return
    // an object; `sublayers` is a copied array, so removing a layer does not change it),
    // `-[NSArray count]` (`NSUInteger`), `-[NSArray objectAtIndex:]` (`NSUInteger` argument),
    // `-[NSObject isKindOfClass:]` (a class; `BOOL`, C `bool` on arm64) and
    // `-[CALayer removeFromSuperlayer]` (no result), with non-null receivers only, on the main
    // thread (the caller's contract).
    unsafe {
        let metal_class = objc_getClass(c"CAMetalLayer".as_ptr());
        if metal_class.is_null() || view.is_null() {
            return 0;
        }
        let send0 = std::mem::transmute::<unsafe extern "C" fn(), Send0>(objc_msgSend);
        let count_of = std::mem::transmute::<unsafe extern "C" fn(), SendCount>(objc_msgSend);
        let at = std::mem::transmute::<unsafe extern "C" fn(), SendIndex>(objc_msgSend);
        let is_kind = std::mem::transmute::<unsafe extern "C" fn(), SendIsKind>(objc_msgSend);
        let remove = std::mem::transmute::<unsafe extern "C" fn(), SendVoid>(objc_msgSend);
        let root = send0(view, sel_registerName(c"layer".as_ptr()));
        if root.is_null() {
            return 0;
        }
        let sublayers = send0(root, sel_registerName(c"sublayers".as_ptr()));
        if sublayers.is_null() {
            return 0;
        }
        let count = count_of(sublayers, sel_registerName(c"count".as_ptr()));
        let mut removed = 0;
        for index in 0..count {
            let layer = at(sublayers, sel_registerName(c"objectAtIndex:".as_ptr()), index);
            if !layer.is_null() && is_kind(layer, sel_registerName(c"isKindOfClass:".as_ptr()), metal_class) {
                remove(layer, sel_registerName(c"removeFromSuperlayer".as_ptr()));
                removed += 1;
            }
        }
        removed
    }
}
