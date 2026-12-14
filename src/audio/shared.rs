//! The preset files shared with Kōon DSP: TOML, one preset each, in the form its daemon reads
//! (`preamp_db`, `filters`, `effects`). Pure text in and out.
//!
//! Kōon DSP knows effects Neiro does not (graphic EQ, convolver, crossfeed, …). Writing over a
//! file keeps them, and anything else not understood here.

use serde::{Deserialize, Serialize};
use toml::{Table, Value};

use super::{
    eq::{BandFilter, EqSettings, FilterKind, MAX_BANDS, Profile},
    fx::Effects,
};

/// Effects Neiro cannot apply; a preset with one of them on sounds different here.
const FOREIGN: [&str; 7] = [
    "graphic",
    "ddc",
    "bass",
    "convolver",
    "stereo",
    "crossfeed",
    "liveprog",
];

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("not a preset: {0}")]
    Read(#[from] toml::de::Error),
    #[error("could not write the preset: {0}")]
    Write(#[from] toml::ser::Error),
    #[error("the preset has more than {MAX_BANDS} filters")]
    TooManyFilters,
}

/// A preset as read from a shared file.
#[derive(Debug, Clone, PartialEq)]
pub struct SharedPreset {
    pub profile: Profile,
    pub effects: Effects,
    /// Has an effect switched on that only Kōon DSP applies.
    pub foreign: bool,
}

impl SharedPreset {
    /// Put the whole preset, effects included, into `eq`.
    pub fn apply_to(&self, eq: &mut EqSettings) {
        eq.apply_profile(&self.profile);
        eq.effects = self.effects;
    }

    /// Whether `eq` already sounds like this preset.
    pub fn is_in(&self, eq: &EqSettings) -> bool {
        let mut other = eq.clone();
        self.apply_to(&mut other);
        (other.preamp_db, &other.bands, other.effects) == (eq.preamp_db, &eq.bands, eq.effects)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum FileKind {
    Peaking,
    LowShelf,
    HighShelf,
    LowPass,
    HighPass,
    BandPass,
    Notch,
}

fn on() -> bool {
    true
}

#[derive(Serialize, Deserialize)]
struct FileFilter {
    #[serde(default = "on")]
    enabled: bool,
    kind: FileKind,
    freq: f64,
    #[serde(default)]
    gain_db: f64,
    q: f64,
}

#[derive(Deserialize)]
struct File {
    #[serde(default)]
    preamp_db: f64,
    #[serde(default)]
    filters: Vec<FileFilter>,
    #[serde(default)]
    effects: Effects,
}

impl From<FileFilter> for BandFilter {
    fn from(f: FileFilter) -> Self {
        let kind = match f.kind {
            FileKind::Peaking => FilterKind::Peaking,
            FileKind::LowShelf => FilterKind::LowShelf,
            FileKind::HighShelf => FilterKind::HighShelf,
            FileKind::LowPass => FilterKind::LowPass,
            FileKind::HighPass => FilterKind::HighPass,
            FileKind::BandPass => FilterKind::BandPass,
            FileKind::Notch => FilterKind::Notch,
        };
        Self {
            enabled: f.enabled,
            ..BandFilter::new(kind, f.freq as f32, f.q as f32, f.gain_db as f32)
        }
    }
}

/// `f32` values written as the short numbers they were typed as (1.4, not 1.399999976), which
/// read back as exactly the same `f32`.
fn tidy(value: f32) -> f64 {
    value
        .to_string()
        .parse()
        .unwrap_or_else(|_| f64::from(value))
}

impl From<&BandFilter> for FileFilter {
    fn from(f: &BandFilter) -> Self {
        let kind = match f.kind {
            FilterKind::Peaking => FileKind::Peaking,
            FilterKind::LowShelf => FileKind::LowShelf,
            FilterKind::HighShelf => FileKind::HighShelf,
            FilterKind::LowPass => FileKind::LowPass,
            FilterKind::HighPass => FileKind::HighPass,
            FilterKind::BandPass => FileKind::BandPass,
            FilterKind::Notch => FileKind::Notch,
        };
        Self {
            enabled: f.enabled,
            kind,
            freq: tidy(f.frequency_hz),
            gain_db: tidy(f.gain_db),
            q: tidy(f.q),
        }
    }
}

fn is_on(effects: Option<&Value>, name: &str) -> bool {
    effects
        .and_then(|e| e.get(name))
        .and_then(|e| e.get("enabled"))
        .and_then(Value::as_bool)
        == Some(true)
}

pub fn parse(name: &str, text: &str) -> Result<SharedPreset, Error> {
    let table: Table = toml::from_str(text)?;
    let foreign = FOREIGN
        .iter()
        .any(|effect| is_on(table.get("effects"), effect));
    let file: File = Value::Table(table).try_into()?;
    let mut profile = Profile {
        name: name.to_owned(),
        preamp_db: file.preamp_db as f32,
        filters: file.filters.into_iter().map(Into::into).collect(),
    };
    profile.sanitize();
    let mut effects = file.effects;
    effects.sanitize();
    Ok(SharedPreset {
        profile,
        effects,
        foreign,
    })
}

/// `bands` without the do-nothing bands that only fill the panel up.
fn worth_writing(bands: &[BandFilter]) -> &[BandFilter] {
    let mut eq = EqSettings::default();
    eq.apply_profile(&Profile {
        name: String::new(),
        preamp_db: 0.0,
        filters: Vec::new(),
    });
    let mut len = bands.len();
    while len > 0 && eq.bands.get(len - 1) == bands.get(len - 1) {
        len -= 1;
    }
    &bands[..len]
}

/// The text of the preset file for `eq`, written over `existing` if there is one.
pub fn write(existing: Option<&str>, eq: &EqSettings) -> Result<String, Error> {
    let mut table: Table = match existing {
        Some(text) => toml::from_str(text)?,
        None => Table::new(),
    };
    let listed = table.get("filters").and_then(Value::as_array);
    if listed.is_some_and(|f| f.len() > MAX_BANDS) {
        return Err(Error::TooManyFilters);
    }
    table.insert("preamp_db".into(), tidy(eq.preamp_db).into());
    let filters: Vec<FileFilter> = worth_writing(&eq.bands).iter().map(Into::into).collect();
    table.insert("filters".into(), Value::try_from(filters)?);
    // A preset without effects stays without them.
    if eq.effects != Effects::default() || table.contains_key("effects") {
        let mut effects = match table.remove("effects") {
            Some(Value::Table(effects)) => effects,
            _ => Table::new(),
        };
        if let Value::Table(ours) = Value::try_from(eq.effects)? {
            for (name, value) in ours {
                match (effects.get_mut(&name), value) {
                    // Key by key: a newer Kōon DSP may have settings unknown here.
                    (Some(Value::Table(theirs)), Value::Table(ours)) => theirs.extend(ours),
                    (_, value) => {
                        effects.insert(name, value);
                    }
                }
            }
        }
        table.insert("effects".into(), Value::Table(effects));
    }
    Ok(toml::to_string_pretty(&table)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::eq::Preset;

    const KOON: &str = r#"
preamp_db = -4.5
note = "kept"

[[filters]]
kind = "low_shelf"
freq = 105.0
gain_db = 4.0
q = 0.7

[[filters]]
enabled = false
kind = "high_pass"
freq = 20.0
q = 0.7

[effects.tube]
enabled = true
drive = 0.4

[effects.crossfeed]
enabled = true
"#;

    #[test]
    fn reads_a_koon_dsp_profile() {
        let preset = parse("Mine", KOON).unwrap();
        assert_eq!(preset.profile.preamp_db, -4.5);
        assert_eq!(preset.profile.filters.len(), 2);
        assert_eq!(preset.profile.filters[0].kind, FilterKind::LowShelf);
        assert!(!preset.profile.filters[1].enabled);
        assert!(preset.effects.tube.enabled && preset.foreign);
        assert_eq!(preset.effects.tube.drive, 0.4);
        assert!(parse("x", "filters = 3").is_err());
    }

    #[test]
    fn writing_keeps_what_it_does_not_understand() {
        let mut eq = EqSettings::default();
        parse("Mine", KOON).unwrap().apply_to(&mut eq);
        eq.set_band(0, 2.0).unwrap();
        eq.effects.reverb.enabled = true;
        let text = write(Some(KOON), &eq).unwrap();
        assert!(text.contains("note = \"kept\""), "{text}");
        let again = parse("Mine", &text).unwrap();
        assert!(again.foreign && again.effects.reverb.enabled);
        // The filler bands of the panel are not written.
        assert_eq!(again.profile.filters.len(), 2);
        assert_eq!(again.profile.filters[0].gain_db, 2.0);
        assert!(again.is_in(&eq), "{text}");
    }

    #[test]
    fn a_preset_without_effects_has_no_effects_table() {
        let mut eq = EqSettings::default();
        eq.apply_preset(Preset::BassBoost);
        let text = write(None, &eq).unwrap();
        assert!(!text.contains("effects"), "{text}");
        assert!(text.contains("kind = \"low_shelf\""));
        assert!(parse("b", &text).unwrap().is_in(&eq));
    }
}
