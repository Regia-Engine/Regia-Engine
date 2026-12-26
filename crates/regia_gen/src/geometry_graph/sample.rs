// SPDX-License-Identifier: MPL-2.0
//! Twelve-node scattered-rock terrain example.

use super::{Graph, Node, NodeOp};
use std::collections::BTreeMap;
impl Graph {
    /// A twelve-node terrain patch with seeded surface scatter and realized rock instances.
    /// Node seven controls rock scale; editing it reruns nodes seven through twelve only.
    pub fn scattered_rocks() -> Self {
        let definitions = [
            (
                NodeOp::Grid {
                    size: [8.0, 8.0],
                    cells: [8, 8],
                },
                vec![],
            ),
            (
                NodeOp::Extrude {
                    faces: vec![],
                    offset: [0.0, 0.0, 0.6],
                },
                vec![("mesh", 1)],
            ),
            (
                NodeOp::NoiseField {
                    seed: 42,
                    frequency: 0.4,
                    amplitude: [0.0, 0.0, 0.25],
                },
                vec![],
            ),
            (
                NodeOp::SetPosition { offset: true },
                vec![("mesh", 2), ("field", 3)],
            ),
            (
                NodeOp::Scatter {
                    count: 24,
                    seed: 2026,
                },
                vec![("mesh", 4)],
            ),
            (
                NodeOp::Sphere {
                    radius: 1.0,
                    segments: 8,
                    rings: 4,
                },
                vec![],
            ),
            (
                NodeOp::Transform {
                    translation: [0.0, 0.0, 0.15],
                    rotation: [0.2, 0.1, 0.0],
                    scale: [0.3, 0.25, 0.4],
                },
                vec![("mesh", 6)],
            ),
            (NodeOp::Instance, vec![("mesh", 7), ("points", 5)]),
            (NodeOp::Merge, vec![("a", 4), ("b", 8)]),
            (
                NodeOp::AttributeSet {
                    name: "surface_noise".into(),
                },
                vec![("mesh", 9), ("field", 3)],
            ),
            (
                NodeOp::Mirror {
                    axis: 0,
                    offset: 0.0,
                    keep_original: false,
                },
                vec![("mesh", 10)],
            ),
            (NodeOp::Output, vec![("mesh", 11)]),
        ];
        Self {
            nodes: definitions
                .into_iter()
                .enumerate()
                .map(|(i, (op, inputs))| {
                    (
                        (i + 1) as u32,
                        Node {
                            op,
                            inputs: inputs.into_iter().map(|(k, v)| (k.into(), v)).collect(),
                            position: [(i % 4) as f32 * 240.0, (i / 4) as f32 * 180.0],
                        },
                    )
                })
                .collect::<BTreeMap<_, _>>(),
            output: 12,
            ..Self::default()
        }
    }
}
