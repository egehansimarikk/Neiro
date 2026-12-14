//! The effects after the equalizer: tube warmth, reverb and compressor. All are off by default,
//! and none allocates once it has been made.

pub mod compressor;
pub mod reverb;
pub mod tube;

use serde::{Deserialize, Serialize};

/// The settings of the three effects, with the field names Kōon DSP's presets use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub compressor: compressor::Settings,
    pub tube: tube::Settings,
    pub reverb: reverb::Settings,
}

impl Effects {
    /// Bring values read from disk back into range; not-a-number becomes the default.
    pub fn sanitize(&mut self) {
        let fix = |value: &mut f64, (low, high): (f64, f64), fallback: f64| {
            *value = if value.is_finite() {
                value.clamp(low, high)
            } else {
                fallback
            };
        };
        let d = Self::default();
        let c = &mut self.compressor;
        fix(
            &mut c.threshold_db,
            compressor::THRESHOLD_RANGE,
            d.compressor.threshold_db,
        );
        fix(&mut c.ratio, compressor::RATIO_RANGE, d.compressor.ratio);
        fix(
            &mut c.attack_ms,
            compressor::ATTACK_RANGE,
            d.compressor.attack_ms,
        );
        fix(
            &mut c.release_ms,
            compressor::RELEASE_RANGE,
            d.compressor.release_ms,
        );
        fix(&mut c.knee_db, compressor::KNEE_RANGE, d.compressor.knee_db);
        fix(
            &mut c.makeup_db,
            compressor::MAKEUP_RANGE,
            d.compressor.makeup_db,
        );
        let t = &mut self.tube;
        fix(&mut t.drive, (0.0, 1.0), d.tube.drive);
        fix(&mut t.warmth, (0.0, 1.0), d.tube.warmth);
        fix(&mut t.trim_db, tube::TRIM_RANGE, d.tube.trim_db);
        let r = &mut self.reverb;
        fix(&mut r.size, (0.0, 1.0), d.reverb.size);
        fix(
            &mut r.pre_delay_ms,
            reverb::PRE_DELAY_RANGE,
            d.reverb.pre_delay_ms,
        );
        fix(&mut r.damping, (0.0, 1.0), d.reverb.damping);
        fix(&mut r.spread, (0.0, 1.0), d.reverb.spread);
        fix(&mut r.low_cut, reverb::LOW_CUT_RANGE, d.reverb.low_cut);
        fix(&mut r.high_cut, reverb::HIGH_CUT_RANGE, d.reverb.high_cut);
        fix(&mut r.mix, (0.0, 1.0), d.reverb.mix);
    }
}

fn db_to_gain(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}
