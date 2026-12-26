// SPDX-License-Identifier: MPL-2.0
//! Fills a frame description for a box-shaped body from plain values.

use super::{BeamMaterial, FrameDef, MAX_BEAMS, MAX_NODES, NodeBeamError, NodeDef};
use crate::Vec3;

/// A box-shaped region of a body whose beams are stiffer and stronger and which carries extra
/// mass, such as an engine block.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StiffRegion {
    /// Lowest corner, m, in the body's own axes.
    pub min: Vec3,
    /// Highest corner, m. Nodes on the region's faces count as inside.
    pub max: Vec3,
    /// Multiplies the stiffness of every beam with both ends inside the region; above zero.
    pub stiffness_scale: f32,
    /// Multiplies the yield and break strains of the same beams; above zero.
    pub strength_scale: f32,
    /// Mass, kg, shared by the nodes inside the region; part of the body's mass, not on top of it.
    pub mass: f32,
}

/// A box-shaped body as plain values: a grid of nodes joined along every cell edge and across
/// every cell face.
///
/// The grid has `cells[0] + 1` by `cells[1] + 1` by `cells[2] + 1` nodes; the node at grid place
/// `(i, j, k)` has index `i + (cells[0] + 1) * (j + (cells[1] + 1) * k)`. The mass is spread by
/// the volume each node stands for, so face, edge and corner nodes carry a half, a quarter and an
/// eighth of an inner node's share.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BoxFrameDef {
    /// Lowest corner of the body, m.
    pub bounds_min: Vec3,
    /// Highest corner of the body, m; above `bounds_min` on every axis.
    pub bounds_max: Vec3,
    /// Cells along X, Y and Z; at least one each.
    pub cells: [u32; 3],
    /// Total mass, kg, including the engine block's.
    pub mass: f32,
    /// What the beams are made of.
    pub material: BeamMaterial,
    /// A stiffer, stronger, heavier region.
    pub engine_block: Option<StiffRegion>,
}

fn bad(reason: &'static str) -> NodeBeamError {
    NodeBeamError::BadFrame { reason }
}

fn inside(region: &StiffRegion, p: Vec3) -> bool {
    p.x >= region.min.x
        && p.x <= region.max.x
        && p.y >= region.min.y
        && p.y <= region.max.y
        && p.z >= region.min.z
        && p.z <= region.max.z
}

impl BoxFrameDef {
    /// Nodes and beams the box would have, saturating.
    fn counts(&self) -> (u64, u64) {
        let [x, y, z] = self.cells.map(u64::from);
        let (px, py, pz) = (x + 1, y + 1, z + 1);
        let nodes = px.saturating_mul(py).saturating_mul(pz);
        let line = |cells: u64, across: u64, along: u64| cells.saturating_mul(across).saturating_mul(along);
        let edges = line(x, py, pz)
            .saturating_add(line(y, px, pz))
            .saturating_add(line(z, px, py));
        let faces = line(x, y, pz)
            .saturating_add(line(x, z, py))
            .saturating_add(line(y, z, px));
        (nodes, edges.saturating_add(faces.saturating_mul(2)))
    }

    /// Builds the frame description.
    ///
    /// Refuses a box over the node or beam budget before building anything, and bounds, cell
    /// counts, masses, material values or region values outside their ranges, each with a named
    /// error.
    pub fn build(&self) -> Result<FrameDef, NodeBeamError> {
        let (nodes, beams) = self.counts();
        if nodes > MAX_NODES as u64 {
            return Err(NodeBeamError::TooManyNodes {
                count: usize::try_from(nodes).unwrap_or(usize::MAX),
                max: MAX_NODES,
            });
        }
        if beams > MAX_BEAMS as u64 {
            return Err(NodeBeamError::TooManyBeams {
                count: usize::try_from(beams).unwrap_or(usize::MAX),
                max: MAX_BEAMS,
            });
        }
        if self.cells.contains(&0) {
            return Err(bad("a box needs at least one cell on every axis"));
        }
        let size = self.bounds_max - self.bounds_min;
        if !(self.bounds_min.is_finite() && self.bounds_max.is_finite() && size.is_finite()) {
            return Err(bad("the box bounds are not finite"));
        }
        if size.x <= 0.0 || size.y <= 0.0 || size.z <= 0.0 {
            return Err(bad("the box bounds are empty"));
        }
        if !self.mass.is_finite() || self.mass <= 0.0 {
            return Err(bad("the box mass is not above zero"));
        }
        if !self.material.is_valid() {
            return Err(bad("the box material has a value outside its range"));
        }
        if let Some(region) = &self.engine_block {
            let scales = [region.stiffness_scale, region.strength_scale];
            if !(region.min.is_finite() && region.max.is_finite()) {
                return Err(bad("the stiff region's bounds are not finite"));
            }
            if scales.iter().any(|scale| !scale.is_finite() || *scale <= 0.0) {
                return Err(bad("a stiff region scale is not above zero"));
            }
            if !region.mass.is_finite() || region.mass < 0.0 || region.mass >= self.mass {
                return Err(bad("the stiff region's mass is not within the box mass"));
            }
        }

        let [nx, ny, nz] = self.cells.map(|cells| cells as usize + 1);
        let along = |index: usize, count: usize, low: f32, high: f32| {
            let t = f64::from(index as u32) / f64::from(count as u32 - 1);
            (f64::from(low) + (f64::from(high) - f64::from(low)) * t) as f32
        };
        // The share of an inner node's volume a node stands for: half per axis on which it sits on
        // the boundary.
        let share = |index: usize, count: usize| {
            if index == 0 || index + 1 == count {
                0.5
            } else {
                1.0
            }
        };

        let mut def = FrameDef::new();
        def.nodes.reserve_exact(nx * ny * nz);
        let mut weights = Vec::with_capacity(nx * ny * nz);
        let mut in_block = Vec::with_capacity(nx * ny * nz);
        let mut weight_sum = 0.0_f64;
        let mut block_sum = 0.0_f64;
        for k in 0..nz {
            for j in 0..ny {
                for i in 0..nx {
                    let position = Vec3::new(
                        along(i, nx, self.bounds_min.x, self.bounds_max.x),
                        along(j, ny, self.bounds_min.y, self.bounds_max.y),
                        along(k, nz, self.bounds_min.z, self.bounds_max.z),
                    );
                    let weight: f64 = share(i, nx) * share(j, ny) * share(k, nz);
                    let block = self
                        .engine_block
                        .as_ref()
                        .is_some_and(|region| inside(region, position));
                    weight_sum += weight;
                    if block {
                        block_sum += weight;
                    }
                    weights.push(weight);
                    in_block.push(block);
                    def.nodes.push(NodeDef {
                        position,
                        velocity: Vec3::ZERO,
                        mass: 0.0,
                        pinned: false,
                    });
                }
            }
        }
        let block_mass = self.engine_block.map_or(0.0, |region| f64::from(region.mass));
        if block_mass > 0.0 && block_sum <= 0.0 {
            return Err(bad("the stiff region has mass but holds no node"));
        }
        let body_mass = f64::from(self.mass) - block_mass;
        for ((node, weight), block) in def.nodes.iter_mut().zip(&weights).zip(&in_block) {
            let mut mass = body_mass * weight / weight_sum;
            if *block && block_mass > 0.0 {
                mass += block_mass * weight / block_sum;
            }
            node.mass = mass as f32;
        }

        let block_material = self.engine_block.map(|region| BeamMaterial {
            axial_rigidity: self.material.axial_rigidity * region.stiffness_scale,
            yield_strain: self.material.yield_strain * region.strength_scale,
            break_strain: self.material.break_strain * region.strength_scale,
            ..self.material
        });
        def.beams.reserve_exact(usize::try_from(beams).unwrap_or(0));
        let index = |i: usize, j: usize, k: usize| i + nx * (j + ny * k);
        let join = |def: &mut FrameDef, a: usize, b: usize| {
            let material = match &block_material {
                Some(material) if in_block[a] && in_block[b] => material,
                _ => &self.material,
            };
            def.add_beam(a, b, material).map(|_| ())
        };
        for k in 0..nz {
            for j in 0..ny {
                for i in 0..nx {
                    let here = index(i, j, k);
                    let (x, y, z) = (i + 1 < nx, j + 1 < ny, k + 1 < nz);
                    // Cell edges from this node.
                    if x {
                        join(&mut def, here, index(i + 1, j, k))?;
                    }
                    if y {
                        join(&mut def, here, index(i, j + 1, k))?;
                    }
                    if z {
                        join(&mut def, here, index(i, j, k + 1))?;
                    }
                    // Both diagonals of each cell face that has this node as its lowest corner.
                    if x && y {
                        join(&mut def, here, index(i + 1, j + 1, k))?;
                        join(&mut def, index(i + 1, j, k), index(i, j + 1, k))?;
                    }
                    if x && z {
                        join(&mut def, here, index(i + 1, j, k + 1))?;
                        join(&mut def, index(i + 1, j, k), index(i, j, k + 1))?;
                    }
                    if y && z {
                        join(&mut def, here, index(i, j + 1, k + 1))?;
                        join(&mut def, index(i, j + 1, k), index(i, j, k + 1))?;
                    }
                }
            }
        }
        Ok(def)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sedan() -> BoxFrameDef {
        BoxFrameDef {
            bounds_min: Vec3::new(-0.9, -0.6, -2.2),
            bounds_max: Vec3::new(0.9, 0.6, 2.2),
            cells: [3, 2, 5],
            mass: 1200.0,
            material: BeamMaterial::STEEL_TUBE,
            engine_block: Some(StiffRegion {
                min: Vec3::new(-1.0, -0.7, 1.2),
                max: Vec3::new(1.0, 0.7, 2.3),
                stiffness_scale: 4.0,
                strength_scale: 4.0,
                mass: 200.0,
            }),
        }
    }

    #[test]
    fn box_counts_match_what_is_built() {
        let def = sedan().build().expect("a valid box");
        assert_eq!((def.nodes.len() as u64, def.beams.len() as u64), sedan().counts());
        assert_eq!((def.nodes.len(), def.beams.len()), (72, 404));
        assert_eq!(def.nodes[0].position, Vec3::new(-0.9, -0.6, -2.2));
        assert_eq!(def.nodes[71].position, Vec3::new(0.9, 0.6, 2.2));
        // X runs fastest.
        assert_eq!(def.nodes[1].position.y, -0.6);
        assert!(def.nodes[1].position.x > -0.9);
    }

    #[test]
    fn box_mass_is_shared_by_volume_and_block() {
        let def = sedan().build().expect("a valid box");
        let total: f64 = def.nodes.iter().map(|node| f64::from(node.mass)).sum();
        assert!((total - 1200.0).abs() < 1.0e-3, "total mass {total}");
        // The two node layers at the front hold the block: 24 nodes, their body share plus 200 kg.
        let front: f64 = def
            .nodes
            .iter()
            .filter(|node| node.position.z > 1.2)
            .map(|node| f64::from(node.mass))
            .sum();
        // Layers at z = 1.32 (inner, weight 1) and z = 2.2 (boundary, weight 0.5) of six layers
        // weighing 0.5 + 4 + 0.5 = 5 in total.
        let expected = 1000.0 * 1.5 / 5.0 + 200.0;
        assert!((front - expected).abs() < 1.0e-3, "front mass {front}");
        // A corner node stands for an eighth of an inner node's volume.
        let inner = def.nodes[1 + 4 * (1 + 3 * 2)].mass;
        assert!((def.nodes[0].mass / inner - 0.125).abs() < 1.0e-6);
    }

    #[test]
    fn block_beams_are_stiffer_and_stronger() {
        let def = sedan().build().expect("a valid box");
        let in_block = |node: u16| def.nodes[usize::from(node)].position.z > 1.2;
        let mut scaled = 0;
        for beam in &def.beams {
            let rigidity = beam.stiffness * beam.rest_length;
            if in_block(beam.a) && in_block(beam.b) {
                scaled += 1;
                assert!((rigidity / 7.6e7 - 4.0).abs() < 1.0e-4);
                assert_eq!(beam.yield_strain, 0.0015 * 4.0);
                assert_eq!(beam.break_strain, 0.2 * 4.0);
            } else {
                assert!((rigidity / 7.6e7 - 1.0).abs() < 1.0e-4);
                assert_eq!(beam.yield_strain, 0.0015);
                assert_eq!(beam.break_strain, 0.2);
            }
            assert!((beam.damping / beam.stiffness - 2.0e-4).abs() < 1.0e-9);
        }
        assert!(scaled > 0 && scaled < def.beams.len());
    }

    #[test]
    fn bad_boxes_are_refused_by_name() {
        let reason = |def: BoxFrameDef| match def.build() {
            Err(NodeBeamError::BadFrame { reason }) => reason,
            other => panic!("expected a bad frame, got {other:?}"),
        };
        assert!(
            reason(BoxFrameDef {
                cells: [3, 0, 5],
                ..sedan()
            })
            .contains("cell")
        );
        assert!(
            reason(BoxFrameDef {
                bounds_max: Vec3::new(0.9, -0.6, 2.2),
                ..sedan()
            })
            .contains("empty")
        );
        assert!(
            reason(BoxFrameDef {
                mass: f32::NAN,
                ..sedan()
            })
            .contains("mass")
        );
        assert!(
            reason(BoxFrameDef {
                mass: 150.0,
                ..sedan()
            })
            .contains("stiff region")
        );
        let mut outside = sedan();
        outside.engine_block = outside.engine_block.map(|region| StiffRegion {
            min: Vec3::new(5.0, 5.0, 5.0),
            max: Vec3::new(6.0, 6.0, 6.0),
            ..region
        });
        assert!(reason(outside).contains("no node"));
        assert_eq!(
            BoxFrameDef {
                cells: [4_000_000; 3],
                ..sedan()
            }
            .build()
            .expect_err("far over budget")
            .code(),
            "node_beam_too_many_nodes"
        );
    }
}
