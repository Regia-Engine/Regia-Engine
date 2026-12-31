// SPDX-License-Identifier: MPL-2.0
//! Which paths name a golden image, and the refusal they get (the guard over whole
//! requests is in `golden_tools`).

use std::path::Path;

use serde_json::{Value, json};

use crate::jobs::reason_error;
use crate::protocol::{INVALID_PARAMS, RpcError};

/// The directory name that holds golden images.
pub const GOLDENS_DIR: &str = "goldens";

/// Whether a path, by its spelling, has a `goldens` component. Both separators count, case folds
/// (Windows and macOS file systems), and the trailing dots and spaces Windows strips do not hide it.
#[must_use]
pub fn names_golden(path: &str) -> bool {
    path.split(['/', '\\']).any(|part| {
        part.trim_end_matches(['.', ' '])
            .trim_start()
            .eq_ignore_ascii_case(GOLDENS_DIR)
    })
}

/// Whether `path`, resolved against `root` when it lies under it, is under a goldens directory: the
/// check for a path a handler built itself, or read from a file.
#[must_use]
pub fn under_goldens(root: &Path, path: &Path) -> bool {
    let shown = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
    names_golden(&shown)
}

/// The `golden_path_denied` error for `path`.
#[must_use]
pub fn golden_path_denied(path: &str) -> RpcError {
    let mut error = reason_error(
        INVALID_PARAMS,
        "F0002",
        "golden_path_denied",
        format!("{path} is under a goldens directory; only the owner changes goldens"),
    );
    if let Some(data) = error.data.as_mut().and_then(Value::as_object_mut) {
        data.insert(
            "hint".into(),
            json!("agent.golden_test reads a golden and agent.bless_golden proposes one: see book/agents/goldens.md"),
        );
    }
    error
}
