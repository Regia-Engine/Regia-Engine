// SPDX-License-Identifier: MPL-2.0
//! The domain rectangles of a geometry loaded with its voxel field (spec 122 § 11.3): where the field, not the
//! ground lattice, is the solid. The static queries ask [`Domains::holds`] before they take a ground hit.
//!
//! The type is always there, so the static code has one form. Without the feature `d2_voxels`, or on a geometry
//! loaded without a field, it holds no rectangle and answers `false`.

#[cfg(feature = "d2_voxels")]
use crate::units::m_to_mm;

/// One volume's domain: its rectangle and the height range of its box, world millimeters.
#[cfg(feature = "d2_voxels")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Domain {
    /// The volume.
    pub(crate) id: regia_voxel_core::VolumeId,
    /// The rectangle, half-open.
    pub(crate) rect: crate::voxel_table::DomainRect,
    /// Lowest and highest height of the box.
    pub(crate) y_mm: [i64; 2],
}

#[cfg(feature = "d2_voxels")]
impl Domain {
    /// The rectangle as the clip of a field query, `[[x0, z0], [x1, z1]]`. A volume's box is within `i32`
    /// millimeters, so no corner saturates.
    pub(crate) fn clip_mm(&self) -> [[i32; 2]; 2] {
        let narrow = |v: i64| v.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        [self.rect.min_mm.map(narrow), self.rect.max_mm.map(narrow)]
    }
}

/// Every domain of a geometry, ascending volume id. Rectangles of two volumes never overlap (the cook refuses
/// volumes that touch).
#[derive(Clone, Debug, Default)]
pub(crate) struct Domains {
    #[cfg(feature = "d2_voxels")]
    list: Vec<Domain>,
}

impl Domains {
    /// Whether a point lies inside a domain rectangle, tested on its millimeter coordinates.
    #[cfg(not(feature = "d2_voxels"))]
    #[inline]
    pub(crate) const fn holds(&self, _x: f32, _z: f32) -> bool {
        false
    }

    /// Whether a point lies inside a domain rectangle, tested on its millimeter coordinates.
    #[cfg(feature = "d2_voxels")]
    #[inline]
    pub(crate) fn holds(&self, x: f32, z: f32) -> bool {
        !self.list.is_empty() && self.at(x, z).is_some()
    }
}

impl Domains {
    /// Allocated heap bytes of the list (a [`Domain`] owns no heap memory).
    pub(crate) fn heap_bytes(&self) -> u64 {
        #[cfg(feature = "d2_voxels")]
        {
            (self.list.capacity() * std::mem::size_of::<Domain>()) as u64
        }
        #[cfg(not(feature = "d2_voxels"))]
        {
            0
        }
    }
}

#[cfg(feature = "d2_voxels")]
impl Domains {
    /// The domains of the volumes of a cooked map.
    pub(crate) fn of(cooked: &crate::WorldGeomCooked) -> Self {
        let list = cooked
            .voxels
            .iter()
            .map(|v| {
                let (lo, hi) = v.spec.box_mm();
                Domain {
                    id: v.spec.id,
                    rect: crate::voxel_table::DomainRect::of(&v.spec, &cooked.lattice),
                    y_mm: [lo[1], hi[1]],
                }
            })
            .collect();
        Self { list }
    }

    /// Every domain, ascending volume id.
    pub(crate) fn list(&self) -> &[Domain] {
        &self.list
    }

    /// The domain a point lies in. A point that is not finite lies in none.
    pub(crate) fn at(&self, x: f32, z: f32) -> Option<&Domain> {
        if self.list.is_empty() || !(x.is_finite() && z.is_finite()) {
            return None;
        }
        let (x_mm, z_mm) = (i64::from(m_to_mm(x)), i64::from(m_to_mm(z)));
        self.list.iter().find(|d| d.rect.contains(x_mm, z_mm))
    }
}
