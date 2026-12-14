// SPDX-License-Identifier: MPL-2.0
//! Browser clear-surface bring-up (ADR-11302), not the scene renderer's low tier.
//!
//! Create a surface asynchronously, insert it as a non-send resource, then install
//! [`WebClearPlugin`](crate::web::WebClearPlugin). Browser platform code lives behind
//! `platform/web.rs`.

pub use crate::platform::web::{
    WebBackend, WebClearPlugin, WebClearSurface, WebSurfaceError, WebSurfaceStats,
};
