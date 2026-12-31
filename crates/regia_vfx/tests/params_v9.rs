// SPDX-License-Identifier: MPL-2.0
//! Tests for `.vfx.ron` v9 named effect parameters and emitter bindings (ADR-14432, FX-01).

use regia_vfx::format::{
    FloatKey, RangeDef, VFX_FORMAT_VERSION, VfxFormatError, VfxParamBinding, VfxParamDef, VfxParamValue,
    VfxSystemDef, vfx_migration_sources,
};

const V8_EFFECT: &str = r##"(
    version: 8,
    name: "spark_burst",
    emitters: [
        (
            name: "sparks",
            spawn: (mode: Burst(12), lifetime: (min: 0.2, max: 0.5)),
            init: (
                shape: Point,
                velocity: (mode: Radial(speed: (min: 1.0, max: 4.0))),
                size: (min: 0.05, max: 0.1),
            ),
            render: (mode: Billboard, sprite: Spark, blend: Additive),
        ),
    ],
)"##;

#[test]
fn vfx_v8_migrates_to_v9_and_v9_params_round_trip() {
    assert_eq!(VFX_FORMAT_VERSION, 10);
    assert_eq!(vfx_migration_sources(), vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);

    let mut def = VfxSystemDef::from_ron(V8_EFFECT).expect("v8 migrates through v9 to v10");
    assert_eq!(def.version, VFX_FORMAT_VERSION);
    assert!(def.system.parameters.is_empty());
    assert!(def.system.param_bindings.is_empty());

    def.system.parameters.push(VfxParamDef {
        name: "intensity".to_string(),
        default: VfxParamValue::Float(1.0),
        range: Some(RangeDef { min: 0.0, max: 4.0 }),
    });
    def.system.parameters.push(VfxParamDef {
        name: "tint".to_string(),
        default: VfxParamValue::Color([1.0, 0.5, 0.2, 1.0]),
        range: None,
    });
    def.system.parameters.push(VfxParamDef {
        name: "scale_curve".to_string(),
        default: VfxParamValue::Curve(vec![FloatKey { t: 0.0, v: 1.0 }, FloatKey { t: 1.0, v: 0.0 }]),
        range: None,
    });
    def.system.param_bindings.push(VfxParamBinding {
        param: "intensity".to_string(),
        emitter: "sparks".to_string(),
        target: "spawn.count_scale".to_string(),
    });
    def.system.param_bindings.push(VfxParamBinding {
        param: "tint".to_string(),
        emitter: String::new(),
        target: "init.color".to_string(),
    });

    let ron = def.to_ron().expect("serialize v9");
    let parsed = VfxSystemDef::from_ron(&ron).expect("parse v9");
    assert_eq!(parsed, def);

    // Unknown parameter in binding is refused.
    let mut bad = def.clone();
    bad.system.param_bindings.push(VfxParamBinding {
        param: "missing".to_string(),
        emitter: "sparks".to_string(),
        target: "spawn.rate".to_string(),
    });
    assert!(matches!(bad.validate(), Err(VfxFormatError::Invalid(_))));

    // Newer version is refused.
    let future = V8_EFFECT.replace("version: 8", &format!("version: {}", VFX_FORMAT_VERSION + 1));
    assert!(matches!(
        VfxSystemDef::from_ron(&future),
        Err(VfxFormatError::Version { .. })
    ));
}

/// A range clamps only a Float parameter; on a color or curve parameter it would never be read,
/// so validation refuses it.
#[test]
fn a_range_on_a_non_float_parameter_is_refused() {
    let mut def = VfxSystemDef::from_ron(V8_EFFECT).expect("v8 migrates to v9");
    def.system.parameters.push(VfxParamDef {
        name: "gain".to_string(),
        default: VfxParamValue::Float(1.0),
        range: Some(RangeDef { min: 0.0, max: 2.0 }),
    });
    def.validate().expect("a ranged Float is valid");
    for default in [
        VfxParamValue::Color([1.0, 1.0, 1.0, 1.0]),
        VfxParamValue::Curve(vec![FloatKey { t: 0.0, v: 1.0 }, FloatKey { t: 1.0, v: 0.0 }]),
    ] {
        let mut bad = def.clone();
        bad.system.parameters.push(VfxParamDef {
            name: "other".to_string(),
            default,
            range: Some(RangeDef { min: 0.0, max: 1.0 }),
        });
        let err = bad.validate().expect_err("a range on a non-Float parameter");
        assert!(
            matches!(err, VfxFormatError::Invalid(ref why) if why.contains("not a Float")),
            "{err}"
        );
    }
}
