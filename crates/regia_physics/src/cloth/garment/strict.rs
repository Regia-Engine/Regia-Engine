// SPDX-License-Identifier: MPL-2.0
//! Readers that refuse unknown fields in the types a garment shares with `.cloth.ron`.
//!
//! `.cloth.ron` ignores unknown fields, and its files must keep loading, so the shared types cannot
//! carry `deny_unknown_fields`. Each `*Fields` type below mirrors one of them through serde's remote
//! derive: it lists the same fields and builds the shared type directly. A field added to a shared
//! type stops this file from compiling until it is listed here too.

use std::collections::BTreeMap;
use std::fmt;

use serde::de::{Deserialize, Deserializer, Error, MapAccess, Visitor};
use serde::ser::Serializer;

use super::super::asset::{
    ClothParamOverrides, ClothParams, MapData, MeshRef, RenderMeshRef, SelfCollisionSetting, StrainCapParams,
    TearSettings, WindSetting,
};

/// A shared type with a reader that refuses unknown fields.
pub(super) trait Strict: Sized {
    /// Reads a value.
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error>;
}

/// Reads a [`Strict`] value, for `#[serde(deserialize_with)]`.
pub(super) fn read<'de, D: Deserializer<'de>, T: Strict>(deserializer: D) -> Result<T, D::Error> {
    T::read(deserializer)
}

/// Makes a [`Strict`] type usable where serde needs a [`Deserialize`] one.
struct Checked<T>(T);

impl<'de, T: Strict> Deserialize<'de> for Checked<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::read(deserializer).map(Self)
    }
}

impl<T: Strict> Strict for Option<T> {
    fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(Option::<Checked<T>>::deserialize(deserializer)?.map(|v| v.0))
    }
}

macro_rules! strict {
    ($($shared:ty => $fields:ident),+ $(,)?) => {$(
        impl Strict for $shared {
            fn read<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                $fields::deserialize(deserializer)
            }
        }
    )+};
}

strict! {
    MeshRef => MeshRefFields,
    RenderMeshRef => RenderMeshRefFields,
    MapData => MapDataFields,
    ClothParams => ClothParamsFields,
    ClothParamOverrides => ClothParamOverridesFields,
    StrainCapParams => StrainCapParamsFields,
    TearSettings => TearSettingsFields,
    SelfCollisionSetting => SelfCollisionSettingFields,
    WindSetting => WindSettingFields,
}

#[derive(serde::Deserialize)]
#[serde(remote = "MeshRef", rename = "MeshRef", deny_unknown_fields)]
struct MeshRefFields {
    source: String,
    node: String,
}

#[derive(serde::Deserialize)]
#[serde(remote = "RenderMeshRef", rename = "RenderMeshRef", deny_unknown_fields)]
struct RenderMeshRefFields {
    source: String,
    node: String,
    #[serde(default)]
    section: u32,
}

#[derive(serde::Deserialize)]
#[serde(remote = "MapData", rename = "MapData", deny_unknown_fields)]
enum MapDataFields {
    Dense(Vec<f32>),
    Sparse {
        default: f32,
        #[serde(default)]
        entries: Vec<(u32, f32)>,
    },
}

#[derive(serde::Deserialize)]
#[serde(remote = "StrainCapParams", rename = "StrainCapParams", deny_unknown_fields)]
struct StrainCapParamsFields {
    max: f32,
    min: f32,
}

#[derive(serde::Deserialize)]
#[serde(remote = "TearSettings", rename = "TearSettings", deny_unknown_fields)]
struct TearSettingsFields {
    strain: f32,
    max_per_step: u32,
}

#[derive(serde::Deserialize)]
#[serde(
    remote = "SelfCollisionSetting",
    rename = "SelfCollisionSetting",
    deny_unknown_fields
)]
enum SelfCollisionSettingFields {
    Off,
    Spheres { radius: f32 },
    VertexTriangle { radius: f32 },
}

#[derive(serde::Deserialize)]
#[serde(remote = "WindSetting", rename = "WindSetting", deny_unknown_fields)]
enum WindSettingFields {
    Aerodynamic { drag: f32, lift: f32 },
    Push { gain: f32 },
}

#[derive(serde::Deserialize)]
#[serde(
    remote = "ClothParams",
    rename = "ClothParams",
    default = "super::default_xpbd_fallback",
    deny_unknown_fields
)]
struct ClothParamsFields {
    gravity_scale: f32,
    gravity_override: Option<[f32; 3]>,
    damping: f32,
    stretch_compliance: f32,
    shear_compliance: f32,
    bend_compliance: f32,
    substeps: u32,
    iterations: u32,
    pull_compliance: f32,
    inertia_scale: f32,
    #[serde(deserialize_with = "read")]
    strain_cap: Option<StrainCapParams>,
    tether: Option<f32>,
    collision_thickness: f32,
    friction: f32,
    #[serde(deserialize_with = "read")]
    self_collision: SelfCollisionSetting,
    self_friction: f32,
    #[serde(deserialize_with = "read")]
    wind_model: WindSetting,
    air_density: f32,
    teleport_distance: f32,
    #[serde(deserialize_with = "read")]
    tear: Option<TearSettings>,
    density: f32,
    wind_scale: f32,
}

#[derive(serde::Deserialize)]
#[serde(
    remote = "ClothParamOverrides",
    rename = "ClothParamOverrides",
    default = "ClothParamOverrides::default",
    deny_unknown_fields
)]
struct ClothParamOverridesFields {
    damping: Option<f32>,
    substeps: Option<u32>,
    iterations: Option<u32>,
    stretch_compliance: Option<f32>,
    shear_compliance: Option<f32>,
    bend_compliance: Option<f32>,
    collision_thickness: Option<f32>,
    #[serde(deserialize_with = "read")]
    self_collision: Option<SelfCollisionSetting>,
    #[serde(deserialize_with = "read")]
    wind_model: Option<WindSetting>,
}

/// Reads a layer's vertex maps. A name listed twice is an error: a plain `BTreeMap` would keep the
/// last one and drop the other without a word.
pub(super) fn read_maps<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeMap<String, MapData>, D::Error> {
    struct Maps;

    impl<'de> Visitor<'de> for Maps {
        type Value = BTreeMap<String, MapData>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a map from vertex-map name to values")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut access: A) -> Result<Self::Value, A::Error> {
            let mut maps = BTreeMap::new();
            while let Some((name, Checked(data))) = access.next_entry::<String, Checked<MapData>>()? {
                if maps.contains_key(&name) {
                    return Err(A::Error::custom(format!("map {name:?} is listed twice")));
                }
                maps.insert(name, data);
            }
            Ok(maps)
        }
    }

    deserializer.deserialize_map(Maps)
}

/// Reads an optional number written without `Some`.
pub(super) fn read_plain<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f32>, D::Error> {
    f32::deserialize(deserializer).map(Some)
}

/// Writes an optional number without `Some`; the field is skipped when there is none.
pub(super) fn write_plain<S: Serializer>(value: &Option<f32>, serializer: S) -> Result<S::Ok, S::Error> {
    match value {
        Some(value) => serializer.serialize_f32(*value),
        None => serializer.serialize_none(),
    }
}
