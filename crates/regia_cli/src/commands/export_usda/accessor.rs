// SPDX-License-Identifier: MPL-2.0
//! Reads glTF accessors into rows of numbers.
//!
//! The `gltf` crate's own readers panic on a count of 0, on a component type the attribute does not
//! allow, and (in debug builds) on a size mismatch. The file comes from outside, so every range and
//! type is checked here and a bad one is a refusal.

use gltf::Accessor;
use gltf::accessor::DataType;
use gltf::accessor::sparse::IndexType;
use gltf::buffer::View;

use super::UsdaError;

type Buffers<'a> = &'a [gltf::buffer::Data];

/// The most rows an accessor without a buffer view may ask for. Its rows are all zero, so no file
/// size bounds them.
const MAX_ROWS_WITHOUT_DATA: usize = 1 << 24;

fn invalid(what: &str, reason: &str) -> UsdaError {
    UsdaError::new("usda_glb_invalid", format!("{what}: {reason}"))
}

/// Rows of `N` finite numbers. Integer components are the normalized form glTF gives them.
pub(super) fn floats<const N: usize>(
    accessor: &Accessor<'_>,
    buffers: Buffers<'_>,
    what: &str,
) -> Result<Vec<[f32; N]>, UsdaError> {
    let convert = |kind: DataType, bytes: &[u8]| -> Option<f32> {
        // glTF packs only UVs, weights and rotations into integers. A packed position or matrix is
        // not in the normalized form, so reading it as one would misplace the mesh.
        if kind != DataType::F32 && (N == 3 || N == 16) {
            return None;
        }
        Some(match (kind, bytes) {
            (DataType::F32, &[a, b, c, d]) => f32::from_le_bytes([a, b, c, d]),
            (DataType::U8, &[a]) => f32::from(a) / 255.0,
            (DataType::I8, &[a]) => (f32::from(i8::from_le_bytes([a])) / 127.0).max(-1.0),
            (DataType::U16, &[a, b]) => f32::from(u16::from_le_bytes([a, b])) / 65535.0,
            (DataType::I16, &[a, b]) => (f32::from(i16::from_le_bytes([a, b])) / 32767.0).max(-1.0),
            _ => return None,
        })
    };
    let rows = read(accessor, buffers, what, 0.0, convert)?;
    if rows.iter().flatten().any(|value| !value.is_finite()) {
        return Err(invalid(what, "a value is not a finite number"));
    }
    Ok(rows)
}

/// Rows of `N` unsigned integers.
pub(super) fn ints<const N: usize>(
    accessor: &Accessor<'_>,
    buffers: Buffers<'_>,
    what: &str,
) -> Result<Vec<[u32; N]>, UsdaError> {
    read(accessor, buffers, what, 0, |kind, bytes| {
        Some(match (kind, bytes) {
            (DataType::U8, &[a]) => u32::from(a),
            (DataType::U16, &[a, b]) => u32::from(u16::from_le_bytes([a, b])),
            (DataType::U32, &[a, b, c, d]) => u32::from_le_bytes([a, b, c, d]),
            _ => return None,
        })
    })
}

fn read<const N: usize, T: Copy>(
    accessor: &Accessor<'_>,
    buffers: Buffers<'_>,
    what: &str,
    zero: T,
    convert: impl Fn(DataType, &[u8]) -> Option<T>,
) -> Result<Vec<[T; N]>, UsdaError> {
    if accessor.dimensions().multiplicity() != N {
        return Err(invalid(what, "its accessor has the wrong number of components"));
    }
    let kind = accessor.data_type();
    let row_of = |bytes: &[u8]| -> Option<[T; N]> {
        let mut row = [zero; N];
        for (value, component) in row.iter_mut().zip(bytes.chunks_exact(kind.size())) {
            *value = convert(kind, component)?;
        }
        Some(row)
    };
    let wrong_type = || invalid(what, "its accessor has the wrong component type");
    let outside = || invalid(what, "its accessor reaches outside the file's data");

    let width = kind.size() * N;
    let mut rows: Vec<[T; N]> = match accessor.view() {
        Some(view) => slices(&view, accessor.offset(), accessor.count(), width, buffers)
            .ok_or_else(outside)?
            .map(|bytes| row_of(bytes).ok_or_else(wrong_type))
            .collect::<Result<_, _>>()?,
        None if accessor.count() > MAX_ROWS_WITHOUT_DATA => return Err(outside()),
        None => vec![[zero; N]; accessor.count()],
    };
    if let Some(sparse) = accessor.sparse() {
        let (indices, values) = (sparse.indices(), sparse.values());
        let index_width = match indices.index_type() {
            IndexType::U8 => 1,
            IndexType::U16 => 2,
            IndexType::U32 => 4,
        };
        let at = slices(
            &indices.view(),
            indices.offset(),
            sparse.count(),
            index_width,
            buffers,
        )
        .ok_or_else(outside)?;
        let new =
            slices(&values.view(), values.offset(), sparse.count(), width, buffers).ok_or_else(outside)?;
        for (index, bytes) in at.zip(new) {
            let mut wide = [0; 4];
            wide[..index.len()].copy_from_slice(index);
            let row = usize::try_from(u32::from_le_bytes(wide))
                .ok()
                .and_then(|index| rows.get_mut(index))
                .ok_or_else(|| invalid(what, "a sparse index is outside its accessor"))?;
            *row = row_of(bytes).ok_or_else(wrong_type)?;
        }
    }
    Ok(rows)
}

/// The bytes of `count` elements of `width` bytes, or `None` when they do not all lie in the view.
fn slices<'b>(
    view: &View<'_>,
    offset: usize,
    count: usize,
    width: usize,
    buffers: Buffers<'b>,
) -> Option<impl Iterator<Item = &'b [u8]> + use<'b>> {
    let start = view.offset();
    let bytes = buffers
        .get(view.buffer().index())?
        .0
        .get(start..start.checked_add(view.length())?)?;
    let stride = view.stride().filter(|stride| *stride > 0).unwrap_or(width);
    if count > 0 {
        let end = stride
            .checked_mul(count - 1)?
            .checked_add(offset)?
            .checked_add(width)?;
        bytes.get(..end)?;
    }
    Some((0..count).filter_map(move |index| {
        let at = offset + stride * index;
        bytes.get(at..at + width)
    }))
}
