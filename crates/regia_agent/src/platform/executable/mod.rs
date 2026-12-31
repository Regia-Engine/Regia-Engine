// SPDX-License-Identifier: MPL-2.0
//! Executable-file checks for render-out program discovery, selected behind the platform seam.

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::is_executable_file;

#[cfg(not(unix))]
mod other;
#[cfg(not(unix))]
pub(crate) use other::is_executable_file;

#[cfg(any(windows, test))]
mod windows;
#[cfg(any(windows, test))]
pub(crate) use windows::find_windows_program;
