// SPDX-License-Identifier: MPL-2.0
//! Offline fracture pieces: plain data and the versioned binary codec (`fracture-pieces` v1,
//! magic `RGFRAC01`, ADR-14320).
//!
//! Pieces are cut by an offline fracture tool; the runtime only decodes and simulates them (no
//! Voronoi or plane cuts at run time). Each [`FracturePiece`] holds one convex hull or a convex
//! decomposition of a few hulls in piece-local space, its local pose in the parent frame, its
//! mass or density ([`PieceMass`]), and its surface friction and restitution.
//!
//! Construction and hull conversion are deterministic: vertex clouds are sorted by IEEE bits and
//! deduplicated, hulled in `f64` through [`crate::geom::hull::greedy_hull`], and merged into a
//! half-edge [`crate::narrow::hull::Hull`] through [`crate::narrow::hull::Hull::from_triangles`].
//!
//! ## Wire layout (`RGFRAC01`, little-endian)
//!
//! - `magic`: 8 bytes `RGFRAC01` (last two digits are [`FRACTURE_PIECES_FORMAT_VERSION`])
//! - `piece_count`: `u32` (`>= 1`)
//! - per piece:
//!   - `name_len`: `u8`, `name`: UTF-8 bytes
//!   - `local_position`: `f32 × 3`
//!   - `local_rotation`: `f32 × 4` (`[x, y, z, w]`)
//!   - `mass_kind`: `u8` (`0` = mass in kg, `1` = density in kg/m³), `mass_value`: `f32`
//!   - `friction`: `f32`, `restitution`: `f32`
//!   - `hull_count`: `u16` (`>= 1`)
//!   - per hull: `vertex_count`: `u16` (`>= 4`), `vertices`: `f32 × 3 × vertex_count`
//! - no trailing bytes.

use std::fmt;

use crate::geom::hull::{HullError, P3, greedy_hull};
use crate::geom::model::fnv1a;
use crate::geom::params::HullParams;
use crate::linalg::{Quaternion, Transform, Vec3};
use crate::narrow::hull::{Hull, HullBuildError};

/// First bytes of [`FracturePieces::encode`]. The last two ASCII digits are the format version.
pub const FRACTURE_PIECES_MAGIC: &[u8; 8] = b"RGFRAC01";

/// Version of the [`FracturePieces::encode`] layout.
pub const FRACTURE_PIECES_FORMAT_VERSION: u32 = 1;

/// Fewest bytes one encoded hull can take: `vertex_count` (`u16`) + 4 vertices (`4 * 12`).
const MIN_HULL_BYTES: usize = 2 + 4 * 12;

/// Fewest bytes one encoded piece can take: empty name (1), pose (28), mass (5), material (8),
/// hull count (2), and one minimum hull.
const MIN_PIECE_BYTES: usize = 1 + 28 + 5 + 8 + 2 + MIN_HULL_BYTES;

/// How a fracture piece specifies its inertial scale.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PieceMass {
    /// Total mass of the piece in kilograms (positive finite).
    Mass(f32),
    /// Material density in kilograms per cubic metre (positive finite).
    Density(f32),
}

impl PieceMass {
    /// Returns `true` when the mass or density is finite and strictly positive.
    #[must_use]
    pub fn is_valid(self) -> bool {
        match self {
            Self::Mass(v) | Self::Density(v) => v.is_finite() && v > 0.0,
        }
    }

    /// Equivalent density (kg/m³) for a runtime hull of positive `volume` (m³).
    #[must_use]
    pub fn effective_density(self, volume: f32) -> Option<f32> {
        if !self.is_valid() || !volume.is_finite() || volume <= 0.0 {
            return None;
        }
        let d = match self {
            Self::Mass(m) => m / volume,
            Self::Density(d) => d,
        };
        if d.is_finite() && d > 0.0 { Some(d) } else { None }
    }
}

/// One convex hull of a fracture piece, given as piece-local vertices.
#[derive(Clone, Debug, PartialEq)]
pub struct FractureHull {
    /// Convex hull vertices in piece-local meters (at least 4 finite points).
    pub vertices: Vec<[f32; 3]>,
}

impl FractureHull {
    /// Construct a hull from its piece-local vertex cloud.
    #[must_use]
    pub fn new(vertices: Vec<[f32; 3]>) -> Self {
        Self { vertices }
    }

    /// The eight corners of an axis-aligned box with half-extents `[hx, hy, hz]` centerd at `offset`.
    #[must_use]
    pub fn box_corners(offset: [f32; 3], half: [f32; 3]) -> Self {
        let mut vertices = Vec::with_capacity(8);
        for sx in [-1.0f32, 1.0] {
            for sy in [-1.0f32, 1.0] {
                for sz in [-1.0f32, 1.0] {
                    vertices.push([
                        offset[0] + sx * half[0],
                        offset[1] + sy * half[1],
                        offset[2] + sz * half[2],
                    ]);
                }
            }
        }
        Self { vertices }
    }
}

/// Plain data for one offline-cut fracture piece.
#[derive(Clone, Debug, PartialEq)]
pub struct FracturePiece {
    /// Piece name (UTF-8; truncated at a character boundary at 255 bytes on encode).
    pub name: String,
    /// One convex hull, or a convex decomposition of several hulls, in piece-local coordinates.
    pub hulls: Vec<FractureHull>,
    /// Piece origin in the parent body's local frame (meters).
    pub local_position: [f32; 3],
    /// Nonzero quaternion `[x, y, z, w]` in the parent's local frame. Stored components are
    /// preserved by the codec; [`Self::local_transform`] normalizes them for runtime use.
    pub local_rotation: [f32; 4],
    /// Mass (kg) or density (kg/m³).
    pub mass: PieceMass,
    /// Coulomb friction coefficient (`>= 0`).
    pub friction: f32,
    /// Restitution coefficient (`0..=1`).
    pub restitution: f32,
}

impl FracturePiece {
    /// Local pose of this piece inside its parent as a [`Transform`].
    #[must_use]
    pub fn local_transform(&self) -> Transform {
        let q = Quaternion::new(
            Vec3::new(
                self.local_rotation[0],
                self.local_rotation[1],
                self.local_rotation[2],
            ),
            self.local_rotation[3],
        )
        .normalize();
        Transform::new(
            Vec3::new(
                self.local_position[0],
                self.local_position[1],
                self.local_position[2],
            ),
            q,
        )
    }

    /// World pose of this piece when the parent breaks at `parent_pose`.
    #[must_use]
    pub fn world_transform(&self, parent_pose: Transform) -> Transform {
        let local = self.local_transform();
        Transform::new(
            parent_pose.apply(local.p),
            parent_pose.q.mul_quat(local.q).normalize(),
        )
    }

    /// Validate all fields of this piece.
    pub fn validate(&self) -> Result<(), FractureValidationError> {
        if self.hulls.is_empty() {
            return Err(FractureValidationError::EmptyHulls);
        }
        if !self.local_position.iter().all(|c| c.is_finite()) {
            return Err(FractureValidationError::NonFiniteField("local_position"));
        }
        if !self.local_rotation.iter().all(|c| c.is_finite()) {
            return Err(FractureValidationError::NonFiniteField("local_rotation"));
        }
        let q_len_sq = self.local_rotation[0] * self.local_rotation[0]
            + self.local_rotation[1] * self.local_rotation[1]
            + self.local_rotation[2] * self.local_rotation[2]
            + self.local_rotation[3] * self.local_rotation[3];
        if !q_len_sq.is_finite() {
            return Err(FractureValidationError::NonFiniteField("local_rotation norm"));
        }
        if q_len_sq <= 1.0e-12 {
            return Err(FractureValidationError::ZeroQuaternion);
        }
        if !self.mass.is_valid() {
            return Err(FractureValidationError::InvalidMass);
        }
        if !self.friction.is_finite() || self.friction < 0.0 {
            return Err(FractureValidationError::InvalidMaterial("friction"));
        }
        if !self.restitution.is_finite() || !(0.0..=1.0).contains(&self.restitution) {
            return Err(FractureValidationError::InvalidMaterial("restitution"));
        }
        for hull in &self.hulls {
            if hull.vertices.len() < 4 {
                return Err(FractureValidationError::TooFewVertices);
            }
            if !hull
                .vertices
                .iter()
                .all(|v| v[0].is_finite() && v[1].is_finite() && v[2].is_finite())
            {
                return Err(FractureValidationError::NonFiniteField("hull_vertex"));
            }
        }
        Ok(())
    }

    /// Build a runtime solver [`Hull`] from this piece's convex hull vertices using `params`.
    ///
    /// When a piece carries multiple sub-hulls from an offline convex decomposition and the solver
    /// body takes a single convex hull, all sub-hull vertices are deterministically merged into
    /// their convex hull. Returns the runtime [`Hull`] and its effective density (kg/m³).
    pub fn to_runtime_hull(&self, params: &HullParams) -> Result<(Hull, f32), FractureHullError> {
        self.validate().map_err(FractureHullError::InvalidPiece)?;
        let mut pts: Vec<P3> = self
            .hulls
            .iter()
            .flat_map(|h| h.vertices.iter())
            .map(|v| [f64::from(v[0]), f64::from(v[1]), f64::from(v[2])])
            .collect();
        canonical_points(&mut pts);
        let max_vertices = params.vertex_budget().min(crate::narrow::hull::MAX_HULL_VERTICES);
        let tol = f64::from(params.tolerance);
        let (built, _) = match greedy_hull(&pts, max_vertices, tol) {
            Ok(h) => h,
            Err(HullError::Flat(n)) => {
                let half = f64::from(params.flat_thickness) * 0.5;
                let mut thick = Vec::with_capacity(pts.len() * 2);
                for p in &pts {
                    thick.push([p[0] - n[0] * half, p[1] - n[1] * half, p[2] - n[2] * half]);
                    thick.push([p[0] + n[0] * half, p[1] + n[1] * half, p[2] + n[2] * half]);
                }
                canonical_points(&mut thick);
                greedy_hull(&thick, max_vertices, tol).map_err(|_| FractureHullError::DegenerateHull)?
            }
            Err(HullError::Degenerate) => return Err(FractureHullError::DegenerateHull),
        };
        let points: Vec<Vec3> = built
            .vertices
            .iter()
            .map(|v| Vec3::new(v[0] as f32, v[1] as f32, v[2] as f32))
            .collect();
        let tris: Vec<[u32; 3]> = built
            .faces
            .iter()
            .map(|f| [f[0] as u32, f[1] as u32, f[2] as u32])
            .collect();
        let hull = Hull::from_triangles(&points, &tris).map_err(FractureHullError::RuntimeHull)?;
        let density = self
            .mass
            .effective_density(hull.volume)
            .ok_or(FractureHullError::InvalidMassForVolume)?;
        Ok((hull, density))
    }
}

/// A set of offline-cut fracture pieces for one destructible object.
#[derive(Clone, Debug, PartialEq)]
pub struct FracturePieces {
    /// The pieces, in deterministic author order.
    pub pieces: Vec<FracturePiece>,
}

/// Validation failure on a [`FracturePiece`] or [`FracturePieces`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FractureValidationError {
    /// The piece list is empty.
    EmptyPieces,
    /// A piece has no hulls.
    EmptyHulls,
    /// A hull has fewer than 4 vertices.
    TooFewVertices,
    /// A float field is NaN or infinite.
    NonFiniteField(&'static str),
    /// The local rotation quaternion has near-zero length.
    ZeroQuaternion,
    /// Mass or density is not finite and strictly positive.
    InvalidMass,
    /// Friction or restitution is out of range or non-finite.
    InvalidMaterial(&'static str),
}

impl fmt::Display for FractureValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPieces => f.write_str("fracture piece set has no pieces"),
            Self::EmptyHulls => f.write_str("fracture piece has no convex hulls"),
            Self::TooFewVertices => f.write_str("fracture hull has fewer than 4 vertices"),
            Self::NonFiniteField(field) => write!(f, "fracture field `{field}` is not finite"),
            Self::ZeroQuaternion => f.write_str("fracture piece local rotation is zero"),
            Self::InvalidMass => f.write_str("fracture piece mass/density must be finite and positive"),
            Self::InvalidMaterial(field) => write!(f, "fracture piece `{field}` is out of range"),
        }
    }
}

impl std::error::Error for FractureValidationError {}

/// Failure converting a [`FracturePiece`] into a runtime [`Hull`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FractureHullError {
    /// The piece failed validation.
    InvalidPiece(FractureValidationError),
    /// The vertices were too few or collinear to form a solid hull.
    DegenerateHull,
    /// Half-edge topology assembly failed.
    RuntimeHull(HullBuildError),
    /// The resulting hull volume cannot yield a valid positive finite density.
    InvalidMassForVolume,
}

impl fmt::Display for FractureHullError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidPiece(e) => write!(f, "{e}"),
            Self::DegenerateHull => f.write_str("fracture piece vertices form a degenerate hull"),
            Self::RuntimeHull(e) => write!(f, "runtime hull build failed: {e}"),
            Self::InvalidMassForVolume => f.write_str("fracture piece mass yields non-finite density"),
        }
    }
}

impl std::error::Error for FractureHullError {}

/// Failure encoding [`FracturePieces`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FractureEncodeError {
    /// A piece failed validation.
    Validation(FractureValidationError),
    /// A count exceeded its wire field width.
    TooMany(&'static str),
}

impl fmt::Display for FractureEncodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(e) => write!(f, "{e}"),
            Self::TooMany(what) => write!(f, "fracture pieces has too many {what} to encode"),
        }
    }
}

impl std::error::Error for FractureEncodeError {}

/// Failure decoding [`FracturePieces`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FractureDecodeError {
    /// Input ended before the expected field.
    Truncated,
    /// Invalid header, version, UTF-8, count, value, or trailing bytes.
    Invalid(&'static str),
}

impl fmt::Display for FractureDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => f.write_str("fracture pieces truncated"),
            Self::Invalid(why) => write!(f, "invalid fracture pieces: {why}"),
        }
    }
}

impl std::error::Error for FractureDecodeError {}

impl FracturePieces {
    /// Direct constructor for callers and tests; validates every piece.
    pub fn new(pieces: Vec<FracturePiece>) -> Result<Self, FractureValidationError> {
        if pieces.is_empty() {
            return Err(FractureValidationError::EmptyPieces);
        }
        for piece in &pieces {
            piece.validate()?;
        }
        Ok(Self { pieces })
    }

    /// Construct a deterministic `nx × ny × nz` grid of box fracture pieces with half-extents
    /// `piece_half` and uniform `density` (useful for tests and synthetic benchmarks).
    #[must_use]
    pub fn box_grid(nx: usize, ny: usize, nz: usize, piece_half: [f32; 3], density: f32) -> Self {
        let nx = nx.max(1);
        let ny = ny.max(1);
        let nz = nz.max(1);
        let sx = 2.0 * piece_half[0];
        let sy = 2.0 * piece_half[1];
        let sz = 2.0 * piece_half[2];
        let ox = -0.5 * (nx as f32 - 1.0) * sx;
        let oy = -0.5 * (ny as f32 - 1.0) * sy;
        let oz = -0.5 * (nz as f32 - 1.0) * sz;
        let mut pieces = Vec::with_capacity(nx * ny * nz);
        let mut idx = 0usize;
        for iy in 0..ny {
            for iz in 0..nz {
                for ix in 0..nx {
                    let pos = [ox + ix as f32 * sx, oy + iy as f32 * sy, oz + iz as f32 * sz];
                    pieces.push(FracturePiece {
                        name: format!("piece_{idx}"),
                        hulls: vec![FractureHull::box_corners([0.0, 0.0, 0.0], piece_half)],
                        local_position: pos,
                        local_rotation: [0.0, 0.0, 0.0, 1.0],
                        mass: PieceMass::Density(density),
                        friction: 0.6,
                        restitution: 0.1,
                    });
                    idx += 1;
                }
            }
        }
        Self { pieces }
    }

    /// Encode to the canonical little-endian `RGFRAC01` byte layout.
    pub fn encode(&self) -> Result<Vec<u8>, FractureEncodeError> {
        if self.pieces.is_empty() {
            return Err(FractureEncodeError::Validation(
                FractureValidationError::EmptyPieces,
            ));
        }
        let piece_count =
            u32::try_from(self.pieces.len()).map_err(|_| FractureEncodeError::TooMany("pieces"))?;
        let mut out = Vec::new();
        out.extend_from_slice(FRACTURE_PIECES_MAGIC);
        out.extend_from_slice(&piece_count.to_le_bytes());

        let write_f32 = |buf: &mut Vec<u8>, v: f32| {
            // Canonicalize -0.0 to +0.0 so the byte form is canonical.
            let c = if v == 0.0 { 0.0f32 } else { v };
            buf.extend_from_slice(&c.to_bits().to_le_bytes());
        };

        for piece in &self.pieces {
            piece.validate().map_err(FractureEncodeError::Validation)?;
            let mut cut = piece.name.len().min(255);
            while !piece.name.is_char_boundary(cut) {
                cut -= 1;
            }
            let name_bytes = &piece.name.as_bytes()[..cut];
            out.push(name_bytes.len() as u8);
            out.extend_from_slice(name_bytes);

            for c in piece.local_position {
                write_f32(&mut out, c);
            }
            for c in piece.local_rotation {
                write_f32(&mut out, c);
            }

            match piece.mass {
                PieceMass::Mass(m) => {
                    out.push(0);
                    write_f32(&mut out, m);
                }
                PieceMass::Density(d) => {
                    out.push(1);
                    write_f32(&mut out, d);
                }
            }
            write_f32(&mut out, piece.friction);
            write_f32(&mut out, piece.restitution);

            let hull_count =
                u16::try_from(piece.hulls.len()).map_err(|_| FractureEncodeError::TooMany("hulls"))?;
            out.extend_from_slice(&hull_count.to_le_bytes());
            for hull in &piece.hulls {
                let vert_count = u16::try_from(hull.vertices.len())
                    .map_err(|_| FractureEncodeError::TooMany("vertices"))?;
                out.extend_from_slice(&vert_count.to_le_bytes());
                for v in &hull.vertices {
                    write_f32(&mut out, v[0]);
                    write_f32(&mut out, v[1]);
                    write_f32(&mut out, v[2]);
                }
            }
        }
        Ok(out)
    }

    /// Decode from `RGFRAC01` bytes. Never panics and never reserves more than the input can hold.
    pub fn decode(bytes: &[u8]) -> Result<Self, FractureDecodeError> {
        let mut r = Reader { b: bytes, at: 0 };
        let magic = r.take(8)?;
        if magic != FRACTURE_PIECES_MAGIC {
            if magic[..6] == FRACTURE_PIECES_MAGIC[..6]
                && magic[6].is_ascii_digit()
                && magic[7].is_ascii_digit()
            {
                return Err(FractureDecodeError::Invalid(
                    "unsupported format version (this build reads RGFRAC01)",
                ));
            }
            return Err(FractureDecodeError::Invalid("magic"));
        }
        let piece_count = r.u32()? as usize;
        if piece_count == 0 {
            return Err(FractureDecodeError::Invalid("empty piece list"));
        }
        let max_pieces = r.remaining() / MIN_PIECE_BYTES;
        if piece_count > max_pieces {
            return Err(FractureDecodeError::Truncated);
        }
        let mut pieces = Vec::with_capacity(piece_count);
        for _ in 0..piece_count {
            let name_len = usize::from(r.u8()?);
            let name_bytes = r.take(name_len)?;
            let name = std::str::from_utf8(name_bytes)
                .map_err(|_| FractureDecodeError::Invalid("piece name is not UTF-8"))?
                .to_owned();
            let local_position = [r.f32()?, r.f32()?, r.f32()?];
            let local_rotation = [r.f32()?, r.f32()?, r.f32()?, r.f32()?];
            let mass_kind = r.u8()?;
            let mass_val = r.f32()?;
            let mass = match mass_kind {
                0 => PieceMass::Mass(mass_val),
                1 => PieceMass::Density(mass_val),
                _ => return Err(FractureDecodeError::Invalid("mass kind")),
            };
            let friction = r.f32()?;
            let restitution = r.f32()?;
            let hull_count = usize::from(r.u16()?);
            if hull_count == 0 {
                return Err(FractureDecodeError::Invalid("piece has zero hulls"));
            }
            let max_hulls = r.remaining() / MIN_HULL_BYTES;
            if hull_count > max_hulls {
                return Err(FractureDecodeError::Truncated);
            }
            let mut hulls = Vec::with_capacity(hull_count);
            for _ in 0..hull_count {
                let vert_count = usize::from(r.u16()?);
                if vert_count < 4 {
                    return Err(FractureDecodeError::Invalid("hull has fewer than 4 vertices"));
                }
                let max_verts = r.remaining() / 12;
                if vert_count > max_verts {
                    return Err(FractureDecodeError::Truncated);
                }
                let mut vertices = Vec::with_capacity(vert_count);
                for _ in 0..vert_count {
                    vertices.push([r.f32()?, r.f32()?, r.f32()?]);
                }
                hulls.push(FractureHull { vertices });
            }
            let piece = FracturePiece {
                name,
                hulls,
                local_position,
                local_rotation,
                mass,
                friction,
                restitution,
            };
            piece
                .validate()
                .map_err(|_| FractureDecodeError::Invalid("piece failed validation"))?;
            pieces.push(piece);
        }
        if r.remaining() != 0 {
            return Err(FractureDecodeError::Invalid("trailing bytes"));
        }
        Ok(Self { pieces })
    }

    /// FNV-1a 64-bit fingerprint of the canonical encoded bytes.
    pub fn fingerprint(&self) -> Result<u64, FractureEncodeError> {
        Ok(fnv1a(&self.encode()?))
    }
}

/// The layout of [`FracturePieces::encode`], written out field by field (for
/// `cargo xtask check-formats`).
#[must_use]
pub fn fracture_pieces_schema_fingerprint() -> String {
    format!(
        "fracture-pieces v{FRACTURE_PIECES_FORMAT_VERSION} little-endian: magic[8]={magic}; \
         pieces:u32 (>=1); piece{{name_len:u8 name:utf8[name_len<=255]; local_position:f32x3; \
         local_rotation:f32x4; mass_kind:u8(0=mass|1=density) mass_value:f32(>0); \
         friction:f32(>=0) restitution:f32(0..=1); hulls:u16 (>=1) [vertices:u16 (>=4) f32x3]}}; \
         no trailing bytes",
        magic = String::from_utf8_lossy(FRACTURE_PIECES_MAGIC),
    )
}

/// The `from` versions of the fracture-pieces migration steps: none yet (v1 is the first layout).
#[must_use]
pub fn fracture_pieces_migration_sources() -> Vec<u32> {
    Vec::new()
}

fn canonical_points(points: &mut Vec<P3>) {
    points.retain(|p| p.iter().all(|c| c.is_finite()));
    points.sort_by(|a, b| {
        a[0].total_cmp(&b[0])
            .then(a[1].total_cmp(&b[1]))
            .then(a[2].total_cmp(&b[2]))
    });
    points.dedup_by(|a, b| a.map(f64::to_bits) == b.map(f64::to_bits));
}

struct Reader<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn remaining(&self) -> usize {
        self.b.len().saturating_sub(self.at)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], FractureDecodeError> {
        let end = self.at.checked_add(n).ok_or(FractureDecodeError::Truncated)?;
        let s = self.b.get(self.at..end).ok_or(FractureDecodeError::Truncated)?;
        self.at = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, FractureDecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, FractureDecodeError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn u32(&mut self) -> Result<u32, FractureDecodeError> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn f32(&mut self) -> Result<f32, FractureDecodeError> {
        Ok(f32::from_bits(self.u32()?))
    }
}
