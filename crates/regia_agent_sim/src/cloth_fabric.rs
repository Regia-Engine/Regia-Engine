// SPDX-License-Identifier: MPL-2.0
//! Fabrics in real units for the `physics.cloth_*` methods: `physics.cloth_fabrics` lists the named ones, and
//! [`read`] understands the `fabric` value of `physics.cloth_set_params` and `physics.cloth_preview`.

use serde_json::{Map, Value, json};

use regia_ecs::prelude::*;
use regia_physics::cloth::{FABRICS, Fabric, FabricLayer, Interlining, fabric_by_name};

use crate::cloth::{bad, number, refused};
use crate::protocol::RpcError;
use crate::schema::{MethodSchema, ParamSchema, Permission};

/// What the `fabric` value of a call takes, for error messages.
const FORMS: &str = "`fabric` is a name from physics.cloth_fabrics, an object with its values (weight, bending, \
                     stretch_warp, stretch_weft, shear, poisson, hysteresis, interlining: { weight, bending }) and \
                     the `name` to start from, or { layers: { <layer>: either of them } }";

/// Schema of `physics.cloth_fabrics`.
#[doc(hidden)]
pub fn schema() -> MethodSchema {
    MethodSchema {
        name: "physics.cloth_fabrics",
        tool: "physics_cloth_fabrics",
        description: "The named fabrics for garments (light_cotton, cotton_jersey, silk, wool_suiting, wool_coat, denim, leather) with their numbers in real units; put one on a garment with physics.cloth_set_params { patch: { fabric } } or try it in physics.cloth_preview.",
        params: &[ParamSchema {
            name: "edge_length",
            kind: "number",
            required: false,
            description: "edge length of the garment's mesh in meters; adds to each row the maps of a .garment.ron that come closest to the fabric on such a mesh",
        }],
        result: "{ units: { <value>: <unit> }, fabrics: [{ name, about, weight, bending, stretch_warp, stretch_weft, shear, poisson, hysteresis, garment_maps?: { density, tri_ke, tri_ka, edge_ke } }] }",
        mutating: false,
        permission: Permission::Read,
    }
}

/// `physics.cloth_fabrics`: static data, so it needs no `ClothPlugin`.
#[doc(hidden)]
pub fn cloth_fabrics(_world: &mut World, params: &Value) -> Result<Value, RpcError> {
    let edge_length = params
        .get("edge_length")
        .filter(|value| !value.is_null())
        .map(|value| number(value, "edge_length"))
        .transpose()?;
    let fabrics = FABRICS
        .iter()
        .map(|row| {
            let layer = FabricLayer::from(row.fabric);
            let mut out = values(&layer);
            out.insert("name".to_owned(), json!(row.name));
            out.insert("about".to_owned(), json!(row.about));
            if let Some(edge_length) = edge_length {
                let maps = layer.maps(edge_length).map_err(|e| refused(&e))?;
                let maps: Map<String, Value> = maps
                    .into_iter()
                    .map(|(map, value)| (map.to_owned(), json!(value)))
                    .collect();
                out.insert("garment_maps".to_owned(), Value::Object(maps));
            }
            Ok(Value::Object(out))
        })
        .collect::<Result<Vec<_>, RpcError>>()?;
    Ok(json!({
        "units": {
            "weight": "g/m2",
            "bending": "uN m",
            "stretch_warp": "N/m",
            "stretch_weft": "N/m",
            "shear": "N/m",
            "poisson": "1",
            "hysteresis": "mN",
        },
        "fabrics": fabrics,
    }))
}

/// The values of a layer, under the names a `fabric` object takes.
fn values(layer: &FabricLayer) -> Map<String, Value> {
    let f = &layer.fabric;
    let mut out: Map<String, Value> = [
        ("weight", f.weight),
        ("bending", f.bending),
        ("stretch_warp", f.stretch_warp),
        ("stretch_weft", f.stretch_weft),
        ("shear", f.shear),
        ("poisson", f.poisson),
        ("hysteresis", f.hysteresis),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), json!(value)))
    .collect();
    if let Some(lining) = &layer.interlining {
        out.insert(
            "interlining".to_owned(),
            json!({ "weight": lining.weight, "bending": lining.bending }),
        );
    }
    out
}

/// `fabrics` as the value [`read`] takes back.
#[doc(hidden)]
pub fn to_json(fabrics: &[(String, FabricLayer)]) -> Value {
    let layers: Map<String, Value> = fabrics
        .iter()
        .map(|(name, layer)| (name.clone(), Value::Object(values(layer))))
        .collect();
    json!({ "layers": layers })
}

/// The fabric of each layer of a garment with `layers` that the `fabric` value of a call asks for. A layer that
/// the call leaves out, or gives as null, keeps the values of its file.
#[doc(hidden)]
pub fn read(value: &Value, layers: &[String]) -> Result<Vec<(String, FabricLayer)>, RpcError> {
    let whole = |fabric: FabricLayer| layers.iter().map(|name| (name.clone(), fabric)).collect();
    let Some(object) = value.as_object() else {
        return if value.is_null() {
            Ok(Vec::new())
        } else {
            layer(value).map(whole)
        };
    };
    let Some(named) = object.get("layers") else {
        return layer(value).map(whole);
    };
    let named = named
        .as_object()
        .filter(|_| object.len() == 1)
        .ok_or_else(|| bad("cloth_bad_param", FORMS))?;
    let mut fabrics = Vec::new();
    for (name, value) in named {
        if !layers.contains(name) {
            return Err(bad(
                "cloth_bad_param",
                format!(
                    "the garment has no layer {name:?} (its layers: {})",
                    layers.join(", ")
                ),
            ));
        }
        if !value.is_null() {
            fabrics.push((name.clone(), layer(value)?));
        }
    }
    Ok(fabrics)
}

/// The row with this name.
fn row(name: &str) -> Result<Fabric, RpcError> {
    fabric_by_name(name)
        .map(|row| row.fabric)
        .map_err(|e| bad(e.code(), e.to_string()))
}

/// One fabric: a name, or an object with values and the name of the row they change.
fn layer(value: &Value) -> Result<FabricLayer, RpcError> {
    if let Some(name) = value.as_str() {
        return Ok(row(name)?.into());
    }
    let object = value.as_object().ok_or_else(|| bad("cloth_bad_param", FORMS))?;
    let base = match object.get("name") {
        None => None,
        Some(Value::String(name)) => Some(row(name)?),
        Some(_) => return Err(bad("cloth_bad_param", "the `name` of a fabric is a string")),
    };
    let mut fabric = base.unwrap_or(Fabric {
        weight: 0.0,
        bending: 0.0,
        stretch_warp: 0.0,
        stretch_weft: 0.0,
        shear: 0.0,
        poisson: 0.0,
        hysteresis: 0.0,
    });
    let mut interlining = None;
    let mut given = 0;
    for (key, value) in object {
        let field = match key.as_str() {
            "name" => continue,
            "interlining" => {
                interlining = lining(value)?;
                continue;
            }
            "weight" => &mut fabric.weight,
            "bending" => &mut fabric.bending,
            "stretch_warp" => &mut fabric.stretch_warp,
            "stretch_weft" => &mut fabric.stretch_weft,
            "shear" => &mut fabric.shear,
            "poisson" => &mut fabric.poisson,
            "hysteresis" => &mut fabric.hysteresis,
            _ => {
                return Err(bad(
                    "cloth_bad_param",
                    format!("`{key}` is not a fabric value: {FORMS}"),
                ));
            }
        };
        *field = number(value, key)?;
        given += 1;
    }
    if base.is_none() && given < 7 {
        return Err(bad(
            "cloth_bad_param",
            "a fabric without a `name` needs weight, bending, stretch_warp, stretch_weft, shear, poisson and \
             hysteresis",
        ));
    }
    let layer = FabricLayer { fabric, interlining };
    layer.validate().map_err(|e| refused(&e))?;
    Ok(layer)
}

fn lining(value: &Value) -> Result<Option<Interlining>, RpcError> {
    if value.is_null() {
        return Ok(None);
    }
    let field = |key: &str| value.get(key).map(|value| number(value, key)).transpose();
    let known = value.as_object().is_some_and(|object| object.len() == 2);
    match (known, field("weight")?, field("bending")?) {
        (true, Some(weight), Some(bending)) => Ok(Some(Interlining { weight, bending })),
        _ => Err(bad(
            "cloth_bad_param",
            "`interlining` is { weight, bending } or null",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layers() -> Vec<String> {
        vec!["shell".to_owned(), "lining".to_owned()]
    }

    fn reason(result: Result<impl std::fmt::Debug, RpcError>) -> String {
        let data = result.expect_err("refused").data.expect("data");
        data["reason"].as_str().unwrap_or_default().to_owned()
    }

    #[test]
    fn fabrics_list_every_row_with_units_without_the_plugin() {
        let mut world = World::new();
        let listed = cloth_fabrics(&mut world, &json!({})).expect("listed");
        let rows = listed["fabrics"].as_array().expect("rows");
        assert_eq!(rows.len(), FABRICS.len());
        for (row, fabric) in rows.iter().zip(&FABRICS) {
            assert_eq!(row["name"], fabric.name);
            assert!(row.get("garment_maps").is_none());
            for value in listed["units"].as_object().expect("units").keys() {
                assert!(row[value].is_number(), "{value}");
            }
        }
        let fine = cloth_fabrics(&mut world, &json!({ "edge_length": 0.01 })).expect("listed");
        let coarse = cloth_fabrics(&mut world, &json!({ "edge_length": 0.02 })).expect("listed");
        let map = |of: &Value, name: &str| of["fabrics"][5]["garment_maps"][name].as_f64().expect("map");
        assert!((map(&fine, "edge_ke") / map(&coarse, "edge_ke") - 2.0).abs() < 1e-5);
        assert_eq!(map(&fine, "density"), map(&coarse, "density"));
        for bad in [json!(0.0), json!(-1.0), json!("fine")] {
            assert_eq!(
                reason(cloth_fabrics(&mut world, &json!({ "edge_length": bad }))),
                "cloth_bad_param"
            );
        }
    }

    #[test]
    fn a_fabric_is_a_name_or_values_for_all_layers_or_some() {
        let denim = row("denim").expect("a row");
        let both = read(&json!("denim"), &layers()).expect("read");
        assert_eq!(both.len(), 2);
        assert!(both.iter().all(|(_, layer)| *layer == denim.into()));

        let value = json!({ "layers": {
            "shell": { "name": "denim", "bending": 70.0, "interlining": { "weight": 40.0, "bending": 9.0 } },
            "lining": null,
        } });
        let one = read(&value, &layers()).expect("read");
        let [(name, layer)] = one.as_slice() else {
            panic!("one layer: {one:?}");
        };
        assert_eq!(name, "shell");
        assert_eq!(layer.fabric.weight, denim.weight);
        assert_eq!(layer.fabric.bending, 70.0);
        assert_eq!(layer.interlining.map(|l| l.weight), Some(40.0));
        // What a call echoes can be sent back.
        assert_eq!(read(&to_json(&one), &layers()).expect("read"), one);
        assert!(read(&Value::Null, &layers()).expect("read").is_empty());
    }

    #[test]
    fn a_fabric_that_does_not_fit_says_why() {
        for (value, code) in [
            (json!("tweed"), "cloth_fabric_unknown"),
            (json!({ "name": "tweed" }), "cloth_fabric_unknown"),
            (json!(3), "cloth_bad_param"),
            (json!({ "weight": 100.0 }), "cloth_bad_param"),
            (json!({ "name": "denim", "gsm": 1.0 }), "cloth_bad_param"),
            (json!({ "name": "denim", "weight": -1.0 }), "cloth_bad_param"),
            (
                json!({ "name": "denim", "interlining": { "weight": 1.0 } }),
                "cloth_bad_param",
            ),
            (json!({ "layers": { "sleeve": "denim" } }), "cloth_bad_param"),
            (json!({ "layers": {}, "name": "denim" }), "cloth_bad_param"),
        ] {
            assert_eq!(reason(read(&value, &layers())), code, "{value}");
        }
    }
}
