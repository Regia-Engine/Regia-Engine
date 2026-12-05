// SPDX-License-Identifier: MPL-2.0
//! Vulkan extension-name merge for the OpenXR graphics binding (spec 58 § 3.4, ADR-10502).
//!
//! The runtime and wgpu must share one `VkInstance` and one `VkDevice`
//! (`XR_KHR_vulkan_enable2`). wgpu-hal builds its own extension list and a callback may only
//! add names. [`merge_vulkan_extensions`] is that add, as a pure list: wgpu's names stay, in
//! wgpu's order, and each runtime name is appended once if it is not already there.

/// Merges the runtime's Vulkan extension names into wgpu's.
///
/// wgpu's names stay, in order. A runtime name already in that list is not repeated. Other
/// runtime names are appended in the runtime's order. Both input sets are subsets of the result.
#[must_use]
pub fn merge_vulkan_extensions<'a>(wgpu_set: &[&'a str], runtime_set: &[&'a str]) -> Vec<&'a str> {
    let mut merged = Vec::with_capacity(wgpu_set.len() + runtime_set.len());
    for name in wgpu_set.iter().chain(runtime_set.iter()) {
        if !merged.contains(name) {
            merged.push(*name);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::merge_vulkan_extensions;

    #[test]
    fn vulkan_extension_merge_keeps_wgpu_and_runtime_sets() {
        let wgpu = [
            "VK_KHR_surface",
            "VK_KHR_get_physical_device_properties2",
            "VK_EXT_debug_utils",
        ];
        let runtime = [
            "VK_KHR_get_physical_device_properties2",
            "VK_KHR_external_memory_capabilities",
            "VK_KHR_external_memory_capabilities",
            "VK_KHR_surface",
        ];
        let merged = merge_vulkan_extensions(&wgpu, &runtime);
        assert!(
            wgpu.iter().all(|name| merged.contains(name)),
            "wgpu's set was dropped: {merged:?}"
        );
        assert!(
            runtime.iter().all(|name| merged.contains(name)),
            "the runtime's set was dropped: {merged:?}"
        );
        assert_eq!(
            merged,
            vec![
                "VK_KHR_surface",
                "VK_KHR_get_physical_device_properties2",
                "VK_EXT_debug_utils",
                "VK_KHR_external_memory_capabilities",
            ]
        );
        assert_eq!(merge_vulkan_extensions(&wgpu, &[]), wgpu.to_vec());
        assert_eq!(merge_vulkan_extensions(&[], &["A", "A", "B"]), vec!["A", "B"]);
    }
}
