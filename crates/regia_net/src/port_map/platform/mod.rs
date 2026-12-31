// SPDX-License-Identifier: MPL-2.0
//! The default IPv4 gateway per operating system (ADR-8893; `docs/04-conventions.md` § 8). Each
//! backend exposes `default_gateway_v4`; the byte layouts are parsed in `port_map::route_table`.

#[cfg(any(target_os = "linux", target_os = "android"))]
mod linux;
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) use linux::default_gateway_v4;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(super) use windows::default_gateway_v4;

#[cfg(any(target_os = "freebsd", target_os = "macos", target_os = "ios"))]
mod bsd;
#[cfg(any(target_os = "freebsd", target_os = "macos", target_os = "ios"))]
pub(super) use bsd::default_gateway_v4;

#[cfg(not(any(unix, windows)))]
mod other;
#[cfg(not(any(unix, windows)))]
pub(super) use other::default_gateway_v4;
