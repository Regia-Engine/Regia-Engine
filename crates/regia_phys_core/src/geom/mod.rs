// SPDX-License-Identifier: MPL-2.0
//! Deterministic convex collision geometry (ADR-14206).
//!
//! - [`hull`]: a greedy `f64` Quickhull with a vertex budget and a tolerance stop.
//! - [`model`]: [`ConvexPart`] (one hull with face planes, wireframe edges and a bounding sphere) and
//!   [`CollisionModel`] (the parts of one object plus bounds over all of them), with a canonical
//!   little-endian codec and an FNV-1a fingerprint of it.
//! - [`params`]: [`HullParams`] and [`MAX_VERTEX_BUDGET`].
//! - [`terrain`]: [`TerrainHeight`], the one ground query surface (height, slope, ray-skip test).
//! - [`height`]: [`height::HeightGrid`], a sampled height grid, and [`height::DisplacedGrid`], a grid
//!   plus a displacement field.
//! - [`shape`]: [`Shape`], the solver's one collision shape (sphere, capsule, half-edge hull,
//!   half-space, compound, mesh, height grid), with its mass, bounds and narrowphase pair order.
//! - [`tri_index`]: [`tri_index::TriIndex`], the spatial index trait over a stored triangle list.
//! - [`tri_source`]: [`tri_source::TriangleSource`], the shape-level triangle source for contact
//!   generation and queries.
//! - [`tris`]: [`tris::StaticTriSet`] and [`tris::MeshGroundSet`], static triangle sets with floor,
//!   wall and ceiling roles, holes, a CSR grid and transform-placed mesh classes.
//! - [`poly2`]: 2-D polygon and slab-clipping helpers.
//! - [`height_edit`]: integer-millimeter cone digs and ring raises on a [`height::HeightGrid`], each
//!   returning a sorted dirty list.
//!
//! These are the authoring and file form of convex parts. The runtime convex shape is the solver's
//! half-edge hull, built from a [`ConvexPart`] by one deterministic conversion.
//!
//! [`HullParams`] holds the three knobs a build takes. Building is deterministic: the points are
//! sorted by bits and de-duplicated, the hull uses `+ - * /` and the IEEE square root in a fixed
//! order, ties go to the lowest index and extrema go through [`crate::float`], so the same points
//! and params give bit-identical parts on every supported target, and [`CollisionModel::fingerprint`]
//! compares two of them.
//!
//! ```
//! use regia_phys_core::geom::{CollisionModel, ConvexPart, HullParams};
//!
//! let mut corners = Vec::new();
//! for x in [-1.0f32, 1.0] {
//!     for y in [-1.0f32, 1.0] {
//!         for z in [-1.0f32, 1.0] {
//!             corners.push([x, y, z]);
//!         }
//!     }
//! }
//! let part = ConvexPart::from_points("box", &corners, &HullParams::default()).expect("a box");
//! assert_eq!((part.vertices.len(), part.planes.len(), part.edges.len()), (8, 6, 12));
//! assert!(part.outside([0.0, 0.0, 0.0]) < 0.0);
//! let model = CollisionModel::from_parts(vec![part]).expect("one part");
//! let bytes = model.encode().expect("small enough to encode");
//! assert_eq!(CollisionModel::decode(&bytes), Ok(model));
//! ```

pub mod compound;
pub mod height;
pub mod height_edit;
pub mod hull;
pub mod mesh;
pub mod model;
pub mod params;
pub mod planar;
pub mod poly2;
pub mod shape;
pub mod terrain;
pub mod tri_index;
pub mod tri_source;
pub mod tris;

pub use hull::{Hull, HullError, greedy_hull};
pub use model::{
    COLLISION_MODEL_FORMAT_VERSION, CollisionModel, ConvexPart, DecodeError, EncodeError, MAGIC,
    collision_model_migration_sources, collision_model_schema_fingerprint, fnv1a,
};
pub use params::{HullParams, MAX_VERTEX_BUDGET};
pub use planar::{
    DEFAULT_PLANAR_SLAB, MAX_PLANAR_COORD, MAX_PLANAR_POLYGON_VERTICES, PLANAR_DECOMPOSE_QUANTUM,
    PlanarChain, PlanarDef, PlanarPolygonError, build_planar_outline_mesh, build_planar_prism,
    decompose_planar_polygon, decompose_planar_polygon_2d, decompose_planar_polygon_with_limit,
    planar_capsule_mass, planar_circle_mass, planar_polygon_area, planar_polygon_mass, planar_shape_mass,
};
pub use shape::{CollisionModelShapeError, MassData, Shape, ShapeKind};
pub use terrain::TerrainHeight;
