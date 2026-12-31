// SPDX-License-Identifier: MPL-2.0
//! The training run.

use std::num::NonZeroUsize;

use regia_physics::cloth::learned::weights::{
    ClothNetMeta, ClothNetWeights, NET_PARAM_COUNT, T_DIRECTION_HEAD_2_BIAS, T_DIRECTION_HEAD_2_WEIGHT,
    T_SCALE_HEAD_2_BIAS, T_SCALE_HEAD_2_WEIGHT, TENSORS,
};
use serde::{Deserialize, Serialize};

use super::checkpoint::Checkpoint;
use super::dataset::CheckedDataset;
use super::episode::{Episode, Iterated, Scene};
use super::error::ClothTrainError;
use super::optimizer::{AdamW, AdamWConfig};

/// Samples one slot may reject in a row before the run stops.
const MAX_REJECTED: u32 = 64;

/// Settings of a training run; the defaults are those of spec 55 § 11.10.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TrainConfig {
    /// Seed of the weights and of every random choice.
    pub seed: u64,
    /// Optimizer steps of the whole run.
    pub steps: u64,
    /// Garments simulated side by side.
    pub batch: u32,
    /// Episode length in substeps at the start of the run.
    pub first_horizon: u32,
    /// Episode length in substeps after the ramp.
    pub last_horizon: u32,
    /// Steps over which the episode length grows.
    pub horizon_ramp: u64,
    /// Optimizer settings.
    pub optimizer: AdamWConfig,
}

impl Default for TrainConfig {
    fn default() -> Self {
        Self {
            seed: 1,
            steps: 500_000,
            batch: 8,
            first_horizon: 16,
            last_horizon: 256,
            horizon_ramp: 100_000,
            optimizer: AdamWConfig::default(),
        }
    }
}

impl TrainConfig {
    /// Episode length for an episode that starts at `step`.
    #[must_use]
    pub fn horizon_at(&self, step: u64) -> u32 {
        let progress = (step as f64 / self.horizon_ramp.max(1) as f64).min(1.0);
        let (first, last) = (f64::from(self.first_horizon), f64::from(self.last_horizon));
        (first + (last - first) * progress).round() as u32
    }

    /// Checks every field.
    ///
    /// # Errors
    /// [`ClothTrainError::ConfigInvalid`] naming the field that is out of range.
    pub fn validate(&self) -> Result<(), ClothTrainError> {
        let ranges = [
            ("steps", self.steps, 1..=100_000_000),
            ("batch", u64::from(self.batch), 1..=256),
            ("first_horizon", u64::from(self.first_horizon), 1..=100_000),
            ("last_horizon", u64::from(self.last_horizon), 1..=100_000),
        ];
        for (name, value, range) in ranges {
            if !range.contains(&value) {
                return Err(ClothTrainError::ConfigInvalid(format!(
                    "{name} must be in {}..={}, got {value}",
                    range.start(),
                    range.end()
                )));
            }
        }
        self.optimizer.validate()
    }
}

/// Numbers of one training step.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct StepReport {
    /// Steps done, this one included.
    pub step: u64,
    /// Mean incremental potential at the proposals in joules.
    pub loss: f64,
    /// Gradient norm before clipping.
    pub gradient_norm: f64,
    /// Learning rate of the step.
    pub learning_rate: f64,
    /// Samples rejected since the start of the run.
    pub rejected: u64,
}

/// A running training.
pub struct Trainer {
    config: TrainConfig,
    dataset: CheckedDataset,
    threads: usize,
    step: u64,
    rejected: u64,
    params: Vec<f64>,
    optimizer: AdamW,
    episodes: Vec<Episode>,
    grads: Vec<Vec<f64>>,
}

/// Network parameters at the start of a run: seeded weights, a direction head that proposes no motion and
/// a scale head that keeps the step scale.
#[must_use]
pub fn initial_params(seed: u64) -> Vec<f64> {
    let weights = ClothNetWeights::seeded_random(seed);
    let mut params: Vec<f64> = weights.values().iter().map(|v| f64::from(*v)).collect();
    let mut fill = |tensor: usize, value: f64| {
        let spec = &TENSORS[tensor];
        params[spec.offset..][..spec.rows * spec.cols].fill(value);
    };
    fill(T_DIRECTION_HEAD_2_WEIGHT, 0.0);
    fill(T_DIRECTION_HEAD_2_BIAS, 0.0);
    fill(T_SCALE_HEAD_2_WEIGHT, 0.0);
    fill(T_SCALE_HEAD_2_BIAS, 3.0_f64.ln());
    params
}

fn default_threads() -> usize {
    std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
}

impl Trainer {
    /// Starts a run.
    ///
    /// # Errors
    /// [`ClothTrainError::ConfigInvalid`] when a setting is out of range or no garment can be generated.
    pub fn new(config: TrainConfig, dataset: CheckedDataset) -> Result<Self, ClothTrainError> {
        config.validate()?;
        let mut episodes = Vec::new();
        for slot in 0..u64::from(config.batch) {
            episodes.push(open_episode(&config, &dataset, 0, [config.seed, slot, 0])?);
        }
        Ok(Self {
            config,
            dataset,
            threads: default_threads(),
            step: 0,
            rejected: 0,
            params: initial_params(config.seed),
            optimizer: AdamW::new(NET_PARAM_COUNT),
            grads: vec![vec![0.0; NET_PARAM_COUNT]; episodes.len()],
            episodes,
        })
    }

    /// Continues a run from a checkpoint.
    ///
    /// # Errors
    /// [`ClothTrainError::CheckpointInvalid`] when the checkpoint was made with another data set or does
    /// not fit this version of the generator.
    pub fn resume(checkpoint: Checkpoint, dataset: CheckedDataset) -> Result<Self, ClothTrainError> {
        let invalid = |why: &str| ClothTrainError::CheckpointInvalid(why.to_owned());
        checkpoint.config.validate()?;
        if checkpoint.manifest_blake3 != dataset.manifest_blake3 {
            return Err(invalid("it was made with another dataset manifest"));
        }
        let sizes = [
            checkpoint.params.len(),
            checkpoint.optimizer.mean.len(),
            checkpoint.optimizer.square.len(),
        ];
        if sizes != [NET_PARAM_COUNT; 3] || checkpoint.episodes.len() != checkpoint.config.batch as usize {
            return Err(invalid("its arrays have the wrong size"));
        }
        let mut episodes = Vec::new();
        for state in checkpoint.episodes {
            episodes.push(Episode::resume(Scene::sample(&dataset, state.key)?, state)?);
        }
        Ok(Self {
            config: checkpoint.config,
            dataset,
            threads: default_threads(),
            step: checkpoint.step,
            rejected: checkpoint.rejected,
            params: checkpoint.params,
            optimizer: checkpoint.optimizer,
            grads: vec![vec![0.0; NET_PARAM_COUNT]; episodes.len()],
            episodes,
        })
    }

    /// Limits the number of worker threads. The result of the run does not depend on it.
    pub fn set_threads(&mut self, threads: NonZeroUsize) {
        self.threads = threads.get();
    }

    /// Settings of the run.
    #[must_use]
    pub fn config(&self) -> &TrainConfig {
        &self.config
    }

    /// Steps done.
    #[must_use]
    pub fn step_count(&self) -> u64 {
        self.step
    }

    /// Whether every step of the run is done.
    #[must_use]
    pub fn finished(&self) -> bool {
        self.step >= self.config.steps
    }

    /// The network parameters.
    #[must_use]
    pub fn params(&self) -> &[f64] {
        &self.params
    }

    /// The state of the run.
    #[must_use]
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            config: self.config,
            manifest_blake3: self.dataset.manifest_blake3,
            step: self.step,
            rejected: self.rejected,
            params: self.params.clone(),
            optimizer: self.optimizer.clone(),
            episodes: self.episodes.iter().map(|e| e.state.clone()).collect(),
        }
    }

    /// Runs one optimizer step.
    ///
    /// # Errors
    /// [`ClothTrainError::Diverged`] when a slot rejects too many samples in a row.
    pub fn step(&mut self) -> Result<StepReport, ClothTrainError> {
        let _span = tracing::debug_span!("cloth_train_step").entered();
        let share = self.episodes.len().div_ceil(self.threads);
        let (config, dataset, params, step) = (&self.config, &self.dataset, &self.params[..], self.step);
        let work = |episodes: &mut [Episode], grads: &mut [Vec<f64>]| {
            let slots = episodes.iter_mut().zip(grads);
            slots
                .map(|(episode, grads)| advance(config, dataset, step, params, episode, grads))
                .collect::<Vec<_>>()
        };
        let chunks = self.episodes.chunks_mut(share).zip(self.grads.chunks_mut(share));
        let results: Vec<_> = std::thread::scope(|scope| {
            let work = &work;
            let workers: Vec<_> = chunks.map(|(e, g)| scope.spawn(move || work(e, g))).collect();
            let join = |w: std::thread::ScopedJoinHandle<'_, _>| match w.join() {
                Ok(result) => result,
                Err(panic) => std::panic::resume_unwind(panic),
            };
            workers.into_iter().flat_map(join).collect()
        });

        let batch = results.len() as f64;
        let mut loss = 0.0;
        for result in results {
            let (slot_loss, rejected) = result?;
            loss += slot_loss / batch;
            self.rejected += u64::from(rejected);
        }
        let (total, rest) = self.grads.split_at_mut(1);
        for (i, sum) in total[0].iter_mut().enumerate() {
            for slot in &*rest {
                *sum += slot[i];
            }
            *sum /= batch;
        }
        let learning_rate = self.config.optimizer.rate_at(self.step, self.config.steps);
        let gradient_norm = self.optimizer.update(
            &self.config.optimizer,
            learning_rate,
            &mut self.params,
            &self.grads[0],
            |_| true,
        );
        self.step += 1;
        Ok(StepReport {
            step: self.step,
            loss,
            gradient_norm,
            learning_rate,
            rejected: self.rejected,
        })
    }

    /// The trained model. Its provenance names the data set, the seed and the number of steps.
    ///
    /// # Errors
    /// [`ClothTrainError::ConfigInvalid`] when the run is not finished, [`ClothTrainError::Model`] when
    /// the weights file refuses the values.
    pub fn model(&self) -> Result<ClothNetWeights, ClothTrainError> {
        if !self.finished() {
            return Err(ClothTrainError::ConfigInvalid(format!(
                "the run stands at step {} of {}; a model is written after the last step",
                self.step, self.config.steps
            )));
        }
        let meta = ClothNetMeta {
            trained_with_rest_dihedrals: true,
            dataset_manifest_blake3: self.dataset.manifest_blake3,
            train_steps: self.step,
            train_seed: self.config.seed,
            license: self.dataset.license.clone(),
            notes: "generated bodies, garments and motions; no recorded or scanned data".to_owned(),
            ..ClothNetMeta::default()
        };
        let values = self.params.iter().map(|v| *v as f32).collect();
        Ok(ClothNetWeights::new(values, meta)?)
    }
}

fn open_episode(
    config: &TrainConfig,
    dataset: &CheckedDataset,
    step: u64,
    key: [u64; 3],
) -> Result<Episode, ClothTrainError> {
    Ok(Episode::start(
        Scene::sample(dataset, key)?,
        key,
        config.horizon_at(step),
    ))
}

/// Runs one iteration of a slot. A refused sample is dropped with its episode and the next episode of the
/// slot takes its place. Returns the loss and the number of rejected samples.
fn advance(
    config: &TrainConfig,
    dataset: &CheckedDataset,
    step: u64,
    params: &[f64],
    episode: &mut Episode,
    grads: &mut [f64],
) -> Result<(f64, u32), ClothTrainError> {
    for rejected in 0..MAX_REJECTED {
        grads.fill(0.0);
        let result = episode.iterate(params, Some(&mut *grads))?;
        let [seed, slot, number] = episode.state.key;
        let next = [seed, slot, number + 1];
        if let Iterated::Accepted { loss, substep_ended } = result
            && grads.iter().all(|g| g.is_finite())
        {
            if substep_ended && (episode.finished() || episode.overstretched()) {
                *episode = open_episode(config, dataset, step, next)?;
            }
            return Ok((loss, rejected));
        }
        *episode = open_episode(config, dataset, step, next)?;
    }
    Err(ClothTrainError::Diverged {
        step,
        rejected: MAX_REJECTED,
    })
}
