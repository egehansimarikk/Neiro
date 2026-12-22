//! Real-time DSP: parametric EQ and preamp, tube warmth, reverb, compressor, volume / pause
//! ramps and a soft clipper.
//!
//! Everything that needs working out is worked out off the audio thread (mixer thread) into a
//! [`DspParams`], a fixed-size `Copy` value that reaches the callback through an `rtrb` ring. The
//! callback takes the newest one; it never locks, allocates or waits. Delay lines are allocated
//! when [`Dsp`] is made, before the stream starts.

use std::sync::atomic::{AtomicU32, Ordering};

use biquad::{Biquad as _, DirectForm2Transposed};
use rtrb::Consumer;

use super::{
    eq::{Biquad, EqSettings, MAX_BANDS},
    fx::{
        compressor::Compressor,
        reverb::{Reverb, Tuning},
        tube::Tube,
    },
};

/// Pause / resume / volume ramp time constant.
const RAMP_SECS: f32 = 0.006;
/// Soft clipping starts here (−1 dBFS).
const CLIP_KNEE: f32 = 0.891;
/// How long the reverb takes to move to new settings.
const REVERB_CHANGE_SECS: f64 = 0.05;

/// One complete, ready-made set of settings for the callback.
#[derive(Debug, Clone, Copy)]
pub struct DspParams {
    enabled: bool,
    /// Linear preamp gain.
    preamp: f64,
    /// How many of `bands` are in use.
    count: usize,
    bands: [Biquad; MAX_BANDS],
    tube: Option<Tube>,
    reverb: Option<Tuning>,
    compressor: Option<Compressor>,
}

impl DspParams {
    pub fn new(eq: &EqSettings, sample_rate: u32) -> Self {
        let rate = f64::from(sample_rate.max(1));
        let count = eq.bands.len().min(MAX_BANDS);
        let mut bands = [Biquad::UNITY; MAX_BANDS];
        for (slot, filter) in bands.iter_mut().zip(&eq.bands) {
            *slot = filter.coefficients(rate);
        }
        let fx = &eq.effects;
        let on = |enabled: bool| enabled && eq.enabled;
        Self {
            enabled: eq.enabled,
            preamp: 10f64.powf(f64::from(eq.preamp_db) / 20.0),
            count,
            bands,
            tube: on(fx.tube.enabled).then(|| Tube::new(&fx.tube, rate)),
            reverb: on(fx.reverb.enabled).then(|| Tuning::new(&fx.reverb, rate)),
            compressor: on(fx.compressor.enabled).then(|| Compressor::new(&fx.compressor, rate)),
        }
    }

    fn flat() -> Self {
        Self {
            enabled: false,
            preamp: 1.0,
            count: 0,
            bands: [Biquad::UNITY; MAX_BANDS],
            tube: None,
            reverb: None,
            compressor: None,
        }
    }
}

/// `f32` in an atomic, for volume.
pub struct AtomicF32(AtomicU32);

impl AtomicF32 {
    pub fn new(v: f32) -> Self {
        Self(AtomicU32::new(v.to_bits()))
    }
    pub fn load(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
    pub fn store(&self, v: f32) {
        self.0.store(v.to_bits(), Ordering::Relaxed);
    }
}

fn df2t(b: Biquad) -> DirectForm2Transposed<f64> {
    DirectForm2Transposed::<f64>::new(b.into())
}

type Filters = [[DirectForm2Transposed<f64>; MAX_BANDS]; 2];

fn equalize(mut x: [f64; 2], set: &mut DspParams, filters: &mut Filters, gain: f64) -> [f64; 2] {
    if set.enabled {
        for (sample, chain) in x.iter_mut().zip(filters) {
            *sample *= gain;
            for f in &mut chain[..set.count] {
                *sample = f.run(*sample);
            }
        }
        if let Some(tube) = &mut set.tube {
            x = tube.process(x);
        }
    }
    x
}

/// Per-stream DSP state, owned by the callback.
pub struct Dsp {
    set: DspParams,
    filters: Filters,
    preamp: f64,
    previous: DspParams,
    previous_filters: Filters,
    previous_gain: f64,
    blend: f64,
    blend_step: f64,
    reverb: Reverb,
    /// Progress of the reverb's move to new settings, 0 to 1.
    reverb_weight: f64,
    reverb_step: f64,
    gain: f32,
    ramp: f32,
    /// The last frame in mono, after the effects and before the volume, for the visualizer.
    tapped: f32,
}

impl Dsp {
    pub fn new(sample_rate: u32) -> Self {
        let rate = sample_rate.max(1);
        Self {
            set: DspParams::flat(),
            previous: DspParams::flat(),
            previous_filters: [[df2t(Biquad::UNITY); MAX_BANDS]; 2],
            preamp: 1.0,
            previous_gain: 1.0,
            blend: 1.0,
            blend_step: 1.0 / (f64::from(RAMP_SECS) * f64::from(rate)),
            filters: [[df2t(Biquad::UNITY); MAX_BANDS]; 2],
            reverb: Reverb::new(f64::from(rate)),
            reverb_weight: 1.0,
            reverb_step: 1.0 / (REVERB_CHANGE_SECS * f64::from(rate)),
            gain: 0.0,
            ramp: 1.0 - (-1.0 / (RAMP_SECS * rate as f32)).exp(),
            tapped: 0.0,
        }
    }

    /// Pick up the newest settings, if any arrived. Called once per callback.
    pub fn refresh(&mut self, updates: &mut Consumer<DspParams>) {
        // Leave rapid edits in the ring until both filter banks are available again.
        if self.blend < 1.0 {
            return;
        }
        let mut newest = None;
        while let Ok(set) = updates.pop() {
            newest = Some(set);
        }
        if let Some(set) = newest {
            self.apply(set);
        }
    }

    pub fn apply(&mut self, mut set: DspParams) {
        if self.set.enabled != set.enabled
            || (set.enabled && (self.set.count != set.count || self.set.bands != set.bands))
        {
            self.previous = self.set;
            self.previous_filters = self.filters;
            self.previous_gain = self.preamp;
            self.blend = 0.0;
            // Keep history only for unchanged bands. Old coefficients run separately.
            for chain in &mut self.filters {
                for (i, filter) in chain.iter_mut().enumerate().take(set.count) {
                    if !self.set.enabled || i >= self.set.count || self.set.bands[i] != set.bands[i]
                    {
                        *filter = df2t(set.bands[i]);
                    }
                }
            }
        }
        if let (Some(new), Some(old)) = (&mut set.tube, &self.set.tube) {
            new.continue_from(old);
        }
        if let (Some(new), Some(old)) = (&mut set.compressor, &self.set.compressor) {
            new.continue_from(old);
        }
        if set.reverb != self.set.reverb {
            // A change that was under way is completed first.
            self.reverb.finish_change();
            self.reverb.change(set.reverb.as_ref());
            self.reverb_weight = 0.0;
        }
        self.set = set;
    }

    /// Forget the previous audio while keeping the current settings and delay storage.
    pub fn reset_state(&mut self) {
        self.blend = 1.0;
        for filter in self.filters.iter_mut().flatten() {
            filter.reset_state();
        }
        self.reverb.reset_state();
        if let Some(tube) = &mut self.set.tube {
            tube.reset_state();
        }
        if let Some(compressor) = &mut self.set.compressor {
            compressor.reset_state();
        }
        self.gain = 0.0;
        self.tapped = 0.0;
    }

    /// Clear state that has decayed to nearly nothing, which processors handle very slowly.
    /// Called after each block.
    pub fn settle(&mut self) {
        if let Some(tube) = &mut self.set.tube {
            tube.flush_denormals();
        }
        if let Some(compressor) = &mut self.set.compressor {
            compressor.flush_denormals();
        }
    }

    /// Current smoothed gain (0 after a pause ramp has finished).
    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Jump the gain (e.g. to 0 after discarding audio, so playback fades back in).
    pub fn set_gain(&mut self, gain: f32) {
        self.gain = gain;
    }

    pub fn tapped(&self) -> f32 {
        self.tapped
    }

    /// Process one stereo frame towards `target_gain`.
    #[inline]
    pub fn frame(&mut self, l: f32, r: f32, target_gain: f32) -> (f32, f32) {
        self.gain += (target_gain - self.gain) * self.ramp;
        let input = [f64::from(l), f64::from(r)];
        self.preamp += (self.set.preamp - self.preamp) * f64::from(self.ramp);
        let mut x = equalize(input, &mut self.set, &mut self.filters, self.preamp);
        if self.blend < 1.0 {
            let old = equalize(
                input,
                &mut self.previous,
                &mut self.previous_filters,
                self.previous_gain,
            );
            for i in 0..2 {
                x[i] = old[i] + self.blend * (x[i] - old[i]);
            }
        }
        // Runs while bypassed too, so that a tail fades out instead of stopping.
        x = self.reverb.process(x, self.reverb_weight);
        if self.reverb_weight < 1.0 {
            self.reverb_weight += self.reverb_step;
            if self.reverb_weight >= 1.0 {
                self.reverb_weight = 1.0;
                self.reverb.finish_change();
            }
        }
        let dry = x;
        if let Some(compressor) = &mut self.set.compressor {
            x = compressor.process(x);
        }
        if self.blend < 1.0 {
            if self.previous.enabled != self.set.enabled {
                let old = self
                    .previous
                    .compressor
                    .as_mut()
                    .map_or(dry, |c| c.process(dry));
                for i in 0..2 {
                    x[i] = old[i] + self.blend * (x[i] - old[i]);
                }
            }
            self.blend = (self.blend + self.blend_step).min(1.0);
        }
        let [l, r] = x;
        self.tapped = (l + r) as f32 * 0.5;
        (
            soft_clip(l as f32 * self.gain),
            soft_clip(r as f32 * self.gain),
        )
    }
}

/// Transparent below the knee, then a tanh curve that approaches ±1 without hard clipping.
#[inline]
pub fn soft_clip(x: f32) -> f32 {
    let a = x.abs();
    if a <= CLIP_KNEE {
        x
    } else {
        let over = (a - CLIP_KNEE) / (1.0 - CLIP_KNEE);
        (CLIP_KNEE + (1.0 - CLIP_KNEE) * over.tanh()).copysign(x)
    }
}

/// Perceptual volume curve for the 0..1 slider.
pub fn volume_curve(v: f32) -> f32 {
    let v = if v.is_finite() {
        v.clamp(0.0, 1.0)
    } else {
        0.0
    };
    v * v * v
}

#[cfg(test)]
mod tests {
    use rtrb::RingBuffer;

    use super::*;
    use crate::audio::eq::Preset;

    fn run(dsp: &mut Dsp, frames: usize, input: f32) -> (f32, f32) {
        (0..frames).fold((0.0, 0.0), |_, _| dsp.frame(input, input, 1.0))
    }

    #[test]
    fn takes_the_newest_parameters_from_the_ring() {
        let (mut tx, mut rx) = RingBuffer::new(4);
        let mut eq = EqSettings::default();
        eq.apply_preset(Preset::BassBoost);
        tx.push(DspParams::new(&EqSettings::default(), 48_000))
            .unwrap();
        tx.push(DspParams::new(&eq, 48_000)).unwrap();
        let mut dsp = Dsp::new(48_000);
        dsp.refresh(&mut rx);
        assert_eq!(rx.slots(), 0);
        assert_eq!(dsp.set.preamp, 10f64.powf(-0.3));
        assert_eq!(dsp.set.count, 10);
    }

    #[test]
    fn dsp_ramps_and_applies_preamp() {
        let mut eq = EqSettings::default();
        eq.set_preamp(-6.0);
        let mut dsp = Dsp::new(48_000);
        dsp.apply(DspParams::new(&eq, 48_000));
        let last = run(&mut dsp, 48_000, 0.5);
        // −6 dB ≈ ×0.501.
        assert!((last.0 - 0.2506).abs() < 0.002, "{last:?}");
        let mut last = last;
        for _ in 0..4_800 {
            last = dsp.frame(0.5, 0.5, 0.0);
        }
        assert!(last.0.abs() < 1e-4);
    }

    #[test]
    fn live_preamp_filter_and_bypass_changes_are_smooth() {
        let mut dsp = Dsp::new(48000);
        let mut set = DspParams::flat();
        set.count = 1;
        set.enabled = true;
        dsp.apply(set);
        run(&mut dsp, 4800, 0.4);
        set.preamp = 0.5;
        dsp.apply(set);
        assert!((dsp.frame(0.4, 0.4, 1.0).0 - 0.4).abs() < 0.001);
        run(&mut dsp, 4800, 0.4);
        set.bands[0].b0 = 0.25;
        dsp.apply(set);
        assert!((dsp.frame(0.4, 0.4, 1.0).0 - 0.2).abs() < 0.001);
        assert!((run(&mut dsp, 480, 0.4).0 - 0.05).abs() < 0.001);
        set.enabled = false;
        dsp.apply(set);
        assert!((dsp.frame(0.4, 0.4, 1.0).0 - 0.05).abs() < 0.001);
        assert!((run(&mut dsp, 480, 0.4).0 - 0.4).abs() < 0.001);
    }

    #[test]
    fn reset_forgets_audio_and_preserves_settings() {
        let mut eq = EqSettings::default();
        eq.apply_preset(Preset::BassBoost);
        eq.effects.tube.enabled = true;
        eq.effects.compressor.enabled = true;
        eq.effects.reverb.enabled = true;
        let mut dsp = Dsp::new(48_000);
        let mut clean = Dsp::new(48_000);
        for (chain, input) in [(&mut dsp, 0.8), (&mut clean, 0.0)] {
            chain.apply(DspParams::new(&eq, 48_000));
            run(chain, 12000, input);
        }
        dsp.reset_state();
        clean.set_gain(0.0);
        for _ in 0..12000 {
            assert_eq!(dsp.frame(0.1, 0.0, 1.0), clean.frame(0.1, 0.0, 1.0));
        }
    }

    #[test]
    fn the_effects_change_the_sound_and_bypass_removes_them() {
        let mut eq = EqSettings::default();
        eq.effects.compressor.enabled = true;
        eq.effects.compressor.threshold_db = -30.0;
        eq.effects.compressor.ratio = 8.0;
        eq.effects.compressor.makeup_db = 0.0;
        let mut dsp = Dsp::new(48_000);
        dsp.apply(DspParams::new(&eq, 48_000));
        assert!(run(&mut dsp, 48_000, 0.5).0 < 0.1);

        eq.enabled = false;
        dsp.apply(DspParams::new(&eq, 48_000));
        assert!((run(&mut dsp, 48_000, 0.5).0 - 0.5).abs() < 1e-4);

        eq.enabled = true;
        eq.effects.compressor.enabled = false;
        eq.effects.reverb.enabled = true;
        eq.effects.reverb.mix = 0.5;
        dsp.apply(DspParams::new(&eq, 48_000));
        run(&mut dsp, 24_000, 0.5);
        // The room rings on after the sound stops.
        let tail = (0..4_800)
            .map(|_| dsp.frame(0.0, 0.0, 1.0).0.abs())
            .fold(0.0, f32::max);
        assert!(tail > 0.01, "{tail}");

        eq.effects.reverb.enabled = false;
        eq.effects.tube.enabled = true;
        eq.effects.tube.drive = 1.0;
        dsp.apply(DspParams::new(&eq, 48_000));
        run(&mut dsp, 24_000, 0.0);
        let driven: Vec<f32> = (0..480)
            .map(|i| {
                let x = (i as f32 * std::f32::consts::TAU / 48.0).sin() * 0.8;
                (dsp.frame(x, x, 1.0).0 - x).abs()
            })
            .collect();
        assert!(driven.iter().any(|d| *d > 0.05));
    }

    #[test]
    fn soft_clip_is_transparent_then_bounded() {
        assert_eq!(soft_clip(0.5), 0.5);
        assert_eq!(soft_clip(-0.8), -0.8);
        assert!(soft_clip(3.0) <= 1.0 && soft_clip(3.0) > 0.99);
        assert!(soft_clip(-30.0) >= -1.0);
        assert!(soft_clip(1.0) < 1.0);
        assert!(soft_clip(0.95) > soft_clip(0.9));
    }

    #[test]
    fn volume_curve_is_monotonic_and_bounded() {
        assert_eq!(volume_curve(0.0), 0.0);
        assert_eq!(volume_curve(1.0), 1.0);
        assert!(volume_curve(0.5) < 0.5);
        assert_eq!(volume_curve(f32::NAN), 0.0);
    }
}
