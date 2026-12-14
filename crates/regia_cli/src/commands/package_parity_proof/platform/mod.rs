// SPDX-License-Identifier: MPL-2.0
//! Process isolation and cleanup seam for parity captures.
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(super) use unix::{isolate, kill_tree, shell};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::{isolate, kill_tree, shell};
#[cfg(not(any(unix, windows)))]
mod portable;
#[cfg(not(any(unix, windows)))]
pub(super) use portable::{isolate, kill_tree, shell};
