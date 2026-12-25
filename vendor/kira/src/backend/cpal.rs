//! Plays audio using [cpal](https://crates.io/crates/cpal).

#![cfg_attr(docsrs, doc(cfg(feature = "cpal")))]

mod error;

pub use cpal;
pub use error::*;

use cpal::{Device, StreamConfig};

/// Settings for the cpal backend.
#[derive(Clone, Default)]
pub struct CpalBackendSettings {
	/// The output audio device to use. If [`None`], the default output
	/// device will be used.
	pub device: Option<Device>,
	/// A StreamConfig given by Cpal. If [`None`], the default supported
	/// config will be used. You can also get a supported config of your
	/// choosing using Cpal functions.
	pub config: Option<StreamConfig>,
	/// Regia patch (ADR-12393): called once on each output stream thread,
	/// from the stream's first data callback, before any audio is rendered
	/// there. Regia registers the thread with the OS scheduler here (MMCSS
	/// on Windows) and releases the registration when the thread ends.
	/// [`None`] calls nothing. Not used on wasm32.
	pub stream_thread_init: Option<fn()>,
}

#[cfg(target_arch = "wasm32")]
mod wasm;
#[cfg(target_arch = "wasm32")]
pub use wasm::CpalBackend;

#[cfg(not(target_arch = "wasm32"))]
mod desktop;
#[cfg(not(target_arch = "wasm32"))]
pub use desktop::CpalBackend;
// Regia patch (ADR-16176): live output stream threads, for lifecycle leak checks.
#[cfg(not(target_arch = "wasm32"))]
pub use desktop::live_stream_threads;
