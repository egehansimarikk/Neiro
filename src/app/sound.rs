//! Sound: the equalizer and effects as the panel edits them, and the presets shared with
//! Kōon DSP — watched, loaded, saved, imported.

use std::{io::Read as _, path::Path, rc::Rc, time::Duration};

use crossbeam::channel::Sender;
use slint::{ComponentHandle, Model as _, ModelRc, SharedString, VecModel};

use crate::{
    audio::{
        autoeq,
        eq::{BandFilter, EqSettings, FilterKind, Preset, Profile},
        fx::Effects,
        shared::{self, SharedPreset},
    },
    platform::portal,
    storage::presets::{PresetDir, Stamp},
    ui::{AppWindow, EffectParam, EffectsData, EqBand, EqState, NoticeKind},
};

use super::{Controller, Msg};

/// An AutoEQ file is a dozen lines.
const MAX_FILE_BYTES: u64 = 64 * 1024;
/// How often the shared directory is looked at.
const SCAN_EVERY: Duration = Duration::from_secs(2);

/// A readable shared preset, by name.
pub(super) type Listed = (String, SharedPreset);

pub(super) struct Sound {
    dir: PresetDir,
    /// The shared presets, as last read.
    presets: Vec<Listed>,
    /// Kept for the window, so that dragging a slider does not rebuild the sliders.
    bands: Rc<VecModel<EqBand>>,
    pub importing: bool,
}

impl Sound {
    pub fn new(dir: PresetDir) -> Self {
        Self {
            dir,
            presets: Vec::new(),
            bands: Rc::new(VecModel::default()),
            importing: false,
        }
    }
}

/// The notice to show instead of a result.
type Failure = (NoticeKind, String);

fn read_profile(path: &Path) -> Result<Profile, Failure> {
    let failed = |err: std::io::Error| (NoticeKind::ImportFailed, err.to_string());
    let mut text = String::new();
    std::fs::File::open(path)
        .map_err(failed)?
        .take(MAX_FILE_BYTES)
        .read_to_string(&mut text)
        .map_err(failed)?;
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    autoeq::parse(&autoeq::name_from_file(&stem), &text).map_err(|err| {
        let kind = match err {
            autoeq::Error::TooManyFilters => NoticeKind::ImportTooMany,
            autoeq::Error::NotParametric | autoeq::Error::BadLine(_) => NoticeKind::ImportFormat,
        };
        (kind, err.to_string())
    })
}

fn read_preset(dir: &PresetDir, name: &str) -> Option<SharedPreset> {
    let text = dir.read(name).ok().flatten()?;
    shared::parse(name, &text)
        .inspect_err(|err| tracing::warn!(name, %err, "skipped a shared preset"))
        .ok()
}

fn read_all(dir: &PresetDir, stamps: &[Stamp]) -> Vec<Listed> {
    stamps
        .iter()
        .filter_map(|s| Some((s.name.clone(), read_preset(dir, &s.name)?)))
        .collect()
}

fn list_now(dir: &PresetDir) -> Vec<Listed> {
    dir.list()
        .map(|stamps| read_all(dir, &stamps))
        .unwrap_or_default()
}

/// Write `eq` as the preset `name`, keeping what an existing file has beyond it.
fn write_preset(dir: &PresetDir, name: &str, eq: &EqSettings) -> anyhow::Result<()> {
    let existing = dir.read(name)?;
    let text = shared::write(existing.as_deref(), eq)?;
    dir.write(name, &text)?;
    Ok(())
}

/// Store a correction under its own name, or the next free one if that is taken by another.
fn add_profile(dir: &PresetDir, mut profile: Profile, effects: Effects) -> anyhow::Result<Profile> {
    let mut eq = EqSettings {
        effects,
        ..EqSettings::default()
    };
    eq.apply_profile(&profile);
    let same = read_preset(dir, &profile.name).is_some_and(|p| p.is_in(&eq));
    if !same {
        profile.name = dir.free_name(&profile.name)?;
        write_preset(dir, &profile.name, &eq)?;
    }
    Ok(profile)
}

/// Move the profiles that 0.1.5 kept in its settings into the shared directory. Returns the
/// names that had to change, or `None` if not all of them are on disk.
fn migrate(dir: &PresetDir, profiles: Vec<Profile>) -> Option<Vec<(String, String)>> {
    let mut renamed = Vec::new();
    for profile in profiles {
        let old = profile.name.clone();
        match add_profile(dir, profile, Effects::default()) {
            Ok(added) if added.name != old => renamed.push((old, added.name)),
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(%err, "could not move an EQ profile to the shared presets");
                return None;
            }
        }
    }
    Some(renamed)
}

/// Runs on the I/O runtime for as long as the app does.
async fn watch(dir: PresetDir, legacy: Vec<Profile>, tx: Sender<Msg>) {
    if !legacy.is_empty() {
        let at = dir.clone();
        let moved = tokio::task::spawn_blocking(move || migrate(&at, legacy)).await;
        if let Ok(Some(renamed)) = moved
            && tx.send(Msg::PresetsMigrated(renamed)).is_err()
        {
            return;
        }
    }
    let mut seen: Option<Vec<Stamp>> = None;
    loop {
        let (at, last) = (dir.clone(), seen.clone());
        let scan = tokio::task::spawn_blocking(move || {
            let stamps = at.list()?;
            let changed = last.as_ref() != Some(&stamps);
            let presets = changed.then(|| read_all(&at, &stamps));
            Ok::<_, std::io::Error>((stamps, presets))
        });
        match scan.await {
            Ok(Ok((stamps, presets))) => {
                seen = Some(stamps);
                // The receiver only disappears when the app is closing.
                if let Some(presets) = presets
                    && tx.send(Msg::Presets(presets)).is_err()
                {
                    return;
                }
            }
            Ok(Err(err)) => tracing::debug!(%err, "could not read the shared presets"),
            Err(_) => return,
        }
        // Windows presets are private. Save, import and delete return the refreshed list.
        if cfg!(target_os = "windows") {
            return;
        }
        tokio::time::sleep(SCAN_EVERY).await;
    }
}

fn band_row(filter: &BandFilter) -> EqBand {
    let hz = filter.frequency_hz;
    let label = if hz >= 999.5 {
        let k = (hz / 100.0).round() / 10.0;
        format!("{k}k")
    } else {
        format!("{}", hz.round())
    };
    EqBand {
        label: label.into(),
        gain: filter.gain_db,
        frequency: hz,
        q: filter.q,
        kind: filter.kind.index() as i32,
        uses_gain: filter.kind.uses_gain(),
    }
}

fn effects_data(fx: &Effects) -> EffectsData {
    EffectsData {
        compressor: fx.compressor.enabled,
        threshold: fx.compressor.threshold_db as f32,
        ratio: fx.compressor.ratio as f32,
        attack: fx.compressor.attack_ms as f32,
        release: fx.compressor.release_ms as f32,
        makeup: fx.compressor.makeup_db as f32,
        tube: fx.tube.enabled,
        drive: fx.tube.drive as f32,
        warmth: fx.tube.warmth as f32,
        reverb: fx.reverb.enabled,
        size: fx.reverb.size as f32,
        damping: fx.reverb.damping as f32,
        mix: fx.reverb.mix as f32,
    }
}

/// Switches arrive as 0 or 1.
fn set_effect(fx: &mut Effects, param: EffectParam, value: f32) {
    let on = value > 0.5;
    let v = f64::from(value);
    match param {
        EffectParam::Compressor => fx.compressor.enabled = on,
        EffectParam::Threshold => fx.compressor.threshold_db = v,
        EffectParam::Ratio => fx.compressor.ratio = v,
        EffectParam::Attack => fx.compressor.attack_ms = v,
        EffectParam::Release => fx.compressor.release_ms = v,
        EffectParam::Makeup => fx.compressor.makeup_db = v,
        EffectParam::Tube => fx.tube.enabled = on,
        EffectParam::Drive => fx.tube.drive = v,
        EffectParam::Warmth => fx.tube.warmth = v,
        EffectParam::Reverb => fx.reverb.enabled = on,
        EffectParam::Size => fx.reverb.size = v,
        EffectParam::Damping => fx.reverb.damping = v,
        EffectParam::Mix => fx.reverb.mix = v,
    }
}

/// SVG path (1000×200 viewbox, 0 dB at y = 100, ±15 dB full scale) of the equalizer's combined
/// response, sampled at log-spaced frequencies from 20 Hz to 20 kHz.
fn response_path(eq: &EqSettings) -> String {
    const POINTS: usize = 160;
    const SAMPLE_RATE: f64 = 48_000.0;
    const RANGE_DB: f64 = 15.0;
    let mut path = String::with_capacity(POINTS * 16);
    for i in 0..POINTS {
        let t = i as f64 / (POINTS - 1) as f64;
        let freq = 20.0 * 1_000f64.powf(t);
        let db = eq.response_db(freq, SAMPLE_RATE).clamp(-RANGE_DB, RANGE_DB);
        let (x, y) = (t * 1000.0, 100.0 - db / RANGE_DB * 95.0);
        let cmd = if i == 0 { 'M' } else { 'L' };
        path.push_str(&format!("{cmd} {x:.1} {y:.1} "));
    }
    path
}

impl Controller {
    pub(super) fn watch_presets(&mut self) {
        let legacy = self.legacy_profiles.clone();
        let tx = self.tx.clone();
        self.runtime
            .spawn(watch(self.sound.dir.clone(), legacy, tx));
    }

    pub(super) fn refresh_eq(&self, window: &AppWindow) {
        let eq = window.global::<EqState>();
        let settings = &self.player.eq;
        let rows: Vec<EqBand> = settings.bands.iter().map(band_row).collect();
        let model = &self.sound.bands;
        if model.row_count() == rows.len() {
            for (i, row) in rows.into_iter().enumerate() {
                if model.row_data(i).as_ref() != Some(&row) {
                    model.set_row_data(i, row);
                }
            }
        } else {
            model.set_vec(rows);
            eq.set_bands(ModelRc::from(Rc::clone(model)));
        }
        eq.set_response_path(response_path(settings).into());
        eq.set_preamp(settings.preamp_db);
        eq.set_preset(settings.preset.map_or(-1, |p| p.index() as i32));
        let listed = settings
            .profile
            .as_ref()
            .and_then(|name| self.sound.presets.iter().position(|(n, _)| n == name));
        eq.set_profile(listed.map_or(-1, |i| i as i32));
        eq.set_profile_name(settings.profile.as_deref().unwrap_or_default().into());
        eq.set_modified(settings.modified);
        eq.set_foreign(listed.is_some_and(|i| self.sound.presets[i].1.foreign));
        eq.set_effects(effects_data(&settings.effects));
        if eq.get_enabled() != settings.enabled {
            eq.set_enabled(settings.enabled);
        }
    }

    pub(super) fn eq_changed(&self) {
        self.player.engine.set_eq(&self.player.eq);
        if let Some(w) = self.window() {
            self.refresh_eq(&w);
        }
    }

    pub(super) fn set_band(&mut self, band: i32, gain: f32) {
        let result = usize::try_from(band)
            .ok()
            .map(|b| self.player.eq.set_band(b, gain));
        if let Some(Ok(())) = result {
            self.eq_changed();
        }
    }

    pub(super) fn set_band_shape(&mut self, band: i32, kind: i32, frequency: f32, q: f32) {
        let kind = usize::try_from(kind)
            .ok()
            .and_then(|k| FilterKind::ALL.get(k));
        let result = usize::try_from(band)
            .ok()
            .zip(kind)
            .map(|(b, &kind)| self.player.eq.set_band_shape(b, kind, frequency, q));
        if let Some(Ok(())) = result {
            self.eq_changed();
        }
    }

    pub(super) fn set_effect(&mut self, param: EffectParam, value: f32) {
        let mut effects = self.player.eq.effects;
        set_effect(&mut effects, param, value);
        self.player.eq.set_effects(effects);
        self.eq_changed();
    }

    pub(super) fn select_preset(&mut self, index: i32) {
        if let Some(preset) = usize::try_from(index).ok().and_then(Preset::from_index) {
            self.player.eq.apply_preset(preset);
            self.eq_changed();
        }
    }

    pub(super) fn select_profile(&mut self, index: i32) {
        let preset = usize::try_from(index)
            .ok()
            .and_then(|i| self.sound.presets.get(i));
        if let Some((_, preset)) = preset {
            preset.apply_to(&mut self.player.eq);
            self.eq_changed();
        }
    }

    /// The directory changed, or was read for the first time. A loaded preset that has not been
    /// edited here follows its file.
    pub(super) fn on_presets(&mut self, presets: Vec<Listed>) {
        self.sound.presets = presets;
        let eq = &mut self.player.eq;
        if let Some(name) = eq.profile.clone() {
            match self.sound.presets.iter().find(|(n, _)| *n == name) {
                Some((_, preset)) if !eq.modified && !preset.is_in(eq) => preset.apply_to(eq),
                Some(_) => {}
                // Deleted elsewhere: the sound stays, the name goes.
                None => {
                    eq.profile = None;
                    eq.modified = false;
                }
            }
        }
        self.eq_changed();
    }

    pub(super) fn on_presets_migrated(&mut self, renamed: Vec<(String, String)>) {
        self.legacy_profiles.clear();
        if let Some((_, new)) = renamed
            .into_iter()
            .find(|(old, _)| self.player.eq.profile.as_ref() == Some(old))
        {
            self.player.eq.profile = Some(new);
        }
    }

    /// Write the current sound over the loaded preset, or (`name`) as a new one.
    pub(super) fn save_preset(&mut self, name: Option<String>) {
        let dir = self.sound.dir.clone();
        let eq = self.player.eq.clone();
        self.spawn(async move {
            let saved = tokio::task::spawn_blocking(move || {
                let name = match name {
                    Some(wanted) => dir.free_name(&wanted)?,
                    None => eq
                        .profile
                        .clone()
                        .ok_or_else(|| anyhow::anyhow!("no preset is loaded"))?,
                };
                write_preset(&dir, &name, &eq)?;
                anyhow::Ok((name, list_now(&dir)))
            })
            .await;
            match saved {
                Ok(Ok((name, presets))) => Msg::PresetSaved { name, presets },
                Ok(Err(err)) => Msg::Failed(NoticeKind::PresetFailed, err.to_string()),
                Err(err) => Msg::Failed(NoticeKind::PresetFailed, err.to_string()),
            }
        });
    }

    pub(super) fn on_preset_saved(&mut self, name: String, presets: Vec<Listed>) {
        let eq = &mut self.player.eq;
        // It may have been edited again while it was being written.
        eq.modified = !presets.iter().any(|(n, p)| *n == name && p.is_in(eq));
        eq.profile = Some(name);
        eq.preset = None;
        self.sound.presets = presets;
        self.eq_changed();
    }

    /// Delete the loaded preset's file; Kōon DSP loses it too.
    pub(super) fn delete_preset(&mut self) {
        let Some(name) = self.player.eq.profile.clone() else {
            return;
        };
        let dir = self.sound.dir.clone();
        // As when a profile was removed before: the correction is off.
        self.player.eq.apply_preset(Preset::Flat);
        self.eq_changed();
        self.spawn(async move {
            let removed = tokio::task::spawn_blocking(move || {
                dir.remove(&name)?;
                Ok::<_, std::io::Error>(list_now(&dir))
            })
            .await;
            match removed {
                Ok(Ok(presets)) => Msg::Presets(presets),
                Ok(Err(err)) => Msg::Failed(NoticeKind::PresetFailed, err.to_string()),
                Err(err) => Msg::Failed(NoticeKind::PresetFailed, err.to_string()),
            }
        });
    }

    /// `title` is the (translated) title of the file dialog.
    pub(super) fn import_profile(&mut self, title: String) {
        if std::mem::replace(&mut self.sound.importing, true) {
            return;
        }
        let dir = self.sound.dir.clone();
        let effects = self.player.eq.effects;
        self.spawn(async move {
            let path = match portal::pick_file(&title).await {
                Ok(Some(path)) => path,
                Ok(None) => return Msg::ImportDone(None),
                Err(err) => return Msg::Failed(NoticeKind::ImportFailed, err.to_string()),
            };
            let imported = tokio::task::spawn_blocking(move || {
                let profile = read_profile(&path)?;
                let profile = add_profile(&dir, profile, effects)
                    .map_err(|err| (NoticeKind::PresetFailed, err.to_string()))?;
                Ok::<_, Failure>((profile, list_now(&dir)))
            })
            .await;
            match imported {
                Ok(Ok(imported)) => Msg::ImportDone(Some(imported)),
                Ok(Err((kind, detail))) => Msg::Failed(kind, detail),
                Err(err) => Msg::Failed(NoticeKind::ImportFailed, err.to_string()),
            }
        });
    }

    pub(super) fn on_import_done(&mut self, imported: Option<(Profile, Vec<Listed>)>) {
        self.sound.importing = false;
        let Some((profile, presets)) = imported else {
            return;
        };
        self.sound.presets = presets;
        self.player.eq.apply_profile(&profile);
        self.eq_changed();
    }

    pub(super) fn show_preset_names(&self) {
        let Some(window) = self.window() else { return };
        let names: Vec<SharedString> = self
            .sound
            .presets
            .iter()
            .map(|(n, _)| n.as_str().into())
            .collect();
        window
            .global::<EqState>()
            .set_presets(ModelRc::new(VecModel::from(names)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> (std::path::PathBuf, PresetDir) {
        let root = std::env::temp_dir().join(format!("neiro-{name}-{}", std::process::id()));
        (root.clone(), PresetDir::new(root.join("profiles")))
    }

    fn profile(gain: f32) -> Profile {
        Profile {
            name: "HD 600".into(),
            preamp_db: -3.0,
            filters: vec![BandFilter::new(FilterKind::Peaking, 2_000.0, 1.0, gain)],
        }
    }

    #[test]
    fn old_profiles_move_to_the_shared_directory_without_replacing_others() {
        let (root, dir) = dir("migrate");
        assert_eq!(migrate(&dir, vec![profile(3.0)]), Some(Vec::new()));
        // Again, as after an interrupted run.
        assert_eq!(migrate(&dir, vec![profile(3.0)]), Some(Vec::new()));
        // Another correction of the same name, such as one made with Kōon DSP, stays.
        assert_eq!(
            migrate(&dir, vec![profile(4.0)]),
            Some(vec![("HD 600".into(), "HD 600 (2)".into())])
        );
        let listed = list_now(&dir);
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].1.profile.filters[0].gain_db, 3.0);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn labels_bands_by_frequency() {
        let label = |hz| band_row(&BandFilter::new(FilterKind::Peaking, hz, 1.0, 0.0)).label;
        assert_eq!(label(31.0), "31");
        assert_eq!(label(1_000.0), "1k");
        assert_eq!(label(2_200.0), "2.2k");
        assert_eq!(label(16_000.0), "16k");
    }
}
