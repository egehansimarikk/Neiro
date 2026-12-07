//! The visualizer's analysis: samples tapped from the output become the levels of
//! logarithmically spaced frequency bands, with a quick attack and a slower decay.
//!
//! Nothing here runs on the real-time thread: the callback only pushes into the [`Tap`]'s ring.

use std::{f32::consts::TAU, sync::Arc, time::Duration};

use realfft::{RealFftPlanner, RealToComplex, num_complex::Complex};
use rtrb::Consumer;

pub const BANDS: usize = 28;
/// Samples per transform: 43 ms and 23 Hz bins at 48 kHz.
const SIZE: usize = 2048;
const MIN_HZ: f32 = 40.0;
const MAX_HZ: f32 = 16_000.0;
/// Levels shown as an empty and as a full bar, relative to a full-scale sine.
const FLOOR_DB: f32 = -66.0;
const CEILING_DB: f32 = -6.0;
/// Music loses energy towards the treble; this much per octave around 1 kHz evens the bars out.
const TILT_DB: f32 = 3.0;
/// Time constants of the smoothing, in seconds.
const ATTACK: f32 = 0.025;
const DECAY: f32 = 0.18;
/// The output may deliver in large blocks: only silence longer than this empties the bars.
const HOLD: Duration = Duration::from_millis(150);

/// The reading end of the output's sample tap: mono, after the EQ and before the volume.
pub struct Tap {
    pub(super) samples: Consumer<f32>,
    pub(super) rate: u32,
}

pub struct Analyzer {
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    /// The newest [`SIZE`] samples, as a ring starting at `oldest`.
    history: Vec<f32>,
    oldest: usize,
    input: Vec<f32>,
    output: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
    tap: Option<Tap>,
    rate: u32,
    target: [f32; BANDS],
    levels: [f32; BANDS],
    quiet: Duration,
}

impl Analyzer {
    pub fn new() -> Self {
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(SIZE);
        Self {
            window: (0..SIZE)
                .map(|i| 0.5 - 0.5 * (TAU * i as f32 / SIZE as f32).cos())
                .collect(),
            history: vec![0.0; SIZE],
            oldest: 0,
            input: fft.make_input_vec(),
            output: fft.make_output_vec(),
            scratch: fft.make_scratch_vec(),
            fft,
            tap: None,
            rate: 48_000,
            target: [0.0; BANDS],
            levels: [0.0; BANDS],
            quiet: Duration::ZERO,
        }
    }

    /// Read from a (re)opened output from now on.
    pub fn connect(&mut self, tap: Tap) {
        self.rate = tap.rate;
        self.tap = Some(tap);
    }

    /// Forget what is waiting in the ring and what was heard before: it is old.
    pub fn reset(&mut self) {
        if let Some(tap) = &mut self.tap {
            let waiting = tap.samples.slots();
            if let Ok(chunk) = tap.samples.read_chunk(waiting) {
                chunk.commit_all();
            }
        }
        self.history.fill(0.0);
        self.target = [0.0; BANDS];
        self.levels = [0.0; BANDS];
        self.quiet = Duration::ZERO;
    }

    /// Every bar is down.
    pub fn is_silent(&self) -> bool {
        self.levels.iter().all(|&l| l == 0.0)
    }

    fn push(&mut self, sample: f32) {
        self.history[self.oldest] = sample;
        self.oldest = (self.oldest + 1) % SIZE;
    }

    /// Move everything waiting in the tap into the history; whether there was anything.
    fn drain(&mut self) -> bool {
        let Some(mut tap) = self.tap.take() else {
            return false;
        };
        let waiting = tap.samples.slots();
        if let Ok(chunk) = tap.samples.read_chunk(waiting) {
            let (a, b) = chunk.as_slices();
            for &sample in a.iter().chain(b) {
                self.push(sample);
            }
            chunk.commit_all();
        }
        self.tap = Some(tap);
        waiting > 0
    }

    /// The bars after another `elapsed`, each 0..1.
    pub fn step(&mut self, elapsed: Duration) -> &[f32; BANDS] {
        if self.drain() {
            self.quiet = Duration::ZERO;
            self.target = self.measure();
        } else {
            self.quiet = self.quiet.saturating_add(elapsed);
            if self.quiet >= HOLD {
                self.target = [0.0; BANDS];
                self.history.fill(0.0);
            }
        }
        self.smooth(elapsed.as_secs_f32());
        &self.levels
    }

    fn smooth(&mut self, secs: f32) {
        for (level, &target) in self.levels.iter_mut().zip(&self.target) {
            let time = if target > *level { ATTACK } else { DECAY };
            *level += (target - *level) * (1.0 - (-secs / time).exp());
            if target == 0.0 && *level < 0.005 {
                *level = 0.0;
            }
        }
    }

    fn measure(&mut self) -> [f32; BANDS] {
        let (newer, older) = self.history.split_at(self.oldest);
        for ((out, &sample), &weight) in self
            .input
            .iter_mut()
            .zip(older.iter().chain(newer))
            .zip(&self.window)
        {
            *out = sample * weight;
        }
        if self
            .fft
            .process_with_scratch(&mut self.input, &mut self.output, &mut self.scratch)
            .is_err()
        {
            // The buffers come from the plan, so their lengths always match.
            return [0.0; BANDS];
        }
        // A full-scale sine reads 1: the window halves the sum and the transform is one-sided.
        let scale = 4.0 / SIZE as f32;
        let bin = |i: usize| self.output.get(i).map_or(0.0, |c| c.norm() * scale);
        let per_hz = SIZE as f32 / self.rate.max(1) as f32;
        std::array::from_fn(|band| {
            let (low, high) = (edge(band), edge(band + 1));
            let (first, last) = ((low * per_hz).ceil(), (high * per_hz).floor());
            let centre = (low * high).sqrt();
            let amplitude = if first <= last {
                (first as usize..=last as usize)
                    .map(bin)
                    .fold(0.0, f32::max)
            } else {
                // A bass band narrower than a bin: read between the two around its middle.
                let at = centre * per_hz;
                let (i, part) = (at as usize, at.fract());
                bin(i) * (1.0 - part) + bin(i + 1) * part
            };
            let db = 20.0 * amplitude.max(1e-9).log10() + TILT_DB * (centre / 1000.0).log2();
            ((db - FLOOR_DB) / (CEILING_DB - FLOOR_DB)).clamp(0.0, 1.0)
        })
    }
}

/// The lower edge of a band in Hz; `edge(BANDS)` is the upper end of the last one.
fn edge(band: usize) -> f32 {
    MIN_HZ * (MAX_HZ / MIN_HZ).powf(band as f32 / BANDS as f32)
}

#[cfg(test)]
mod tests {
    use rtrb::RingBuffer;

    use super::*;

    const FRAME: Duration = Duration::from_millis(33);

    fn tone(hz: f32, amplitude: f32) -> impl Iterator<Item = f32> {
        (0..SIZE).map(move |i| amplitude * (TAU * hz * i as f32 / 48_000.0).sin())
    }

    fn loudest(levels: &[f32; BANDS]) -> usize {
        (0..BANDS).fold(0, |best, i| if levels[i] > levels[best] { i } else { best })
    }

    fn band_of(hz: f32) -> usize {
        (0..BANDS).rfind(|&b| edge(b) <= hz).unwrap()
    }

    #[test]
    fn a_tone_raises_its_own_band() {
        for hz in [60.0, 440.0, 1_000.0, 8_000.0] {
            let (mut producer, samples) = RingBuffer::new(SIZE);
            let mut analyzer = Analyzer::new();
            analyzer.connect(Tap {
                samples,
                rate: 48_000,
            });
            for s in tone(hz, 0.25) {
                producer.push(s).unwrap();
            }
            let levels = *analyzer.step(Duration::from_secs(1));
            // A low tone's energy leaks across the bin-sized neighbouring bands.
            assert!(
                loudest(&levels).abs_diff(band_of(hz)) <= 1,
                "{hz} Hz: {levels:?}"
            );
            assert!(levels[loudest(&levels)] > 0.6, "{hz} Hz: {levels:?}");
            assert!(levels[(band_of(hz) + BANDS / 2) % BANDS] < 0.2);
        }
    }

    #[test]
    fn bars_fall_slowly_and_reach_zero_when_the_samples_stop() {
        let (mut producer, samples) = RingBuffer::new(SIZE);
        let mut analyzer = Analyzer::new();
        analyzer.connect(Tap {
            samples,
            rate: 48_000,
        });
        for s in tone(1_000.0, 0.5) {
            producer.push(s).unwrap();
        }
        let band = band_of(1_000.0);
        let up = analyzer.step(FRAME)[band];
        assert!(up > 0.4, "a quick attack: {up}");
        // Held while the next block may still be on its way.
        assert!(analyzer.step(FRAME)[band] >= up);
        let mut last = 1.0;
        for _ in 0..5 {
            last = analyzer.step(FRAME)[band];
        }
        let held = analyzer.step(FRAME)[band];
        assert!(held < last && held > 0.0, "a slow decay: {held} {last}");
        for _ in 0..60 {
            analyzer.step(FRAME);
        }
        assert!(analyzer.is_silent());
    }

    #[test]
    fn resetting_discards_what_is_waiting() {
        let (mut producer, samples) = RingBuffer::new(SIZE);
        let mut analyzer = Analyzer::new();
        analyzer.connect(Tap {
            samples,
            rate: 48_000,
        });
        for s in tone(1_000.0, 0.5) {
            producer.push(s).unwrap();
        }
        analyzer.reset();
        analyzer.step(FRAME);
        assert!(analyzer.is_silent());
    }

    #[test]
    fn bands_cover_the_audible_range_in_order() {
        assert!((edge(0) - MIN_HZ).abs() < 0.01);
        assert!((edge(BANDS) - MAX_HZ).abs() < 1.0);
        assert!((0..BANDS).all(|b| edge(b) < edge(b + 1)));
    }
}
