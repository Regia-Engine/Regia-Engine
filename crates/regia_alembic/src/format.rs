// SPDX-License-Identifier: MIT
// Ported from Algebraic-UG/alembic_rust @ 6f7ad9b1265dc32b2626abaca15d793f33a59bd8 (MIT),
// src/format/{layout,ogawa,data_type,schema}.rs
// (https://github.com/Algebraic-UG/alembic_rust). Copyright (c) 2026 Algebraic UG. Changed for Regia Engine.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without restriction,
// including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense,
// and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so,
// subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or substantial
// portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT
// LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
// WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
// SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//! Constants and small types of the file layout, shared by the writer and the reader.

use crate::hash::DIGEST_LEN;

pub(crate) const MAGIC: &[u8; 5] = b"Ogawa";
pub(crate) const FROZEN: u8 = 0xff;
pub(crate) const FROZEN_OFFSET: u64 = 5;
pub(crate) const CONTAINER_VERSION: [u8; 2] = [0, 1];
pub(crate) const ROOT_OFFSET: u64 = 8;
pub(crate) const HEADER_LEN: u64 = 16;

/// Set in a child reference that names a data record; clear for a group record.
pub(crate) const DATA_BIT: u64 = 1 << 63;
/// Record positions stay below this value.
pub(crate) const POSITION_LIMIT: u64 = 0x7fff_ffff_ffff_ffff;

/// Version of the archive layout inside the container.
pub(crate) const ARCHIVE_VERSION: i32 = 0;
/// The Alembic library version (1.8.12) whose layout this crate writes.
pub(crate) const LIBRARY_VERSION: i32 = 10_812;

/// Two digests that end the header record of an object's children: its properties and its children.
pub(crate) const HIERARCHY_HASHES_LEN: usize = 2 * DIGEST_LEN;

/// Bit fields of the first word of a property header.
pub(crate) mod property_bits {
    pub(crate) const KIND_MASK: u32 = 0b11;
    pub(crate) const COMPOUND: u32 = 0;
    pub(crate) const SCALAR: u32 = 1;
    pub(crate) const ARRAY: u32 = 2;
    /// An array whose samples all have one element.
    pub(crate) const SCALAR_LIKE_ARRAY: u32 = 3;
    /// The byte width of the fields after the word: 0 = 1 byte, 1 = 2 bytes, 2 = 4 bytes.
    pub(crate) const WIDTH_SHIFT: u32 = 2;
    pub(crate) const POD_SHIFT: u32 = 4;
    pub(crate) const HAS_TIME_SAMPLING: u32 = 1 << 8;
    /// The first and last changed sample follow the sample count.
    pub(crate) const HAS_CHANGED_RANGE: u32 = 1 << 9;
    /// All samples have the same element count.
    pub(crate) const HOMOGENEOUS: u32 = 1 << 10;
    /// All samples are equal and only one is stored.
    pub(crate) const CONSTANT: u32 = 1 << 11;
    pub(crate) const EXTENT_SHIFT: u32 = 12;
    pub(crate) const METADATA_SHIFT: u32 = 20;
}

/// Metadata index of an entry without metadata.
pub(crate) const NO_METADATA: u8 = 0;
/// Metadata index of an entry whose metadata follows in place instead of in the dictionary.
pub(crate) const INLINE_METADATA: u8 = 255;

/// Names of the schemas and properties this crate reads and writes.
pub(crate) mod names {
    pub(crate) const TOP_OBJECT: &str = "ABC";
    pub(crate) const SCHEMA_KEY: &str = "schema";
    pub(crate) const SCHEMA_BASE_KEY: &str = "schemaBaseType";
    pub(crate) const SCHEMA_TITLE_KEY: &str = "schemaObjTitle";
    pub(crate) const GEOM_BASE: &str = "AbcGeom_GeomBase_v1";
    pub(crate) const XFORM: &str = "AbcGeom_Xform_v3";
    pub(crate) const POLY_MESH: &str = "AbcGeom_PolyMesh_v1";
    pub(crate) const CURVES: &str = "AbcGeom_Curve_v2";
    pub(crate) const POINTS: &str = "AbcGeom_Points_v1";

    pub(crate) const XFORM_COMPOUND: &str = ".xform";
    pub(crate) const GEOM_COMPOUND: &str = ".geom";
    pub(crate) const ARB_GEOM_PARAMS: &str = ".arbGeomParams";

    pub(crate) const INHERITS: &str = ".inherits";
    pub(crate) const OPS: &str = ".ops";
    pub(crate) const VALS: &str = ".vals";
    pub(crate) const NOT_IDENTITY: &str = "isNotConstantIdentity";
    pub(crate) const ANIMATED_CHANNELS: &str = ".animChans";

    pub(crate) const POSITIONS: &str = "P";
    pub(crate) const SELF_BOUNDS: &str = ".selfBnds";
    pub(crate) const VELOCITIES: &str = ".velocities";
    pub(crate) const NORMALS: &str = "N";
    pub(crate) const UVS: &str = "uv";
    pub(crate) const FACE_INDICES: &str = ".faceIndices";
    pub(crate) const FACE_COUNTS: &str = ".faceCounts";
    pub(crate) const CURVE_COUNTS: &str = "nVertices";
    pub(crate) const CURVE_BASIS_AND_TYPE: &str = "curveBasisAndType";
    pub(crate) const CURVE_WIDTHS: &str = "width";
    pub(crate) const POINT_IDS: &str = ".pointIds";
    pub(crate) const POINT_WIDTHS: &str = ".widths";
    /// The value array of an indexed geometry parameter.
    pub(crate) const PARAM_VALUES: &str = ".vals";
    /// The index array of an indexed geometry parameter.
    pub(crate) const PARAM_INDICES: &str = ".indices";
}

/// The scalar type of a property's components.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
#[expect(missing_docs, reason = "the variant names are the type names")]
pub enum Pod {
    Bool,
    Uint8,
    Int8,
    Uint16,
    Int16,
    Uint32,
    Int32,
    Uint64,
    Int64,
    Float16,
    Float32,
    Float64,
    String,
    WideString,
}

const PODS: [Pod; 14] = [
    Pod::Bool,
    Pod::Uint8,
    Pod::Int8,
    Pod::Uint16,
    Pod::Int16,
    Pod::Uint32,
    Pod::Int32,
    Pod::Uint64,
    Pod::Int64,
    Pod::Float16,
    Pod::Float32,
    Pod::Float64,
    Pod::String,
    Pod::WideString,
];

impl Pod {
    pub(crate) fn from_code(code: u32) -> Option<Pod> {
        PODS.get(code as usize).copied()
    }

    pub(crate) fn code(self) -> u32 {
        self as u32
    }

    /// The type name Alembic tools print, such as `float32_t`.
    pub fn name(self) -> &'static str {
        match self {
            Pod::Bool => "bool_t",
            Pod::Uint8 => "uint8_t",
            Pod::Int8 => "int8_t",
            Pod::Uint16 => "uint16_t",
            Pod::Int16 => "int16_t",
            Pod::Uint32 => "uint32_t",
            Pod::Int32 => "int32_t",
            Pod::Uint64 => "uint64_t",
            Pod::Int64 => "int64_t",
            Pod::Float16 => "float16_t",
            Pod::Float32 => "float32_t",
            Pod::Float64 => "float64_t",
            Pod::String => "string",
            Pod::WideString => "wstring",
        }
    }
}

/// The type of one element of a property: `extent` components of type `pod`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DataType {
    /// The component type.
    pub pod: Pod,
    /// How many components one element has, for example 3 for a position.
    pub extent: u8,
}

impl DataType {
    pub(crate) const fn new(pod: Pod, extent: u8) -> Self {
        DataType { pod, extent }
    }
}
