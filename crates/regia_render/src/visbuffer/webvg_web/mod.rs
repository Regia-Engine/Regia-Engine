// SPDX-License-Identifier: MPL-2.0
//! The web visibility path: an opt-in WebGPU visibility pass for the web player
//! (`docs/specs/147-web-virtual-geometry.md` § 5, ADR-15788, ADR-16978). Off by default.
//!
//! # What it is built from
//!
//! - [`limits`]: the device gate. The path needs a WebGPU core device: compute, eight storage
//!   buffers per stage and the other § 5.2 minimums. A device below them reports `webvg_limits`
//!   and no visibility pipeline is created; the caller's frame stays on its existing path.
//! - [`status`]: the switch and what `render.get_webvg` reports ([`WebvgPath`], a resource).
//! - [`page`]: the arena layout of a decoded page and the decoder the stream scheduler calls.
//! - [`select`]: cluster selection on the CPU over a partly streamed pack. The native selection
//!   shader binds nine storage buffers, one more than a core device grants.
//! - [`draw`]: the cluster lists, the indirect draw (`firstInstance` 0) and the software dispatch.
//! - [`session`]: one open pack: stream pipeline, resident cluster records, residency floor.
//! - [`WebvgVisibility`]: the GPU side. Small clusters go through the compute raster of
//!   `vis_software.wgsl` (two `atomic<u32>` words per pixel, ADR-1887); it needs no 64-bit atomics,
//!   so it is the raster of this path and not a substitute for another one. Larger clusters go
//!   through the hardware raster of `vis_raster.wgsl`. Both write the native ID format.
//!
//! The pure parts hold no GPU type and compile for every target, `wasm32-unknown-unknown`
//! included. Nothing here runs unless a host turns the switch on, so a native frame is unchanged.

pub mod draw;
pub mod limits;
pub mod page;
pub mod select;
pub mod session;
pub mod status;

pub use super::gpu::webvg_raster::{WebvgFrame, WebvgTargets, WebvgVisibility, WebvgVisibilityError};
pub use draw::{
    WEBVG_CLUSTER_VERTICES, WEBVG_RASTER_STORAGE_BUFFERS, WEBVG_WEB_SHADERS, WebvgDrawArgs, WebvgDrawList,
    build_draw_list, declares_wide_atomic, web_cluster_capacity, web_cluster_list_entries,
    web_resolve_fallback, web_software_capacity, web_software_dispatch, web_state_words,
};
pub use limits::{
    WEBVG_BUFFER_BYTES, WEBVG_STORAGE_BINDING_BYTES, WEBVG_STORAGE_BUFFERS, WEBVG_WORKGROUP_INVOCATIONS,
    WEBVG_WORKGROUP_STORAGE_BYTES, WebvgLimit, WebvgLimitShortfall, WebvgLimitsReport, check_webvg_adapter,
    check_webvg_device, check_webvg_limits, limits_have_compute, request_webvg_device,
    webvg_device_descriptor, webvg_required_limits,
};
pub use page::{
    WEBVG_CLUSTER_WORDS, WEBVG_VERTEX_WORDS, WebvgArenaPageDecoder, arena_page_words, relocate_arena_page,
    stream_error_of, vertex_attribute_word,
};
pub use select::{
    WEBVG_MAX_SOFTWARE_PX, WEBVG_ROOT_ERROR, WebvgInstance, WebvgSelection, WebvgView, floor_error,
    in_floor_set, residency_floor, select_clusters,
};
pub use session::{WEBVG_REFINE_PAGES, WebvgPageUpload, WebvgSession};
pub use status::{WebvgBackend, WebvgPackSession, WebvgPath, WebvgStatus};

#[cfg(test)]
mod tests;
