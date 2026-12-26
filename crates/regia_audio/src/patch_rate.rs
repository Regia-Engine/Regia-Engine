// SPDX-License-Identifier: MPL-2.0
//! Preordered finite differences of smoothed patch parameters.

use std::collections::{HashMap, HashSet};

use crate::{AudioError, AudioPatchDef, SmoothedParam};

pub(crate) struct Rate {
    source: usize,
    output: usize,
    previous: f32,
    filtered: f64,
}

/// Resolves forward references and rejects ambiguous names or cycles before any voice starts.
pub(crate) fn compile(def: &AudioPatchDef) -> Result<Vec<Rate>, AudioError> {
    if !def.parameters.iter().any(|p| p.derivative.is_some()) {
        return Ok(Vec::new());
    }
    let mut indices = HashMap::new();
    let mut ready = HashSet::new();
    let mut pending = Vec::new();
    for (index, p) in def.parameters.iter().enumerate() {
        if indices.insert(p.name.as_str(), index).is_some() {
            return Err(AudioError::Invalid(format!(
                "ambiguous patch parameter '{}'",
                p.name
            )));
        }
        if let Some(source) = &p.derivative {
            if p.binding.is_some()
                || !p.smoothing_secs.is_finite()
                || p.smoothing_secs <= 0.0
                || !p.min.is_finite()
                || !p.max.is_finite()
                || p.min > 0.0
                || p.max < 0.0
            {
                return Err(AudioError::Invalid(format!(
                    "rate '{}' needs a finite range containing zero, positive smoothing_secs and no binding",
                    p.name
                )));
            }
            pending.push((index, source));
        } else {
            if !p.min.is_finite() || !p.max.is_finite() {
                return Err(AudioError::Invalid(format!(
                    "rate graph needs a finite range on '{}'",
                    p.name
                )));
            }
            ready.insert(index);
        }
    }
    let mut order = Vec::with_capacity(pending.len());
    while !pending.is_empty() {
        let before = pending.len();
        pending.retain(|&(output, source)| {
            let Some(&source) = indices.get(source.as_str()) else {
                return true;
            };
            if !ready.contains(&source) {
                return true;
            }
            let p = &def.parameters[source];
            let previous = if p.derivative.is_some() { 0.0 } else { p.min };
            order.push(Rate {
                source,
                output,
                previous,
                filtered: 0.0,
            });
            ready.insert(output);
            false
        });
        if pending.len() == before {
            return Err(AudioError::Invalid(format!(
                "unresolved or cyclic patch derivative '{}'",
                pending[0].1
            )));
        }
    }
    Ok(order)
}

/// Ordinary parameters slew first. Rates see the same tick's source and feed later rates.
pub(crate) fn advance(
    rates: &mut [Rate],
    def: &AudioPatchDef,
    params: &mut HashMap<String, SmoothedParam>,
    dt: f64,
) {
    if !dt.is_finite() || dt <= 0.0 {
        return;
    }
    for p in params.values_mut() {
        if p.def.derivative.is_none() {
            p.tick(dt);
        }
    }
    for rate in rates {
        let value = params[&def.parameters[rate.source].name].value;
        if let Some(p) = params.get_mut(&def.parameters[rate.output].name) {
            let delta = f64::from(value) - f64::from(rate.previous);
            let tau = f64::from(p.def.smoothing_secs);
            let alpha = -(-dt / tau).exp_m1();
            rate.filtered += (alpha / dt) * delta - alpha * rate.filtered;
            rate.previous = value;
            p.set_target((delta / dt) as f32);
            p.value = (rate.filtered as f32).clamp(p.def.min, p.def.max);
        }
    }
}
