// SPDX-License-Identifier: MIT
// SPDX-FileCopyrightText: 2026 Erin Catto
// Ported from Box3D (https://github.com/erincatto/box3d, commit c49bcc63b0a4adabab43042cdcafd6cf9d5cedf3),
// src/wide4.c, src/wide8.c and src/contact_solver_wide.inl, MIT licence.
//! Wide SIMD solver primitives and contact solver.
//!
//! Scalar row expression order is shared by isolated rows and every lane backend. Strict uses
//! `ScalarW4` on one thread without invoking the task executor. Fast selects scalar or hardware
//! lanes and worker count through execution settings. Contacts with several manifolds or hit events
//! retain scalar stages within their graph color; overflow remains serial and first.

pub(crate) mod contact;
pub(crate) mod dispatch;
pub mod lanes;
