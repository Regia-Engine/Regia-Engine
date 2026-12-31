// SPDX-License-Identifier: MPL-2.0
//! Stateless character-family probe for `detsim.walker_simulate`.

use regia_phys_core::character::StepTick;
use regia_phys_core::character::walker::{WalkerInput, WalkerParams, WalkerState, step};
use regia_phys_core::hash::Mix;
use regia_phys_core::linalg::Vec3;
use regia_phys_core::query::floor::{FloorHitId, FloorKind, FloorQuery, FloorRule, FloorSample};
use regia_phys_core::{Mode, PinnedLibm, StateHash};
use serde_json::{Value, json};

use crate::protocol::{INVALID_PARAMS, RpcError};

fn bad(code: &str, message: impl Into<String>) -> RpcError {
    RpcError::new(
        INVALID_PARAMS,
        code,
        message,
        "see book/agents/character-family.md",
    )
}

#[derive(Clone, Copy)]
struct Floor {
    height: f32,
    slope: [f32; 2],
    normal: [f32; 3],
}
struct ProbeGround {
    floors: Vec<Floor>,
    roof: Option<f32>,
}
impl FloorQuery for ProbeGround {
    fn floor_under(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        let mut best: Option<FloorSample> = None;
        for (i, f) in self.floors.iter().enumerate() {
            let height = (f.height + f.slope[0] * xz[0]) + f.slope[1] * xz[1];
            let sample = FloorSample {
                y: height,
                normal: f.normal,
                kind: FloorKind::Surface,
                layer: self.layer_of_point([xz[0], y, xz[1]]),
                hit_id: FloorHitId::Triangle(i as u32),
                rule: FloorRule::SurfaceInReach,
            };
            if !height.is_finite() {
                return Some(sample);
            }
            if height <= y && best.is_none_or(|old| height > old.y) {
                best = Some(sample);
            }
        }
        best
    }

    fn raw_ground(&self, _: [f32; 2]) -> Option<FloorSample> {
        None
    }
    fn nearest_floor(&self, xz: [f32; 2], y: f32) -> Option<FloorSample> {
        let mut nearest: Option<FloorSample> = None;
        for (i, floor) in self.floors.iter().enumerate() {
            let height = (floor.height + floor.slope[0] * xz[0]) + floor.slope[1] * xz[1];
            if nearest.is_none_or(|old| (height - y).abs() < (old.y - y).abs()) {
                nearest = Some(FloorSample {
                    y: height,
                    normal: floor.normal,
                    kind: FloorKind::Surface,
                    layer: self.layer_of_point([xz[0], y, xz[1]]),
                    hit_id: FloorHitId::Triangle(i as u32),
                    rule: FloorRule::NearestBand,
                });
            }
        }
        nearest
    }
    fn rest_floor(&self, xz: [f32; 2], y: f32, clearance: f32) -> Option<FloorSample> {
        let query_y = self
            .roof
            .map_or(y, |roof| regia_phys_core::float::det_min(y, roof - clearance));
        self.floor_under(xz, query_y).map(|mut floor| {
            floor.rule = FloorRule::HeadroomFit;
            floor
        })
    }
    fn ceiling_over(&self, _: [f32; 2], y: f32) -> Option<f32> {
        self.roof.filter(|r| *r >= y)
    }
    fn layer_of_point(&self, p: [f32; 3]) -> u32 {
        u32::from(self.roof.is_some_and(|r| r > p[1]))
    }
}

fn finite_number(v: &Value) -> Option<f32> {
    v.as_f64()
        .map(|v| v as f32)
        .filter(|v| v.is_finite() && v.abs() <= 1.0e6)
}
fn vec3(v: &Value) -> Option<Vec3> {
    let a = v.as_array()?;
    if a.len() != 3 {
        return None;
    }
    Some(Vec3::new(
        finite_number(&a[0])?,
        finite_number(&a[1])?,
        finite_number(&a[2])?,
    ))
}

/// Run a bounded, read-only probe with the family selected by the request's `family` object.
#[doc(hidden)]
pub fn simulate(params: &Value) -> Result<Value, RpcError> {
    let family = params
        .get("family")
        .and_then(Value::as_object)
        .ok_or_else(|| bad("character_bad_params", "family must be an object"))?;
    if let Some(k) = family
        .keys()
        .find(|k| !["params", "inputs", "floors", "roof", "mode"].contains(&k.as_str()))
    {
        return Err(bad("character_bad_params", format!("unknown family field {k}")));
    }
    let mode = match family.get("mode").and_then(Value::as_str) {
        None if !family.contains_key("mode") => Mode::Strict,
        Some("strict") => Mode::Strict,
        Some("fast") => Mode::Fast,
        _ => return Err(bad("character_bad_params", "mode must be strict or fast")),
    };
    let _fp = mode.enter_step();
    let settings: WalkerParams = match family.get("params") {
        None => WalkerParams::default(),
        Some(v) => {
            serde_json::from_value(v.clone()).map_err(|e| bad("character_bad_params", e.to_string()))?
        }
    };
    settings.validate().map_err(|e| bad(e.code(), e.to_string()))?;
    let steps = params
        .get("steps")
        .and_then(Value::as_u64)
        .filter(|n| (1..=100_000).contains(n))
        .ok_or_else(|| bad("character_bad_dt", "steps must be an integer from 1 to 100000"))?;
    let rate = match params.get("rate_hz") {
        None => 60,
        Some(v) => v
            .as_u64()
            .filter(|v| (1..=1000).contains(v))
            .ok_or_else(|| bad("character_bad_dt", "rate_hz must be an integer from 1 to 1000"))?,
    };
    let mut inputs = Vec::new();
    if let Some(value) = family.get("inputs") {
        let array = value.as_array().filter(|a| a.len() <= 4096).ok_or_else(|| {
            bad(
                "character_bad_input",
                "inputs must be an array of at most 4096 tick commands",
            )
        })?;
        for value in array {
            inputs.push(
                serde_json::from_value::<WalkerInput>(value.clone())
                    .map_err(|e| bad("character_bad_input", e.to_string()))?,
            );
        }
    }
    let floor_y = match params.get("floor_y") {
        None => 0.0,
        Some(v) => finite_number(v).ok_or_else(|| {
            bad(
                "character_bad_params",
                "floor_y must be finite within the probe bounds",
            )
        })?,
    };
    let mut floors = vec![Floor {
        height: floor_y,
        slope: [0.0; 2],
        normal: [0.0, 1.0, 0.0],
    }];
    if let Some(value) = family.get("floors") {
        floors.clear();
        let array = value.as_array().filter(|a| a.len() <= 64).ok_or_else(|| {
            bad(
                "character_bad_params",
                "floors must be an array of at most 64 [height, slope_x, slope_z] triples",
            )
        })?;
        for value in array {
            let v = vec3(value)
                .ok_or_else(|| bad("character_bad_params", "floor must be [height, slope_x, slope_z]"))?;
            let n = Vec3::new(-v.y, 1.0, -v.z).normalize();
            floors.push(Floor {
                height: v.x,
                slope: [v.y, v.z],
                normal: n.to_array(),
            });
        }
    }
    let roof = family
        .get("roof")
        .map(|v| finite_number(v).ok_or_else(|| bad("character_bad_params", "roof must be a finite number")))
        .transpose()?;
    let ground = ProbeGround { floors, roof };
    let start = match params.get("start") {
        None => Vec3::new(0.0, floor_y, 0.0),
        Some(v) => vec3(v).ok_or_else(|| {
            bad(
                "character_bad_state",
                "start must be three finite feet coordinates",
            )
        })?,
    };
    let mut state = WalkerState {
        position: start,
        grounded: ground
            .floor_under([start.x, start.z], start.y)
            .is_some_and(|f| f.y == start.y),
        ..WalkerState::default()
    };
    let mut mix = Mix::new_raw(u64::from_le_bytes(*b"CHARPROB"));
    let mut landings = Vec::new();
    let mut landing_count = 0;
    let mut jumps = 0;
    let tick = StepTick {
        dt: 1.0 / rate as f32,
        mode,
        math: &PinnedLibm,
    };
    for index in 0..steps {
        let input = inputs.get(index as usize).copied().unwrap_or_default();
        let report =
            step(&settings, &ground, &mut state, &input, tick).map_err(|e| bad(e.code(), e.to_string()))?;
        state.hash_into(&mut mix);
        jumps += u64::from(report.jumped);
        if let Some(impact) = report.landing {
            landing_count += 1;
            if landings.len() < 256 {
                landings.push(json!({"tick":index,"speed":impact.speed,"normal":impact.normal.to_array()}));
            }
        }
    }
    let attitude = state.attitude.map(|a| {
        json!({
            "right": a.right.to_array(),
            "up": a.up.to_array(),
            "front": a.front.to_array(),
            "yaw_rate": a.yaw_rate,
            "pitch_rate": a.pitch_rate,
            "roll_rate": a.roll_rate,
        })
    });
    Ok(json!({"model":"family","steps":steps,"rate_hz":rate,
        "final":{"pos":state.position.to_array(),"vel":state.velocity.to_array(),"yaw":state.yaw,"grounded":state.grounded,"posture":state.posture,"floor":state.floor.map(|f|json!({"y":f.y,"normal":f.normal,"layer":f.layer})),"attitude":attitude},
        "jumps":jumps,"landing_count":landing_count,"landings":landings,"hash":format!("{:016x}",mix.finish())}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_probe_dispatches_and_strict_fast_hashes_agree() {
        let request = json!({"steps":4,"rate_hz":8,"family":{"params":{"max_speed":4.0,"acceleration":8.0,"gravity":8.0},"inputs":[{"movement":[1.0,0.0]},{"movement":[1.0,0.0]}]}});
        let direct = simulate(&request).expect("family probe");
        let mut world = regia_app::prelude::World::new();
        match crate::call_local(&mut world, "detsim.walker_simulate", request.clone(), None) {
            crate::LocalReply::Done(Ok(reply)) => assert_eq!(reply, direct),
            reply => panic!(
                "unexpected dispatch result: {}",
                match reply {
                    crate::LocalReply::Done(Err(_)) => "error",
                    _ => "pending",
                }
            ),
        }
        let mut fast = request.clone();
        fast["family"]["mode"] = json!("fast");
        assert_eq!(
            simulate(&fast).expect("valid test fixture")["hash"],
            direct["hash"]
        );
        assert_eq!(direct["model"], "family");
    }
    #[test]
    fn family_probe_reports_landings_and_rejects_invalid_settings() {
        let request =
            json!({"steps":16,"rate_hz":8,"start":[0.0,2.0,0.0],"family":{"params":{"gravity":8.0}}});
        let out = simulate(&request).expect("valid test fixture");
        assert_eq!(out["landing_count"], 1);
        assert_eq!(out["landings"][0]["normal"], json!([0.0, 1.0, 0.0]));
        for request in [
            json!({"steps":1,"family":{"params":{"gravity":-1.0}}}),
            json!({"steps":1,"family":{"mode":"unknown"}}),
            json!({"steps":1,"family":{"inputs":[{"size":0.0}]}}),
        ] {
            assert!(simulate(&request).is_err());
        }
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;

    #[test]
    fn family_probe_has_discoverable_errors_and_guide() {
        for code in [
            "character_bad_dt",
            "character_bad_params",
            "character_bad_input",
            "character_bad_state",
            "character_bad_result",
        ] {
            assert!(
                crate::discovery::errors_explain(&json!({"code":code})).is_ok(),
                "{code}"
            );
        }
        assert!(crate::discovery::guide(&json!({"topic":"character-family"})).is_ok());
    }

    #[test]
    fn family_probe_rejects_unknown_or_malformed_controls() {
        for request in [
            json!({"steps":1,"family":null}),
            json!({"steps":0,"family":{}}),
            json!({"steps":1,"family":{"typo":0}}),
            json!({"steps":1,"family":{"params":{"typo":0}}}),
            json!({"steps":1,"family":{"inputs":[{"typo":0}]}}),
            json!({"steps":1,"family":{"floors":[[1.0,0.0]]}}),
            json!({"steps":1,"family":{"mode":7}}),
        ] {
            assert!(simulate(&request).is_err(), "{request}");
        }
    }
}

#[cfg(test)]
mod ground_tests {
    use super::*;

    #[test]
    fn probe_floor_ties_keep_the_lowest_surface_id() {
        let floor = Floor {
            height: 0.0,
            slope: [0.0; 2],
            normal: [0.0, 1.0, 0.0],
        };
        let ground = ProbeGround {
            floors: vec![floor, floor],
            roof: None,
        };
        assert_eq!(
            ground
                .floor_under([0.0; 2], 0.0)
                .expect("valid test fixture")
                .hit_id,
            FloorHitId::Triangle(0)
        );
    }

    #[test]
    fn finite_parameters_cannot_hide_floor_arithmetic_overflow() {
        let request = json!({"steps":1,"family":{"floors":[[0.0,1000000.0,0.0]],"params":{"max_speed":f32::MAX,"velocity_rule":"desired"},"inputs":[{"movement":[1.0,0.0]}]}});
        assert!(simulate(&request).is_err());
    }
}

#[cfg(test)]
mod nested_settings_tests {
    use super::*;

    #[test]
    fn nested_rule_and_posture_typos_are_rejected() {
        let mut params = serde_json::to_value(WalkerParams::default()).expect("valid test fixture");
        params["postures"]["standing"]["typo"] = json!(1.0);
        assert!(simulate(&json!({"steps":1,"family":{"params":params}})).is_err());
        for (key, value) in [
            (
                "slope_rule",
                json!({"directional":{"offset":1.0,"factor":0.5,"min":0.0,"max":2.0,"typo":1}}),
            ),
            (
                "boundary",
                json!({"clamp":{"min":[-1.0,-1.0],"max":[1.0,1.0],"typo":1}}),
            ),
            ("yaw_rule", json!({"wrap":{"min":-1.0,"max":1.0,"typo":1}})),
            ("options", json!({"typo":1})),
            ("options", json!({"terrain":{"typo":true}})),
            ("options", json!({"ground":{"turn":{"typo":1.0}}})),
            (
                "options",
                json!({"jump":{"impulse":{"normal_weight":1.0,"up_weight":1.0,"typo":1}}}),
            ),
            ("options", json!({"gravity":"sometimes"})),
        ] {
            let mut params = serde_json::to_value(WalkerParams::default()).expect("valid test fixture");
            params[key] = value;
            assert!(
                simulate(&json!({"steps":1,"family":{"params":params}})).is_err(),
                "{key}"
            );
        }
    }
}

#[cfg(test)]
mod option_tests {
    use super::*;

    #[test]
    fn options_and_steering_inputs_reach_the_step_and_report_the_attitude() {
        let input = json!({"movement":[0.0,1.0],"turn":1.0,"condition":0.5});
        let request = json!({"steps":2,"rate_hz":4,"family":{
            "params":{"gravity":8.0,"options":{
                "gravity":"always",
                "command":"body",
                "contact":{"normal":{"rest_speed":0.125}},
                "rotation":{"attitude":{"max_rate":8.0,"tilt_up_weight":2.0}},
                "ground":{"forward_speed":4.0,"acceleration":8.0,"turn":{"gain":2.0,"idle_rate":4.0,"moving_rate":4.0}}
            }},
            "inputs":[input, input]}});
        let reply = simulate(&request).expect("family probe");
        let end = &reply["final"];
        assert_eq!(end["grounded"], json!(true));
        assert_eq!(end["vel"][1], json!(-1.0), "gravity over the late half kick");
        assert!(end["vel"][2].as_f64().is_some_and(|v| v > 1.0));
        assert!(end["attitude"]["yaw_rate"].as_f64().is_some_and(|v| v > 0.0));
        // The probe reports the stored axes as they are, and the hash covers their bits. `up` is the
        // f32 cross product of the unit front and right axes, so it can miss unit length by a rounding step.
        let axis = |name: &str| {
            let at = |i: usize| end["attitude"][name][i].as_f64().expect("axis component") as f32;
            Vec3::new(at(0), at(1), at(2))
        };
        let (right, up, front) = (axis("right"), axis("up"), axis("front"));
        assert_eq!(
            up.to_array().map(f32::to_bits),
            front.cross(right).to_array().map(f32::to_bits),
            "up is front x right, bit for bit"
        );
        // Yaw alone keeps the body level: these components are products with an exact zero.
        assert_eq!([up.x, up.z, right.y, front.y], [0.0; 4]);
        assert!((up.y - 1.0).abs() <= 2.0 * f32::EPSILON, "up.y {}", up.y);
        assert!(
            front.x > 0.0 && right.z < 0.0,
            "a positive turn moves the front toward +X"
        );
        let plain = simulate(&json!({"steps":2,"family":{}})).expect("family probe");
        assert!(plain["final"]["attitude"].is_null());
    }

    #[test]
    fn option_domains_and_the_condition_factor_are_checked() {
        let options = json!({"fall_drag":{"vertical":{"coefficient":-1.0}}});
        let request = json!({"steps":1,"family":{"params":{"options":options}}});
        assert!(simulate(&request).is_err());
        let refused = json!({"steps":1,"family":{"inputs":[{"condition":-1.0}]}});
        assert!(simulate(&refused).is_err());
        let clamped = json!({"steps":1,"family":{
            "params":{"options":{"condition":{"clamp":{"non_finite":1.0}}}},
            "inputs":[{"condition":-1.0}]}});
        assert!(simulate(&clamped).is_ok());
    }
}

#[cfg(test)]
mod clearance_tests {
    use super::*;

    #[test]
    fn rest_floor_can_choose_a_lower_plane_when_the_highest_lacks_clearance() {
        let base = Floor {
            height: 0.0,
            slope: [0.0; 2],
            normal: [0.0, 1.0, 0.0],
        };
        let ground = ProbeGround {
            floors: vec![base, Floor { height: 1.0, ..base }],
            roof: Some(1.5),
        };
        let floor = ground.rest_floor([0.0; 2], 1.0, 1.0).expect("lower floor fits");
        assert_eq!(floor.y, 0.0);
        assert_eq!(floor.rule, FloorRule::HeadroomFit);
        assert_eq!(
            ground.nearest_floor([0.0; 2], 0.75).expect("nearest floor").y,
            1.0
        );
        assert!(ground.raw_ground([0.0; 2]).is_none());
    }
}
