// SPDX-License-Identifier: MPL-2.0
//! Portable check of the Vulkan read-only depth store-op rule (ADR-13716): read-only depth/stencil
//! render passes use `VK_ATTACHMENT_STORE_OP_NONE` whenever the effective Vulkan version or an
//! enabled extension supports it, avoiding a `SYNC-HAZARD-WRITE-AFTER-WRITE` at
//! `vkCmdEndRenderPass` against the read-only pre-pass layout transition.

#[path = "../../../vendor/wgpu-hal/src/vulkan/regia_read_only_depth_store.rs"]
mod regia_read_only_depth_store;

use regia_read_only_depth_store::{supports_store_op_none, use_store_op_none};

const VK_1_1: u32 = (1 << 22) | (1 << 12);
const VK_1_2: u32 = (1 << 22) | (2 << 12);
const VK_1_3: u32 = (1 << 22) | (3 << 12);
const VK_1_4: u32 = (1 << 22) | (4 << 12);

/// Vulkan 1.3+ supports `VK_ATTACHMENT_STORE_OP_NONE` in core; Vulkan 1.1/1.2 require an enabled
/// extension (`VK_KHR_load_store_op_none`, `VK_EXT_load_store_op_none`, `VK_KHR_dynamic_rendering`,
/// or `VK_QCOM_render_pass_store_ops`).
#[test]
fn store_op_none_support_requires_vulkan_1_3_or_extension() {
    assert!(supports_store_op_none(VK_1_3, VK_1_3, false));
    assert!(supports_store_op_none(VK_1_4, VK_1_3, false));
    assert!(supports_store_op_none(VK_1_2, VK_1_3, true));
    assert!(supports_store_op_none(VK_1_1, VK_1_3, true));
    assert!(!supports_store_op_none(VK_1_2, VK_1_3, false));
    assert!(!supports_store_op_none(VK_1_1, VK_1_3, false));
}

/// Only a read-only depth/stencil layout on a supporting device overrides the store op to `NONE`;
/// writable depth attachments keep their mapped `STORE` / `DONT_CARE`.
#[test]
fn read_only_depth_layout_uses_store_op_none_only_when_supported() {
    assert!(use_store_op_none(true, true));
    assert!(!use_store_op_none(true, false));
    assert!(!use_store_op_none(false, true));
    assert!(!use_store_op_none(false, false));
}
