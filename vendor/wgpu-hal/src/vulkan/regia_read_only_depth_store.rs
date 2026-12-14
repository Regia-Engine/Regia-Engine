//! Regia patch (ADR-13716): read-only depth/stencil render-pass store op.
//!
//! When a wgpu render pass attaches depth/stencil read-only (`depth_ops: None`), `wgpu-core`
//! transitions the image into `VK_IMAGE_LAYOUT_DEPTH_STENCIL_READ_ONLY_OPTIMAL` with read-only
//! synchronization (`DEPTH_STENCIL_ATTACHMENT_READ | SHADER_READ`), while still passing
//! `AttachmentOps::STORE` because `wgpu_hal::AttachmentOps` has no `NONE` flag. Under Vulkan,
//! `VK_ATTACHMENT_STORE_OP_STORE` and `VK_ATTACHMENT_STORE_OP_DONT_CARE` perform a
//! `DEPTH_STENCIL_ATTACHMENT_WRITE` at `LATE_FRAGMENT_TESTS` during `vkCmdEndRenderPass`,
//! triggering VVL `SYNC-HAZARD-WRITE-AFTER-WRITE` against the pre-pass layout transition.
//! Using `VK_ATTACHMENT_STORE_OP_NONE` whenever supported eliminates that write access.
//! Original Regia code; `crates/regia_core/tests/vulkan_read_only_depth_store.rs` compiles this
//! file on its own.

/// True when the Vulkan device may set `VK_ATTACHMENT_STORE_OP_NONE` on a `VkAttachmentDescription`.
///
/// `VK_ATTACHMENT_STORE_OP_NONE` is core in Vulkan 1.3 (`min_api_version >= api_version_1_3`),
/// and is also valid on Vulkan 1.1/1.2 when `VK_KHR_load_store_op_none`,
/// `VK_EXT_load_store_op_none`, `VK_KHR_dynamic_rendering`, or `VK_QCOM_render_pass_store_ops`
/// is enabled.
#[must_use]
pub(crate) const fn supports_store_op_none(
    effective_api_version: u32,
    api_version_1_3: u32,
    extension_enabled: bool,
) -> bool {
    effective_api_version >= api_version_1_3 || extension_enabled
}

/// True when a depth/stencil attachment's `storeOp` and `stencilStoreOp` should be overridden to
/// `VK_ATTACHMENT_STORE_OP_NONE`.
#[must_use]
pub(crate) const fn use_store_op_none(is_read_only_layout: bool, store_op_none_supported: bool) -> bool {
    is_read_only_layout && store_op_none_supported
}
