// SPDX-License-Identifier: MPL-2.0
//! Typed per-tile shapes and alternative tiles, stored in reserved [`TileDef::properties`] keys.
//!
//! A tile's collision, navigation and occlusion polygons and its alternatives (flipped or
//! transposed variants offered by the palette) live in custom properties whose keys start with
//! [`RESERVED_PREFIX`]. The `.tilemap.ron` format therefore carries them with no format change,
//! and every reader decodes them through this module (ADR-12836).
//!
//! Encodings, all [`PropertyValue::String`]:
//! - polygons: points `x,y` separated by spaces, polygons separated by `;`, in tile pixels with the
//!   origin at the tile's top-left corner and +Y down (`"0,0 16,0 16,16;4,4 8,4 8,8"`);
//! - alternatives: flip tokens separated by spaces, each a non-empty subset of `x` (flip
//!   horizontally), `y` (flip vertically) and `d` (transpose), letters in that order (`"x y xy"`).
//!
//! Numbers are written with Rust's shortest round-trip `f32` formatting, so decode(encode(p)) == p.

use std::fmt::Write as _;

use crate::tilemap::{FLIP_DIAGONAL_BIT, FLIP_X_BIT, FLIP_Y_BIT, PropertyValue, TileDef};

/// Prefix of every property key this module owns. Ordinary custom properties do not use it.
pub const RESERVED_PREFIX: &str = "regia.";
/// Property key of a tile's collision polygons.
pub const COLLISION_POLYGONS_KEY: &str = "regia.collision_polygons";
/// Property key of a tile's navigation polygons.
pub const NAVIGATION_POLYGONS_KEY: &str = "regia.navigation_polygons";
/// Property key of a tile's occlusion (light occluder) polygons.
pub const OCCLUSION_POLYGONS_KEY: &str = "regia.occlusion_polygons";
/// Property key of a tile's alternatives.
pub const ALTERNATIVES_KEY: &str = "regia.alternatives";
/// Property key of a tile layer's shadow-casting flag (`false` disables shadows for that layer).
pub const CASTS_SHADOWS_KEY: &str = "regia.casts_shadows";

/// Most polygons one shape kind of one tile holds.
pub const MAX_TILE_POLYGONS: usize = 64;
/// Most points one polygon holds.
pub const MAX_POLYGON_POINTS: usize = 1024;
/// Largest absolute coordinate, in tile pixels. Shapes may extend past the tile, not without bound.
pub const MAX_SHAPE_COORD: f32 = 1_000_000.0;
/// Longest encoded value, in bytes: the tilemap format's custom-property string limit.
pub const MAX_ENCODED_BYTES: usize = 64 * 1024;

/// One polygon: points in tile pixels, origin top-left, +Y down.
pub type TilePolygon = Vec<[f32; 2]>;

/// A per-tile shape layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TileShapeKind {
    /// Physics collision.
    Collision,
    /// Walkable navigation area.
    Navigation,
    /// Light occlusion.
    Occlusion,
}

impl TileShapeKind {
    /// Every kind, in a stable order.
    pub const ALL: [Self; 3] = [Self::Collision, Self::Navigation, Self::Occlusion];

    /// The reserved property key holding this kind's polygons.
    #[must_use]
    pub const fn key(self) -> &'static str {
        match self {
            Self::Collision => COLLISION_POLYGONS_KEY,
            Self::Navigation => NAVIGATION_POLYGONS_KEY,
            Self::Occlusion => OCCLUSION_POLYGONS_KEY,
        }
    }

    /// The kind's name in agent requests: `collision`, `navigation` or `occlusion`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Collision => "collision",
            Self::Navigation => "navigation",
            Self::Occlusion => "occlusion",
        }
    }

    /// The kind named `name` ([`Self::name`]).
    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }
}

/// A flipped or transposed variant of a tile, placed as the tile's GID with flip bits.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TileAlternative {
    /// Mirror horizontally.
    pub flip_x: bool,
    /// Mirror vertically.
    pub flip_y: bool,
    /// Transpose (swap X and Y); with the flips this gives the 90-degree rotations.
    pub diagonal: bool,
}

impl TileAlternative {
    /// The token of this alternative (`x`, `y`, `d`, `xy`, `xd`, `yd`, `xyd`); empty for identity.
    #[must_use]
    pub fn token(self) -> String {
        let mut out = String::new();
        if self.flip_x {
            out.push('x');
        }
        if self.flip_y {
            out.push('y');
        }
        if self.diagonal {
            out.push('d');
        }
        out
    }

    /// The alternative written as `token` ([`Self::token`]); `None` for an empty, unordered,
    /// repeated or unknown token.
    #[must_use]
    pub fn parse(token: &str) -> Option<Self> {
        let mut alt = Self::default();
        let mut rank = 0u8;
        for c in token.chars() {
            let (next, flag) = match c {
                'x' => (1, &mut alt.flip_x),
                'y' => (2, &mut alt.flip_y),
                'd' => (3, &mut alt.diagonal),
                _ => return None,
            };
            if next <= rank {
                return None;
            }
            rank = next;
            *flag = true;
        }
        (rank > 0).then_some(alt)
    }

    /// True when no flag is set (the tile itself, not an alternative).
    #[must_use]
    pub const fn is_identity(self) -> bool {
        !(self.flip_x || self.flip_y || self.diagonal)
    }

    /// `gid` with this alternative's flip bits set (the bits already on `gid` are replaced).
    #[must_use]
    pub const fn apply(self, gid: u32) -> u32 {
        let mut out = gid & !(FLIP_X_BIT | FLIP_Y_BIT | FLIP_DIAGONAL_BIT);
        if self.flip_x {
            out |= FLIP_X_BIT;
        }
        if self.flip_y {
            out |= FLIP_Y_BIT;
        }
        if self.diagonal {
            out |= FLIP_DIAGONAL_BIT;
        }
        out
    }
}

/// Why per-tile shape or alternative data could not be read or written.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TileDataError {
    /// The reserved key holds a value that is not a string.
    #[error("property `{0}` must be a string")]
    NotAString(&'static str),
    /// A coordinate is not a finite number within [`MAX_SHAPE_COORD`].
    #[error("bad coordinate `{0}`: expected a finite number within +/-{MAX_SHAPE_COORD}")]
    BadCoordinate(String),
    /// A point is not two comma-separated numbers.
    #[error("bad point `{0}`: expected `x,y`")]
    BadPoint(String),
    /// A polygon has fewer than three points.
    #[error("a polygon needs at least 3 points, found {0}")]
    TooFewPoints(usize),
    /// A polygon has more than [`MAX_POLYGON_POINTS`] points.
    #[error("a polygon holds at most {MAX_POLYGON_POINTS} points, found {0}")]
    TooManyPoints(usize),
    /// More than [`MAX_TILE_POLYGONS`] polygons.
    #[error("a tile holds at most {MAX_TILE_POLYGONS} polygons per shape, found {0}")]
    TooManyPolygons(usize),
    /// The encoded value is longer than [`MAX_ENCODED_BYTES`].
    #[error("the encoded value is {0} bytes, more than {MAX_ENCODED_BYTES}")]
    TooLong(usize),
    /// An alternative token is empty, unordered, repeated or unknown.
    #[error("bad alternative `{0}`: expected a subset of `x`, `y`, `d` in that order")]
    BadAlternative(String),
    /// The same alternative is listed twice.
    #[error("alternative `{0}` is listed twice")]
    DuplicateAlternative(String),
}

fn coord(text: &str) -> Result<f32, TileDataError> {
    match text.parse::<f32>() {
        Ok(v) if v.is_finite() && v.abs() <= MAX_SHAPE_COORD => Ok(v),
        _ => Err(TileDataError::BadCoordinate(text.to_owned())),
    }
}

fn check_polygons(polygons: &[TilePolygon]) -> Result<(), TileDataError> {
    if polygons.len() > MAX_TILE_POLYGONS {
        return Err(TileDataError::TooManyPolygons(polygons.len()));
    }
    for polygon in polygons {
        if polygon.len() < 3 {
            return Err(TileDataError::TooFewPoints(polygon.len()));
        }
        if polygon.len() > MAX_POLYGON_POINTS {
            return Err(TileDataError::TooManyPoints(polygon.len()));
        }
        for v in polygon.iter().flatten() {
            if !v.is_finite() || v.abs() > MAX_SHAPE_COORD {
                return Err(TileDataError::BadCoordinate(v.to_string()));
            }
        }
    }
    Ok(())
}

/// `polygons` in the reserved string encoding (module docs); empty input gives an empty string.
///
/// # Errors
/// A polygon with fewer than 3 or more than [`MAX_POLYGON_POINTS`] points, more than
/// [`MAX_TILE_POLYGONS`] polygons, a coordinate outside [`MAX_SHAPE_COORD`] or not finite, or an
/// encoding longer than [`MAX_ENCODED_BYTES`].
pub fn encode_polygons(polygons: &[TilePolygon]) -> Result<String, TileDataError> {
    check_polygons(polygons)?;
    let mut out = String::new();
    for (i, polygon) in polygons.iter().enumerate() {
        if i > 0 {
            out.push(';');
        }
        for (j, [x, y]) in polygon.iter().enumerate() {
            if j > 0 {
                out.push(' ');
            }
            // Writing to a String cannot fail.
            let _ = write!(out, "{x},{y}");
        }
    }
    if out.len() > MAX_ENCODED_BYTES {
        return Err(TileDataError::TooLong(out.len()));
    }
    Ok(out)
}

/// The polygons encoded in `text` ([`encode_polygons`]); an empty or blank string gives none.
///
/// # Errors
/// A malformed point or coordinate, or any limit [`encode_polygons`] enforces.
pub fn decode_polygons(text: &str) -> Result<Vec<TilePolygon>, TileDataError> {
    if text.len() > MAX_ENCODED_BYTES {
        return Err(TileDataError::TooLong(text.len()));
    }
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let mut polygons = Vec::new();
    for part in text.split(';') {
        if polygons.len() == MAX_TILE_POLYGONS {
            return Err(TileDataError::TooManyPolygons(MAX_TILE_POLYGONS + 1));
        }
        let mut polygon = Vec::new();
        for point in part.split_whitespace() {
            if polygon.len() == MAX_POLYGON_POINTS {
                return Err(TileDataError::TooManyPoints(MAX_POLYGON_POINTS + 1));
            }
            let Some((x, y)) = point.split_once(',') else {
                return Err(TileDataError::BadPoint(point.to_owned()));
            };
            polygon.push([coord(x)?, coord(y)?]);
        }
        polygons.push(polygon);
    }
    check_polygons(&polygons)?;
    Ok(polygons)
}

/// The `kind` polygons of `def`; none when the key is absent.
///
/// # Errors
/// The key holds a non-string value or a malformed encoding.
pub fn tile_polygons(def: &TileDef, kind: TileShapeKind) -> Result<Vec<TilePolygon>, TileDataError> {
    match def.properties.get(kind.key()) {
        None => Ok(Vec::new()),
        Some(PropertyValue::String(text)) => decode_polygons(text),
        Some(_) => Err(TileDataError::NotAString(kind.key())),
    }
}

/// Stores `polygons` as the `kind` shape of `def`; an empty list removes the key.
///
/// # Errors
/// Any limit [`encode_polygons`] enforces; `def` is unchanged then.
pub fn set_tile_polygons(
    def: &mut TileDef,
    kind: TileShapeKind,
    polygons: &[TilePolygon],
) -> Result<(), TileDataError> {
    if polygons.is_empty() {
        def.properties.remove(kind.key());
        return Ok(());
    }
    let text = encode_polygons(polygons)?;
    def.properties
        .insert(kind.key().to_owned(), PropertyValue::String(text));
    Ok(())
}

/// `alternatives` in the reserved token encoding (module docs).
///
/// # Errors
/// The identity (no flag) or a repeated alternative.
pub fn encode_alternatives(alternatives: &[TileAlternative]) -> Result<String, TileDataError> {
    let mut out = String::new();
    for (i, alt) in alternatives.iter().enumerate() {
        if alt.is_identity() {
            return Err(TileDataError::BadAlternative(String::new()));
        }
        if alternatives[..i].contains(alt) {
            return Err(TileDataError::DuplicateAlternative(alt.token()));
        }
        if i > 0 {
            out.push(' ');
        }
        out.push_str(&alt.token());
    }
    Ok(out)
}

/// The alternatives encoded in `text` ([`encode_alternatives`]), in listed order.
///
/// # Errors
/// A bad or repeated token.
pub fn decode_alternatives(text: &str) -> Result<Vec<TileAlternative>, TileDataError> {
    if text.len() > MAX_ENCODED_BYTES {
        return Err(TileDataError::TooLong(text.len()));
    }
    let mut out: Vec<TileAlternative> = Vec::new();
    for token in text.split_whitespace() {
        let alt =
            TileAlternative::parse(token).ok_or_else(|| TileDataError::BadAlternative(token.to_owned()))?;
        if out.contains(&alt) {
            return Err(TileDataError::DuplicateAlternative(token.to_owned()));
        }
        out.push(alt);
    }
    Ok(out)
}

/// The alternatives of `def`; none when the key is absent.
///
/// # Errors
/// The key holds a non-string value or a malformed encoding.
pub fn tile_alternatives(def: &TileDef) -> Result<Vec<TileAlternative>, TileDataError> {
    match def.properties.get(ALTERNATIVES_KEY) {
        None => Ok(Vec::new()),
        Some(PropertyValue::String(text)) => decode_alternatives(text),
        Some(_) => Err(TileDataError::NotAString(ALTERNATIVES_KEY)),
    }
}

/// Stores `alternatives` on `def`; an empty list removes the key.
///
/// # Errors
/// The identity or a repeated alternative; `def` is unchanged then.
pub fn set_tile_alternatives(
    def: &mut TileDef,
    alternatives: &[TileAlternative],
) -> Result<(), TileDataError> {
    if alternatives.is_empty() {
        def.properties.remove(ALTERNATIVES_KEY);
        return Ok(());
    }
    let text = encode_alternatives(alternatives)?;
    def.properties
        .insert(ALTERNATIVES_KEY.to_owned(), PropertyValue::String(text));
    Ok(())
}

/// True when `key` is reserved for this module (starts with [`RESERVED_PREFIX`]).
#[must_use]
pub fn is_reserved_key(key: &str) -> bool {
    key.starts_with(RESERVED_PREFIX)
}

/// True unless `properties` explicitly sets [`CASTS_SHADOWS_KEY`] to `false` (spec 86 § 16.3).
#[must_use]
pub fn layer_casts_shadows(properties: &std::collections::BTreeMap<String, PropertyValue>) -> bool {
    match properties.get(CASTS_SHADOWS_KEY) {
        Some(PropertyValue::Bool(false)) => false,
        Some(PropertyValue::String(s)) if s.trim().eq_ignore_ascii_case("false") => false,
        _ => true,
    }
}

/// Occlusion polygons of `def` (`regia.occlusion_polygons`); empty when absent or malformed.
#[must_use]
pub fn tile_occlusion_polygons(def: &TileDef) -> Vec<TilePolygon> {
    match tile_polygons(def, TileShapeKind::Occlusion) {
        Ok(polygons) => polygons,
        Err(err) => {
            tracing::warn!(
                target: "regia_2d",
                tile_id = def.id,
                error = %err,
                "invalid regia.occlusion_polygons; skipped"
            );
            Vec::new()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tilemap::{
        Orientation, TILEMAP_FORMAT_VERSION, TileCollision, TileFrame, TileMapAsset, TilesetDef,
    };

    fn square(size: f32) -> TilePolygon {
        vec![[0.0, 0.0], [size, 0.0], [size, size], [0.0, size]]
    }

    #[test]
    fn polygons_round_trip_exactly() {
        let polygons = vec![square(16.0), vec![[0.1, 0.2], [15.333_333, -2.5], [7.75, 1.0e-3]]];
        let text = encode_polygons(&polygons).expect("valid");
        assert_eq!(text, "0,0 16,0 16,16 0,16;0.1,0.2 15.333333,-2.5 7.75,0.001");
        assert_eq!(decode_polygons(&text).expect("valid"), polygons);
        assert!(decode_polygons("").expect("valid").is_empty());
        assert!(decode_polygons("  ").expect("valid").is_empty());
    }

    #[test]
    fn polygon_limits_are_errors() {
        assert_eq!(
            encode_polygons(&[vec![[0.0, 0.0], [1.0, 0.0]]]),
            Err(TileDataError::TooFewPoints(2))
        );
        assert!(matches!(
            encode_polygons(&[vec![[f32::NAN, 0.0], [1.0, 0.0], [1.0, 1.0]]]),
            Err(TileDataError::BadCoordinate(_))
        ));
        assert!(matches!(
            encode_polygons(&[vec![[2.0e6, 0.0], [1.0, 0.0], [1.0, 1.0]]]),
            Err(TileDataError::BadCoordinate(_))
        ));
        let many = vec![square(1.0); MAX_TILE_POLYGONS + 1];
        assert_eq!(
            encode_polygons(&many),
            Err(TileDataError::TooManyPolygons(MAX_TILE_POLYGONS + 1))
        );
        let long: TilePolygon = (0..=MAX_POLYGON_POINTS).map(|i| [i as f32, 0.0]).collect();
        assert_eq!(
            encode_polygons(&[long]),
            Err(TileDataError::TooManyPoints(MAX_POLYGON_POINTS + 1))
        );
        assert!(matches!(
            decode_polygons("0,0 1"),
            Err(TileDataError::BadPoint(_))
        ));
        assert!(matches!(
            decode_polygons("0,0 1,0 inf,1"),
            Err(TileDataError::BadCoordinate(_))
        ));
        assert!(matches!(
            decode_polygons(&"0,0 1,0 1,1;".repeat(MAX_TILE_POLYGONS + 1)),
            Err(TileDataError::TooManyPolygons(_))
        ));
    }

    #[test]
    fn alternatives_parse_and_apply_flip_bits() {
        let alts = vec![
            TileAlternative {
                flip_x: true,
                ..Default::default()
            },
            TileAlternative {
                flip_x: true,
                flip_y: true,
                diagonal: false,
            },
            TileAlternative {
                flip_x: false,
                flip_y: true,
                diagonal: true,
            },
        ];
        let text = encode_alternatives(&alts).expect("valid");
        assert_eq!(text, "x xy yd");
        assert_eq!(decode_alternatives(&text).expect("valid"), alts);
        assert_eq!(alts[1].apply(7), 7 | FLIP_X_BIT | FLIP_Y_BIT);
        assert_eq!(alts[0].apply(7 | FLIP_DIAGONAL_BIT), 7 | FLIP_X_BIT);
        for bad in ["", "yx", "xx", "q", "dx"] {
            assert_eq!(TileAlternative::parse(bad), None, "{bad}");
        }
        assert!(matches!(
            decode_alternatives("x x"),
            Err(TileDataError::DuplicateAlternative(_))
        ));
        assert!(matches!(
            encode_alternatives(&[TileAlternative::default()]),
            Err(TileDataError::BadAlternative(_))
        ));
    }

    #[test]
    fn tile_fields_round_trip_through_the_tilemap_file() {
        let mut def = TileDef {
            id: 3,
            class: "wall".into(),
            collision: TileCollision::Solid,
            animation: vec![TileFrame {
                tile: 3,
                duration_ms: 100,
            }],
            ..Default::default()
        };
        def.properties.insert("hp".into(), PropertyValue::Int(5));
        set_tile_polygons(&mut def, TileShapeKind::Collision, &[square(16.0)]).expect("valid");
        set_tile_polygons(&mut def, TileShapeKind::Navigation, &[square(8.0)]).expect("valid");
        set_tile_polygons(
            &mut def,
            TileShapeKind::Occlusion,
            &[vec![[0.5, 0.5], [3.0, 0.5], [3.0, 2.25]]],
        )
        .expect("valid");
        set_tile_alternatives(
            &mut def,
            &[TileAlternative {
                flip_x: true,
                ..Default::default()
            }],
        )
        .expect("valid");
        let map = TileMapAsset {
            version: TILEMAP_FORMAT_VERSION,
            orientation: Orientation::default(),
            width: 1,
            height: 1,
            tile_width: 16,
            tile_height: 16,
            background: None,
            tilesets: vec![TilesetDef {
                name: "t".into(),
                first_gid: 1,
                image: "t.png".into(),
                image_width: 64,
                image_height: 16,
                tile_width: 16,
                tile_height: 16,
                columns: 4,
                tile_count: 4,
                spacing: 0,
                margin: 0,
                tiles: vec![def.clone()],
                properties: std::collections::BTreeMap::new(),
            }],
            layers: Vec::new(),
            properties: Default::default(),
        };
        map.validate().expect("valid");
        let back = TileMapAsset::from_ron(&map.to_ron().expect("valid")).expect("valid");
        let read = back.tilesets[0].tile(3).expect("valid");
        assert_eq!(read, &def);
        for kind in TileShapeKind::ALL {
            assert_eq!(
                tile_polygons(read, kind).expect("valid"),
                tile_polygons(&def, kind).expect("valid")
            );
        }
        assert_eq!(tile_alternatives(read).expect("valid").len(), 1);
        set_tile_polygons(&mut def, TileShapeKind::Collision, &[]).expect("valid");
        assert!(!def.properties.contains_key(COLLISION_POLYGONS_KEY));
        def.properties
            .insert(ALTERNATIVES_KEY.into(), PropertyValue::Int(1));
        assert_eq!(
            tile_alternatives(&def),
            Err(TileDataError::NotAString(ALTERNATIVES_KEY))
        );
        assert!(is_reserved_key(NAVIGATION_POLYGONS_KEY));
        assert!(!is_reserved_key("hp"));
        assert_eq!(TileShapeKind::parse("occlusion"), Some(TileShapeKind::Occlusion));
        assert_eq!(TileShapeKind::parse("light"), None);
    }
}
