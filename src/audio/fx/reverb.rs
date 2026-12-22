// SPDX-License-Identifier: GPL-3.0-or-later
// Ported from Kōon DSP (`koondsp-core`), by the same author, so that a shared preset sounds the
// same in both.
//! Algorithmic stereo reverb.
//!
//! The sound passes a pre-delay and a few all-pass filters that smear every transient into a
//! dense group of echoes. It then circulates in sixteen delay lines of different length. After
//! each round, a Hadamard matrix spreads every line over all others. The matrix changes no
//! energy, so the gain of the lines alone decides how long the sound takes to decay, exactly and
//! at any sample rate. A low-pass filter in each line lets treble decay faster, like the air and
//! the walls of a room.
//!
//! The delay lines are too large to run twice during a change of the settings. Instead there is
//! one set of them, which moves from the old settings to the new ones. Where the length of a line
//! changes, it is read at both positions meanwhile.

use std::f64::consts::PI;

use serde::{Deserialize, Serialize};

use biquad::{Biquad as _, DirectForm2Transposed};

use crate::audio::eq::{BandFilter, Biquad, FilterKind, SHELF_Q as BUTTERWORTH_Q};

pub const PRE_DELAY_RANGE: (f64, f64) = (0.0, 200.0);
pub const LOW_CUT_RANGE: (f64, f64) = (20.0, 1000.0);
pub const HIGH_CUT_RANGE: (f64, f64) = (1000.0, 20_000.0);

/// Seconds until the sound has decayed by 60 dB, in the smallest and in the largest room.
const DECAY_RANGE: (f64, f64) = (0.25, 8.0);
/// Length of the delay lines in the largest room, in seconds.
const LINE_RANGE: (f64, f64) = (0.029, 0.097);
/// The same in the smallest room, as a share of it.
const SMALLEST: f64 = 0.2;
/// Where the damping is measured, in Hz.
const DAMPING_FREQ: f64 = 5000.0;
/// Share of the decay time that is left there at full damping.
const DAMPED_DECAY: f64 = 0.1;

const LINES: usize = 16;
/// Enough for every rate up to 384 kHz. Beyond that, rooms are smaller than they should be.
const LINE_SPACE: usize = 1 << 16;
const PRE_DELAY_SPACE: usize = 1 << 17;
const DIFFUSER_SPACE: usize = 1 << 13;
/// All-pass filters in front of the lines, for the left and the right side, in seconds.
const DIFFUSERS: [[f64; 4]; 2] = [
    [0.00477, 0.0036, 0.01273, 0.00931],
    [0.00509, 0.00338, 0.01191, 0.00997],
];
const DIFFUSION: [f64; 4] = [0.75, 0.75, 0.625, 0.625];

/// All shares are between 0 and 1.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub enabled: bool,
    /// Size of the room, which also determines how long the sound decays.
    pub size: f64,
    /// Time before the first echo, in milliseconds.
    pub pre_delay_ms: f64,
    /// How much faster treble decays.
    pub damping: f64,
    /// Difference between the channels. 0 is a mono reverb.
    pub spread: f64,
    /// Range of the reverb, in Hz. The direct sound is not affected.
    pub low_cut: f64,
    pub high_cut: f64,
    /// Share of the reverb in the output.
    pub mix: f64,
}

impl Settings {
    /// Time until the reverb has decayed by 60 dB, in seconds.
    #[must_use]
    pub fn decay_seconds(&self) -> f64 {
        let (shortest, longest) = DECAY_RANGE;
        shortest * (longest / shortest).powf(self.size.clamp(0.0, 1.0))
    }
}

/// Kōon DSP's "small room".
impl Default for Settings {
    fn default() -> Self {
        Self {
            enabled: false,
            size: 0.18,
            pre_delay_ms: 4.0,
            damping: 0.45,
            spread: 0.7,
            low_cut: 120.0,
            high_cut: 9000.0,
            mix: 0.16,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Line {
    length: usize,
    /// Level after one round.
    gain: f64,
    /// Pole of the low-pass filter.
    pole: f64,
}

/// Everything that follows from the settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tuning {
    is_on: bool,
    dry: f64,
    wet: f64,
    spread: f64,
    pre_delay: usize,
    lines: [Line; LINES],
    low_cut: Biquad,
    high_cut: Biquad,
}

impl Tuning {
    pub fn new(settings: &Settings, sample_rate: f64) -> Self {
        let size = settings.size.clamp(0.0, 1.0);
        let damping = settings.damping.clamp(0.0, 1.0);
        let mix = settings.mix.clamp(0.0, 1.0);
        let decay = settings.decay_seconds();
        let (shortest, longest) = LINE_RANGE;
        let damping_cos = (2.0 * PI * DAMPING_FREQ.min(sample_rate * 0.45) / sample_rate).cos();

        let mut energy = 0.0;
        let lines = std::array::from_fn(|i| {
            let position = i as f64 / (LINES - 1) as f64;
            let full = shortest * (longest / shortest).powf(position);
            let seconds = full * (SMALLEST + (1.0 - SMALLEST) * size);
            let length = ((seconds * sample_rate).round() as usize).clamp(1, LINE_SPACE - 1);
            let gain = 10f64.powf(-3.0 * length as f64 / (decay * sample_rate));
            energy += gain * gain / LINES as f64;
            let damped_decay = 1.0 - (1.0 - DAMPED_DECAY) * damping;
            let treble = gain.powf(1.0 / damped_decay - 1.0);
            Line {
                length,
                gain,
                pole: low_pass_pole(treble, damping_cos),
            }
        });
        // The reverb of a steady sound is then about as loud as the sound itself, however long
        // it lasts.
        let loudness = ((1.0 - energy) / (energy * LINES as f64)).sqrt();
        let (low, high) = PRE_DELAY_RANGE;
        let pre_delay = settings.pre_delay_ms.clamp(low, high) / 1000.0 * sample_rate;
        let cut = |kind, freq: f64, (low, high): (f64, f64)| {
            let filter = BandFilter::new(kind, freq.clamp(low, high) as f32, BUTTERWORTH_Q, 0.0);
            filter.coefficients(sample_rate)
        };
        Self {
            is_on: true,
            dry: 1.0 - mix,
            wet: mix * loudness,
            spread: settings.spread.clamp(0.0, 1.0),
            pre_delay: (pre_delay.round() as usize).min(PRE_DELAY_SPACE - 1),
            lines,
            low_cut: cut(FilterKind::HighPass, settings.low_cut, LOW_CUT_RANGE),
            high_cut: cut(FilterKind::LowPass, settings.high_cut, HIGH_CUT_RANGE),
        }
    }

    /// The same room, of which nothing is heard.
    const fn silent(self) -> Self {
        Self {
            is_on: false,
            dry: 1.0,
            wet: 0.0,
            ..self
        }
    }
}

/// Pole of a one-pole low-pass filter with the given gain at the frequency with this cosine.
fn low_pass_pole(gain: f64, cos: f64) -> f64 {
    let power = gain * gain;
    let rest = 1.0 - power;
    if rest < 1e-9 {
        return 0.0;
    }
    let half = 1.0 - power * cos;
    (half - (half * half - rest * rest).max(0.0).sqrt()) / rest
}

fn mix(a: f64, b: f64, weight: f64) -> f64 {
    a + (b - a) * weight
}

fn mix_coefficients(a: &Biquad, b: &Biquad, weight: f64) -> Biquad {
    // All stable filters form a triangle in the plane of a1 and a2, so everything between two
    // stable ones is stable as well.
    Biquad {
        b0: mix(a.b0, b.b0, weight),
        b1: mix(a.b1, b.b1, weight),
        b2: mix(a.b2, b.b2, weight),
        a1: mix(a.a1, b.a1, weight),
        a2: mix(a.a2, b.a2, weight),
    }
}

/// Ring buffers in one piece of memory that share a clock.
#[derive(Debug)]
struct Delays {
    memory: Vec<f64>,
    /// Frames since the start. What lies before counts as silence, so that starting over does
    /// not require clearing the memory.
    time: usize,
}

impl Delays {
    #[inline]
    fn index(&self, ring: &Ring, delay: usize) -> usize {
        // Rings start at different places, which makes better use of the processor's cache.
        ring.start + (self.time.wrapping_sub(delay).wrapping_add(ring.skew) & ring.mask)
    }

    #[inline]
    fn read(&self, ring: &Ring, delay: usize) -> f64 {
        if delay > self.time {
            return 0.0;
        }
        self.memory[self.index(ring, delay)]
    }

    #[inline]
    fn write(&mut self, ring: &Ring, x: f64) {
        let index = self.index(ring, 0);
        // A tail that never ends would slow the processor down.
        self.memory[index] = if x.abs() < 1e-30 { 0.0 } else { x };
    }
}

#[derive(Debug, Clone, Copy)]
struct Ring {
    start: usize,
    mask: usize,
    skew: usize,
}

/// Running reverb for one stereo stream.
#[derive(Debug)]
pub struct Reverb {
    delays: Delays,
    pre_delays: [Ring; 2],
    diffusers: [[(Ring, usize); 4]; 2],
    lines: [Ring; LINES],
    /// Memory of the low-pass filters in the lines.
    low: [f64; LINES],
    cuts: [[DirectForm2Transposed<f64>; 2]; 2],
    current: Tuning,
    /// What `current` is changing to. Equal to it when there is no change.
    next: Tuning,
}

impl Reverb {
    /// Allocates everything that will ever be necessary.
    #[must_use]
    pub fn new(sample_rate: f64) -> Self {
        let size = LINES * LINE_SPACE + 2 * PRE_DELAY_SPACE + 8 * DIFFUSER_SPACE;
        let silent = Tuning::new(&Settings::default(), sample_rate).silent();
        let unused = Ring {
            start: 0,
            mask: 0,
            skew: 0,
        };
        let mut reverb = Self {
            delays: Delays {
                memory: vec![0.0; size],
                time: 0,
            },
            pre_delays: [unused; 2],
            diffusers: [[(unused, 1); 4]; 2],
            lines: [unused; LINES],
            low: [0.0; LINES],
            cuts: [[DirectForm2Transposed::<f64>::new(silent.low_cut.into()); 2]; 2],
            current: silent,
            next: silent,
        };
        reverb.lay_out(sample_rate);
        reverb
    }

    /// Lays the delay lines out for this rate.
    fn lay_out(&mut self, sample_rate: f64) {
        let mut start = 0;
        let mut count = 0;
        let mut ring = |space: usize, seconds: f64| {
            // Only as much as this rate needs, so that the memory in use stays in the cache.
            let needed = (seconds * sample_rate) as usize + 2;
            let ring = Ring {
                start,
                mask: needed.next_power_of_two().min(space) - 1,
                skew: count * 517,
            };
            start += space;
            count += 1;
            ring
        };
        self.lines = [(); LINES].map(|()| ring(LINE_SPACE, LINE_RANGE.1));
        self.pre_delays = [(); 2].map(|()| ring(PRE_DELAY_SPACE, PRE_DELAY_RANGE.1 / 1000.0));
        self.diffusers = DIFFUSERS.map(|side| {
            side.map(|seconds| {
                let ring = ring(DIFFUSER_SPACE, seconds);
                let length = (seconds * sample_rate).round() as usize;
                (ring, length.clamp(1, ring.mask))
            })
        });
    }

    pub fn reset_state(&mut self) {
        self.delays.time = 0;
        self.low = [0.0; LINES];
        self.cuts
            .iter_mut()
            .flatten()
            .for_each(|cut| cut.reset_state());
    }

    /// Begins a transition to another tuning (made for this reverb's rate), or to none.
    pub fn change(&mut self, tuning: Option<&Tuning>) {
        self.next = match tuning {
            Some(tuning) => *tuning,
            None => self.current.silent(),
        };
        if self.next.is_on && !self.current.is_on {
            self.reset_state();
            self.current = self.next.silent();
        }
    }

    /// Ends a transition.
    pub const fn finish_change(&mut self) {
        self.current = self.next;
    }

    /// Processes a frame. `weight` goes from 0 to 1 during a transition and is 1 otherwise.
    #[inline]
    pub fn process(&mut self, frame: [f64; 2], weight: f64) -> [f64; 2] {
        if !self.current.is_on && !self.next.is_on {
            return frame;
        }
        let (from, to) = (&self.current, &self.next);
        let is_changing = from != to && weight < 1.0;
        let delays = &mut self.delays;
        let read = |delays: &Delays, ring: &Ring, from: usize, to: usize| {
            let new = delays.read(ring, to);
            if is_changing && from != to {
                mix(delays.read(ring, from), new, weight)
            } else {
                new
            }
        };

        let mut input = [0.0; 2];
        for (side, ring) in self.pre_delays.iter().enumerate() {
            delays.write(ring, frame[side]);
            let mut x = read(delays, ring, from.pre_delay, to.pre_delay);
            for ((ring, length), gain) in self.diffusers[side].iter().zip(DIFFUSION) {
                let delayed = delays.read(ring, *length);
                let stored = x - gain * delayed;
                delays.write(ring, stored);
                x = delayed + gain * stored;
            }
            input[side] = x;
        }

        let mut rounds = [0.0; LINES];
        for (i, ring) in self.lines.iter().enumerate() {
            let (from, to) = (&from.lines[i], &to.lines[i]);
            let x = read(delays, ring, from.length, to.length);
            let (mut gain, mut pole) = (to.gain, to.pole);
            if is_changing {
                gain = mix(from.gain, gain, weight);
                pole = mix(from.pole, pole, weight);
            }
            self.low[i] = x + (self.low[i] - x) * pole;
            rounds[i] = self.low[i] * gain;
        }

        hadamard(&mut rounds);
        // Any two results of the matrix have nothing in common, just like the channels should.
        let mut output = [rounds[5] * 4.0, rounds[10] * 4.0];
        for (i, ring) in self.lines.iter().enumerate() {
            delays.write(ring, rounds[i] + input[i % 2]);
        }
        delays.time += 1;

        let (mut dry, mut wet, mut spread) = (to.dry, to.wet, to.spread);
        let (mut low_cut, mut high_cut) = (to.low_cut, to.high_cut);
        if is_changing {
            dry = mix(from.dry, dry, weight);
            wet = mix(from.wet, wet, weight);
            spread = mix(from.spread, spread, weight);
            low_cut = mix_coefficients(&from.low_cut, &low_cut, weight);
            high_cut = mix_coefficients(&from.high_cut, &high_cut, weight);
        }
        for (x, [low, high]) in output.iter_mut().zip(&mut self.cuts) {
            low.update_coefficients(low_cut.into());
            high.update_coefficients(high_cut.into());
            *x = high.run(low.run(*x)) * wet;
        }
        let [left, right] = widen(output, spread);
        [frame[0] * dry + left, frame[1] * dry + right]
    }
}

/// Scales the difference between the channels.
#[inline]
fn widen([left, right]: [f64; 2], width: f64) -> [f64; 2] {
    let mid = 0.5 * (left + right);
    let side = 0.5 * (left - right) * width;
    [mid + side, mid - side]
}

/// Multiplies with a normalised Hadamard matrix.
#[inline]
fn hadamard(x: &mut [f64; LINES]) {
    let mut half = 1;
    while half < LINES {
        for block in x.chunks_exact_mut(2 * half) {
            let (first, second) = block.split_at_mut(half);
            for (a, b) in first.iter_mut().zip(second) {
                (*a, *b) = (*a + *b, *a - *b);
            }
        }
        half *= 2;
    }
    for x in x {
        // 1 / √16
        *x *= 0.25;
    }
}
