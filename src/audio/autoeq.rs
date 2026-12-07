//! Reads the parametric EQ text that AutoEQ and Equalizer APO write
//! (`ParametricEQ.txt` and `FixedBandEQ.txt`):
//!
//! ```text
//! Preamp: -6.2 dB
//! Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70
//! Filter 2: ON PK Fc 2200 Hz Gain -3.1 dB Q 1.80
//! ```

use super::eq::{
    BAND_COUNT, BandFilter, EqSettings, FilterKind, MAX_PROFILE_GAIN_DB, Profile, SHELF_Q,
};

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("not a parametric EQ file")]
    NotParametric,
    #[error("more than {BAND_COUNT} filters")]
    TooManyFilters,
    #[error("line {0}: unsupported or malformed filter")]
    BadLine(usize),
}

/// The word after `key`, as a finite number.
fn number_after(words: &[&str], key: &str) -> Option<f32> {
    let at = words.iter().position(|w| w.eq_ignore_ascii_case(key))?;
    words
        .get(at + 1)?
        .parse()
        .ok()
        .filter(|n: &f32| n.is_finite())
}

/// `None` for a filter that is switched off or empty.
fn filter(words: &[&str], line: usize) -> Result<Option<BandFilter>, Error> {
    let bad = Error::BadLine(line);
    let state = words
        .iter()
        .position(|w| w.eq_ignore_ascii_case("ON") || w.eq_ignore_ascii_case("OFF"))
        .ok_or(bad.clone())?;
    if words[state].eq_ignore_ascii_case("OFF") {
        return Ok(None);
    }
    let kind = match words.get(state + 1).map(|k| k.to_ascii_uppercase()) {
        Some(k) => match k.as_str() {
            "NONE" => return Ok(None),
            "PK" | "PEQ" => FilterKind::Peaking,
            "LS" | "LSC" | "LSQ" => FilterKind::LowShelf,
            "HS" | "HSC" | "HSQ" => FilterKind::HighShelf,
            _ => return Err(bad),
        },
        None => return Err(bad),
    };
    let frequency_hz = number_after(words, "Fc").ok_or(bad.clone())?;
    let gain_db = number_after(words, "Gain").ok_or(bad.clone())?;
    // A shelf may be written without a Q.
    let q = match number_after(words, "Q") {
        Some(q) => q,
        None if kind != FilterKind::Peaking => SHELF_Q,
        None => return Err(bad),
    };
    let in_range = (10.0..=24_000.0).contains(&frequency_hz)
        && (0.05..=50.0).contains(&q)
        && gain_db.abs() <= MAX_PROFILE_GAIN_DB;
    if !in_range {
        return Err(bad);
    }
    Ok(Some(BandFilter {
        kind,
        frequency_hz,
        q,
        gain_db,
    }))
}

pub fn parse(name: &str, text: &str) -> Result<Profile, Error> {
    let mut preamp = None;
    let mut filters = Vec::new();
    for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let Some(first) = words.first() else { continue };
        if first.eq_ignore_ascii_case("Preamp:") {
            preamp = number_after(&words, "Preamp:");
        } else if first.eq_ignore_ascii_case("Filter") || first.eq_ignore_ascii_case("Filter:") {
            filters.extend(filter(&words, index + 1)?);
        }
        // Comments and other Equalizer APO commands are not ours to interpret.
    }
    if filters.is_empty() {
        return Err(Error::NotParametric);
    }
    if filters.len() > BAND_COUNT {
        return Err(Error::TooManyFilters);
    }
    let mut profile = Profile {
        name: name.to_owned(),
        preamp_db: 0.0,
        filters,
    };
    profile.preamp_db = preamp.unwrap_or_else(|| headroom(&profile));
    profile.sanitize();
    Ok(profile)
}

/// A preamp that cancels the largest boost, for files that give none.
fn headroom(profile: &Profile) -> f32 {
    let mut eq = EqSettings::default();
    eq.apply_profile(profile.clone());
    let peak = (0..200)
        .map(|i| 20.0 * 1_000f64.powf(f64::from(i) / 199.0))
        .map(|f| eq.response_db(f, 48_000.0))
        .fold(0.0, f64::max);
    -peak as f32
}

/// "HD 600 ParametricEQ.txt" → "HD 600".
pub fn name_from_file(stem: &str) -> String {
    let name = ["ParametricEQ", "FixedBandEQ"]
        .iter()
        .find_map(|suffix| stem.strip_suffix(suffix))
        .unwrap_or(stem)
        .trim_matches([' ', '-', '_']);
    let name = if name.is_empty() { stem } else { name };
    name.chars().take(48).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\u{feff}Preamp: -6.2 dB\r\n\
        Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\r\n\
        Filter 2: ON PK Fc 2200 Hz Gain -3.1 dB Q 1.80\r\n\
        Filter 3: OFF PK Fc 100 Hz Gain 9 dB Q 1\r\n\
        Filter 4: ON None\r\n\
        # a comment\r\n\
        Filter 5: ON HSC Fc 10000 Hz Gain -2 dB\r\n";

    #[test]
    fn reads_a_parametric_file() {
        let profile = parse("Test", SAMPLE).unwrap();
        assert_eq!(profile.preamp_db, -6.2);
        let kinds: Vec<_> = profile.filters.iter().map(|f| f.kind).collect();
        assert_eq!(
            kinds,
            [
                FilterKind::LowShelf,
                FilterKind::Peaking,
                FilterKind::HighShelf
            ]
        );
        assert_eq!(profile.filters[1].frequency_hz, 2200.0);
        assert_eq!(profile.filters[1].q, 1.8);
        assert_eq!(profile.filters[2].q, SHELF_Q);
    }

    #[test]
    fn derives_a_missing_preamp_from_the_boost() {
        let profile = parse("T", "Filter 1: ON PK Fc 1000 Hz Gain 6 dB Q 1.41").unwrap();
        assert!((profile.preamp_db + 6.0).abs() < 0.1, "{profile:?}");
    }

    #[test]
    fn refuses_what_it_cannot_apply() {
        assert_eq!(
            parse("T", "GraphicEQ: 20 -6; 21 -5.9"),
            Err(Error::NotParametric)
        );
        assert_eq!(parse("T", ""), Err(Error::NotParametric));
        assert_eq!(
            parse("T", "Preamp: 0 dB\nFilter 1: ON LP Fc 100 Hz"),
            Err(Error::BadLine(2))
        );
        assert_eq!(
            parse("T", "Filter 1: ON PK Fc nan Hz Gain 1 dB Q 1"),
            Err(Error::BadLine(1))
        );
        let eleven = "Filter 1: ON PK Fc 100 Hz Gain 1 dB Q 1\n".repeat(11);
        assert_eq!(parse("T", &eleven), Err(Error::TooManyFilters));
    }

    #[test]
    fn names_profiles_after_their_file() {
        assert_eq!(name_from_file("HD 600 ParametricEQ"), "HD 600");
        assert_eq!(name_from_file("x_FixedBandEQ"), "x");
        assert_eq!(name_from_file("ParametricEQ"), "ParametricEQ");
    }
}
