// SPDX-License-Identifier: MPL-2.0
//! AdamW with gradient clipping, a linear warmup and a cosine decay.
//!
//! Decoupled weight decay after Loshchilov and Hutter, "Decoupled Weight Decay Regularization" (2019).

use serde::{Deserialize, Serialize};

use super::error::ClothTrainError;

/// Settings of the optimizer; the defaults are those of spec 55 § 11.10.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct AdamWConfig {
    /// Highest learning rate, reached at the end of the warmup.
    pub learning_rate: f64,
    /// Learning rate at the end of the run.
    pub final_learning_rate: f64,
    /// Steps of the linear warmup.
    pub warmup_steps: u64,
    /// Decay rate of the gradient mean.
    pub beta1: f64,
    /// Decay rate of the squared gradient mean.
    pub beta2: f64,
    /// Added to the root of the squared gradient mean.
    pub eps: f64,
    /// Decoupled weight decay.
    pub weight_decay: f64,
    /// Largest L2 norm of the whole gradient.
    pub clip_norm: f64,
}

impl Default for AdamWConfig {
    fn default() -> Self {
        Self {
            learning_rate: 1e-4,
            final_learning_rate: 1e-6,
            warmup_steps: 2_000,
            beta1: 0.9,
            beta2: 0.999,
            eps: 1e-8,
            weight_decay: 1e-4,
            clip_norm: 1.0,
        }
    }
}

impl AdamWConfig {
    /// Learning rate of step `step` (counted from zero) of a run of `total` steps.
    #[must_use]
    pub fn rate_at(&self, step: u64, total: u64) -> f64 {
        if step < self.warmup_steps {
            return self.learning_rate * (step + 1) as f64 / self.warmup_steps as f64;
        }
        let span = total.saturating_sub(self.warmup_steps).max(1) as f64;
        let progress = ((step - self.warmup_steps) as f64 / span).min(1.0);
        let cosine = 0.5 * (1.0 + (std::f64::consts::PI * progress).cos());
        self.final_learning_rate + (self.learning_rate - self.final_learning_rate) * cosine
    }

    /// Checks every field.
    ///
    /// # Errors
    /// [`ClothTrainError::ConfigInvalid`] naming the field that is out of range.
    pub fn validate(&self) -> Result<(), ClothTrainError> {
        let positive = [
            ("learning_rate", self.learning_rate),
            ("eps", self.eps),
            ("clip_norm", self.clip_norm),
        ];
        let not_negative = [
            ("final_learning_rate", self.final_learning_rate),
            ("weight_decay", self.weight_decay),
        ];
        let bad = positive
            .iter()
            .find(|(_, v)| !(v.is_finite() && *v > 0.0))
            .or_else(|| not_negative.iter().find(|(_, v)| !(v.is_finite() && *v >= 0.0)));
        if let Some((name, value)) = bad {
            return Err(ClothTrainError::ConfigInvalid(format!("{name} is {value}")));
        }
        for (name, beta) in [("beta1", self.beta1), ("beta2", self.beta2)] {
            if !(0.0..1.0).contains(&beta) {
                return Err(ClothTrainError::ConfigInvalid(format!(
                    "{name} must be in 0..1, got {beta}"
                )));
            }
        }
        Ok(())
    }
}

/// Moments of the optimizer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AdamW {
    /// Mean of the gradients.
    pub mean: Vec<f64>,
    /// Mean of the squared gradients.
    pub square: Vec<f64>,
    /// Updates done so far.
    pub updates: u64,
}

impl AdamW {
    /// Moments of zero for `count` parameters.
    #[must_use]
    pub fn new(count: usize) -> Self {
        Self {
            mean: vec![0.0; count],
            square: vec![0.0; count],
            updates: 0,
        }
    }

    /// Clips `grads` and updates `params`; returns the gradient norm before clipping.
    ///
    /// Weight decay applies to every parameter for which `decays` is true.
    pub fn update(
        &mut self,
        config: &AdamWConfig,
        rate: f64,
        params: &mut [f64],
        grads: &[f64],
        decays: impl Fn(usize) -> bool,
    ) -> f64 {
        let norm = grads.iter().map(|g| g * g).sum::<f64>().sqrt();
        let clip = (config.clip_norm / norm.max(f64::MIN_POSITIVE)).min(1.0);
        self.updates += 1;
        let exponent = self.updates.min(i32::MAX as u64) as i32;
        let mean_fix = 1.0 / (1.0 - config.beta1.powi(exponent));
        let square_fix = 1.0 / (1.0 - config.beta2.powi(exponent));
        let moments = self.mean.iter_mut().zip(&mut self.square);
        for (i, ((p, g), (mean, square))) in params.iter_mut().zip(grads).zip(moments).enumerate() {
            let g = g * clip;
            *mean = config.beta1 * *mean + (1.0 - config.beta1) * g;
            *square = config.beta2 * *square + (1.0 - config.beta2) * g * g;
            if decays(i) {
                *p -= rate * config.weight_decay * *p;
            }
            *p -= rate * *mean * mean_fix / ((*square * square_fix).sqrt() + config.eps);
        }
        norm
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedule_warms_up_and_decays() {
        let config = AdamWConfig::default();
        assert!(config.rate_at(0, 500_000) < 1e-6);
        assert!((config.rate_at(1_999, 500_000) - 1e-4).abs() < 1e-12);
        assert!(config.rate_at(250_000, 500_000) < 6e-5);
        assert!((config.rate_at(500_000, 500_000) - 1e-6).abs() < 1e-12);
    }

    #[test]
    fn finds_the_minimum_of_a_bowl() {
        let config = AdamWConfig {
            weight_decay: 0.0,
            ..AdamWConfig::default()
        };
        let mut params = vec![1.0, -2.0];
        let mut adam = AdamW::new(2);
        for _ in 0..4000 {
            let grads = [2.0 * (params[0] - 0.5), 2.0 * (params[1] + 1.0)];
            adam.update(&config, 1e-3, &mut params, &grads, |_| true);
        }
        assert!((params[0] - 0.5).abs() < 1e-3, "{params:?}");
        assert!((params[1] + 1.0).abs() < 1e-3, "{params:?}");
    }
}
