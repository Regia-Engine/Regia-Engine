// SPDX-License-Identifier: MPL-2.0
//! Little-endian conversion between typed values and sample bytes.

use crate::format::{DataType, Pod};

/// A single number of a sample.
pub(crate) trait Component: Copy + Default {
    const POD: Pod;
    const WIDTH: usize;
    fn put(self, into: &mut Vec<u8>);
    /// Reads the number at the start of `bytes`, which holds at least [`Self::WIDTH`] bytes.
    fn take(bytes: &[u8]) -> Self;
}

macro_rules! components {
    ($($ty:ty => $pod:ident),* $(,)?) => {$(
        impl Component for $ty {
            const POD: Pod = Pod::$pod;
            const WIDTH: usize = size_of::<$ty>();

            fn put(self, into: &mut Vec<u8>) {
                into.extend_from_slice(&self.to_le_bytes());
            }

            fn take(bytes: &[u8]) -> Self {
                let mut own = [0u8; size_of::<$ty>()];
                own.copy_from_slice(&bytes[..size_of::<$ty>()]);
                <$ty>::from_le_bytes(own)
            }
        }
    )*};
}

components! {
    u8 => Uint8,
    i32 => Int32,
    u32 => Uint32,
    u64 => Uint64,
    f32 => Float32,
    f64 => Float64,
}

/// One element of an array sample: a number, or a fixed group of numbers such as a position.
pub(crate) trait Element: Copy {
    const TYPE: DataType;
    /// The bytes one element takes in the file.
    const WIDTH: usize;
    fn put(self, into: &mut Vec<u8>);
    /// Reads the element at the start of `bytes`, which holds at least [`Self::WIDTH`] bytes.
    fn take(bytes: &[u8]) -> Self;
}

impl<C: Component> Element for C {
    const TYPE: DataType = DataType::new(C::POD, 1);
    const WIDTH: usize = C::WIDTH;

    fn put(self, into: &mut Vec<u8>) {
        Component::put(self, into);
    }

    fn take(bytes: &[u8]) -> Self {
        Component::take(bytes)
    }
}

impl<C: Component, const N: usize> Element for [C; N] {
    const TYPE: DataType = DataType::new(C::POD, N as u8);
    const WIDTH: usize = N * C::WIDTH;

    fn put(self, into: &mut Vec<u8>) {
        for component in self {
            component.put(into);
        }
    }

    fn take(bytes: &[u8]) -> Self {
        std::array::from_fn(|i| Component::take(&bytes[i * C::WIDTH..]))
    }
}

/// The file bytes of `elements`.
pub(crate) fn encode<E: Element>(elements: &[E]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(elements.len() * E::WIDTH);
    for element in elements {
        element.put(&mut bytes);
    }
    bytes
}

/// The elements in `bytes`; `None` if the length is not a whole number of elements.
pub(crate) fn decode<E: Element>(bytes: &[u8]) -> Option<Vec<E>> {
    bytes
        .len()
        .is_multiple_of(E::WIDTH)
        .then(|| bytes.chunks_exact(E::WIDTH).map(E::take).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn elements_round_trip_as_little_endian() {
        let bytes = encode(&[[1.0f32, -2.5], [0.0, f32::MAX]]);
        assert_eq!(bytes[..4], [0, 0, 0x80, 0x3f]);
        assert_eq!(
            decode::<[f32; 2]>(&bytes),
            Some(vec![[1.0, -2.5], [0.0, f32::MAX]])
        );
        assert_eq!(decode::<[f32; 3]>(&bytes), None);
        assert_eq!(decode::<u64>(&[]), Some(vec![]));
    }
}
