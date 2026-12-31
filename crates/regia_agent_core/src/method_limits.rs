// SPDX-License-Identifier: MPL-2.0
//! Limits and param rows that a method and its contract or schema row both state.

use crate::schema::ParamSchema;

/// Most cells one `tilemap.paint` call may paint.
pub const MAX_PAINT_CELLS: u64 = 65_536;

/// Largest inline `.autotile.ron` text `tilemap.autotile_register` accepts (bytes).
pub const MAX_RULES_BYTES: usize = 1 << 20;

/// Most poses one push takes.
#[doc(hidden)]
pub const MAX_POSES: u64 = 240;

/// Longest time step of one pose, seconds.
#[doc(hidden)]
pub const MAX_DT: f64 = 1.0;

/// The optional parameter every call may carry: why the agent makes the call.
pub const REASON_PARAM: &str = "reason";

/// The parameters of both methods, read by `os_accessibility::simulate_param`.
pub const OS_ACCESSIBILITY_PARAMS: [ParamSchema; 2] = [
    ParamSchema {
        name: "simulate",
        kind: "object",
        required: false,
        description: "OS settings to act on in place of the real ones: { high_contrast?: bool, text_scale?: 0.25 to 10.0, reduced_motion?: bool }. A field left out or null counts as not reported by the OS.",
    },
    ParamSchema {
        name: "clear",
        kind: "boolean",
        required: false,
        description: "true ends the simulation and goes back to what the OS reports.",
    },
];
