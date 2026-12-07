//! Real-time DSP: 10-band biquad EQ, preamp, volume / pause ramps and a soft clipper.
//!
//! Coefficients are computed off the audio thread (mixer thread) and published through
//! [`DspParams`], a sequence-lock over plain atomics: the single writer bumps the sequence to an
//! odd value, stores, then bumps it to even. The callback copies the set and keeps it only if the
//! sequence was even and unchanged; otherwise it keeps the previous set and tries again on the
//! next callback. No locks, no allocation, never waits.

use std::sync::atomic::{AtomicU32, AtomicU64, Ordering, fence};

use biquad::{Biquad as _, Coefficients, DirectForm2Transposed};

use super::eq::{BAND_COUNT, Biquad, EqSettings};

const COEFFS: usize = 5;
/// Pause / resume / volume ramp time constant.
const RAMP_SECS: f32 = 0.006;
/// Soft clipping starts here (−1 dBFS).
const CLIP_KNEE: f32 = 0.891;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CoeffSet {
    pub enabled: bool,
    /// Linear preamp gain.
    pub preamp: f64,
    pub bands: [Biquad; BAND_COUNT],
}

impl CoeffSet {
    pub fn from_settings(eq: &EqSettings, sample_rate: u32) -> Self {
        let rate = f64::from(sample_rate.max(1));
        let filters = eq.filters();
        Self {
            enabled: eq.enabled,
            preamp: 10f64.powf(f64::from(eq.preamp_db) / 20.0),
            bands: std::array::from_fn(|i| filters[i].coefficients(rate)),
        }
    }

    fn flat() -> Self {
        let unity = Biquad {
            b0: 1.0,
            b1: 0.0,
            b2: 0.0,
            a1: 0.0,
            a2: 0.0,
        };
        Self {
            enabled: false,
            preamp: 1.0,
            bands: [unity; BAND_COUNT],
        }
    }
}

/// Shared between the mixer thread (writer) and the callback (reader).
pub struct DspParams {
    seq: AtomicU64,
    enabled: AtomicU64,
    preamp: AtomicU64,
    bands: [[AtomicU64; COEFFS]; BAND_COUNT],
}

impl DspParams {
    pub fn new() -> Self {
        let p = Self {
            seq: AtomicU64::new(0),
            enabled: AtomicU64::new(0),
            preamp: AtomicU64::new(1f64.to_bits()),
            bands: std::array::from_fn(|_| std::array::from_fn(|_| AtomicU64::new(0))),
        };
        p.publish(&CoeffSet::flat());
        p
    }

    /// Single writer only (the mixer thread).
    pub fn publish(&self, set: &CoeffSet) {
        let seq = self.seq.load(Ordering::Relaxed);
        self.seq.store(seq.wrapping_add(1), Ordering::Relaxed);
        fence(Ordering::Release);
        self.enabled
            .store(u64::from(set.enabled), Ordering::Relaxed);
        self.preamp.store(set.preamp.to_bits(), Ordering::Relaxed);
        for (slot, b) in self.bands.iter().zip(&set.bands) {
            for (atom, v) in slot.iter().zip([b.b0, b.b1, b.b2, b.a1, b.a2]) {
                atom.store(v.to_bits(), Ordering::Relaxed);
            }
        }
        self.seq.store(seq.wrapping_add(2), Ordering::Release);
    }

    /// Copy the current set if it changed since `last_seq`. Wait-free; `None` when unchanged or
    /// when a write is in progress (try again next time).
    pub fn read_if_changed(&self, last_seq: u64) -> Option<(u64, CoeffSet)> {
        let s1 = self.seq.load(Ordering::Acquire);
        if s1 == last_seq || s1 % 2 == 1 {
            return None;
        }
        let load = |a: &AtomicU64| f64::from_bits(a.load(Ordering::Relaxed));
        let set = CoeffSet {
            enabled: self.enabled.load(Ordering::Relaxed) != 0,
            preamp: load(&self.preamp),
            bands: std::array::from_fn(|i| {
                let c = &self.bands[i];
                Biquad {
                    b0: load(&c[0]),
                    b1: load(&c[1]),
                    b2: load(&c[2]),
                    a1: load(&c[3]),
                    a2: load(&c[4]),
                }
            }),
        };
        fence(Ordering::Acquire);
        let s2 = self.seq.load(Ordering::Relaxed);
        (s1 == s2).then_some((s1, set))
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

fn df2t(b: &Biquad) -> DirectForm2Transposed<f64> {
    DirectForm2Transposed::<f64>::new(Coefficients {
        a1: b.a1,
        a2: b.a2,
        b0: b.b0,
        b1: b.b1,
        b2: b.b2,
    })
}

/// Per-stream DSP state, owned by the callback. Everything is fixed-size.
pub struct Dsp {
    seq: u64,
    set: CoeffSet,
    filters: [[DirectForm2Transposed<f64>; BAND_COUNT]; 2],
    gain: f32,
    ramp: f32,
    /// The last frame in mono, after the EQ and before the volume, for the visualizer.
    tapped: f32,
}

impl Dsp {
    pub fn new(sample_rate: u32) -> Self {
        let set = CoeffSet::flat();
        Self {
            seq: u64::MAX,
            filters: std::array::from_fn(|_| std::array::from_fn(|i| df2t(&set.bands[i]))),
            set,
            gain: 0.0,
            ramp: 1.0 - (-1.0 / (RAMP_SECS * sample_rate.max(1) as f32)).exp(),
            tapped: 0.0,
        }
    }

    /// Pick up new coefficients, if any. Called once per callback.
    pub fn refresh(&mut self, params: &DspParams) {
        let Some((seq, set)) = params.read_if_changed(self.seq) else {
            return;
        };
        self.seq = seq;
        if set.enabled && !self.set.enabled {
            // Re-enabling: start from clean filter state rather than stale history.
            for chain in &mut self.filters {
                for (f, b) in chain.iter_mut().zip(&set.bands) {
                    *f = df2t(b);
                }
            }
        } else {
            for chain in &mut self.filters {
                for (f, b) in chain.iter_mut().zip(&set.bands) {
                    f.update_coefficients(Coefficients {
                        a1: b.a1,
                        a2: b.a2,
                        b0: b.b0,
                        b1: b.b1,
                        b2: b.b2,
                    });
                }
            }
        }
        self.set = set;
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
        let (mut l, mut r) = (f64::from(l), f64::from(r));
        if self.set.enabled {
            l *= self.set.preamp;
            r *= self.set.preamp;
            for f in &mut self.filters[0] {
                l = f.run(l);
            }
            for f in &mut self.filters[1] {
                r = f.run(r);
            }
        }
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
    use super::*;
    use crate::audio::eq::Preset;

    #[test]
    fn publishes_and_reads_coefficients() {
        let params = DspParams::new();
        let (seq, flat) = params.read_if_changed(u64::MAX).unwrap();
        assert!(!flat.enabled);
        assert!(params.read_if_changed(seq).is_none());

        let mut eq = EqSettings::default();
        eq.apply_preset(Preset::BassBoost);
        let set = CoeffSet::from_settings(&eq, 48_000);
        params.publish(&set);
        let (seq2, read) = params.read_if_changed(seq).unwrap();
        assert_ne!(seq, seq2);
        assert_eq!(read, set);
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
    fn dsp_ramps_and_applies_preamp() {
        let params = DspParams::new();
        let mut eq = EqSettings {
            preamp_db: -6.0,
            ..EqSettings::default()
        };
        eq.enabled = true;
        params.publish(&CoeffSet::from_settings(&eq, 48_000));
        let mut dsp = Dsp::new(48_000);
        dsp.refresh(&params);
        let mut last = (0.0, 0.0);
        for _ in 0..48_000 {
            last = dsp.frame(0.5, 0.5, 1.0);
        }
        // −6 dB ≈ ×0.501.
        assert!((last.0 - 0.2506).abs() < 0.002, "{last:?}");
        for _ in 0..4_800 {
            last = dsp.frame(0.5, 0.5, 0.0);
        }
        assert!(last.0.abs() < 1e-4);
    }

    #[test]
    fn volume_curve_is_monotonic_and_bounded() {
        assert_eq!(volume_curve(0.0), 0.0);
        assert_eq!(volume_curve(1.0), 1.0);
        assert!(volume_curve(0.5) < 0.5);
        assert_eq!(volume_curve(f32::NAN), 0.0);
    }
}
