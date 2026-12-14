//! Parametric equalizer and effect settings. Pure data: the mixer thread turns these into
//! coefficients off the real-time thread and hands them to the callback.

use serde::{Deserialize, Serialize};

use super::{Error, fx::Effects};

/// The bands of the built-in layout; an equalizer never has fewer.
pub const BAND_COUNT: usize = 10;
/// The most a loaded preset may bring.
pub const MAX_BANDS: usize = 32;

/// Centre / corner frequencies of the built-in layout in Hz (ISO octave bands).
pub const BAND_FREQUENCIES_HZ: [f32; BAND_COUNT] = [
    31.0, 62.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0,
];

pub const MIN_GAIN_DB: f32 = -12.0;
pub const MAX_GAIN_DB: f32 = 12.0;
/// Imported presets may go further than the sliders.
pub const MAX_PROFILE_GAIN_DB: f32 = 30.0;
pub const FREQUENCY_RANGE_HZ: (f32, f32) = (10.0, 24_000.0);
pub const Q_RANGE: (f32, f32) = (0.05, 50.0);

/// Q for the peaking bands: one octave bandwidth.
pub const OCTAVE_Q: f32 = std::f32::consts::SQRT_2;
/// Q (slope) for the shelving bands at both ends.
pub const SHELF_Q: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// The panel offers the first three; the others come from presets made elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterKind {
    LowShelf,
    Peaking,
    HighShelf,
    LowPass,
    HighPass,
    BandPass,
    Notch,
}

impl FilterKind {
    pub const ALL: [FilterKind; 7] = [
        FilterKind::Peaking,
        FilterKind::LowShelf,
        FilterKind::HighShelf,
        FilterKind::LowPass,
        FilterKind::HighPass,
        FilterKind::BandPass,
        FilterKind::Notch,
    ];

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|k| *k == self).unwrap_or(0)
    }

    pub fn uses_gain(self) -> bool {
        matches!(self, Self::Peaking | Self::LowShelf | Self::HighShelf)
    }
}

fn on() -> bool {
    true
}

/// One filter of the chain, ready to be turned into biquad coefficients.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BandFilter {
    pub kind: FilterKind,
    pub frequency_hz: f32,
    pub q: f32,
    pub gain_db: f32,
    #[serde(default = "on")]
    pub enabled: bool,
}

impl BandFilter {
    pub fn new(kind: FilterKind, frequency_hz: f32, q: f32, gain_db: f32) -> Self {
        Self {
            kind,
            frequency_hz,
            q,
            gain_db,
            enabled: true,
        }
    }

    /// Band `index` of the built-in layout: low shelf, eight peaking bands, high shelf.
    pub fn layout(index: usize, gain_db: f32) -> Self {
        let (kind, q) = match index {
            0 => (FilterKind::LowShelf, SHELF_Q),
            i if i == BAND_COUNT - 1 => (FilterKind::HighShelf, SHELF_Q),
            _ => (FilterKind::Peaking, OCTAVE_Q),
        };
        let frequency = BAND_FREQUENCIES_HZ[index.min(BAND_COUNT - 1)];
        Self::new(kind, frequency, q, gain_db)
    }

    fn sanitize(&mut self) {
        self.gain_db = clamp(self.gain_db, MAX_PROFILE_GAIN_DB);
        if !(self.frequency_hz.is_finite() && self.frequency_hz > 0.0) {
            self.frequency_hz = 1_000.0;
            self.gain_db = 0.0;
        }
        self.frequency_hz = self
            .frequency_hz
            .clamp(FREQUENCY_RANGE_HZ.0, FREQUENCY_RANGE_HZ.1);
        if !(self.q.is_finite() && self.q > 0.0) {
            self.q = SHELF_Q;
        }
        self.q = self.q.clamp(Q_RANGE.0, Q_RANGE.1);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Preset {
    Flat,
    VShapeIem,
    BassBoost,
    Vocal,
}

impl Preset {
    /// In UI order.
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

/// A named correction: what an AutoEQ file or a shared preset gives.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub preamp_db: f32,
    /// At most [`MAX_BANDS`].
    pub filters: Vec<BandFilter>,
}

impl Profile {
    pub fn sanitize(&mut self) {
        self.filters.truncate(MAX_BANDS);
        self.preamp_db = clamp(self.preamp_db, MAX_PROFILE_GAIN_DB);
        self.filters.iter_mut().for_each(BandFilter::sanitize);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "Saved")]
pub struct EqSettings {
    /// The master switch: off bypasses the equalizer, preamp and every effect.
    pub enabled: bool,
    pub preamp_db: f32,
    /// [`BAND_COUNT`] to [`MAX_BANDS`] filters.
    pub bands: Vec<BandFilter>,
    /// The built-in preset the bands are, if they still are one.
    pub preset: Option<Preset>,
    /// The shared preset that was loaded.
    pub profile: Option<String>,
    /// Edited since `profile` was loaded or saved.
    pub modified: bool,
    pub effects: Effects,
}

/// [`EqSettings`] as stored, including what 0.1.5 and earlier wrote.
#[derive(Deserialize)]
#[serde(default)]
struct Saved {
    enabled: bool,
    preamp_db: f32,
    bands: Vec<BandFilter>,
    /// Up to 0.1.5: the gains of the fixed bands.
    gains_db: Option<[f32; BAND_COUNT]>,
    preset: Option<Preset>,
    profile: Option<SavedProfile>,
    modified: bool,
    effects: Effects,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SavedProfile {
    Name(String),
    /// Up to 0.1.5 the active profile was stored whole, its filters replacing the bands.
    Whole(Profile),
}

impl Default for Saved {
    fn default() -> Self {
        Self {
            enabled: true,
            preamp_db: 0.0,
            bands: Vec::new(),
            gains_db: None,
            preset: Some(Preset::Flat),
            profile: None,
            modified: false,
            effects: Effects::default(),
        }
    }
}

impl From<Saved> for EqSettings {
    fn from(saved: Saved) -> Self {
        let mut bands = saved.bands;
        if bands.is_empty() {
            let gains = saved.gains_db.unwrap_or_default();
            bands = (0..BAND_COUNT)
                .map(|i| BandFilter::layout(i, gains[i]))
                .collect();
        }
        let mut modified = saved.modified;
        let profile = saved.profile.map(|profile| match profile {
            SavedProfile::Name(name) => name,
            SavedProfile::Whole(profile) => {
                bands = padded(&profile.filters);
                // The preamp could be moved while a profile was active.
                modified = saved.preamp_db != profile.preamp_db;
                profile.name
            }
        });
        Self {
            enabled: saved.enabled,
            preamp_db: saved.preamp_db,
            bands,
            preset: saved.preset.filter(|_| profile.is_none()),
            profile,
            modified,
            effects: saved.effects,
        }
    }
}

/// `filters`, filled up to [`BAND_COUNT`] with bands that do nothing.
fn padded(filters: &[BandFilter]) -> Vec<BandFilter> {
    let mut bands: Vec<BandFilter> = filters.iter().copied().take(MAX_BANDS).collect();
    bands.extend(
        (bands.len()..BAND_COUNT)
            .map(|i| BandFilter::new(FilterKind::Peaking, BAND_FREQUENCIES_HZ[i], OCTAVE_Q, 0.0)),
    );
    bands
}

impl Default for EqSettings {
    fn default() -> Self {
        Saved::default().into()
    }
}

impl EqSettings {
    /// Load a built-in preset; the preamp is set to the headroom it needs to avoid clipping.
    /// The effects stay as they are.
    pub fn apply_preset(&mut self, preset: Preset) {
        let gains = preset.gains_db();
        self.bands = (0..BAND_COUNT)
            .map(|i| BandFilter::layout(i, gains[i]))
            .collect();
        self.preamp_db = headroom_db(&gains);
        self.preset = Some(preset);
        self.profile = None;
        self.modified = false;
    }

    /// Load a correction. The effects stay as they are: an AutoEQ file has none.
    pub fn apply_profile(&mut self, profile: &Profile) {
        self.preamp_db = profile.preamp_db;
        self.bands = padded(&profile.filters);
        self.preset = None;
        self.profile = Some(profile.name.clone());
        self.modified = false;
    }

    fn band_mut(&mut self, band: usize) -> Result<&mut BandFilter, Error> {
        self.bands.get_mut(band).ok_or(Error::NoSuchBand(band))
    }

    /// The filters are no longer the preset they were loaded from.
    fn filters_edited(&mut self) {
        self.preset = None;
        self.edited();
    }

    fn edited(&mut self) {
        self.modified = self.profile.is_some();
    }

    pub fn set_band(&mut self, band: usize, gain_db: f32) -> Result<(), Error> {
        let slot = self.band_mut(band)?;
        slot.gain_db = clamp(gain_db, MAX_GAIN_DB);
        slot.enabled = true;
        self.filters_edited();
        Ok(())
    }

    /// Change what kind of filter a band is, where it sits and how wide it is.
    pub fn set_band_shape(
        &mut self,
        band: usize,
        kind: FilterKind,
        frequency_hz: f32,
        q: f32,
    ) -> Result<(), Error> {
        let slot = self.band_mut(band)?;
        slot.kind = kind;
        slot.frequency_hz = frequency_hz;
        slot.q = q;
        slot.enabled = true;
        slot.sanitize();
        self.filters_edited();
        Ok(())
    }

    pub fn set_preamp(&mut self, gain_db: f32) {
        self.preamp_db = clamp(gain_db, MAX_GAIN_DB);
        self.edited();
    }

    pub fn set_effects(&mut self, mut effects: Effects) {
        effects.sanitize();
        self.effects = effects;
        self.edited();
    }

    /// Bring values read from disk back into range.
    pub fn sanitize(&mut self) {
        self.preamp_db = clamp(self.preamp_db, MAX_PROFILE_GAIN_DB);
        self.bands.truncate(MAX_BANDS);
        if self.bands.len() < BAND_COUNT {
            self.bands = padded(&self.bands);
        }
        self.bands.iter_mut().for_each(BandFilter::sanitize);
        self.effects.sanitize();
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

impl Biquad {
    /// Passes everything unchanged.
    pub const UNITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };
}

impl From<Biquad> for biquad::Coefficients<f64> {
    fn from(b: Biquad) -> Self {
        Self {
            a1: b.a1,
            a2: b.a2,
            b0: b.b0,
            b1: b.b1,
            b2: b.b2,
        }
    }
}

impl BandFilter {
    pub fn coefficients(&self, sample_rate: f64) -> Biquad {
        if !self.enabled {
            return Biquad::UNITY;
        }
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
            FilterKind::LowPass => (
                (1.0 - cos) / 2.0,
                1.0 - cos,
                (1.0 - cos) / 2.0,
                1.0 + alpha,
                -2.0 * cos,
                1.0 - alpha,
            ),
            FilterKind::HighPass => (
                (1.0 + cos) / 2.0,
                -(1.0 + cos),
                (1.0 + cos) / 2.0,
                1.0 + alpha,
                -2.0 * cos,
                1.0 - alpha,
            ),
            FilterKind::BandPass => (alpha, 0.0, -alpha, 1.0 + alpha, -2.0 * cos, 1.0 - alpha),
            FilterKind::Notch => (1.0, -2.0 * cos, 1.0, 1.0 + alpha, -2.0 * cos, 1.0 - alpha),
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
    /// Total response of the equalizer including preamp, in dB (0 when bypassed).
    pub fn response_db(&self, frequency_hz: f64, sample_rate: f64) -> f64 {
        if !self.enabled {
            return 0.0;
        }
        f64::from(self.preamp_db)
            + self
                .bands
                .iter()
                .map(|f| {
                    f.coefficients(sample_rate)
                        .magnitude_db(frequency_hz, sample_rate)
                })
                .sum::<f64>()
    }
}

/// Negative preamp that cancels the largest boost, so a boosted preset cannot clip by itself.
pub fn headroom_db(gains_db: &[f32]) -> f32 {
    let peak = gains_db.iter().copied().fold(0.0_f32, f32::max);
    -peak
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
        assert_eq!(eq.bands[3].gain_db, MAX_GAIN_DB);
        assert_eq!(eq.preset, None);
        assert!(eq.set_band(BAND_COUNT, 1.0).is_err());
        eq.set_band(2, f32::NAN).unwrap();
        assert_eq!(eq.bands[2].gain_db, 0.0);
    }

    #[test]
    fn filter_chain_uses_shelves_at_the_ends() {
        let filters = EqSettings::default().bands;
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
    fn a_profile_fills_the_bands_and_edits_are_remembered() {
        let mut eq = EqSettings::default();
        eq.apply_profile(&Profile {
            name: "Test".into(),
            preamp_db: -15.0,
            filters: vec![BandFilter::new(FilterKind::Peaking, 3_000.0, 2.0, 15.0)],
        });
        eq.sanitize();
        assert_eq!(eq.preamp_db, -15.0);
        assert_eq!(eq.bands.len(), BAND_COUNT);
        assert_eq!(eq.bands[0].frequency_hz, 3_000.0);
        assert_eq!(eq.bands[9].gain_db, 0.0);
        assert!(response(&eq, 3_000.0).abs() < 0.1);
        assert!(!eq.modified);
        eq.set_band_shape(0, FilterKind::HighShelf, 1.0e9, 0.0)
            .unwrap();
        assert!(eq.modified && eq.profile.is_some());
        assert_eq!(eq.bands[0].frequency_hz, FREQUENCY_RANGE_HZ.1);
        assert_eq!(eq.bands[0].q, SHELF_Q);
        eq.apply_preset(Preset::Flat);
        assert!(eq.profile.is_none() && !eq.modified);
    }

    #[test]
    fn reads_the_settings_of_older_versions() {
        let gains: EqSettings = serde_json::from_str(
            r#"{"enabled":false,"gains_db":[1,0,0,0,0,0,0,0,0,2],"preset":null}"#,
        )
        .unwrap();
        assert!(!gains.enabled);
        assert_eq!(gains.bands[0].gain_db, 1.0);
        assert_eq!(gains.bands[9].kind, FilterKind::HighShelf);
        let profile: EqSettings = serde_json::from_str(
            r#"{"preamp_db":-3,"profile":{"name":"HD 600","preamp_db":-3,
                "filters":[{"kind":"Peaking","frequency_hz":2000,"q":1,"gain_db":3}]}}"#,
        )
        .unwrap();
        assert_eq!(profile.profile.as_deref(), Some("HD 600"));
        assert_eq!(profile.bands[0].frequency_hz, 2_000.0);
        assert!(profile.bands[0].enabled && profile.preset.is_none() && !profile.modified);
        let nudged: EqSettings = serde_json::from_str(
            r#"{"preamp_db":-5,"profile":{"name":"a","preamp_db":-3,"filters":[]}}"#,
        )
        .unwrap();
        assert!(nudged.modified);
        let again: EqSettings =
            serde_json::from_str(&serde_json::to_string(&profile).unwrap()).unwrap();
        assert_eq!(again, profile);
    }

    #[test]
    fn pass_filters_cut_where_they_should() {
        let low =
            BandFilter::new(FilterKind::LowPass, 1_000.0, SHELF_Q, 0.0).coefficients(48_000.0);
        assert!(low.magnitude_db(100.0, 48_000.0).abs() < 0.1);
        assert!(low.magnitude_db(10_000.0, 48_000.0) < -35.0);
        let notch = BandFilter::new(FilterKind::Notch, 1_000.0, 2.0, 0.0).coefficients(48_000.0);
        assert!(notch.magnitude_db(1_000.0, 48_000.0) < -60.0);
    }

    #[test]
    fn filters_above_nyquist_stay_stable() {
        let filter = BandFilter::new(FilterKind::Peaking, 20_000.0, 1.0, 6.0);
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
