// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/wide4.c, src/wide8.c and src/contact_solver_wide.inl, MIT licence.
//! Wide SIMD solver primitives and contact solver.
//!
//! [`crate::Mode::Fast`] with `ExecConfig::wide_solver` on runs colored contacts through one
//! canonical wide arithmetic on every backend: platform SIMD lanes (`Sse2W4` / `Avx2W8` on
//! `x86_64`, `NeonW4` on `aarch64`) or the scalar-lane backends (`ScalarW4` / `ScalarW8`, no
//! intrinsics), single-threaded or across worker threads, with bit-identical results for every
//! width and worker count. [`crate::Mode::Strict`] and default Fast steps do not use this module;
//! they run the scalar reference solver.

pub(crate) mod contact;
pub(crate) mod dispatch;
pub mod lanes;
