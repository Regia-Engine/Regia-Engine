// SPDX-License-Identifier: MPL-2.0
//! Pending writes to a named effect input (ADR-15107).
//!
//! Logic inserts [`EffectInputOrders`] on the target entity. With the `client` feature, a
//! [`EffectInputDrive`] holds the three-layer state and [`drain_effect_input_orders`] applies the
//! pending orders onto its runtime layer. An entity that has orders and no drive keeps the orders.

use regia_ecs::prelude::*;

/// One pending write. `clear` drops the runtime layer of `input`. A float arrives in `number`
/// (an integer converted at the logic boundary is already a float). A color arrives in `color`.
#[derive(Clone, Debug, PartialEq)]
pub struct EffectInputOrder {
    /// Input name.
    pub input: String,
    /// Drop the runtime value instead of writing one.
    pub clear: bool,
    /// Float write. `None` when this order is a color or a clear.
    pub number: Option<f32>,
    /// Linear RGBA write. `None` when this order is a float or a clear.
    pub color: Option<[f32; 4]>,
    /// Seconds of a linear float blend. Zero writes at once. Ignored for a color or a clear.
    pub blend_seconds: f32,
}

/// Orders waiting for a drive. Without a drive they stay here.
#[derive(Component, Clone, Debug, Default, PartialEq)]
pub struct EffectInputOrders {
    /// Oldest first.
    pub pending: Vec<EffectInputOrder>,
}

/// The live input layers of one effect copy. Present only when the client feature is on,
/// because the state type lives in `regia_vfx`.
#[cfg(feature = "client")]
#[derive(Component, Clone, Debug, Default)]
pub struct EffectInputDrive {
    /// Runtime, placed and orphan layers for this copy.
    pub state: regia_vfx::inputs::EffectInputState,
}

/// Applies every pending order onto the drive's runtime layer, then drops the orders.
/// A refused order is dropped too: the stored value stays, and later orders in the same list
/// still run. An entity with orders and no drive is left alone.
///
/// Runs after the logic step so an order pushed this tick is applied this tick. A float blend
/// then advances by this fixed step (`Time::delta` is one step inside `FixedUpdate`), including
/// a blend this tick just started. A zero delta leaves the blend where it is.
#[cfg(feature = "client")]
pub fn drain_effect_input_orders(
    time: Res<regia_app::Time>,
    mut query: Query<(&mut EffectInputOrders, &mut EffectInputDrive)>,
) {
    let _span = tracing::debug_span!(target: "regia_framework", "effect_input_drain").entered();
    let dt = time.delta_secs();
    for (mut orders, mut drive) in &mut query {
        if !orders.pending.is_empty() {
            let pending = std::mem::take(&mut orders.pending);
            for order in pending {
                let mapped = regia_vfx::inputs::InputOrder {
                    input: order.input,
                    clear: order.clear,
                    number: order.number,
                    color: order.color,
                    blend_seconds: order.blend_seconds,
                };
                if let Err(error) = regia_vfx::inputs::apply_orders(&mut drive.state, &[mapped]) {
                    tracing::debug!(
                        target: "regia_framework",
                        code = error.code(),
                        "effect input order refused"
                    );
                }
            }
        }
        drive.state.advance_blends(dt);
    }
}

#[cfg(all(test, feature = "client"))]
mod tests {
    use super::*;
    use regia_app::prelude::*;
    use regia_vfx::format::{RangeDef, SystemModule, VfxParamDef, VfxParamValue, VfxSystemDef};
    use regia_vfx::inputs::EffectInputState;

    fn rate_state() -> EffectInputState {
        let def = VfxSystemDef {
            version: 9,
            name: "t".into(),
            system: SystemModule {
                parameters: vec![VfxParamDef {
                    name: "rate".into(),
                    default: VfxParamValue::Float(10.0),
                    range: Some(RangeDef { min: 0.0, max: 40.0 }),
                }],
                ..SystemModule::default()
            },
            emitters: Vec::new(),
        };
        EffectInputState::from_def(&def)
    }

    #[test]
    fn drain_effect_input_orders_writes_runtime() {
        let mut app = App::new();
        app.add_systems(Update, drain_effect_input_orders);
        let driven = app
            .world_mut()
            .spawn((
                EffectInputOrders {
                    pending: vec![EffectInputOrder {
                        input: "rate".into(),
                        clear: false,
                        number: Some(5.0),
                        color: None,
                        blend_seconds: 0.0,
                    }],
                },
                EffectInputDrive { state: rate_state() },
            ))
            .id();
        let waiting = app
            .world_mut()
            .spawn(EffectInputOrders {
                pending: vec![EffectInputOrder {
                    input: "rate".into(),
                    clear: false,
                    number: Some(1.0),
                    color: None,
                    blend_seconds: 0.0,
                }],
            })
            .id();
        app.update();
        let drive = app.world().get::<EffectInputDrive>(driven).expect("drive");
        match drive.state.resolved("rate") {
            Some(VfxParamValue::Float(v)) => assert!((v - 5.0).abs() < 1e-6),
            other => panic!("expected float, got {other:?}"),
        }
        assert!(
            app.world()
                .get::<EffectInputOrders>(driven)
                .expect("orders")
                .pending
                .is_empty()
        );
        assert_eq!(
            app.world()
                .get::<EffectInputOrders>(waiting)
                .expect("waiting")
                .pending
                .len(),
            1
        );
    }

    #[test]
    fn drain_effect_input_blend_advances_on_the_fixed_step() {
        let mut app = App::new();
        app.add_systems(FixedUpdate, drain_effect_input_orders);
        let driven = app
            .world_mut()
            .spawn((
                EffectInputOrders {
                    pending: vec![EffectInputOrder {
                        input: "rate".into(),
                        clear: false,
                        number: Some(20.0),
                        color: None,
                        blend_seconds: 1.0,
                    }],
                },
                EffectInputDrive { state: rate_state() },
            ))
            .id();
        // `update_time` in `First` replaces the frame delta from `TimeUpdateStrategy`.
        // A manual step of 1/60 runs one `FixedUpdate`, which sees that step as `Time::delta`.
        let step = std::time::Duration::from_secs_f64(1.0 / 60.0);
        app.insert_resource(TimeUpdateStrategy::ManualDuration(step));
        app.update();
        let drive = app.world().get::<EffectInputDrive>(driven).expect("drive");
        let expected = 10.0 + (20.0 - 10.0) * (1.0 / 60.0);
        match drive.state.resolved("rate") {
            Some(VfxParamValue::Float(v)) => assert!((v - expected).abs() < 1e-4, "{v} != {expected}"),
            other => panic!("expected float, got {other:?}"),
        }
        assert!(!drive.state.blends().is_empty());
    }
}
