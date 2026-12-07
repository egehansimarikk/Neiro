//! 10-band parametric equalizer settings. Pure data: the mixer thread turns these into biquad
//! coefficients off the real-time thread and swaps them in atomically.

use serde::{Deserialize, Serialize};

use super::Error;

pub const BAND_COUNT: usize = 10;

/// Centre / corner frequencies in Hz (ISO octave bands).
pub const BAND_FREQUENCIES_HZ: [f32; BAND_COUNT] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];

/// Short labels shown under each slider.
pub const BAND_LABELS: [&str; BAND_COUNT] = [
    "31", "62", "125", "250", "500", "1k", "2k", "4k", "8k", "16k",
];

pub const MIN_GAIN_DB: f32 = -12.0;
pub const MAX_GAIN_DB: f32 = 12.0;
/// Imported profiles may go further than the sliders.
pub const MAX_PROFILE_GAIN_DB: f32 = 30.0;

/// Q for the peaking bands: one octave bandwidth.
pub const OCTAVE_Q: f32 = std::f32::consts::SQRT_2;
/// Q (slope) for the shelving bands at both ends.
pub const SHELF_Q: f32 = std::f32::consts::FRAC_1_SQRT_2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterKind {
    LowShelf,
    Peaking,
    HighShelf,
}

/// One filter of the chain, ready to be turned into biquad coefficients.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BandFilter {
    pub kind: FilterKind,
    pub frequency_hz: f32,
    pub q: f32,
    pub gain_db: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    Flat,
    VShapeIem,
    BassBoost,
    Vocal,
}

impl Preset {
    /// In UI order. The UI appends a "Custom" entry after these.
    pub const ALL: [Preset; 4] = [
        Preset::Flat,
        Preset::VShapeIem,
        Preset::BassBoost,
        Preset::Vocal,
    ];

    pub fn gains_db(self) -> [f32; BAND_COUNT] {
        match self {
            Preset::Flat => [0.0; BAND_COUNT],
            Preset::VShapeIem => [5.0, 4.0, 2.5, 0.5, -1.5, -2.0, -0.5, 2.0, 3.5, 4.0],
            Preset::BassBoost => [6.0, 5.5, 4.5, 2.5, 0.5, 0.0, 0.0, 0.0, 0.0, 0.0],
            Preset::Vocal => [-2.0, -1.5, -1.0, 0.5, 2.0, 3.0, 3.0, 2.0, 0.5, -0.5],
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|p| *p == self).unwrap_or(0)
    }

    pub fn from_index(index: usize) -> Option<Self> {
        Self::ALL.get(index).copied()
    }
}

/// An imported parametric correction (e.g. from AutoEQ): its filters replace the ten fixed bands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub preamp_db: f32,
    /// At most [`BAND_COUNT`].
    pub filters: Vec<BandFilter>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EqSettings {
    pub enabled: bool,
    pub preamp_db: f32,
    pub gains_db: [f32; BAND_COUNT],
    /// `None` once a band has been edited by hand ("Custom"), or while a profile is active.
    pub preset: Option<Preset>,
    /// While set, it is what plays; `gains_db` are not used.
    pub profile: Option<Profile>,
}

impl Default for EqSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            preamp_db: 0.0,
            gains_db: [0.0; BAND_COUNT],
            preset: Some(Preset::Flat),
            profile: None,
        }
    }
}

impl EqSettings {
    /// Load a preset; the preamp is set to the headroom the preset needs to avoid clipping.
    pub fn apply_preset(&mut self, preset: Preset) {
        self.gains_db = preset.gains_db();
        self.preamp_db = headroom_db(&self.gains_db);
        self.preset = Some(preset);
        self.profile = None;
    }

    pub fn apply_profile(&mut self, profile: Profile) {
        self.preamp_db = profile.preamp_db;
        self.preset = None;
        self.profile = Some(profile);
    }

    pub fn set_band(&mut self, band: usize, gain_db: f32) -> Result<(), Error> {
        let slot = self.gains_db.get_mut(band).ok_or(Error::NoSuchBand(band))?;
        *slot = clamp_gain(gain_db);
        self.preset = None;
        self.profile = None;
        Ok(())
    }

    pub fn set_preamp(&mut self, gain_db: f32) {
        self.preamp_db = clamp_gain(gain_db);
    }

    /// Bring values read from disk back into range.
    pub fn sanitize(&mut self) {
        self.preamp_db = clamp(self.preamp_db, MAX_PROFILE_GAIN_DB);
        for gain in &mut self.gains_db {
            *gain = clamp_gain(*gain);
        }
        if let Some(profile) = &mut self.profile {
            profile.sanitize();
        }
    }

    /// The filter chain: the active profile, or low shelf, eight peaking bands, high shelf.
    pub fn filters(&self) -> [BandFilter; BAND_COUNT] {
        if let Some(profile) = &self.profile {
            return std::array::from_fn(|i| {
                profile.filters.get(i).copied().unwrap_or(BandFilter {
                    kind: FilterKind::Peaking,
                    frequency_hz: BAND_FREQUENCIES_HZ[i],
                    q: OCTAVE_Q,
                    gain_db: 0.0,
                })
            });
        }
        std::array::from_fn(|i| {
            let kind = match i {
                0 => FilterKind::LowShelf,
                i if i == BAND_COUNT - 1 => FilterKind::HighShelf,
                _ => FilterKind::Peaking,
            };
            BandFilter {
                kind,
                frequency_hz: BAND_FREQUENCIES_HZ[i],
                q: if kind == FilterKind::Peaking {
                    OCTAVE_Q
                } else {
                    SHELF_Q
                },
                gain_db: self.gains_db[i],
            }
        })
    }
}

/// Normalized biquad coefficients (a0 = 1), RBJ "Audio EQ Cookbook" formulas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Biquad {
    pub b0: f64,
    pub b1: f64,
    pub b2: f64,
    pub a1: f64,
    pub a2: f64,
}

impl BandFilter {
    pub fn coefficients(&self, sample_rate: f64) -> Biquad {
        let a = 10f64.powf(f64::from(self.gain_db) / 40.0);
        // An imported filter may sit above what a low output rate can express.
        let frequency = f64::from(self.frequency_hz).min(sample_rate * 0.49);
        let w0 = std::f64::consts::TAU * frequency / sample_rate;
        let (sin, cos) = w0.sin_cos();
        let alpha = sin / (2.0 * f64::from(self.q));
        let sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        let (b0, b1, b2, a0, a1, a2) = match self.kind {
            FilterKind::Peaking => (
                1.0 + alpha * a,
                -2.0 * cos,
                1.0 - alpha * a,
                1.0 + alpha / a,
                -2.0 * cos,
                1.0 - alpha / a,
            ),
            FilterKind::LowShelf => (
                a * ((a + 1.0) - (a - 1.0) * cos + sqrt_a_alpha),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos),
                a * ((a + 1.0) - (a - 1.0) * cos - sqrt_a_alpha),
                (a + 1.0) + (a - 1.0) * cos + sqrt_a_alpha,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos),
                (a + 1.0) + (a - 1.0) * cos - sqrt_a_alpha,
            ),
            FilterKind::HighShelf => (
                a * ((a + 1.0) + (a - 1.0) * cos + sqrt_a_alpha),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos),
                a * ((a + 1.0) + (a - 1.0) * cos - sqrt_a_alpha),
                (a + 1.0) - (a - 1.0) * cos + sqrt_a_alpha,
                2.0 * ((a - 1.0) - (a + 1.0) * cos),
                (a + 1.0) - (a - 1.0) * cos - sqrt_a_alpha,
            ),
        };
        Biquad {
            b0: b0 / a0,
            b1: b1 / a0,
            b2: b2 / a0,
            a1: a1 / a0,
            a2: a2 / a0,
        }
    }
}

impl Biquad {
    /// Magnitude response in dB at `frequency_hz`.
    pub fn magnitude_db(&self, frequency_hz: f64, sample_rate: f64) -> f64 {
        let w = std::f64::consts::TAU * frequency_hz / sample_rate;
        let (s1, c1) = w.sin_cos();
        let (s2, c2) = (2.0 * w).sin_cos();
        // H(e^jw) = (b0 + b1 e^-jw + b2 e^-2jw) / (1 + a1 e^-jw + a2 e^-2jw)
        let num = (
            self.b0 + self.b1 * c1 + self.b2 * c2,
            -(self.b1 * s1 + self.b2 * s2),
        );
        let den = (
            1.0 + self.a1 * c1 + self.a2 * c2,
            -(self.a1 * s1 + self.a2 * s2),
        );
        let power = (num.0 * num.0 + num.1 * num.1)
            / (den.0 * den.0 + den.1 * den.1).max(f64::MIN_POSITIVE);
        10.0 * power.max(f64::MIN_POSITIVE).log10()
    }
}

impl EqSettings {
    /// Total response of the chain including preamp, in dB (0 when disabled).
    pub fn response_db(&self, frequency_hz: f64, sample_rate: f64) -> f64 {
        if !self.enabled {
            return 0.0;
        }
        f64::from(self.preamp_db)
            + self
                .filters()
                .iter()
                .map(|f| {
                    f.coefficients(sample_rate)
                        .magnitude_db(frequency_hz, sample_rate)
                })
                .sum::<f64>()
    }
}

impl Profile {
    pub fn sanitize(&mut self) {
        self.filters.truncate(BAND_COUNT);
        self.preamp_db = clamp(self.preamp_db, MAX_PROFILE_GAIN_DB);
        for filter in &mut self.filters {
            filter.gain_db = clamp(filter.gain_db, MAX_PROFILE_GAIN_DB);
            if !(filter.frequency_hz.is_finite() && filter.frequency_hz > 0.0) {
                filter.frequency_hz = 1_000.0;
                filter.gain_db = 0.0;
            }
            if !(filter.q.is_finite() && filter.q > 0.0) {
                filter.q = SHELF_Q;
            }
        }
    }
}

/// Negative preamp that cancels the largest boost, so a boosted preset cannot clip by itself.
pub fn headroom_db(gains_db: &[f32]) -> f32 {
    let peak = gains_db.iter().copied().fold(0.0_f32, f32::max);
    -peak
}

fn clamp_gain(gain_db: f32) -> f32 {
    clamp(gain_db, MAX_GAIN_DB)
}

/// Into ±`limit`; not-a-number becomes 0.
fn clamp(gain_db: f32, limit: f32) -> f32 {
    if gain_db.is_finite() {
        gain_db.clamp(-limit, limit)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_stay_within_range_and_flat_is_flat() {
        assert!(Preset::Flat.gains_db().iter().all(|g| *g == 0.0));
        for preset in Preset::ALL {
            assert!(
                preset
                    .gains_db()
                    .iter()
                    .all(|g| (MIN_GAIN_DB..=MAX_GAIN_DB).contains(g))
            );
            assert_eq!(Preset::from_index(preset.index()), Some(preset));
        }
    }

    #[test]
    fn v_shape_boosts_the_ends_and_cuts_the_mids() {
        let g = Preset::VShapeIem.gains_db();
        assert!(g[0] > 0.0 && g[BAND_COUNT - 1] > 0.0);
        assert!(g[5] < 0.0);
    }

    #[test]
    fn applying_a_preset_sets_headroom() {
        let mut eq = EqSettings::default();
        eq.apply_preset(Preset::BassBoost);
        assert_eq!(eq.preamp_db, -6.0);
        assert_eq!(eq.preset, Some(Preset::BassBoost));
    }

    #[test]
    fn editing_a_band_makes_it_custom_and_clamps() {
        let mut eq = EqSettings::default();
        eq.set_band(3, 40.0).unwrap();
        assert_eq!(eq.gains_db[3], MAX_GAIN_DB);
        assert_eq!(eq.preset, None);
        assert!(eq.set_band(BAND_COUNT, 1.0).is_err());
        eq.set_band(2, f32::NAN).unwrap();
        assert_eq!(eq.gains_db[2], 0.0);
    }

    #[test]
    fn filter_chain_uses_shelves_at_the_ends() {
        let filters = EqSettings::default().filters();
        assert_eq!(filters[0].kind, FilterKind::LowShelf);
        assert_eq!(filters[BAND_COUNT - 1].kind, FilterKind::HighShelf);
        assert!(
            filters[1..BAND_COUNT - 1]
                .iter()
                .all(|f| f.kind == FilterKind::Peaking)
        );
    }

    fn response(eq: &EqSettings, f: f64) -> f64 {
        eq.response_db(f, 48_000.0)
    }

    #[test]
    fn flat_eq_has_a_flat_response() {
        let eq = EqSettings::default();
        for f in [20.0, 100.0, 1_000.0, 10_000.0, 20_000.0] {
            assert!(response(&eq, f).abs() < 1e-6, "{f} Hz");
        }
    }

    #[test]
    fn peaking_band_hits_its_gain_at_centre() {
        let mut eq = EqSettings::default();
        eq.set_band(5, 6.0).unwrap();
        assert!((response(&eq, 1_000.0) - 6.0).abs() < 0.05);
        assert!(response(&eq, 50.0).abs() < 0.3);
    }

    #[test]
    fn low_shelf_lifts_lows_only() {
        let mut eq = EqSettings::default();
        eq.set_band(0, 6.0).unwrap();
        assert!((response(&eq, 10.0) - 6.0).abs() < 0.3);
        assert!(response(&eq, 5_000.0).abs() < 0.1);
    }

    #[test]
    fn a_profile_replaces_the_bands_until_a_preset_or_slider_is_used() {
        let mut eq = EqSettings::default();
        eq.apply_profile(Profile {
            name: "Test".into(),
            preamp_db: -15.0,
            filters: vec![BandFilter {
                kind: FilterKind::Peaking,
                frequency_hz: 3_000.0,
                q: 2.0,
                gain_db: 15.0,
            }],
        });
        eq.sanitize();
        assert_eq!(eq.preamp_db, -15.0);
        assert_eq!(eq.filters()[0].frequency_hz, 3_000.0);
        assert_eq!(eq.filters()[9].gain_db, 0.0);
        assert!(response(&eq, 3_000.0).abs() < 0.1);
        eq.set_band(1, 2.0).unwrap();
        assert!(eq.profile.is_none());
    }

    #[test]
    fn filters_above_nyquist_stay_stable() {
        let filter = BandFilter {
            kind: FilterKind::Peaking,
            frequency_hz: 20_000.0,
            q: 1.0,
            gain_db: 6.0,
        };
        let c = filter.coefficients(32_000.0);
        // Poles inside the unit circle.
        assert!(c.a2.abs() < 1.0 && c.a1.abs() < 1.0 + c.a2);
    }

    #[test]
    fn disabled_eq_is_transparent() {
        let mut eq = EqSettings::default();
        eq.apply_preset(Preset::BassBoost);
        eq.enabled = false;
        assert_eq!(response(&eq, 40.0), 0.0);
    }
}
