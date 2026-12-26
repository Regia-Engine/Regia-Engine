//! Invalid-input probes for candidate error diagnostics.
use crate::{Backend, Mesh, Op, fixtures::grid_box};

/// A malformed operand and the face indices a diagnostic should identify.
pub struct Invalid {
    /// Stable probe name.
    pub name: &'static str,
    /// Malformed input.
    pub mesh: Mesh,
    /// Affected source triangles.
    pub faces: Vec<u32>,
}

/// Malformed meshes exercise errors rather than relying on backend preconditions.
pub fn cases() -> Vec<Invalid> {
    let base = grid_box([0.; 3], [1.; 3], [1; 3]);
    let mut open = base.clone();
    open.triangles.pop();
    open.faces.pop();
    let mut winding = base.clone();
    winding.triangles[0].swap(1, 2);
    let mut bad_index = base.clone();
    bad_index.triangles[0][0] = u32::MAX;
    let mut nonfinite = base.clone();
    nonfinite.positions[0][0] = f64::NAN;
    let mut degenerate = base;
    degenerate.positions[0] = degenerate.positions[1];
    vec![
        Invalid {
            name: "open_edges",
            mesh: open,
            faces: vec![10],
        },
        Invalid {
            name: "wrong_winding",
            mesh: winding,
            faces: vec![0],
        },
        Invalid {
            name: "bad_index",
            mesh: bad_index,
            faces: vec![0],
        },
        Invalid {
            name: "nonfinite",
            mesh: nonfinite,
            faces: vec![0],
        },
        Invalid {
            name: "degenerate",
            mesh: degenerate,
            faces: vec![0],
        },
    ]
}

/// Produce the backend's raw diagnostic, leaving face-detail assessment visible.
pub fn probe<B: Backend>(input: &Invalid) -> String {
    let other = grid_box([0.25; 3], [1.25; 3], [1; 3]);
    match std::panic::catch_unwind(|| B::boolean(&input.mesh, &other, Op::Union)) {
        Ok(Err(error)) => format!("ERROR {error}"),
        Ok(Ok(_)) => "INVALID ACCEPTED".into(),
        Err(_) => "PANIC".into(),
    }
}
