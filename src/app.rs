//! UI controller. Lives on the UI thread only: owns the window handle, the (mock) catalogue and
//! playback, EQ settings and theming, and keeps the Slint globals in sync with them.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use slint::{ComponentHandle, Image, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::{
    audio::eq::{BAND_COUNT, BAND_LABELS, EqSettings, MAX_GAIN_DB, MIN_GAIN_DB, Preset},
    ui::{
        self, AppState, AppWindow, CardData, CardKind, EqBand, EqState, LyricLine, PlayerState,
        SearchFilter, TrackData,
        mock::{Catalog, Collection, CollectionKind},
        player_mock::{MockPlayback, TickEvent},
        theme::ThemeEngine,
    },
};

/// Position updates per second while playing.
const TICK: Duration = Duration::from_millis(100);
const WAVEFORM_BARS: usize = 96;
const QUICK_PICKS: usize = 12;
/// Settings → Language: 0 = system, 1 = English, 2 = Türkçe.
const LANGUAGES: [&str; 2] = ["en", "tr"];
/// Placeholder outputs until the cpal engine enumerates real devices (M2).
const MOCK_DEVICES: [&str; 3] = [
    "Default output (PipeWire)",
    "Built-in Audio Analog Stereo",
    "USB DAC",
];

/// Wayland `app_id` / X11 WM_CLASS; matches `io.github.egehansimarikk.neiro.desktop`.
const APP_ID: &str = "io.github.egehansimarikk.neiro";

pub fn run() -> anyhow::Result<()> {
    let window = AppWindow::new().context("failed to create the main window")?;
    // Needs the platform (created with the first window) and must happen before the window is shown.
    slint::set_xdg_app_id(APP_ID).context("could not set the Wayland app id")?;
    let controller = Controller::new(&window);
    let controller = Rc::new(RefCell::new(controller));

    controller.borrow().init_ui(&window);
    wire_callbacks(&window, &controller);
    apply_language(0);

    // Drive the mock playback clock. Kept alive until `run` returns.
    let ticker = Timer::default();
    {
        let controller = Rc::clone(&controller);
        ticker.start(TimerMode::Repeated, TICK, move || {
            if let Ok(mut c) = controller.try_borrow_mut() {
                c.tick();
            }
        });
    }

    window.run().context("the UI event loop failed")?;
    Ok(())
}

struct Controller {
    window: slint::Weak<AppWindow>,
    catalog: Catalog,
    images: HashMap<String, Image>,
    playback: MockPlayback,
    eq: EqSettings,
    liked: HashSet<usize>,
    theme: ThemeEngine,
    dynamic_color: bool,
    query: String,
    filter: SearchFilter,
    last_tick: Instant,
}

impl Controller {
    fn new(window: &AppWindow) -> Self {
        let catalog = Catalog::generate();
        let images = catalog_images(&catalog);
        let durations = catalog.tracks.iter().map(|t| t.duration_secs).collect();
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        Self {
            window: window.as_weak(),
            playback: MockPlayback::new(durations, seed),
            liked: [0, 2, 6, 9, 12]
                .into_iter()
                .filter(|&i| i < catalog.tracks.len())
                .collect(),
            catalog,
            images,
            eq: EqSettings::default(),
            theme: ThemeEngine::new(window),
            dynamic_color: true,
            query: String::new(),
            filter: SearchFilter::All,
            last_tick: Instant::now(),
        }
    }

    fn window(&self) -> Option<AppWindow> {
        self.window.upgrade()
    }

    // ── Conversions ─────────────────────────────────────────────────────────

    fn track_data(&self, index: usize) -> TrackData {
        let Some(t) = self.catalog.tracks.get(index) else {
            return TrackData::default();
        };
        TrackData {
            id: t.id.as_str().into(),
            title: t.title.into(),
            artist: t.artist.into(),
            album: t.album.into(),
            duration: ui::format_time(f64::from(t.duration_secs)).into(),
            cover: self
                .images
                .get(&format!("album:{}", t.album))
                .cloned()
                .unwrap_or_default(),
            explicit: t.explicit,
            liked: self.liked.contains(&index),
        }
    }

    fn card_data(&self, c: &Collection) -> CardData {
        CardData {
            id: c.id.as_str().into(),
            title: c.title.as_str().into(),
            subtitle: c.subtitle.as_str().into(),
            cover: self.images.get(&c.id).cloned().unwrap_or_default(),
            kind: match c.kind {
                CollectionKind::Album => CardKind::Album,
                CollectionKind::Playlist => CardKind::Playlist,
                CollectionKind::Artist => CardKind::Artist,
                CollectionKind::Mix => CardKind::Mix,
            },
        }
    }

    fn tracks_model(&self, indices: impl IntoIterator<Item = usize>) -> ModelRc<TrackData> {
        let rows: Vec<TrackData> = indices.into_iter().map(|i| self.track_data(i)).collect();
        ModelRc::new(VecModel::from(rows))
    }

    fn cards_model<'a>(&self, cols: impl IntoIterator<Item = &'a Collection>) -> ModelRc<CardData> {
        let rows: Vec<CardData> = cols.into_iter().map(|c| self.card_data(c)).collect();
        ModelRc::new(VecModel::from(rows))
    }

    // ── Initial population ──────────────────────────────────────────────────

    fn init_ui(&self, window: &AppWindow) {
        self.theme.set_brand_now();
        let c = &self.catalog;
        let app = window.global::<AppState>();
        if let Some(hero) = c.mixes.first() {
            app.set_hero(self.card_data(hero));
        }
        app.set_quick_picks(self.tracks_model(c.radio_for(0).into_iter().take(QUICK_PICKS)));
        app.set_listen_again(
            self.cards_model(c.albums.iter().take(3).chain(c.playlists.iter().take(3))),
        );
        app.set_mixes(self.cards_model(&c.mixes));
        app.set_new_releases(self.cards_model(c.albums.iter().rev()));
        app.set_library_playlists(self.cards_model(c.playlists.iter().chain(&c.mixes)));
        app.set_library_albums(self.cards_model(&c.albums));
        self.refresh_liked(window);

        let player = window.global::<PlayerState>();
        let devices: Vec<SharedString> = MOCK_DEVICES.iter().map(|d| (*d).into()).collect();
        player.set_devices(ModelRc::new(VecModel::from(devices)));
        player.set_telemetry_mock(true);
        self.refresh_player(window);

        let eq = window.global::<EqState>();
        eq.set_min_gain(MIN_GAIN_DB);
        eq.set_max_gain(MAX_GAIN_DB);
        self.refresh_eq(window);
    }

    // ── Refreshers ──────────────────────────────────────────────────────────

    fn refresh_liked(&self, window: &AppWindow) {
        let mut liked: Vec<usize> = self.liked.iter().copied().collect();
        liked.sort_unstable();
        window
            .global::<AppState>()
            .set_liked_songs(self.tracks_model(liked));
    }

    fn refresh_search(&self, window: &AppWindow) {
        let results = self.catalog.search(&self.query);
        let app = window.global::<AppState>();
        app.set_song_results(self.tracks_model(results.songs));
        app.set_album_results(
            self.cards_model(
                results
                    .albums
                    .iter()
                    .filter_map(|&i| self.catalog.albums.get(i)),
            ),
        );
        app.set_artist_results(
            self.cards_model(
                results
                    .artists
                    .iter()
                    .filter_map(|&i| self.catalog.artists.get(i)),
            ),
        );
    }

    /// Everything that depends on the current track or the queue.
    fn refresh_player(&self, window: &AppWindow) {
        let p = window.global::<PlayerState>();
        let current = self.playback.current();
        p.set_has_track(current.is_some());
        p.set_current(current.map(|i| self.track_data(i)).unwrap_or_default());
        p.set_duration(self.playback.duration() as f32);
        p.set_duration_text(ui::format_time(self.playback.duration()).into());
        p.set_shuffle(self.playback.queue.shuffle());
        p.set_repeat_mode(self.playback.queue.repeat().as_index());
        p.set_queue(self.tracks_model(self.playback.queue.in_play_order().copied()));
        p.set_queue_index(self.playback.queue.position().map_or(-1, |i| i as i32));

        let (waveform, lyrics) = match current {
            Some(i) => (
                self.catalog.waveform(i, WAVEFORM_BARS),
                self.catalog.lyrics(i),
            ),
            None => (Vec::new(), Vec::new()),
        };
        p.set_waveform(ModelRc::new(VecModel::from(waveform)));
        let lyrics: Vec<LyricLine> = lyrics
            .iter()
            .map(|l| LyricLine {
                time: l.time_secs,
                text: l.text.into(),
            })
            .collect();
        p.set_lyrics(ModelRc::new(VecModel::from(lyrics)));

        let codec = current
            .and_then(|i| self.catalog.tracks.get(i))
            .map_or("—", |t| t.codec);
        p.set_sample_rate_text(
            if codec.starts_with("AAC") {
                "44.1 kHz"
            } else {
                "48 kHz"
            }
            .into(),
        );
        p.set_codec_text(codec.into());
        self.refresh_position(window);
    }

    fn refresh_position(&self, window: &AppWindow) {
        let p = window.global::<PlayerState>();
        let position = self.playback.position();
        p.set_playing(self.playback.playing());
        p.set_position(position as f32);
        p.set_position_text(ui::format_time(position).into());
        let lyric = self
            .playback
            .current()
            .map(|i| self.catalog.lyrics(i))
            .map_or(-1, |lines| {
                current_line(lines.iter().map(|l| l.time_secs), position as f32)
            });
        if p.get_lyric_index() != lyric {
            p.set_lyric_index(lyric);
        }
    }

    fn refresh_eq(&self, window: &AppWindow) {
        let eq = window.global::<EqState>();
        let bands: Vec<EqBand> = (0..BAND_COUNT)
            .map(|i| EqBand {
                label: BAND_LABELS[i].into(),
                gain: self.eq.gains_db[i],
            })
            .collect();
        eq.set_bands(ModelRc::new(VecModel::from(bands)));
        eq.set_response_path(response_path(&self.eq).into());
        eq.set_preamp(self.eq.preamp_db);
        eq.set_preset(self.eq.preset.map_or(Preset::ALL.len(), Preset::index) as i32);
        if eq.get_enabled() != self.eq.enabled {
            eq.set_enabled(self.eq.enabled);
        }
    }

    /// Track lists show the like state, so they are rebuilt after a like toggle.
    fn refresh_track_lists(&self, window: &AppWindow) {
        let c = &self.catalog;
        window
            .global::<AppState>()
            .set_quick_picks(self.tracks_model(c.radio_for(0).into_iter().take(QUICK_PICKS)));
        self.refresh_liked(window);
        self.refresh_search(window);
        let p = window.global::<PlayerState>();
        p.set_queue(self.tracks_model(self.playback.queue.in_play_order().copied()));
        if let Some(i) = self.playback.current() {
            p.set_current(self.track_data(i));
        }
    }

    fn on_track_changed(&self) {
        let Some(window) = self.window() else { return };
        self.refresh_player(&window);
        self.apply_artwork_theme();
    }

    fn apply_artwork_theme(&self) {
        if !self.dynamic_color {
            return;
        }
        if let Some(art) = self
            .playback
            .current()
            .and_then(|i| self.catalog.track_cover(i))
        {
            self.theme.transition_to_artwork(art.clone());
        }
    }

    // ── Actions ─────────────────────────────────────────────────────────────

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f64();
        self.last_tick = now;
        match self.playback.tick(dt) {
            TickEvent::TrackChanged => self.on_track_changed(),
            TickEvent::Ended => {
                if let Some(w) = self.window() {
                    self.refresh_player(&w);
                }
            }
            TickEvent::None => {
                if self.playback.playing()
                    && let Some(w) = self.window()
                {
                    self.refresh_position(&w);
                }
            }
        }
    }

    fn play_track(&mut self, id: &str) {
        let Some(index) = self.catalog.track_index(id) else {
            tracing::warn!(id, "unknown track");
            return;
        };
        self.playback.play_queue(self.catalog.radio_for(index), 0);
        self.on_track_changed();
    }

    fn play_collection(&mut self, id: &str, shuffle: bool) {
        let tracks = if id == "liked" {
            let mut liked: Vec<usize> = self.liked.iter().copied().collect();
            liked.sort_unstable();
            liked
        } else {
            match self.catalog.collection(id) {
                Some(c) => c.tracks.clone(),
                None => {
                    tracing::warn!(id, "unknown collection");
                    return;
                }
            }
        };
        if tracks.is_empty() {
            return;
        }
        self.playback.queue.set_shuffle(shuffle);
        let start = if shuffle {
            (self.last_tick.elapsed().subsec_nanos() as usize) % tracks.len()
        } else {
            0
        };
        self.playback.play_queue(tracks, start);
        self.on_track_changed();
    }

    fn toggle_like(&mut self, id: &str) {
        let Some(index) = self.catalog.track_index(id) else {
            return;
        };
        if !self.liked.remove(&index) {
            self.liked.insert(index);
        }
        if let Some(w) = self.window() {
            self.refresh_track_lists(&w);
        }
    }
}

/// Index of the lyric line active at `position` (last line whose time has passed), or -1.
fn current_line(times: impl Iterator<Item = f32>, position: f32) -> i32 {
    times.take_while(|t| *t <= position).count() as i32 - 1
}

/// SVG path (1000×200 viewbox, 0 dB at y = 100, ±15 dB full scale) of the EQ response,
/// sampled at log-spaced frequencies from 20 Hz to 20 kHz.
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

fn catalog_images(catalog: &Catalog) -> HashMap<String, Image> {
    catalog
        .albums
        .iter()
        .chain(&catalog.artists)
        .chain(&catalog.mixes)
        .chain(&catalog.playlists)
        .filter_map(|c| {
            catalog
                .cover(&c.id)
                .map(|art| (c.id.clone(), art.to_image()))
        })
        .collect()
}

/// Select the UI language. `index`: 0 = follow the system locale, 1 = English, 2 = Türkçe.
fn apply_language(index: i32) {
    let code = match index {
        1 => "en",
        2 => "tr",
        _ => system_language(),
    };
    if let Err(err) = slint::select_bundled_translation(code) {
        tracing::warn!(code, ?err, "could not select translation");
    }
}

fn system_language() -> &'static str {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .unwrap_or_default();
    LANGUAGES
        .iter()
        .copied()
        .find(|code| locale.starts_with(code))
        .unwrap_or("en")
}

/// Run `f` on the controller unless it is already borrowed (a re-entrant callback).
fn with(controller: &Rc<RefCell<Controller>>, f: impl FnOnce(&mut Controller)) {
    match controller.try_borrow_mut() {
        Ok(mut c) => f(&mut c),
        Err(_) => tracing::warn!("re-entrant UI callback ignored"),
    }
}

fn wire_callbacks(window: &AppWindow, controller: &Rc<RefCell<Controller>>) {
    let app = window.global::<AppState>();
    let player = window.global::<PlayerState>();
    let eq = window.global::<EqState>();

    macro_rules! on {
        ($global:expr, $method:ident, |$c:ident $(, $arg:ident : $ty:ty)*| $body:block) => {{
            let controller = Rc::clone(controller);
            $global.$method(move |$($arg: $ty),*| with(&controller, |$c| $body));
        }};
    }

    // Navigation & content
    on!(app, on_play_track, |c, id: SharedString| {
        c.play_track(&id)
    });
    on!(
        app,
        on_play_collection,
        |c, id: SharedString, shuffle: bool| { c.play_collection(&id, shuffle) }
    );
    on!(app, on_toggle_like, |c, id: SharedString| {
        c.toggle_like(&id)
    });
    on!(
        app,
        on_search_changed,
        |c, query: SharedString, filter: SearchFilter| {
            c.query = query.to_string();
            c.filter = filter;
            if let Some(w) = c.window() {
                c.refresh_search(&w);
            }
        }
    );
    on!(app, on_dynamic_color_changed, |c, enabled: bool| {
        c.dynamic_color = enabled;
        if enabled {
            c.apply_artwork_theme();
        } else {
            c.theme.transition_to_brand();
        }
    });
    app.on_language_changed(apply_language);

    // Transport
    on!(player, on_toggle_play, |c| {
        c.playback.toggle_play();
        c.last_tick = Instant::now();
        if let Some(w) = c.window() {
            c.refresh_position(&w);
        }
    });
    on!(player, on_next, |c| {
        if c.playback.next() {
            c.on_track_changed();
        }
    });
    on!(player, on_previous, |c| {
        if c.playback.previous() {
            c.on_track_changed();
        } else if let Some(w) = c.window() {
            c.refresh_position(&w);
        }
    });
    on!(player, on_seek, |c, seconds: f32| {
        c.playback.seek(f64::from(seconds));
        if let Some(w) = c.window() {
            c.refresh_position(&w);
        }
    });
    on!(player, on_play_queue_index, |c, index: i32| {
        if usize::try_from(index).is_ok_and(|i| c.playback.jump_to(i)) {
            c.on_track_changed();
        }
    });
    on!(player, on_toggle_shuffle, |c| {
        c.playback.toggle_shuffle();
        if let Some(w) = c.window() {
            c.refresh_player(&w);
        }
    });
    on!(player, on_cycle_repeat, |c| {
        let mode = c.playback.cycle_repeat();
        if let Some(w) = c.window() {
            w.global::<PlayerState>().set_repeat_mode(mode.as_index());
        }
    });
    on!(player, on_set_volume, |c, volume: f32| {
        if let Some(w) = c.window() {
            let p = w.global::<PlayerState>();
            p.set_volume(volume.clamp(0.0, 1.0));
            p.set_muted(false);
        }
    });
    on!(player, on_toggle_mute, |c| {
        if let Some(w) = c.window() {
            let p = w.global::<PlayerState>();
            p.set_muted(!p.get_muted());
        }
    });
    on!(player, on_select_device, |c, index: i32| {
        if let Some(w) = c.window() {
            w.global::<PlayerState>().set_device_index(index);
        }
    });

    // Equalizer
    on!(eq, on_set_band, |c, band: i32, gain: f32| {
        let result = usize::try_from(band)
            .map_err(|_| crate::audio::Error::NoSuchBand(usize::MAX))
            .and_then(|b| c.eq.set_band(b, gain));
        match result {
            Ok(()) => {
                if let Some(w) = c.window() {
                    c.refresh_eq(&w);
                }
            }
            Err(err) => tracing::warn!(%err, "ignored EQ edit"),
        }
    });
    on!(eq, on_select_preset, |c, index: i32| {
        if let Some(preset) = usize::try_from(index).ok().and_then(Preset::from_index) {
            c.eq.apply_preset(preset);
            if let Some(w) = c.window() {
                c.refresh_eq(&w);
            }
        }
    });
    on!(eq, on_set_preamp, |c, db: f32| {
        c.eq.set_preamp(db);
        if let Some(w) = c.window() {
            w.global::<EqState>().set_preamp(c.eq.preamp_db);
        }
    });
    on!(eq, on_set_enabled, |c, enabled: bool| {
        c.eq.enabled = enabled
    });
}

#[cfg(test)]
mod tests {
    use super::current_line;

    #[test]
    fn finds_the_active_lyric_line() {
        let times = [0.0, 5.0, 10.0];
        assert_eq!(current_line(times.into_iter(), -1.0), -1);
        assert_eq!(current_line(times.into_iter(), 0.0), 0);
        assert_eq!(current_line(times.into_iter(), 7.5), 1);
        assert_eq!(current_line(times.into_iter(), 99.0), 2);
    }
}
