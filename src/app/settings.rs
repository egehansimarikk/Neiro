//! What Neiro remembers between runs, and keeping the database in step with it.

use serde::{Deserialize, Serialize};
use slint::ComponentHandle;

use crate::{
    audio::{
        MAX_CROSSFADE_SECS,
        eq::{EqSettings, Profile},
    },
    player::RepeatMode,
    ui::{AppState, AppWindow, PlayerState},
};

use super::Controller;

/// Database key.
pub(super) const KEY: &str = "settings";
/// Imported EQ profiles kept; the oldest goes first.
pub(super) const MAX_PROFILES: usize = 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Settings {
    pub volume: f32,
    pub muted: bool,
    pub crossfade: f32,
    pub output_device: Option<String>,
    pub repeat: RepeatMode,
    pub eq: EqSettings,
    pub profiles: Vec<Profile>,
    /// 0 = system, 1 = English, 2 = Türkçe, 3 = Deutsch.
    pub language: i32,
    /// 0 = system, 1 = light, 2 = dark.
    pub theme_mode: i32,
    pub dynamic_color: bool,
    pub rail_expanded: bool,
    /// Spectrum bars in the Now Playing view.
    pub visualizer: bool,
    pub tray: bool,
    /// Closing the window hides it, while the tray icon is there.
    pub close_to_tray: bool,
    pub start_minimized: bool,
    /// The most the cached audio may take, in MiB.
    pub cache_limit_mb: i32,
    /// Download the songs coming up in the queue ahead.
    pub prefetch: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            volume: 0.7,
            muted: false,
            crossfade: 0.0,
            output_device: None,
            repeat: RepeatMode::Off,
            eq: EqSettings::default(),
            profiles: Vec::new(),
            language: 0,
            theme_mode: 2,
            dynamic_color: true,
            rail_expanded: true,
            visualizer: true,
            tray: false,
            close_to_tray: false,
            start_minimized: false,
            cache_limit_mb: 2048,
            prefetch: true,
        }
    }
}

impl Settings {
    /// Bring values read from disk back into range.
    pub fn sanitize(&mut self) {
        let unit = |v: f32, max: f32, fallback: f32| {
            if v.is_finite() {
                v.clamp(0.0, max)
            } else {
                fallback
            }
        };
        self.volume = unit(self.volume, 1.0, 0.7);
        self.crossfade = unit(self.crossfade, MAX_CROSSFADE_SECS, 0.0);
        self.language = self.language.clamp(0, 3);
        self.theme_mode = self.theme_mode.clamp(0, 2);
        self.cache_limit_mb = self.cache_limit_mb.clamp(512, 10 * 1024);
        self.eq.sanitize();
        self.profiles.truncate(MAX_PROFILES);
        for profile in &mut self.profiles {
            profile.sanitize();
        }
        // The active profile is always one of the listed ones.
        if let Some(active) = &self.eq.profile
            && !self.profiles.iter().any(|p| p.name == active.name)
        {
            self.profiles.push(active.clone());
        }
    }
}

impl Controller {
    /// Put the saved settings into the engine and the window. Called once, before it is shown.
    pub(super) fn apply_settings(&mut self, window: &AppWindow) {
        let settings = self.saved.clone();
        let app = window.global::<AppState>();
        app.set_language(settings.language);
        app.set_theme_mode(settings.theme_mode);
        app.set_dynamic_color(settings.dynamic_color);
        app.set_rail_expanded(settings.rail_expanded);
        app.set_visualizer(settings.visualizer);
        app.set_tray_enabled(settings.tray);
        app.set_close_to_tray(settings.close_to_tray);
        app.set_start_minimized(settings.start_minimized);
        self.dynamic_color = settings.dynamic_color;

        app.set_cache_limit_mb(settings.cache_limit_mb);
        app.set_prefetch(settings.prefetch);
        // Before anything is written to the cache.
        self.offline.limit_mb = settings.cache_limit_mb;
        if let Some(cache) = &self.cache {
            let mib = u64::try_from(settings.cache_limit_mb).unwrap_or(0);
            cache.set_audio_limit(mib * 1024 * 1024);
        }

        self.player.volume = settings.volume;
        self.player.muted = settings.muted;
        self.apply_volume();
        self.player.engine.set_crossfade(settings.crossfade);
        window
            .global::<PlayerState>()
            .set_crossfade(settings.crossfade);
        self.player.queue.set_repeat(settings.repeat);
        if let Some(device) = &settings.output_device {
            self.player.restore_device(device.clone());
        }
        self.player.eq = settings.eq;
        self.profiles = settings.profiles;
        self.player.engine.set_eq(&self.player.eq);
    }

    fn snapshot(&self, window: &AppWindow) -> Settings {
        let app = window.global::<AppState>();
        Settings {
            volume: self.player.volume,
            muted: self.player.muted,
            crossfade: window.global::<PlayerState>().get_crossfade(),
            output_device: self.player.device().map(str::to_owned),
            repeat: self.player.queue.repeat(),
            eq: self.player.eq.clone(),
            profiles: self.profiles.clone(),
            language: app.get_language(),
            theme_mode: app.get_theme_mode(),
            dynamic_color: app.get_dynamic_color(),
            rail_expanded: app.get_rail_expanded(),
            visualizer: app.get_visualizer(),
            tray: app.get_tray_enabled(),
            close_to_tray: app.get_close_to_tray(),
            start_minimized: app.get_start_minimized(),
            cache_limit_mb: app.get_cache_limit_mb(),
            prefetch: app.get_prefetch(),
        }
    }

    /// Hand anything that changed to the storage thread (which coalesces bursts).
    pub(super) fn save_settings(&mut self) {
        let Some(window) = self.window() else { return };
        let now = self.snapshot(&window);
        if now != self.saved {
            self.saved.clone_from(&now);
            if let Some(writer) = &self.writer {
                writer.save(now);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::audio::eq::Preset;

    use super::*;

    #[test]
    fn missing_fields_take_defaults_and_bad_values_are_repaired() {
        let mut settings: Settings = serde_json::from_str(
            r#"{ "volume": 7.0, "language": 9, "eq": { "preset": "BassBoost" } }"#,
        )
        .unwrap();
        settings.sanitize();
        assert_eq!(settings.volume, 1.0);
        assert_eq!(settings.language, 3);
        assert_eq!(settings.eq.preset, Some(Preset::BassBoost));
        assert!(settings.rail_expanded && settings.eq.enabled);
        // Settings from before the tray: the visualizer is on, the tray stays out of the way.
        assert!(settings.visualizer);
        assert!(!settings.tray && !settings.close_to_tray && !settings.start_minimized);
    }

    #[test]
    fn an_active_profile_is_listed() {
        let mut settings = Settings::default();
        settings.eq.apply_profile(Profile {
            name: "Mine".into(),
            preamp_db: -3.0,
            filters: Vec::new(),
        });
        let text = serde_json::to_string(&settings).unwrap();
        let mut again: Settings = serde_json::from_str(&text).unwrap();
        again.sanitize();
        assert_eq!(again.profiles.len(), 1);
        assert_eq!(again.eq, settings.eq);
    }
}
