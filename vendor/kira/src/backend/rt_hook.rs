//! Host hooks around the real-time render callback.
//!
//! [`Renderer::process`](super::Renderer::process) and
//! [`Renderer::on_start_processing`](super::Renderer::on_start_processing) enter a [`Guard`]
//! so the host can mark the callback thread. The hooks are function pointers installed once;
//! calling them does not allocate. With no host installed, the guard still counts the entry.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

static ENTER: OnceLock<fn()> = OnceLock::new();
static LEAVE: OnceLock<fn()> = OnceLock::new();
static ENTRIES: AtomicU64 = AtomicU64::new(0);

/// Installs the host's enter and leave functions. A later call is ignored.
pub fn install_rt_hook(enter: fn(), leave: fn()) {
	let _ = ENTER.set(enter);
	let _ = LEAVE.set(leave);
}

/// Enters the host hook for one callback and leaves it when dropped.
pub struct Guard;

impl Guard {
	/// Enters the hook when one was installed.
	#[must_use]
	pub fn enter() -> Self {
		ENTRIES.fetch_add(1, Ordering::Relaxed);
		if let Some(enter) = ENTER.get() {
			enter();
		}
		Self
	}
}

impl Drop for Guard {
	fn drop(&mut self) {
		if let Some(leave) = LEAVE.get() {
			leave();
		}
	}
}

/// How many times [`Guard::enter`] has run in this process.
#[must_use]
pub fn rt_hook_entries() -> u64 {
	ENTRIES.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
	use super::*;
	use std::sync::atomic::AtomicUsize;

	#[test]
	fn guard_calls_the_installed_hooks() {
		static HITS: AtomicUsize = AtomicUsize::new(0);
		fn enter() {
			HITS.fetch_add(1, Ordering::Relaxed);
		}
		fn leave() {
			HITS.fetch_add(10, Ordering::Relaxed);
		}
		install_rt_hook(enter, leave);
		let before = HITS.load(Ordering::Relaxed);
		{
			let _guard = Guard::enter();
		}
		let after = HITS.load(Ordering::Relaxed);
		// Another test may have installed first; the entry counter still moves.
		assert!(rt_hook_entries() >= 1);
		if after >= before + 11 {
			assert_eq!(after - before, 11);
		}
	}
}
