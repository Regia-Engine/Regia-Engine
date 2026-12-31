// SPDX-License-Identifier: MPL-2.0
//! The LOD chain of a garment with its visible sections: [`GarmentAsset::cook`] makes one
//! [`CookedGarment`] per LOD from the meshes a loader read.
//!
//! A coarser LOD has its own sim meshes but no maps of its own. [`GarmentSource::at_lod`] resamples
//! what the file gives for LOD 0: every coarse vertex takes the maps and the joint pin of the nearest
//! LOD 0 vertex of its layer in the rest pose, and every stitch moves to the nearest coarse vertices.
//! A tie goes to the lower index, so the result does not depend on anything but the meshes.

use std::collections::{BTreeMap, BTreeSet};

use super::super::asset::{
    MapData, RenderMeshInput, RenderSection, SimMeshInput, bind_render, edge_wings, nearest_vertex,
};
use super::build::{CookedGarment, GarmentSkeleton};
use super::{
    GarmentError, GarmentSolverChoice, GarmentSource, HingeAngleOverride, JointPinDef,
    MAX_BODY_MESH_TRIANGLES, RestDihedralMode, StitchDef, invalid,
};

/// Refuses a skinned body mesh the solvers cannot collide with.
///
/// # Errors
/// [`GarmentError::AssetInvalid`] for more than [`MAX_BODY_MESH_TRIANGLES`] triangles, a vertex that
/// is not finite or a triangle outside the vertices.
pub(in crate::cloth) fn check_body_mesh(mesh: &SimMeshInput) -> Result<(), GarmentError> {
    let count = mesh.positions.len();
    if mesh.triangles.len() > MAX_BODY_MESH_TRIANGLES {
        return Err(invalid(format!(
            "the body mesh has {} triangles, the limit is {MAX_BODY_MESH_TRIANGLES}",
            mesh.triangles.len()
        )));
    }
    if mesh.positions.iter().any(|p| !p.is_finite())
        || mesh.triangles.iter().flatten().any(|&i| i as usize >= count)
    {
        return Err(invalid(
            "the body mesh has a vertex that is not finite or a triangle outside its vertices".to_owned(),
        ));
    }
    Ok(())
}

/// The meshes of one layer at one LOD.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GarmentLayerMesh {
    /// The sim mesh, with the UV set the layer's pattern names as `uvs`.
    pub sim: SimMeshInput,
    /// The visible section; `None` draws the sim mesh.
    pub render: Option<RenderMeshInput>,
}

/// Every mesh a garment names, in the bind-pose model space of its skeleton.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct GarmentMeshes {
    /// LOD 0 of every layer, in layer order.
    pub layers: Vec<GarmentLayerMesh>,
    /// For every entry of [`GarmentSource::lods`] the meshes of the layers it lists, in its order. A
    /// `render` of `None` draws the section of LOD 0.
    pub lods: Vec<Vec<GarmentLayerMesh>>,
    /// The mesh [`GarmentSource::tets`] indexes.
    pub trim: Option<SimMeshInput>,
    /// The mesh `collision.body_mesh` names.
    pub body: Option<SimMeshInput>,
}

/// One LOD of a [`GarmentAsset`].
#[derive(Debug, Clone)]
pub struct GarmentLod {
    /// Distance in meters from which this LOD is used; 0 for LOD 0.
    pub distance_m: f32,
    /// The solver at this LOD.
    pub solver: GarmentSolverChoice,
    /// The garment to simulate; `None` for a [`GarmentSolverChoice::Skinned`] LOD, which keeps the
    /// meshes of the LOD before it.
    pub garment: Option<CookedGarment>,
    /// The visible section of every layer. A binding names a triangle of the whole garment.
    pub sections: Vec<RenderSection>,
}

/// A garment ready to put on a body: its LOD chain, visible sections and body mesh.
#[derive(Debug, Clone)]
pub struct GarmentAsset {
    name: String,
    layers: Vec<String>,
    lods: Vec<GarmentLod>,
    body_mesh: Option<SimMeshInput>,
}

impl GarmentAsset {
    /// Cooks every LOD of `source` from its meshes. `skeleton` is the skeleton file the garment names,
    /// when it names one.
    ///
    /// # Errors
    /// As [`CookedGarment::cook_with_trim`], and [`GarmentError::AssetInvalid`] when `meshes` does not
    /// fit the layers and LODs or a render mesh does not fit its sim mesh.
    pub fn cook(
        source: &GarmentSource,
        meshes: &GarmentMeshes,
        skeleton: Option<&GarmentSkeleton>,
    ) -> Result<Self, GarmentError> {
        source.validate()?;
        if meshes.layers.len() != source.layers.len() || meshes.lods.len() != source.lods.len() {
            return Err(invalid(format!(
                "meshes for {} layers and {} LODs, the garment has {} and {}",
                meshes.layers.len(),
                meshes.lods.len(),
                source.layers.len(),
                source.lods.len()
            )));
        }
        if let Some(body) = &meshes.body {
            check_body_mesh(body)?;
        }
        let fine: Vec<SimMeshInput> = meshes.layers.iter().map(|mesh| mesh.sim.clone()).collect();
        let cook = |source: &GarmentSource, sims: &[SimMeshInput], renders: &[Option<&RenderMeshInput>]| {
            let garment = CookedGarment::cook_with_trim(source, sims, meshes.trim.as_ref(), skeleton)?;
            Ok::<_, GarmentError>((garment, bind_sections(source, sims, renders)?))
        };
        let own: Vec<_> = meshes.layers.iter().map(|mesh| mesh.render.as_ref()).collect();
        let (garment, sections) = cook(source, &fine, &own)?;
        let mut lods = vec![GarmentLod {
            distance_m: 0.0,
            solver: source.solver,
            garment: Some(garment),
            sections,
        }];
        for (index, (lod, listed)) in source.lods.iter().zip(&meshes.lods).enumerate() {
            let (garment, sections) = if lod.preferred_solver == GarmentSolverChoice::Skinned {
                (None, Vec::new())
            } else {
                let (coarse, sims) = source.at_lod(index, &fine, listed)?;
                let mut renders = own.clone();
                for (layer, mesh) in lod.layers.iter().zip(listed) {
                    if let (Some(at), Some(render)) = (source.layer_position(&layer.name), &mesh.render) {
                        renders[at] = Some(render);
                    }
                }
                let (garment, sections) = cook(&coarse, &sims, &renders)?;
                (Some(garment), sections)
            };
            lods.push(GarmentLod {
                distance_m: lod.distance_m,
                solver: lod.preferred_solver,
                garment,
                sections,
            });
        }
        Ok(Self {
            name: source.name.clone(),
            layers: source.layers.iter().map(|layer| layer.name.clone()).collect(),
            lods,
            body_mesh: meshes.body.clone(),
        })
    }

    /// Name of the garment.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The names of the layers, innermost first; [`GarmentLod::sections`] follows this order.
    #[must_use]
    pub fn layers(&self) -> &[String] {
        &self.layers
    }

    /// The LODs, finest first. There is always at least one, and the first has a garment.
    #[must_use]
    pub fn lods(&self) -> &[GarmentLod] {
        &self.lods
    }

    /// The mesh the garment's `collision.body_mesh` names.
    #[must_use]
    pub fn body_mesh(&self) -> Option<&SimMeshInput> {
        self.body_mesh.as_ref()
    }

    /// The LOD whose meshes LOD `lod` uses: itself, or for one without simulation the last before it
    /// that has some.
    #[must_use]
    pub fn mesh_lod(&self, lod: usize) -> usize {
        (0..=lod.min(self.lods.len() - 1))
            .rev()
            .find(|&i| self.lods[i].garment.is_some())
            .unwrap_or(0)
    }
}

/// The visible section of every layer, with triangle numbers of the whole garment.
fn bind_sections(
    source: &GarmentSource,
    sims: &[SimMeshInput],
    renders: &[Option<&RenderMeshInput>],
) -> Result<Vec<RenderSection>, GarmentError> {
    let mut first = 0;
    let mut sections = Vec::with_capacity(sims.len());
    for ((layer, sim), render) in source.layers.iter().zip(sims).zip(renders) {
        let mut section =
            bind_render(sim, *render).map_err(|e| invalid(format!("layer {:?}: {e}", layer.name)))?;
        for vertex in &mut section.vertices {
            vertex.triangle += first;
        }
        first += sim.triangles.len() as u32;
        sections.push(section);
    }
    Ok(sections)
}

impl GarmentSource {
    fn layer_position(&self, name: &str) -> Option<usize> {
        self.layers.iter().position(|layer| layer.name == name)
    }

    /// The garment as LOD `lods[lod]` runs it, and the sim mesh of every layer: a source without LODs
    /// whose maps, joint pins, hinge angles and stitches fit the coarser meshes. `fine` holds the
    /// LOD 0 mesh of every layer, `coarse` the meshes of the layers that LOD lists, in its order.
    ///
    /// A hinge angle whose edge has no counterpart in the coarser mesh is left out, and so is a stitch
    /// whose ends fall on one vertex.
    ///
    /// # Errors
    /// [`GarmentError::AssetInvalid`] when there is no such LOD, the meshes do not fit the layers or a
    /// map does not fit its LOD 0 mesh.
    pub fn at_lod(
        &self,
        lod: usize,
        fine: &[SimMeshInput],
        coarse: &[GarmentLayerMesh],
    ) -> Result<(Self, Vec<SimMeshInput>), GarmentError> {
        let what = format!("lods[{lod}]");
        let level = self
            .lods
            .get(lod)
            .ok_or_else(|| invalid(format!("{what} of {}", self.lods.len())))?;
        if fine.len() != self.layers.len() || coarse.len() != level.layers.len() {
            return Err(invalid(format!(
                "{what}: {} fine and {} coarse meshes for {} layers of which it lists {}",
                fine.len(),
                coarse.len(),
                self.layers.len(),
                level.layers.len()
            )));
        }
        let mut source = self.clone();
        source.lods.clear();
        source.solver = level.preferred_solver;
        source.learned_params = self.learned_params.with_overrides(&level.learned_overrides);
        source.xpbd_fallback = self.xpbd_fallback.apply(&level.xpbd_overrides);
        let mut meshes = fine.to_vec();
        // Coarse vertex of every LOD 0 vertex, for the layers that change.
        let mut moved: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for (listed, mesh) in level.layers.iter().zip(coarse) {
            let Some(at) = self.layer_position(&listed.name) else {
                return Err(invalid(format!(
                    "{what} names an unknown layer {:?}",
                    listed.name
                )));
            };
            let (old, new) = (&fine[at], &mesh.sim);
            if old.positions.is_empty() || new.positions.is_empty() {
                return Err(invalid(format!(
                    "{what} layer {:?}: a sim mesh has no vertices",
                    listed.name
                )));
            }
            let nearest = |from: &SimMeshInput, to: &SimMeshInput| -> Vec<u32> {
                to.positions
                    .iter()
                    .map(|&p| nearest_vertex(&from.positions, p) as u32)
                    .collect()
            };
            let (from_fine, to_coarse) = (nearest(old, new), nearest(new, old));
            let layer = &mut source.layers[at];
            layer.sim_mesh = listed.sim_mesh.clone();
            if listed.render_mesh.is_some() {
                layer.render_mesh.clone_from(&listed.render_mesh);
            }
            for (name, data) in &mut layer.maps {
                let values = data
                    .expand(old.positions.len(), "lod")
                    .map_err(|e| invalid(format!("layer {:?} map {name:?}: {e}", listed.name)))?;
                *data = MapData::Dense(from_fine.iter().map(|&i| values[i as usize]).collect());
            }
            let pins: BTreeMap<u32, &str> = self.layers[at]
                .joint_pins
                .iter()
                .map(|pin| (pin.vertex, pin.joint.as_str()))
                .collect();
            layer.joint_pins = from_fine
                .iter()
                .zip(0..)
                .filter_map(|(i, vertex)| {
                    pins.get(i).map(|joint| JointPinDef {
                        vertex,
                        joint: (*joint).to_owned(),
                    })
                })
                .collect();
            if let RestDihedralMode::Authored { overrides, .. } = &mut layer.rest_dihedrals {
                *overrides = move_hinges(overrides, &to_coarse, new);
            }
            meshes[at] = new.clone();
            moved.insert(at as u32, to_coarse);
        }
        let place = |layer: u32, vertex: u32| match moved.get(&layer) {
            Some(map) => map.get(vertex as usize).copied(),
            None => Some(vertex),
        };
        source.stitches = move_stitches(&self.stitches, place, &meshes);
        if let Some(part) = &mut source.tets {
            part.attach_stitches = move_stitches(&part.attach_stitches, place, &meshes);
        }
        Ok((source, meshes))
    }
}

/// The hinge angles whose edges are hinges of `mesh` after moving their ends.
fn move_hinges(
    overrides: &[HingeAngleOverride],
    to_coarse: &[u32],
    mesh: &SimMeshInput,
) -> Vec<HingeAngleOverride> {
    let wings = edge_wings(&mesh.triangles);
    let mut seen = BTreeSet::new();
    overrides
        .iter()
        .filter_map(|hinge| {
            let a = *to_coarse.get(hinge.edge.0 as usize)?;
            let b = *to_coarse.get(hinge.edge.1 as usize)?;
            let edge = (a.min(b), a.max(b));
            let between_two = wings.get(&edge).is_some_and(|w| w.len() == 2 && w[0] != w[1]);
            (between_two && seen.insert(edge)).then_some(HingeAngleOverride {
                edge,
                angle_rad: hinge.angle_rad,
            })
        })
        .collect()
}

/// The stitches with their ends on the coarser meshes, each pair once.
fn move_stitches(
    stitches: &[StitchDef],
    place: impl Fn(u32, u32) -> Option<u32>,
    meshes: &[SimMeshInput],
) -> Vec<StitchDef> {
    let mut seen = BTreeSet::new();
    stitches
        .iter()
        .filter_map(|stitch| {
            let mut moved = *stitch;
            moved.a_vertex = place(stitch.a_layer, stitch.a_vertex)?;
            moved.b_vertex = place(stitch.b_layer, stitch.b_vertex)?;
            let (a, b) = ((moved.a_layer, moved.a_vertex), (moved.b_layer, moved.b_vertex));
            // A weld inside one triangle would leave the triangle without area.
            let collapses = moved.weld
                && meshes.get(moved.a_layer as usize).is_some_and(|mesh| {
                    mesh.triangles
                        .iter()
                        .any(|t| t.contains(&a.1) && t.contains(&b.1))
                });
            (a != b && !collapses && seen.insert((a.min(b), a.max(b)))).then_some(moved)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use regia_core::math::Vec3;

    use super::super::super::asset::MeshRef;
    use super::super::{
        GarmentCollision, GarmentLayerSource, GarmentLodLayerRef, GarmentLodSource, LearnedClothParams,
        LearnedLodOverrides, PatternRestKind, default_xpbd_fallback,
    };
    use super::*;

    /// A square sheet of `n` by `n` quads, one meter wide, in the plane `y = 0`.
    fn sheet(n: u32) -> SimMeshInput {
        let row = n + 1;
        let mut mesh = SimMeshInput::default();
        for z in 0..row {
            for x in 0..row {
                mesh.positions
                    .push(Vec3::new(x as f32 / n as f32, 0.0, z as f32 / n as f32));
            }
        }
        for z in 0..n {
            for x in 0..n {
                let a = z * row + x;
                mesh.triangles.push([a, a + row, a + 1]);
                mesh.triangles.push([a + 1, a + row, a + row + 1]);
            }
        }
        mesh
    }

    fn mesh_ref(node: &str) -> MeshRef {
        MeshRef {
            source: "sheet.glb".to_owned(),
            node: node.to_owned(),
        }
    }

    fn source() -> GarmentSource {
        let pinned: Vec<(u32, f32)> = (0..5).map(|v| (v, 1.0)).collect();
        GarmentSource {
            format_version: super::super::GARMENT_FORMAT_VERSION,
            name: "sheet".to_owned(),
            skeleton: Some("body".to_owned()),
            solver: GarmentSolverChoice::Xpbd,
            model: None,
            layers: vec![GarmentLayerSource {
                name: "sheet".to_owned(),
                layer_index: 0,
                sim_mesh: mesh_ref("fine"),
                render_mesh: None,
                layer_gap: 0.004,
                pattern_rest: PatternRestKind::RestMesh3d,
                rest_dihedrals: RestDihedralMode::Flat,
                maps: [(
                    "pin".to_owned(),
                    MapData::Sparse {
                        default: 0.0,
                        entries: pinned,
                    },
                )]
                .into(),
                attach_slack: 0.0,
                attach_damping: 0.0,
                joint_pins: vec![JointPinDef {
                    vertex: 4,
                    joint: "root".to_owned(),
                }],
            }],
            stitches: vec![
                StitchDef {
                    a_layer: 0,
                    a_vertex: 20,
                    b_layer: 0,
                    b_vertex: 24,
                    rest_length: 0.1,
                    stiffness: None,
                    weld: false,
                },
                // Both ends are nearest to one coarse vertex.
                StitchDef {
                    a_layer: 0,
                    a_vertex: 20,
                    b_layer: 0,
                    b_vertex: 21,
                    rest_length: 0.1,
                    stiffness: None,
                    weld: false,
                },
            ],
            tets: None,
            collision: GarmentCollision::default(),
            learned_params: LearnedClothParams::default(),
            xpbd_fallback: default_xpbd_fallback(),
            lods: vec![
                GarmentLodSource {
                    distance_m: 8.0,
                    preferred_solver: GarmentSolverChoice::Xpbd,
                    layers: vec![GarmentLodLayerRef {
                        name: "sheet".to_owned(),
                        sim_mesh: mesh_ref("coarse"),
                        render_mesh: None,
                    }],
                    xpbd_overrides: Default::default(),
                    learned_overrides: LearnedLodOverrides {
                        iterations: Some(7),
                        ..Default::default()
                    },
                },
                GarmentLodSource {
                    distance_m: 20.0,
                    preferred_solver: GarmentSolverChoice::Skinned,
                    layers: Vec::new(),
                    xpbd_overrides: Default::default(),
                    learned_overrides: LearnedLodOverrides::default(),
                },
            ],
        }
    }

    fn layer_mesh(n: u32) -> GarmentLayerMesh {
        GarmentLayerMesh {
            sim: sheet(n),
            render: None,
        }
    }

    #[test]
    fn a_coarser_lod_takes_maps_pins_and_stitches_from_the_nearest_vertices() {
        let (coarse, meshes) = source()
            .at_lod(0, &[sheet(4)], &[layer_mesh(2)])
            .expect("the LOD resolves");
        assert_eq!(meshes[0].positions.len(), 9);
        let pin = coarse.layers[0].maps["pin"].expand(9, "pin").expect("dense");
        assert_eq!(pin, [1.0, 1.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0]);
        assert_eq!(
            coarse.layers[0].joint_pins,
            [JointPinDef {
                vertex: 2,
                joint: "root".to_owned()
            }]
        );
        assert_eq!(coarse.learned_params.iterations, 7);
        // Vertex 21 is halfway between two coarse vertices; the tie goes to the lower one.
        let ends: Vec<_> = coarse.stitches.iter().map(|s| (s.a_vertex, s.b_vertex)).collect();
        assert_eq!(ends, [(6, 8)]);
        coarse.validate().expect("still a valid garment");
    }

    #[test]
    fn the_asset_has_a_garment_per_simulated_lod() {
        let meshes = GarmentMeshes {
            layers: vec![layer_mesh(4)],
            lods: vec![vec![layer_mesh(2)], Vec::new()],
            ..GarmentMeshes::default()
        };
        let asset = GarmentAsset::cook(&source(), &meshes, None).expect("the garment cooks");
        assert_eq!(asset.lods().len(), 3);
        assert_eq!(asset.lods()[1].sections[0].vertices.len(), 9);
        assert!(asset.lods()[2].garment.is_none());
        assert_eq!([0, 1, 2, 9].map(|lod| asset.mesh_lod(lod)), [0, 1, 1, 1]);
    }

    #[test]
    fn a_body_mesh_past_the_limit_is_refused() {
        let mut body = sheet(4);
        body.triangles.resize(MAX_BODY_MESH_TRIANGLES, [0, 1, 2]);
        check_body_mesh(&body).expect("the limit itself is allowed");
        body.triangles.push([0, 1, 2]);
        let error = check_body_mesh(&body).expect_err("one triangle too many");
        assert_eq!(error.code(), "garment_asset_invalid");
        body.triangles = vec![[0, 1, u32::MAX]];
        assert!(check_body_mesh(&body).is_err(), "a triangle outside the vertices");
        body.triangles.clear();
        body.positions[0].x = f32::NAN;
        assert!(check_body_mesh(&body).is_err(), "a vertex that is not finite");
    }

    #[test]
    fn a_lod_with_the_wrong_meshes_is_refused() {
        let error = source()
            .at_lod(0, &[sheet(4)], &[])
            .expect_err("one coarse mesh is missing");
        assert_eq!(error.code(), "garment_asset_invalid");
        assert!(source().at_lod(5, &[sheet(4)], &[]).is_err());
    }
}
