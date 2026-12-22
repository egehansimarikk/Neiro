// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Kōon DSP (`koondsp-core`), by the same author, so that a shared preset sounds the
// same in both.
//! Dynamic range compressor.
//!
//! The level of the input decides on the gain (feed-forward), and the louder channel decides for
//! both (stereo-linked), so that the image does not move. All of it happens in dB: the reduction
//! that the level calls for approaches the actual one with the attack time when it grows, and with
//! the release time when it shrinks.

use serde::{Deserialize, Serialize};

use super::db_to_gain;

pub const THRESHOLD_RANGE: (f64, f64) = (-60.0, 0.0);
pub const RATIO_RANGE: (f64, f64) = (1.0, 20.0);
pub const ATTACK_RANGE: (f64, f64) = (0.1, 200.0);
pub const RELEASE_RANGE: (f64, f64) = (5.0, 2000.0);
pub const KNEE_RANGE: (f64, f64) = (0.0, 24.0);
pub const MAKEUP_RANGE: (f64, f64) = (0.0, 24.0);

/// Time over which the mean of the power is formed.
const RMS_SECONDS: f64 = 0.01;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Detector {
    /// Mean power, which is close to the perceived loudness.
    #[default]
    Rms,
    /// Every single sample.
    Peak,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    pub detector: Detector,
    /// Level above which the sound is compressed, in dBFS.
    pub threshold_db: f64,
    /// By how many dB the input must rise for the output to rise by one.
    pub ratio: f64,
    pub attack_ms: f64,
    pub release_ms: f64,
    /// Width of the transition around the threshold, in dB.
    pub knee_db: f64,
    /// Gain for everything, in dB.
    pub makeup_db: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            detector: Detector::Rms,
            threshold_db: -24.0,
            ratio: 3.0,
            attack_ms: 10.0,
            release_ms: 150.0,
            knee_db: 6.0,
            makeup_db: 3.0,
        }
    }
}

/// Running compressor for one stereo stream.
#[derive(Debug, Clone, Copy)]
pub struct Compressor {
    detector: Detector,
    threshold: f64,
    /// Reduction for every dB above the threshold.
    slope: f64,
    knee: f64,
    makeup: f64,
    attack: f64,
    release: f64,
    rms: f64,

    power: f64,
    /// In dB, positive.
    reduction: f64,
}

impl Compressor {
    #[must_use]
    pub fn new(settings: &Settings, sample_rate: f64) -> Self {
        let within = |x: f64, (low, high): (f64, f64)| x.clamp(low, high);
        let speed = |seconds: f64| 1.0 - (-1.0 / (sample_rate * seconds)).exp();
        Self {
            detector: settings.detector,
            threshold: within(settings.threshold_db, THRESHOLD_RANGE),
            slope: 1.0 - 1.0 / within(settings.ratio, RATIO_RANGE),
            knee: within(settings.knee_db, KNEE_RANGE),
            makeup: within(settings.makeup_db, MAKEUP_RANGE),
            attack: speed(within(settings.attack_ms, ATTACK_RANGE) / 1000.0),
            release: speed(within(settings.release_ms, RELEASE_RANGE) / 1000.0),
            rms: speed(RMS_SECONDS),
            power: 0.0,
            reduction: 0.0,
        }
    }

    pub fn reset_state(&mut self) {
        self.power = 0.0;
        self.reduction = 0.0;
    }

    /// Takes over the level and the reduction, so that the output continues where the other one
    /// was.
    pub const fn continue_from(&mut self, other: &Self) {
        self.power = other.power;
        self.reduction = other.reduction;
    }

    #[inline]
    pub fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let power = (frame[0] * frame[0]).max(frame[1] * frame[1]);
        self.power = match self.detector {
            Detector::Rms => self.power + (power - self.power) * self.rms,
            Detector::Peak => power,
        };
        let wanted = self.wanted_reduction(10.0 * (self.power + 1e-20).log10());
        let speed = if wanted > self.reduction {
            self.attack
        } else {
            self.release
        };
        self.reduction += (wanted - self.reduction) * speed;
        let gain = db_to_gain(self.makeup - self.reduction);
        frame.map(|x| x * gain)
    }

    /// Reduction in dB that a steady level leads to.
    fn wanted_reduction(&self, level: f64) -> f64 {
        let over = level - self.threshold;
        if 2.0 * over <= -self.knee {
            0.0
        } else if 2.0 * over < self.knee {
            let into = over + self.knee / 2.0;
            self.slope * into * into / (2.0 * self.knee)
        } else {
            self.slope * over
        }
    }

    pub fn flush_denormals(&mut self) {
        for x in [&mut self.power, &mut self.reduction] {
            if x.abs() < 1e-30 {
                *x = 0.0;
            }
        }
    }
}
