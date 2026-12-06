//! MOCK AUDIO for Milestone 2: the mock catalogue has no real streams until InnerTube (M3), so its
//! tracks play short generated tunes instead (pad chords, bass, arpeggio, hi-hat), one per seed.
//! Everything is a pure function of time, so seeking is exact. Marked as mock in the UI.

use super::{Error, TrackInfo, decode::PcmSource};

const BLOCK_FRAMES: u64 = 1024;
const FADE_SECS: f64 = 1.5;
const TAU: f64 = std::f64::consts::TAU;

/// Chord roots as semitone offsets with a minor flag, four bars each.
const PROGRESSIONS: [[(i32, bool); 4]; 4] = [
    [(0, false), (7, false), (9, true), (5, false)],
    [(9, true), (5, false), (0, false), (7, false)],
    [(0, false), (9, true), (5, false), (7, false)],
    [(2, true), (7, false), (0, false), (0, false)],
];

pub struct MockSynth {
    info: TrackInfo,
    rate: f64,
    frame: u64,
    total: u64,
    root_hz: f64,
    beats_per_sec: f64,
    progression: [(i32, bool); 4],
    seed: u64,
}

impl MockSynth {
    pub fn new(seed: u64, duration_secs: f64, out_rate: u32) -> Self {
        let h = splitmix(seed);
        let rate = f64::from(out_rate);
        Self {
            info: TrackInfo {
                codec: "Synth".into(),
                source_rate: out_rate,
                channels: 2,
                bitrate_kbps: None,
                duration_secs: Some(duration_secs),
                title: None,
                artist: None,
                mock: true,
            },
            rate,
            frame: 0,
            total: (duration_secs.max(0.0) * rate) as u64,
            // A2..G#3 roots.
            root_hz: 110.0 * semitones((h % 12) as i32),
            beats_per_sec: (76 + (h >> 8) % 40) as f64 / 60.0,
            progression: PROGRESSIONS[((h >> 16) % PROGRESSIONS.len() as u64) as usize],
            seed: h,
        }
    }

    fn sample(&self, frame: u64) -> (f32, f32) {
        let t = frame as f64 / self.rate;
        let beat = t * self.beats_per_sec;
        let bar = (beat / 4.0).floor() as usize;
        let in_bar = beat - (bar as f64) * 4.0;
        let (offset, minor) = self.progression[bar % 4];
        let root = self.root_hz * semitones(offset);
        let third = if minor { 3 } else { 4 };
        let chord = [root, root * semitones(third), root * semitones(7)];

        // Pad: chord an octave up, slightly detuned per side, soft edges at chord changes.
        let edge = (in_bar * 6.0).min((4.0 - in_bar) * 6.0).clamp(0.0, 1.0);
        let (mut l, mut r) = (0.0, 0.0);
        for (i, f) in chord.iter().enumerate() {
            let f = f * 2.0;
            let w = 0.05 * edge / (1.0 + i as f64 * 0.3);
            l += w * (TAU * f * 0.998 * t).sin();
            r += w * (TAU * f * 1.002 * t).sin();
        }

        // Bass on beats 1 and 3.
        let half = (beat / 2.0).fract() * 2.0 / self.beats_per_sec;
        let bass_env = (-half * 3.0).exp() * (half * 200.0).min(1.0);
        let bass = 0.16 * bass_env * ((TAU * root / 2.0 * t).sin() + 0.3 * (TAU * root * t).sin());
        l += bass;
        r += bass;

        // Arpeggio on eighth notes, alternating sides.
        let eighth = beat * 2.0;
        let step = eighth.floor() as u64;
        let since = eighth.fract() / (2.0 * self.beats_per_sec);
        let pattern = [0usize, 1, 2, 1, 2, 0, 1, 2];
        let note = chord[pattern[((step + self.seed) % 8) as usize]] * 4.0;
        let pluck = 0.07 * (-since * 9.0).exp() * (since * 400.0).min(1.0) * (TAU * note * t).sin();
        if step.is_multiple_of(2) {
            l += pluck;
            r += pluck * 0.5;
        } else {
            l += pluck * 0.5;
            r += pluck;
        }

        // Hi-hat on the off-beats: deterministic noise with a fast decay.
        let off = (beat + 0.5).fract() / self.beats_per_sec;
        let hat = 0.025 * (-off * 45.0).exp() * noise(frame ^ self.seed);
        l += hat;
        r += hat;

        let remaining = (self.total.saturating_sub(frame)) as f64 / self.rate;
        let fade = (t / FADE_SECS).min(remaining / FADE_SECS).clamp(0.0, 1.0);
        ((l * fade) as f32, (r * fade) as f32)
    }
}

impl PcmSource for MockSynth {
    fn info(&self) -> &TrackInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<bool, Error> {
        let end = (self.frame + BLOCK_FRAMES).min(self.total);
        if self.frame >= end {
            return Ok(false);
        }
        out.reserve(((end - self.frame) * 2) as usize);
        for f in self.frame..end {
            let (l, r) = self.sample(f);
            out.push(l);
            out.push(r);
        }
        self.frame = end;
        Ok(true)
    }

    fn seek(&mut self, secs: f64) -> Result<f64, Error> {
        self.frame = ((secs.max(0.0) * self.rate) as u64).min(self.total);
        Ok(self.frame as f64 / self.rate)
    }
}

fn semitones(n: i32) -> f64 {
    2f64.powf(f64::from(n) / 12.0)
}

fn splitmix(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// Uniform noise in [-1, 1) from a frame index.
fn noise(x: u64) -> f64 {
    (splitmix(x) >> 11) as f64 / (1u64 << 52) as f64 - 1.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_for_its_duration_and_stays_in_range() {
        let mut s = MockSynth::new(3, 2.0, 48_000);
        let mut out = Vec::new();
        while s.read(&mut out).unwrap() {}
        assert_eq!(out.len(), 2 * 96_000);
        assert!(out.iter().all(|x| x.abs() < 1.0));
        assert!(out.iter().any(|x| x.abs() > 0.05), "should be audible");
    }

    #[test]
    fn seeking_is_exact_and_deterministic() {
        let mut a = MockSynth::new(9, 10.0, 48_000);
        let mut b = MockSynth::new(9, 10.0, 48_000);
        assert_eq!(a.seek(4.0).unwrap(), 4.0);
        let (mut x, mut y) = (Vec::new(), Vec::new());
        a.read(&mut x).unwrap();
        b.frame = 4 * 48_000;
        b.read(&mut y).unwrap();
        assert_eq!(x, y);
    }
}
