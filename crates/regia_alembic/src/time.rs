// SPDX-License-Identifier: MPL-2.0
//! When the samples of an object happen.

use crate::error::{Error, Result};

/// The period the format stores for a sampling whose times follow no cycle.
const ACYCLIC_PERIOD: f64 = f64::MAX / 32.0;

/// When the samples of an object happen, in seconds.
///
/// Objects refer to a sampling by [`TimeSamplingId`]. Sample `i` of a sampling with `n` stored times is at
/// `times[i % n] + (i / n) * period`; an acyclic sampling stores the time of every sample.
#[derive(Debug, Clone, PartialEq)]
pub struct TimeSampling {
    /// `None` for an acyclic sampling.
    period: Option<f64>,
    times: Vec<f64>,
}

/// Names a [`TimeSampling`] of one archive. The default is [`TimeSamplingId::STATIC`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct TimeSamplingId(pub(crate) u32);

impl TimeSamplingId {
    /// The sampling every archive has: one sample per second from time 0. Meant for objects with one sample.
    pub const STATIC: TimeSamplingId = TimeSamplingId(0);
}

impl Default for TimeSampling {
    fn default() -> Self {
        TimeSampling {
            period: Some(1.0),
            times: vec![0.0],
        }
    }
}

impl TimeSampling {
    /// One sample every `seconds_per_sample`, the first at `start`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidTimeSampling`] if the step is not positive and finite, or `start` is not finite.
    pub fn uniform(seconds_per_sample: f64, start: f64) -> Result<Self> {
        Self::cyclic(seconds_per_sample, vec![start])
    }

    /// `times.len()` samples that repeat every `period` seconds, for example shutter open and close per frame.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidTimeSampling`] if the period is not positive and finite, or the times are empty, not finite,
    /// not ascending or span more than one period.
    pub fn cyclic(period: f64, times: Vec<f64>) -> Result<Self> {
        if !(period > 0.0 && period < ACYCLIC_PERIOD) {
            return Err(Error::InvalidTimeSampling(
                "the period must be positive and finite",
            ));
        }
        check_times(&times)?;
        if times[times.len() - 1] - times[0] > period {
            return Err(Error::InvalidTimeSampling("the times span more than one period"));
        }
        Ok(TimeSampling {
            period: Some(period),
            times,
        })
    }

    /// The time of every sample. An object that uses the sampling can have at most `times.len()` samples.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidTimeSampling`] if the times are empty, not finite or not ascending.
    pub fn acyclic(times: Vec<f64>) -> Result<Self> {
        check_times(&times)?;
        Ok(TimeSampling { period: None, times })
    }

    /// The seconds between repetitions of the stored times; `None` if every sample has its own stored time.
    pub fn period(&self) -> Option<f64> {
        self.period
    }

    /// The stored times: one cycle, or every sample of an acyclic sampling.
    pub fn stored_times(&self) -> &[f64] {
        &self.times
    }

    /// The time of a sample; `None` past the end of an acyclic sampling.
    pub fn time(&self, sample: u32) -> Option<f64> {
        let sample = sample as usize;
        match self.period {
            None => self.times.get(sample).copied(),
            Some(period) => {
                let cycle = sample / self.times.len();
                Some(self.times[sample % self.times.len()] + cycle as f64 * period)
            }
        }
    }

    pub(crate) fn encode(&self, max_samples: u32, into: &mut Vec<u8>) -> Result<()> {
        let count = u32::try_from(self.times.len()).map_err(|_| Error::TooLarge {
            what: "the number of stored times",
        })?;
        into.extend_from_slice(&max_samples.to_le_bytes());
        into.extend_from_slice(&self.period.unwrap_or(ACYCLIC_PERIOD).to_le_bytes());
        into.extend_from_slice(&count.to_le_bytes());
        for time in &self.times {
            into.extend_from_slice(&time.to_le_bytes());
        }
        Ok(())
    }

    /// Builds a sampling from the period and times of a file.
    pub(crate) fn from_file(period: f64, times: Vec<f64>) -> Result<Self> {
        if period == ACYCLIC_PERIOD {
            Self::acyclic(times)
        } else {
            Self::cyclic(period, times)
        }
    }
}

fn check_times(times: &[f64]) -> Result<()> {
    if times.is_empty() {
        return Err(Error::InvalidTimeSampling("at least one time is needed"));
    }
    if !times.iter().all(|time| time.is_finite()) {
        return Err(Error::InvalidTimeSampling("a time is not finite"));
    }
    if !times.is_sorted() {
        return Err(Error::InvalidTimeSampling("the times are not ascending"));
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn times_follow_the_cycle() {
        let film = TimeSampling::uniform(0.25, 10.0).unwrap();
        assert_eq!(film.time(0), Some(10.0));
        assert_eq!(film.time(6), Some(11.5));
        let shutter = TimeSampling::cyclic(1.0, vec![0.0, 0.5]).unwrap();
        assert_eq!(shutter.time(5), Some(2.5));
        let own = TimeSampling::acyclic(vec![0.0, 0.1, 4.0]).unwrap();
        assert_eq!(own.time(2), Some(4.0));
        assert_eq!(own.time(3), None);
    }

    #[test]
    fn unusable_times_are_errors() {
        assert!(TimeSampling::uniform(0.0, 0.0).is_err());
        assert!(TimeSampling::uniform(f64::NAN, 0.0).is_err());
        assert!(TimeSampling::uniform(f64::INFINITY, 0.0).is_err());
        assert!(TimeSampling::uniform(1.0, f64::NAN).is_err());
        assert!(TimeSampling::cyclic(1.0, vec![0.0, 2.0]).is_err());
        assert!(TimeSampling::acyclic(vec![]).is_err());
        assert!(TimeSampling::acyclic(vec![1.0, 0.0]).is_err());
    }
}
