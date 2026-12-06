//! Audio. M1: equalizer model and presets (shared by the UI now and the DSP chain in M2).

pub mod eq;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("equalizer band {0} does not exist (bands: 0..{max})", max = eq::BAND_COUNT)]
    NoSuchBand(usize),
}
