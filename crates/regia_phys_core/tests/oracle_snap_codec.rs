// SPDX-License-Identifier: MPL-2.0
//! Differential oracle: every encoder, decoder and arena operation of `snap`, `types` and `arena`
//! runs beside the verbatim source copy in [`reference`] on seeded inputs, and the outputs must be
//! equal byte for byte (floats compared with `to_bits`).

use std::collections::BTreeMap;

#[path = "support/rng.rs"]
mod rng;
use regia_phys_core::arena::{Arena, EntityId, RETIRED, Slot, SlotChange};
use regia_phys_core::snap::{self, Codec, Error, Reader, Writer};
use regia_phys_core::types::{Basis3, BasisPose, Collider, ColliderShape, Vec3};
use rng::Rng;

/// Cases per oracle (the brief's floor is 10k).
const CASES: usize = 12_000;

#[allow(dead_code, clippy::all)]
mod reference {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt;

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Vec3 {
        pub x: f32,
        pub y: f32,
        pub z: f32,
    }

    impl Vec3 {
        pub const ZERO: Vec3 = Vec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        };

        pub const fn new(x: f32, y: f32, z: f32) -> Self {
            Vec3 { x, y, z }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Mat3 {
        pub right: Vec3,
        pub up: Vec3,
        pub front: Vec3,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Transform {
        pub position: Vec3,
        pub rotation: Mat3,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub enum Shape {
        None,
        Sphere {
            radius: f32,
        },
        Box {
            centre: [f32; 3],
            half: [f32; 3],
        },
        Hull {
            centre: [f32; 3],
            radius: f32,
            wall: f32,
        },
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    pub struct Collider {
        pub shape: Shape,
        pub mass: f32,
    }

    pub const DEFAULT_MASS: f32 = 1500.0;

    impl Collider {
        pub const NONE: Collider = Collider {
            shape: Shape::None,
            mass: DEFAULT_MASS,
        };
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
    pub struct EntityId {
        pub index: u32,
        pub generation: u32,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum SnapshotError {
        BadMagic,
        UnsupportedVersion(u32),
        Truncated,
        BadUtf8,
        Invalid(&'static str),
        TrailingBytes,
    }

    impl fmt::Display for SnapshotError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                SnapshotError::BadMagic => write!(f, "not a snapshot (bad magic)"),
                SnapshotError::UnsupportedVersion(v) => write!(f, "unsupported snapshot version {v}"),
                SnapshotError::Truncated => write!(f, "snapshot is truncated"),
                SnapshotError::BadUtf8 => write!(f, "snapshot string is not UTF-8"),
                SnapshotError::Invalid(what) => write!(f, "invalid snapshot: {what}"),
                SnapshotError::TrailingBytes => write!(f, "bytes after the end of the snapshot"),
            }
        }
    }

    pub fn fnv1a(bytes: &[u8]) -> u64 {
        fnv1a_extend(0xcbf2_9ce4_8422_2325, bytes)
    }

    pub fn fnv1a_extend(mut hash: u64, bytes: &[u8]) -> u64 {
        for &b in bytes {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    pub fn put_u32(w: &mut Vec<u8>, v: u32) {
        w.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_u64(w: &mut Vec<u8>, v: u64) {
        w.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_f32(w: &mut Vec<u8>, v: f32) {
        w.extend_from_slice(&v.to_bits().to_le_bytes());
    }

    pub fn put_len(w: &mut Vec<u8>, n: usize) {
        put_u32(w, u32::try_from(n).expect("length exceeds u32"));
    }

    pub fn put_str(w: &mut Vec<u8>, s: &str) {
        put_len(w, s.len());
        w.extend_from_slice(s.as_bytes());
    }

    pub fn put_opt_f32(w: &mut Vec<u8>, v: Option<f32>) {
        match v {
            None => w.push(0),
            Some(v) => {
                w.push(1);
                put_f32(w, v);
            }
        }
    }

    pub fn put_opt_i32(w: &mut Vec<u8>, v: Option<i32>) {
        match v {
            None => w.push(0),
            Some(v) => {
                w.push(1);
                w.extend_from_slice(&v.to_le_bytes());
            }
        }
    }

    pub fn put_vec3(w: &mut Vec<u8>, v: Vec3) {
        for c in [v.x, v.y, v.z] {
            put_f32(w, c);
        }
    }

    pub fn put_opt_id(w: &mut Vec<u8>, id: Option<EntityId>) {
        match id {
            None => w.push(0),
            Some(id) => {
                w.push(1);
                put_id(w, id);
            }
        }
    }

    pub fn put_i32(w: &mut Vec<u8>, v: i32) {
        w.extend_from_slice(&v.to_le_bytes());
    }

    pub fn put_id(w: &mut Vec<u8>, id: EntityId) {
        put_u32(w, id.index);
        put_u32(w, id.generation);
    }

    /// `put_entity_marked`'s transform block.
    pub fn put_transform(w: &mut Vec<u8>, t: &Transform) {
        for v in [t.rotation.right, t.rotation.up, t.rotation.front, t.position] {
            for c in [v.x, v.y, v.z] {
                put_f32(w, c);
            }
        }
    }

    /// `put_entity_marked`'s radius line.
    pub fn put_radius(w: &mut Vec<u8>, radius: f32) {
        put_f32(w, radius);
    }

    /// `put_entity_marked`'s collider block.
    pub fn put_collider(w: &mut Vec<u8>, collider: &Collider) {
        match collider.shape {
            Shape::None => w.push(0),
            Shape::Sphere { radius } => {
                w.push(1);
                put_f32(w, radius);
            }
            Shape::Box { centre, half } => {
                w.push(2);
                for v in centre.into_iter().chain(half) {
                    put_f32(w, v);
                }
            }
            Shape::Hull { centre, radius, wall } => {
                w.push(3);
                for v in centre.into_iter().chain([radius, wall]) {
                    put_f32(w, v);
                }
            }
        }
        put_f32(w, collider.mass);
    }

    pub struct Reader<'a> {
        pub buf: &'a [u8],
        pub at: usize,
        pub version: u32,
    }

    impl Reader<'_> {
        pub fn bounded_count(
            &mut self,
            max: usize,
            min_record_bytes: usize,
            too_many: &'static str,
        ) -> Result<usize, SnapshotError> {
            let count = usize::try_from(self.u32()?).map_err(|_| SnapshotError::Invalid(too_many))?;
            if count > max {
                return Err(SnapshotError::Invalid(too_many));
            }
            let remaining = self.buf.len().saturating_sub(self.at);
            if count > remaining / min_record_bytes {
                return Err(SnapshotError::Truncated);
            }
            Ok(count)
        }

        pub fn take(&mut self, n: usize) -> Result<&[u8], SnapshotError> {
            let end = self.at.checked_add(n).ok_or(SnapshotError::Truncated)?;
            let out = self.buf.get(self.at..end).ok_or(SnapshotError::Truncated)?;
            self.at = end;
            Ok(out)
        }

        pub fn u8(&mut self) -> Result<u8, SnapshotError> {
            Ok(self.take(1)?[0])
        }

        pub fn u32(&mut self) -> Result<u32, SnapshotError> {
            let b = self.take(4)?;
            Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        }

        pub fn u64(&mut self) -> Result<u64, SnapshotError> {
            let b = self.take(8)?;
            Ok(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        }

        pub fn counter64(&mut self) -> Result<u64, SnapshotError> {
            let value = self.u64()?;
            if value > u64::MAX / 2 {
                return Err(SnapshotError::Invalid("counter exceeds safe range"));
            }
            Ok(value)
        }

        pub fn counter32(&mut self) -> Result<u32, SnapshotError> {
            let value = self.u32()?;
            if value > u32::MAX / 2 {
                return Err(SnapshotError::Invalid("counter exceeds safe range"));
            }
            Ok(value)
        }

        pub fn f32(&mut self) -> Result<f32, SnapshotError> {
            let value = f32::from_bits(self.u32()?);
            if !value.is_finite() {
                return Err(SnapshotError::Invalid("non-finite float"));
            }
            Ok(value)
        }

        pub fn flag(&mut self) -> Result<bool, SnapshotError> {
            match self.u8()? {
                0 => Ok(false),
                1 => Ok(true),
                _ => Err(SnapshotError::Invalid("flag byte is not 0 or 1")),
            }
        }

        pub fn opt_f32(&mut self) -> Result<Option<f32>, SnapshotError> {
            if self.flag()? {
                Ok(Some(self.f32()?))
            } else {
                Ok(None)
            }
        }

        pub fn i32(&mut self) -> Result<i32, SnapshotError> {
            Ok(self.u32()? as i32)
        }

        pub fn opt_i32(&mut self) -> Result<Option<i32>, SnapshotError> {
            if self.flag()? {
                Ok(Some(self.i32()?))
            } else {
                Ok(None)
            }
        }

        pub fn string(&mut self) -> Result<String, SnapshotError> {
            let n = self.u32()? as usize;
            let bytes = self.take(n)?;
            String::from_utf8(bytes.to_vec()).map_err(|_| SnapshotError::BadUtf8)
        }

        pub fn vec3(&mut self) -> Result<Vec3, SnapshotError> {
            Ok(Vec3::new(self.f32()?, self.f32()?, self.f32()?))
        }

        /// The transform read at the head of `entity`.
        pub fn transform(&mut self) -> Result<Transform, SnapshotError> {
            let (right, up, front, position) = (self.vec3()?, self.vec3()?, self.vec3()?, self.vec3()?);
            Ok(Transform {
                position,
                rotation: Mat3 { right, up, front },
            })
        }

        pub fn collider(&mut self) -> Result<Collider, SnapshotError> {
            let shape = match self.u8()? {
                0 => Shape::None,
                1 => Shape::Sphere { radius: self.f32()? },
                2 => {
                    let mut v = [0.0f32; 6];
                    for c in &mut v {
                        *c = self.f32()?;
                    }
                    Shape::Box {
                        centre: [v[0], v[1], v[2]],
                        half: [v[3], v[4], v[5]],
                    }
                }
                3 if self.version >= 12 => {
                    let mut v = [0.0f32; 5];
                    for c in &mut v {
                        *c = self.f32()?;
                    }
                    Shape::Hull {
                        centre: [v[0], v[1], v[2]],
                        radius: v[3],
                        wall: v[4],
                    }
                }
                _ => return Err(SnapshotError::Invalid("unknown collider shape")),
            };
            Ok(Collider {
                shape,
                mass: self.f32()?,
            })
        }

        pub fn id(&mut self) -> Result<EntityId, SnapshotError> {
            Ok(EntityId {
                index: self.u32()?,
                generation: self.u32()?,
            })
        }

        pub fn next_id(
            &mut self,
            last: &mut Option<EntityId>,
            what: &'static str,
        ) -> Result<EntityId, SnapshotError> {
            let id = self.id()?;
            if last.is_some_and(|l| l >= id) {
                return Err(SnapshotError::Invalid(what));
            }
            *last = Some(id);
            Ok(id)
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub struct Slot<E> {
        pub generation: u32,
        pub entity: Option<E>,
    }

    pub const RETIRED: u32 = u32::MAX;

    #[derive(Clone, Copy, Debug)]
    pub enum SlotChange {
        Spawn,
        Remove(EntityId),
    }

    #[derive(Clone, Debug, Default, PartialEq)]
    pub struct Arena<E> {
        slots: Vec<Slot<E>>,
        free: BTreeSet<u32>,
        pub retired: Option<BTreeMap<EntityId, E>>,
        edits: Edits,
    }

    #[derive(Clone, Copy, Debug, Default)]
    struct Edits(u64);

    impl PartialEq for Edits {
        fn eq(&self, _: &Self) -> bool {
            true
        }
    }

    #[derive(Clone, Debug)]
    pub struct SpawnPlan {
        slots: Vec<(u32, bool)>,
        free: BTreeSet<u32>,
    }

    impl SpawnPlan {
        pub fn new<E>(arena: &Arena<E>) -> Self {
            Self {
                slots: arena
                    .slots
                    .iter()
                    .map(|s| (s.generation, s.entity.is_some()))
                    .collect(),
                free: arena.free.clone(),
            }
        }

        pub fn push(&mut self, input: SlotChange) -> Option<EntityId> {
            match input {
                SlotChange::Spawn => {
                    let index = self.free.pop_first().unwrap_or_else(|| {
                        let index = u32::try_from(self.slots.len()).expect("more than u32::MAX entity slots");
                        self.slots.push((0, false));
                        index
                    });
                    let slot = &mut self.slots[index as usize];
                    slot.1 = true;
                    Some(EntityId {
                        index,
                        generation: slot.0,
                    })
                }
                SlotChange::Remove(id) => {
                    if let Some(slot) = self.slots.get_mut(id.index as usize)
                        && *slot == (id.generation, true)
                    {
                        *slot = (id.generation.saturating_add(1), false);
                        if slot.0 != RETIRED {
                            self.free.insert(id.index);
                        }
                    }
                    None
                }
            }
        }
    }

    impl<E: Clone> Arena<E> {
        pub fn from_slots(slots: Vec<Slot<E>>) -> Self {
            let free = slots
                .iter()
                .enumerate()
                .filter(|(_, s)| s.entity.is_none() && s.generation != RETIRED)
                .map(|(i, _)| i as u32)
                .collect();
            Arena {
                slots,
                free,
                retired: None,
                edits: Edits::default(),
            }
        }

        pub fn slots(&self) -> &[Slot<E>] {
            &self.slots
        }

        pub fn edits(&self) -> u64 {
            self.edits.0
        }

        pub fn len(&self) -> usize {
            self.slots.iter().filter(|s| s.entity.is_some()).count()
        }

        pub fn insert(&mut self, entity: E) -> EntityId {
            self.edits.0 += 1;
            if let Some(index) = self.free.pop_first() {
                let slot = &mut self.slots[index as usize];
                slot.entity = Some(entity);
                EntityId {
                    index,
                    generation: slot.generation,
                }
            } else {
                let index = u32::try_from(self.slots.len()).expect("more than u32::MAX entity slots");
                self.slots.push(Slot {
                    generation: 0,
                    entity: Some(entity),
                });
                EntityId { index, generation: 0 }
            }
        }

        pub fn plan_slots(&self, changes: impl IntoIterator<Item = SlotChange>) -> Vec<EntityId> {
            let mut free = self.free.clone();
            let mut touched: BTreeMap<u32, (u32, bool)> = BTreeMap::new();
            let mut len = self.slots.len() as u32;
            let state = |index: u32, touched: &BTreeMap<u32, (u32, bool)>| {
                touched.get(&index).copied().or_else(|| {
                    self.slots
                        .get(index as usize)
                        .map(|s| (s.generation, s.entity.is_some()))
                })
            };
            let mut out = Vec::new();
            for change in changes {
                match change {
                    SlotChange::Spawn => {
                        let index = free.pop_first().unwrap_or_else(|| {
                            len += 1;
                            len - 1
                        });
                        let generation = state(index, &touched).map_or(0, |s| s.0);
                        touched.insert(index, (generation, true));
                        out.push(EntityId { index, generation });
                    }
                    SlotChange::Remove(id) if state(id.index, &touched) == Some((id.generation, true)) => {
                        let next = id.generation.saturating_add(1);
                        touched.insert(id.index, (next, false));
                        if next != RETIRED {
                            free.insert(id.index);
                        }
                    }
                    _ => {}
                }
            }
            out
        }

        pub fn remove(&mut self, id: EntityId) -> Option<E> {
            let slot = self.slots.get_mut(id.index as usize)?;
            if slot.generation != id.generation {
                return None;
            }
            let entity = slot.entity.take()?;
            self.edits.0 += 1;
            if let Some(retired) = &mut self.retired {
                retired.insert(id, entity.clone());
            }
            slot.generation = slot.generation.saturating_add(1);
            if slot.generation != RETIRED {
                self.free.insert(id.index);
            }
            Some(entity)
        }

        pub fn get(&self, id: EntityId) -> Option<&E> {
            let slot = self.slots.get(id.index as usize)?;
            if slot.generation == id.generation {
                slot.entity.as_ref()
            } else {
                None
            }
        }

        pub fn iter(&self) -> impl Iterator<Item = (EntityId, &E)> {
            self.slots.iter().enumerate().filter_map(|(i, s)| {
                s.entity.as_ref().map(|e| {
                    (
                        EntityId {
                            index: i as u32,
                            generation: s.generation,
                        },
                        e,
                    )
                })
            })
        }
    }

    /// The slot block of `SnapshotRef::encode`, marks left out.
    pub fn put_slots<E>(w: &mut Vec<u8>, slots: &[Slot<E>], put_entity: impl Fn(&mut Vec<u8>, &E)) {
        put_len(w, slots.len());
        for slot in slots.iter() {
            put_u32(w, slot.generation);
            match &slot.entity {
                None => w.push(0),
                Some(e) => {
                    w.push(1);
                    put_entity(w, e);
                }
            }
        }
    }

    /// The slot block of `Snapshot::from_bytes`.
    pub fn read_slots<E>(
        r: &mut Reader<'_>,
        max: usize,
        read_entity: impl Fn(&mut Reader<'_>) -> Result<E, SnapshotError>,
    ) -> Result<Vec<Slot<E>>, SnapshotError> {
        let slot_len = r.bounded_count(max, 5, "too many entity slots")?;
        let mut slots = Vec::new();
        for _ in 0..slot_len {
            let generation = r.u32()?;
            let entity = if r.flag()? { Some(read_entity(r)?) } else { None };
            slots.push(Slot { generation, entity });
        }
        Ok(slots)
    }
}

/// The source's tuned values, as test fixtures only: the snapshot count ceilings with their
/// minimum record sizes, and the default collider mass.
struct PartnerFixture {
    slots: (usize, usize),
    projectiles: (usize, usize),
    powerups: (usize, usize),
    default_mass: f32,
}

fn partner_fixture() -> PartnerFixture {
    PartnerFixture {
        slots: (65_536, 5),
        projectiles: (65_536, 85),
        powerups: (16_384, 65),
        default_mass: 1500.0,
    }
}

// ---- seeded inputs ------------------------------------------------------------------------------

/// Any f32 bit pattern: a quarter are specials (zeros, infinities, NaNs with payloads, subnormals).
fn any_f32(rng: &mut Rng) -> f32 {
    match rng.next_u32() % 8 {
        0 => [
            0.0,
            -0.0,
            f32::INFINITY,
            f32::NEG_INFINITY,
            f32::NAN,
            -f32::NAN,
            1.0e-40,
            f32::MAX,
        ][(rng.next_u32() % 8) as usize],
        1 => f32::from_bits(rng.next_u32()),
        _ => (rng.f32() - 0.5) * 2000.0,
    }
}

/// A finite f32 (what the readers accept).
fn finite_f32(rng: &mut Rng) -> f32 {
    loop {
        let v = any_f32(rng);
        if v.is_finite() {
            return v;
        }
    }
}

fn vec3(rng: &mut Rng, f: fn(&mut Rng) -> f32) -> Vec3 {
    Vec3::new(f(rng), f(rng), f(rng))
}

fn transform(rng: &mut Rng, f: fn(&mut Rng) -> f32) -> BasisPose {
    BasisPose {
        position: vec3(rng, f),
        rotation: Basis3 {
            right: vec3(rng, f),
            up: vec3(rng, f),
            front: vec3(rng, f),
        },
    }
}

fn collider(rng: &mut Rng, f: fn(&mut Rng) -> f32) -> Collider {
    let shape = match rng.next_u32() % 4 {
        0 => ColliderShape::None,
        1 => ColliderShape::Sphere { radius: f(rng) },
        2 => ColliderShape::Box {
            centre: [f(rng), f(rng), f(rng)],
            half: [f(rng), f(rng), f(rng)],
        },
        _ => ColliderShape::Hull {
            centre: [f(rng), f(rng), f(rng)],
            radius: f(rng),
            wall: f(rng),
        },
    };
    Collider { shape, mass: f(rng) }
}

fn r_vec3(v: Vec3) -> reference::Vec3 {
    reference::Vec3::new(v.x, v.y, v.z)
}

fn r_transform(t: &BasisPose) -> reference::Transform {
    reference::Transform {
        position: r_vec3(t.position),
        rotation: reference::Mat3 {
            right: r_vec3(t.rotation.right),
            up: r_vec3(t.rotation.up),
            front: r_vec3(t.rotation.front),
        },
    }
}

fn r_collider(c: &Collider) -> reference::Collider {
    let shape = match c.shape {
        ColliderShape::None => reference::Shape::None,
        ColliderShape::Sphere { radius } => reference::Shape::Sphere { radius },
        ColliderShape::Box { centre, half } => reference::Shape::Box { centre, half },
        ColliderShape::Hull { centre, radius, wall } => reference::Shape::Hull { centre, radius, wall },
    };
    reference::Collider { shape, mass: c.mass }
}

fn r_id(id: EntityId) -> reference::EntityId {
    reference::EntityId {
        index: id.index,
        generation: id.generation,
    }
}

fn bits3(v: Vec3) -> [u32; 3] {
    [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]
}

fn r_bits3(v: reference::Vec3) -> [u32; 3] {
    [v.x.to_bits(), v.y.to_bits(), v.z.to_bits()]
}

fn transform_bits(t: &BasisPose) -> [[u32; 3]; 4] {
    [
        bits3(t.rotation.right),
        bits3(t.rotation.up),
        bits3(t.rotation.front),
        bits3(t.position),
    ]
}

fn r_transform_bits(t: &reference::Transform) -> [[u32; 3]; 4] {
    [
        r_bits3(t.rotation.right),
        r_bits3(t.rotation.up),
        r_bits3(t.rotation.front),
        r_bits3(t.position),
    ]
}

/// A collider as tag plus float bits, for exact comparison.
fn collider_bits(c: &Collider) -> (u8, Vec<u32>) {
    let mass = c.mass.to_bits();
    match c.shape {
        ColliderShape::None => (0, vec![mass]),
        ColliderShape::Sphere { radius } => (1, vec![radius.to_bits(), mass]),
        ColliderShape::Box { centre, half } => (
            2,
            centre
                .iter()
                .chain(&half)
                .map(|v| v.to_bits())
                .chain([mass])
                .collect(),
        ),
        ColliderShape::Hull { centre, radius, wall } => (
            3,
            centre
                .iter()
                .chain(&[radius, wall])
                .map(|v| v.to_bits())
                .chain([mass])
                .collect(),
        ),
    }
}

fn r_collider_bits(c: &reference::Collider) -> (u8, Vec<u32>) {
    let mass = c.mass.to_bits();
    match c.shape {
        reference::Shape::None => (0, vec![mass]),
        reference::Shape::Sphere { radius } => (1, vec![radius.to_bits(), mass]),
        reference::Shape::Box { centre, half } => (
            2,
            centre
                .iter()
                .chain(&half)
                .map(|v| v.to_bits())
                .chain([mass])
                .collect(),
        ),
        reference::Shape::Hull { centre, radius, wall } => (
            3,
            centre
                .iter()
                .chain(&[radius, wall])
                .map(|v| v.to_bits())
                .chain([mass])
                .collect(),
        ),
    }
}

/// The port's error and the source's error say the same thing.
fn same_error(port: &Error, source: &reference::SnapshotError) -> bool {
    port.to_string() == source.to_string()
}

/// Compare one read: both `Ok` with equal values (by `eq`), or both `Err` with the same message.
fn same<A, B>(
    port: &Result<A, Error>,
    source: &Result<B, reference::SnapshotError>,
    eq: impl Fn(&A, &B) -> bool,
) -> bool {
    match (port, source) {
        (Ok(a), Ok(b)) => eq(a, b),
        (Err(a), Err(b)) => same_error(a, b),
        _ => false,
    }
}

/// Random bytes, often a valid prefix of something.
fn bytes(rng: &mut Rng, max: usize) -> Vec<u8> {
    let n = (rng.next_u32() as usize) % (max + 1);
    (0..n)
        .map(|_| match rng.next_u32() % 4 {
            0 => 0,
            1 => 1,
            _ => rng.next_u32() as u8,
        })
        .collect()
}

// ---- oracles ------------------------------------------------------------------------------------

#[test]
fn fnv1a_matches_the_source_on_seeded_bytes() {
    let mut rng = Rng::new(0x5eed_0001);
    for _ in 0..CASES {
        let a = bytes(&mut rng, 96);
        let b = bytes(&mut rng, 32);
        assert_eq!(snap::fnv1a(&a), reference::fnv1a(&a));
        let h = snap::fnv1a(&a);
        assert_eq!(snap::fnv1a_extend(h, &b), reference::fnv1a_extend(h, &b));
    }
    assert_eq!(snap::fnv1a(&[]), 0xcbf2_9ce4_8422_2325);
}

#[test]
fn field_writers_match_the_source_byte_for_byte() {
    let mut rng = Rng::new(0x5eed_0002);
    for case in 0..CASES {
        let mut port = Writer::new();
        let mut source = Vec::new();
        for _ in 0..1 + rng.next_u32() % 12 {
            match rng.next_u32() % 12 {
                0 => {
                    let v = rng.next_u32();
                    port.put_u32(v);
                    reference::put_u32(&mut source, v);
                }
                1 => {
                    let v = rng.next_u64();
                    port.put_u64(v);
                    reference::put_u64(&mut source, v);
                }
                2 => {
                    let v = any_f32(&mut rng);
                    port.put_f32(v);
                    reference::put_f32(&mut source, v);
                }
                3 => {
                    let n = (rng.next_u32() % 40) as usize;
                    port.put_len(n);
                    reference::put_len(&mut source, n);
                }
                4 => {
                    let s: String = (0..rng.next_u32() % 12)
                        .map(|_| ['a', 'Z', '0', ' ', 'é', '中'][(rng.next_u32() % 6) as usize])
                        .collect();
                    port.put_str(&s);
                    reference::put_str(&mut source, &s);
                }
                5 => {
                    let v = rng.bool().then(|| any_f32(&mut rng));
                    port.put_opt_f32(v);
                    reference::put_opt_f32(&mut source, v);
                }
                6 => {
                    let v = rng.bool().then(|| rng.next_u32() as i32);
                    port.put_opt_i32(v);
                    reference::put_opt_i32(&mut source, v);
                }
                7 => {
                    let v = vec3(&mut rng, any_f32);
                    port.put_vec3(v);
                    reference::put_vec3(&mut source, r_vec3(v));
                }
                8 => {
                    let id = EntityId {
                        index: rng.next_u32(),
                        generation: rng.next_u32(),
                    };
                    port.put_id(id);
                    reference::put_id(&mut source, r_id(id));
                }
                9 => {
                    let id = rng.bool().then(|| EntityId {
                        index: rng.next_u32(),
                        generation: rng.next_u32(),
                    });
                    port.put_opt_id(id);
                    reference::put_opt_id(&mut source, id.map(r_id));
                }
                10 => {
                    // The source writes a flag inline as its presence byte: `push(1)` for
                    // true, `push(0)` for false (see `put_opt_f32` above).
                    let v = rng.bool();
                    port.put_flag(v);
                    source.push(if v { 1 } else { 0 });
                }
                _ => {
                    let v = rng.next_u32() as i32;
                    port.put_i32(v);
                    reference::put_i32(&mut source, v);
                }
            }
        }
        assert_eq!(port.finish().expect("no overflow"), source, "case {case}");
    }
}

#[test]
fn physics_encoders_match_the_entity_record_blocks() {
    let mut rng = Rng::new(0x5eed_0003);
    let mut cases = [0usize; 4];
    for case in 0..CASES {
        let t = transform(&mut rng, any_f32);
        let radius = any_f32(&mut rng);
        let c = collider(&mut rng, any_f32);
        cases[collider_bits(&c).0 as usize] += 1;

        let mut port = Writer::new();
        t.encode(&mut port);
        let mut source = Vec::new();
        reference::put_transform(&mut source, &r_transform(&t));
        assert_eq!(port.as_bytes(), &source[..], "transform, case {case}");

        let mut port = Writer::new();
        port.put_f32(radius);
        let mut source = Vec::new();
        reference::put_radius(&mut source, radius);
        assert_eq!(port.as_bytes(), &source[..], "radius, case {case}");

        let mut port = Writer::new();
        c.encode(&mut port);
        let mut source = Vec::new();
        reference::put_collider(&mut source, &r_collider(&c));
        assert_eq!(port.as_bytes(), &source[..], "collider, case {case}");
    }
    assert!(
        cases.iter().all(|&n| n > CASES / 8),
        "every collider shape is exercised: {cases:?}"
    );
}

#[test]
fn field_readers_match_the_source_on_seeded_and_damaged_bytes() {
    let mut rng = Rng::new(0x5eed_0004);
    for case in 0..CASES {
        // Half the buffers are valid encodings with a byte flipped or the tail cut, half are noise.
        let buf = if rng.bool() {
            let mut w = Vec::new();
            reference::put_transform(&mut w, &r_transform(&transform(&mut rng, finite_f32)));
            reference::put_collider(&mut w, &r_collider(&collider(&mut rng, finite_f32)));
            reference::put_opt_f32(&mut w, Some(any_f32(&mut rng)));
            if rng.bool() && !w.is_empty() {
                let at = rng.next_u32() as usize % w.len();
                w[at] ^= 1 << (rng.next_u32() % 8);
            }
            if rng.bool() {
                w.truncate(rng.next_u32() as usize % (w.len() + 1));
            }
            w
        } else {
            bytes(&mut rng, 80)
        };
        let mut port = Reader::new(&buf);
        let mut source = reference::Reader {
            buf: &buf,
            at: 0,
            version: u32::MAX,
        };
        let mut last_port = None;
        let mut last_source = None;
        for step in 0..24 {
            let op = rng.next_u32() % 17;
            let ok = match op {
                0 => same(&port.u8(), &source.u8(), |a, b| a == b),
                1 => same(&port.u32(), &source.u32(), |a, b| a == b),
                2 => same(&port.u64(), &source.u64(), |a, b| a == b),
                3 => same(&port.counter64(), &source.counter64(), |a, b| a == b),
                4 => same(&port.counter32(), &source.counter32(), |a, b| a == b),
                5 => same(&port.f32(), &source.f32(), |a, b| a.to_bits() == b.to_bits()),
                6 => same(&port.flag(), &source.flag(), |a, b| a == b),
                7 => same(&port.opt_f32(), &source.opt_f32(), |a, b| {
                    a.map(f32::to_bits) == b.map(f32::to_bits)
                }),
                8 => same(&port.i32(), &source.i32(), |a, b| a == b),
                9 => same(&port.opt_i32(), &source.opt_i32(), |a, b| a == b),
                10 => same(&port.string(), &source.string(), |a, b| a == b),
                11 => same(&port.vec3(), &source.vec3(), |a, b| bits3(*a) == r_bits3(*b)),
                12 => same(&BasisPose::decode(&mut port), &source.transform(), |a, b| {
                    transform_bits(a) == r_transform_bits(b)
                }),
                13 => same(&Collider::decode(&mut port), &source.collider(), |a, b| {
                    collider_bits(a) == r_collider_bits(b)
                }),
                14 => same(&EntityId::decode(&mut port), &source.id(), |a, b| r_id(*a) == *b),
                15 => same(
                    &port.next_id(&mut last_port, "ids not ascending"),
                    &source.next_id(&mut last_source, "ids not ascending"),
                    |a, b| r_id(*a) == *b,
                ),
                _ => {
                    let max = (rng.next_u32() % 64) as usize;
                    let min = 1 + (rng.next_u32() % 16) as usize;
                    same(
                        &port.bounded_count(max, min, "too many records"),
                        &source.bounded_count(max, min, "too many records"),
                        |a, b| a == b,
                    )
                }
            };
            assert!(ok, "case {case}, step {step}, op {op}");
            assert_eq!(
                port.position(),
                source.at,
                "case {case}, step {step}, op {op}: position"
            );
            assert_eq!(
                last_port.map(r_id),
                last_source,
                "case {case}, step {step}: last id"
            );
        }
    }
}

#[test]
fn arena_operations_match_the_source() {
    let mut rng = Rng::new(0x5eed_0005);
    for case in 0..CASES {
        // Start from raw slots, some near the retirement generation.
        let mut raw = Vec::new();
        for _ in 0..rng.next_u32() % 6 {
            let generation = match rng.next_u32() % 4 {
                0 => RETIRED,
                1 => RETIRED - 1 - rng.next_u32() % 2,
                _ => rng.next_u32() % 5,
            };
            let live = generation != RETIRED && rng.bool();
            raw.push((generation, live.then(|| rng.next_u32())));
        }
        let mut port: Arena<u32> = Arena::from_slots(
            raw.iter()
                .map(|&(generation, entity)| Slot { generation, entity })
                .collect(),
        );
        let mut source: reference::Arena<u32> = reference::Arena::from_slots(
            raw.iter()
                .map(|&(generation, entity)| reference::Slot { generation, entity })
                .collect(),
        );
        let capture = rng.bool();
        port.capture_removed(capture);
        if capture {
            source.retired = Some(BTreeMap::new());
        }
        let mut ids: Vec<EntityId> = port.iter().map(|(id, _)| id).collect();
        for step in 0..20 {
            let pick = |rng: &mut Rng, ids: &[EntityId]| -> EntityId {
                if ids.is_empty() || rng.next_u32().is_multiple_of(4) {
                    EntityId {
                        index: rng.next_u32() % 8,
                        generation: rng.next_u32() % 4,
                    }
                } else {
                    let id = ids[rng.next_u32() as usize % ids.len()];
                    if rng.next_u32().is_multiple_of(5) {
                        EntityId {
                            generation: id.generation.wrapping_sub(1),
                            ..id
                        }
                    } else {
                        id
                    }
                }
            };
            match rng.next_u32() % 5 {
                0 | 1 => {
                    let v = rng.next_u32();
                    let a = port.insert(v).expect("room");
                    let b = source.insert(v);
                    assert_eq!(r_id(a), b, "case {case}, step {step}: insert");
                    ids.push(a);
                }
                2 => {
                    let id = pick(&mut rng, &ids);
                    assert_eq!(
                        port.remove(id),
                        source.remove(r_id(id)),
                        "case {case}, step {step}: remove"
                    );
                }
                3 => {
                    let changes: Vec<SlotChange> = (0..rng.next_u32() % 8)
                        .map(|_| {
                            if rng.bool() {
                                SlotChange::Spawn
                            } else {
                                SlotChange::Remove(pick(&mut rng, &ids))
                            }
                        })
                        .collect();
                    let r_changes: Vec<reference::SlotChange> = changes
                        .iter()
                        .map(|c| match *c {
                            SlotChange::Spawn => reference::SlotChange::Spawn,
                            SlotChange::Remove(id) => reference::SlotChange::Remove(r_id(id)),
                        })
                        .collect();
                    let planned: Vec<_> = port
                        .plan_slots(changes.iter().copied())
                        .into_iter()
                        .map(r_id)
                        .collect();
                    assert_eq!(
                        planned,
                        source.plan_slots(r_changes.iter().copied()),
                        "case {case}, step {step}: plan"
                    );
                    let mut p = port.spawn_plan();
                    let mut s = reference::SpawnPlan::new(&source);
                    for (c, rc) in changes.iter().zip(&r_changes) {
                        assert_eq!(
                            p.push(*c).map(r_id),
                            s.push(*rc),
                            "case {case}, step {step}: spawn plan"
                        );
                    }
                }
                _ => {
                    let id = pick(&mut rng, &ids);
                    assert_eq!(
                        port.get(id),
                        source.get(r_id(id)),
                        "case {case}, step {step}: get"
                    );
                }
            }
            let a: Vec<(u32, Option<u32>)> = port.slots().iter().map(|s| (s.generation, s.entity)).collect();
            let b: Vec<(u32, Option<u32>)> =
                source.slots().iter().map(|s| (s.generation, s.entity)).collect();
            assert_eq!(a, b, "case {case}, step {step}: slots");
            assert_eq!(port.len(), source.len());
            assert_eq!(port.edits(), source.edits());
        }
        let removed = port.take_removed();
        let expected: BTreeMap<EntityId, u32> = source
            .retired
            .take()
            .unwrap_or_default()
            .into_iter()
            .map(|(id, e)| {
                (
                    EntityId {
                        index: id.index,
                        generation: id.generation,
                    },
                    e,
                )
            })
            .collect();
        assert_eq!(removed, expected, "case {case}: captured removals");
    }
}

#[test]
fn arena_slot_block_encodes_and_decodes_like_the_source() {
    let mut rng = Rng::new(0x5eed_0006);
    for case in 0..CASES {
        let mut arena: Arena<(BasisPose, f32, Collider)> = Arena::new();
        let mut ids = Vec::new();
        for _ in 0..rng.next_u32() % 6 {
            if rng.next_u32().is_multiple_of(3) && !ids.is_empty() {
                let id = ids.swap_remove(rng.next_u32() as usize % ids.len());
                arena.remove(id);
            } else {
                let body = (
                    transform(&mut rng, any_f32),
                    any_f32(&mut rng),
                    collider(&mut rng, any_f32),
                );
                ids.push(arena.insert(body).expect("room"));
            }
        }
        let mut port = Writer::new();
        arena.encode(&mut port, |w, (t, r, c)| {
            t.encode(w);
            w.put_f32(*r);
            c.encode(w);
        });
        let port = port.finish().expect("encodes");
        let r_slots: Vec<reference::Slot<(reference::Transform, f32, reference::Collider)>> = arena
            .slots()
            .iter()
            .map(|s| reference::Slot {
                generation: s.generation,
                entity: s
                    .entity
                    .as_ref()
                    .map(|(t, r, c)| (r_transform(t), *r, r_collider(c))),
            })
            .collect();
        let mut source = Vec::new();
        reference::put_slots(&mut source, &r_slots, |w, (t, r, c)| {
            reference::put_transform(w, t);
            reference::put_radius(w, *r);
            reference::put_collider(w, c);
        });
        assert_eq!(port, source, "case {case}: encode");

        // Damage the bytes, then decode with both.
        let mut damaged = port.clone();
        if rng.bool() && !damaged.is_empty() {
            let at = rng.next_u32() as usize % damaged.len();
            damaged[at] ^= 1 << (rng.next_u32() % 8);
        }
        if rng.next_u32().is_multiple_of(3) {
            damaged.truncate(rng.next_u32() as usize % (damaged.len() + 1));
        }
        let max = if rng.bool() {
            65_536
        } else {
            (rng.next_u32() % 6) as usize
        };
        let mut pr = Reader::new(&damaged);
        let mut sr = reference::Reader {
            buf: &damaged,
            at: 0,
            version: u32::MAX,
        };
        let a = Arena::decode(&mut pr, max, |r| {
            Ok((BasisPose::decode(r)?, r.f32()?, Collider::decode(r)?))
        });
        let b = reference::read_slots(&mut sr, max, |r| Ok((r.transform()?, r.f32()?, r.collider()?)));
        let ok = same(&a, &b, |a, b| {
            a.slots().len() == b.len()
                && a.slots().iter().zip(b).all(|(x, y)| {
                    x.generation == y.generation
                        && match (&x.entity, &y.entity) {
                            (None, None) => true,
                            (Some((t, r, c)), Some((rt, rr, rc))) => {
                                transform_bits(t) == r_transform_bits(rt)
                                    && r.to_bits() == rr.to_bits()
                                    && collider_bits(c) == r_collider_bits(rc)
                            }
                            _ => false,
                        }
                })
        });
        assert!(ok, "case {case}: decode");
        assert_eq!(pr.position(), sr.at, "case {case}: position");
    }
}

/// Source test `short_hostile_collection_counts_are_rejected_before_allocation`, on the count
/// reader alone: a count over its ceiling is `Invalid` and a count the unread bytes cannot hold is
/// `Truncated`, both before a record is read or a vector sized.
#[test]
fn short_hostile_collection_counts_are_rejected_before_allocation() {
    let fx = partner_fixture();
    for ((max, min), what) in [
        (fx.slots, "too many entity slots"),
        (fx.projectiles, "too many projectiles"),
        (fx.powerups, "too many powerup spawns"),
    ] {
        let mut huge = Vec::new();
        reference::put_u32(&mut huge, u32::MAX);
        assert_eq!(
            Reader::new(&huge).bounded_count(max, min, what),
            Err(Error::Invalid(what))
        );
        let mut short = Vec::new();
        reference::put_u32(&mut short, 10);
        short.extend_from_slice(&[0u8; 4]);
        assert_eq!(
            Reader::new(&short).bounded_count(max, min, what),
            Err(Error::Truncated)
        );
    }
    // The arena decoder refuses the same way, before it reads a slot.
    let mut huge = Vec::new();
    reference::put_u32(&mut huge, u32::MAX);
    let r = Arena::<u8>::decode(&mut Reader::new(&huge), fx.slots.0, |r| r.u8());
    assert_eq!(r.err(), Some(Error::Invalid("too many entity slots")));
}

/// Source test `padded_counts_above_ceiling_are_rejected_in_both_decoders`: one record over the
/// ceiling is refused even when the bytes for every record are present.
#[test]
fn padded_counts_above_ceiling_are_rejected() {
    let fx = partner_fixture();
    for ((max, min), what) in [
        (fx.slots, "too many entity slots"),
        (fx.projectiles, "too many projectiles"),
        (fx.powerups, "too many powerup spawns"),
    ] {
        let mut padded = Vec::new();
        reference::put_u32(&mut padded, (max + 1) as u32);
        padded.resize(4 + (max + 1) * min, 0);
        let mut source = reference::Reader {
            buf: &padded,
            at: 0,
            version: u32::MAX,
        };
        assert_eq!(
            source.bounded_count(max, min, what),
            Err(reference::SnapshotError::Invalid(what))
        );
        assert_eq!(
            Reader::new(&padded).bounded_count(max, min, what),
            Err(Error::Invalid(what))
        );
        // At the ceiling the same padding is accepted.
        let mut at_max = Vec::new();
        reference::put_u32(&mut at_max, max as u32);
        at_max.resize(4 + max * min, 0);
        assert_eq!(Reader::new(&at_max).bounded_count(max, min, what), Ok(max));
    }
    let mut padded = Vec::new();
    reference::put_u32(&mut padded, (fx.slots.0 + 1) as u32);
    padded.resize(4 + (fx.slots.0 + 1) * fx.slots.1, 0);
    let r = Arena::<u8>::decode(&mut Reader::new(&padded), fx.slots.0, |r| r.u8());
    assert_eq!(r.err(), Some(Error::Invalid("too many entity slots")));
}

/// Source test `exhausted_counters_are_refused_before_the_next_simulation_step`, on the counter
/// readers: a counter past half its range is refused so the next increment can never wrap.
#[test]
fn exhausted_counters_are_refused() {
    for v in [u64::MAX, u64::MAX / 2 + 1] {
        let b = v.to_le_bytes();
        assert_eq!(
            Reader::new(&b).counter64(),
            Err(Error::Invalid("counter exceeds safe range"))
        );
    }
    assert_eq!(
        Reader::new(&(u64::MAX / 2).to_le_bytes()).counter64(),
        Ok(u64::MAX / 2)
    );
    for v in [u32::MAX, u32::MAX / 2 + 1] {
        let b = v.to_le_bytes();
        assert_eq!(
            Reader::new(&b).counter32(),
            Err(Error::Invalid("counter exceeds safe range"))
        );
    }
    assert_eq!(
        Reader::new(&(u32::MAX / 2).to_le_bytes()).counter32(),
        Ok(u32::MAX / 2)
    );
}

/// The neutral public defaults differ from the source's tuned value, which lives in the fixture.
#[test]
fn neutral_defaults_and_the_fixture_mass() {
    let fx = partner_fixture();
    assert_eq!(reference::Collider::NONE.mass, fx.default_mass);
    assert_eq!(Collider::NONE.shape, ColliderShape::None);
    assert_eq!(Collider::default(), Collider::NONE);
    let with_fixture = Collider {
        mass: fx.default_mass,
        ..Collider::NONE
    };
    let mut port = Writer::new();
    with_fixture.encode(&mut port);
    let mut source = Vec::new();
    reference::put_collider(&mut source, &reference::Collider::NONE);
    assert_eq!(port.as_bytes(), &source[..]);
    assert_eq!(BasisPose::IDENTITY, BasisPose::at(Vec3::ZERO));
    let _ = snap::Error::BadMagic;
    let _ = reference::SnapshotError::UnsupportedVersion(0);
}
