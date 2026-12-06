//! UI controller. Lives on the UI thread only: owns the window handle, the (mock) catalogue, the
//! play queue and the audio engine handle, EQ settings and theming, and keeps the Slint globals in
//! sync with them.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use slint::{ComponentHandle, Image, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::{
    audio::{
        DeviceInfo, Engine, EngineEvent, OutputInfo, Source, TrackInfo,
        eq::{BAND_COUNT, BAND_LABELS, EqSettings, MAX_GAIN_DB, MIN_GAIN_DB, Preset},
    },
    player::PlayQueue,
    ui::{
        self, AppState, AppWindow, CardData, CardKind, EqBand, EqState, LyricLine, PlayerState,
        SearchFilter, TrackData,
        mock::{Catalog, Collection, CollectionKind},
        theme::ThemeEngine,
    },
};

/// UI refresh rate for position, events and telemetry.
const TICK: Duration = Duration::from_millis(100);
const WAVEFORM_BARS: usize = 96;
/// Bar height for tracks without a precomputed waveform (opened files and URLs).
const FLAT_WAVEFORM: f32 = 0.35;
const QUICK_PICKS: usize = 12;
/// Going "previous" later than this restarts the current track instead.
const RESTART_THRESHOLD_SECS: f64 = 3.0;
const DEFAULT_VOLUME: f32 = 0.7;
/// Settings → Language: 0 = system, 1 = English, 2 = Türkçe.
const LANGUAGES: [&str; 2] = ["en", "tr"];

/// Wayland `app_id` / X11 WM_CLASS; matches `io.github.egehansimarikk.neiro.desktop`.
const APP_ID: &str = "io.github.egehansimarikk.neiro";

/// `open` are files / URLs from the command line: they are queued and start playing.
pub fn run(open: Vec<Source>) -> anyhow::Result<()> {
    // HTTP streaming runs here; the UI thread never waits on it.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("neiro-io")
        .enable_all()
        .build()
        .context("could not start the I/O runtime")?;
    let engine = Engine::start(runtime.handle().clone()).context("could not start audio")?;

    let window = AppWindow::new().context("failed to create the main window")?;
    // Needs the platform (created with the first window) and must happen before the window is shown.
    slint::set_xdg_app_id(APP_ID).context("could not set the Wayland app id")?;
    let controller = Rc::new(RefCell::new(Controller::new(&window, engine, open)));

    controller.borrow().init_ui(&window);
    wire_callbacks(&window, &controller);
    apply_language(0);
    controller.borrow_mut().autoplay();

    // Drive position, engine events and telemetry. Kept alive until `run` returns.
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

    // Release the callbacks' references so the engine shuts down before the I/O runtime.
    drop(ticker);
    drop(window);
    drop(controller);
    drop(runtime);
    Ok(())
}

/// A file or URL opened from the command line.
struct External {
    source: Source,
    title: String,
    artist: String,
    duration: Option<f64>,
}

struct Controller {
    window: slint::Weak<AppWindow>,
    catalog: Catalog,
    images: HashMap<String, Image>,
    /// Indices `0..catalog.tracks.len()` are catalogue tracks, the rest index `externals`.
    externals: Vec<External>,
    queue: PlayQueue<usize>,
    engine: Engine,
    playing: bool,
    /// The queue ran out (or nothing was loaded yet): play starts the current track again.
    ended: bool,
    position: f64,
    next_token: u64,
    current_token: Option<u64>,
    /// Follow-up tracks handed to the engine: token → (play position, item).
    pending_next: HashMap<u64, (usize, usize)>,
    infos: HashMap<u64, TrackInfo>,
    /// Consecutive tracks that failed to open; stops skipping after a full lap of the queue.
    failures: usize,
    output: Option<OutputInfo>,
    devices: Vec<DeviceInfo>,
    device: Option<String>,
    volume: f32,
    muted: bool,
    eq: EqSettings,
    liked: HashSet<usize>,
    theme: ThemeEngine,
    dynamic_color: bool,
    query: String,
    filter: SearchFilter,
    started: Instant,
}

impl Controller {
    fn new(window: &AppWindow, engine: Engine, open: Vec<Source>) -> Self {
        let catalog = Catalog::generate();
        let images = catalog_images(&catalog);
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        let externals = open
            .into_iter()
            .map(|source| External {
                title: source.display_name(),
                artist: String::new(),
                duration: None,
                source,
            })
            .collect();
        Self {
            window: window.as_weak(),
            queue: PlayQueue::new(seed),
            engine,
            playing: false,
            ended: true,
            position: 0.0,
            next_token: 1,
            current_token: None,
            pending_next: HashMap::new(),
            infos: HashMap::new(),
            failures: 0,
            output: None,
            devices: Vec::new(),
            device: None,
            volume: DEFAULT_VOLUME,
            muted: false,
            liked: [0, 2, 6, 9, 12]
                .into_iter()
                .filter(|&i| i < catalog.tracks.len())
                .collect(),
            catalog,
            images,
            externals,
            eq: EqSettings::default(),
            theme: ThemeEngine::new(window),
            dynamic_color: true,
            query: String::new(),
            filter: SearchFilter::All,
            started: Instant::now(),
        }
    }

    fn window(&self) -> Option<AppWindow> {
        self.window.upgrade()
    }

    // ── Tracks: catalogue (mock) and opened files ───────────────────────────

    fn external(&self, index: usize) -> Option<&External> {
        index
            .checked_sub(self.catalog.tracks.len())
            .and_then(|i| self.externals.get(i))
    }

    fn track_index(&self, id: &str) -> Option<usize> {
        if let Some(i) = id
            .strip_prefix("ext:")
            .and_then(|i| i.parse::<usize>().ok())
        {
            return (i < self.externals.len()).then_some(self.catalog.tracks.len() + i);
        }
        self.catalog.track_index(id)
    }

    fn source_of(&self, index: usize) -> Option<Source> {
        if let Some(t) = self.catalog.tracks.get(index) {
            // MOCK: catalogue tracks play generated audio until InnerTube (M3).
            return Some(Source::Mock {
                seed: index as u64,
                duration_secs: f64::from(t.duration_secs),
            });
        }
        self.external(index).map(|e| e.source.clone())
    }

    fn duration_of(&self, index: usize) -> f64 {
        if let Some(t) = self.catalog.tracks.get(index) {
            return f64::from(t.duration_secs);
        }
        self.external(index).and_then(|e| e.duration).unwrap_or(0.0)
    }

    fn current_info(&self) -> Option<&TrackInfo> {
        self.current_token.and_then(|t| self.infos.get(&t))
    }

    // ── Conversions ─────────────────────────────────────────────────────────

    fn track_data(&self, index: usize) -> TrackData {
        if let Some(e) = self.external(index) {
            return TrackData {
                id: format!("ext:{}", index - self.catalog.tracks.len()).into(),
                title: e.title.as_str().into(),
                artist: e.artist.as_str().into(),
                album: SharedString::new(),
                duration: e
                    .duration
                    .map_or_else(SharedString::new, |d| ui::format_time(d).into()),
                cover: Image::default(),
                explicit: false,
                liked: self.liked.contains(&index),
            };
        }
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
        player.set_volume(self.volume);
        self.refresh_devices(window);
        self.refresh_player(window);

        let eq = window.global::<EqState>();
        eq.set_min_gain(MIN_GAIN_DB);
        eq.set_max_gain(MAX_GAIN_DB);
        self.refresh_eq(window);
        self.engine.set_eq(&self.eq);
        self.engine.set_volume(self.volume);
    }

    /// Start playing files / URLs given on the command line.
    fn autoplay(&mut self) {
        if self.externals.is_empty() {
            return;
        }
        let first = self.catalog.tracks.len();
        let tracks = (first..first + self.externals.len()).collect();
        self.queue.replace(tracks, 0);
        self.start_current(0.0);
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

    fn refresh_devices(&self, window: &AppWindow) {
        let p = window.global::<PlayerState>();
        // "" is the system default; Slint shows it translated.
        let names: Vec<SharedString> = std::iter::once(SharedString::new())
            .chain(self.devices.iter().map(|d| d.name.as_str().into()))
            .collect();
        p.set_devices(ModelRc::new(VecModel::from(names)));
        let index = self
            .device
            .as_ref()
            .and_then(|id| self.devices.iter().position(|d| &d.id == id))
            .map_or(0, |i| i + 1);
        p.set_device_index(index as i32);
    }

    /// Everything that depends on the current track or the queue.
    fn refresh_player(&self, window: &AppWindow) {
        let p = window.global::<PlayerState>();
        let current = self.queue.current().copied();
        p.set_has_track(current.is_some());
        p.set_current(current.map(|i| self.track_data(i)).unwrap_or_default());
        let duration = current.map_or(0.0, |i| self.duration_of(i));
        p.set_duration(duration as f32);
        p.set_duration_text(ui::format_time(duration).into());
        p.set_shuffle(self.queue.shuffle());
        p.set_repeat_mode(self.queue.repeat().as_index());
        p.set_queue(self.tracks_model(self.queue.in_play_order().copied()));
        p.set_queue_index(self.queue.position().map_or(-1, |i| i as i32));

        let catalog_track = current.filter(|&i| i < self.catalog.tracks.len());
        let (waveform, lyrics) = match (catalog_track, current) {
            (Some(i), _) => (
                self.catalog.waveform(i, WAVEFORM_BARS),
                self.catalog.lyrics(i),
            ),
            (None, Some(_)) => (vec![FLAT_WAVEFORM; WAVEFORM_BARS], Vec::new()),
            (None, None) => (Vec::new(), Vec::new()),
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
        self.refresh_telemetry(window);
        self.refresh_position(window);
    }

    fn refresh_telemetry(&self, window: &AppWindow) {
        let p = window.global::<PlayerState>();
        let info = self.current_info();
        let out_rate = self.output.as_ref().map(|o| o.rate);
        let rate_text = match (info.map(|i| i.source_rate), out_rate) {
            (Some(src), Some(out)) if src != out => format!("{} → {}", khz(src), khz(out)),
            (_, Some(out)) => khz(out),
            (Some(src), None) => khz(src),
            (None, None) => "—".into(),
        };
        p.set_sample_rate_text(rate_text.into());
        let codec = info.map_or_else(
            || "—".to_owned(),
            |i| match i.bitrate_kbps {
                Some(kbps) => format!("{} · {kbps} kbps", i.codec),
                None => i.codec.clone(),
            },
        );
        p.set_codec_text(codec.into());
        // Catalogue tracks are generated audio even before their info arrives.
        let mock = info.map_or_else(
            || {
                self.queue
                    .current()
                    .is_some_and(|&i| i < self.catalog.tracks.len())
            },
            |i| i.mock,
        );
        p.set_telemetry_mock(mock);
        p.set_output_text(
            self.output
                .as_ref()
                .map_or_else(String::new, |o| {
                    format!(
                        "{} · {} · {} · {} ch",
                        o.host,
                        o.device,
                        khz(o.rate),
                        o.channels
                    )
                })
                .into(),
        );
    }

    fn refresh_position(&self, window: &AppWindow) {
        let p = window.global::<PlayerState>();
        let position = self.position;
        p.set_playing(self.playing);
        p.set_position(position as f32);
        p.set_position_text(ui::format_time(position).into());
        let lyric = self
            .queue
            .current()
            .map(|&i| self.catalog.lyrics(i))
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
        p.set_queue(self.tracks_model(self.queue.in_play_order().copied()));
        if let Some(&i) = self.queue.current() {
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
        match self
            .queue
            .current()
            .and_then(|&i| self.catalog.track_cover(i))
        {
            Some(art) => self.theme.transition_to_artwork(art.clone()),
            None => self.theme.transition_to_brand(),
        }
    }

    // ── Playback ────────────────────────────────────────────────────────────

    fn new_token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    /// (Re)start the queue's current item at `start_secs`.
    fn start_current(&mut self, start_secs: f64) {
        let Some(source) = self.queue.current().and_then(|&i| self.source_of(i)) else {
            return;
        };
        let token = self.new_token();
        self.engine.load(token, source, start_secs);
        self.current_token = Some(token);
        self.pending_next.clear();
        self.infos.retain(|&t, _| t == token);
        self.position = start_secs;
        self.playing = true;
        self.ended = false;
        self.send_next();
        self.on_track_changed();
    }

    /// Tell the engine what follows the current track (gapless / crossfade).
    fn send_next(&mut self) {
        let next = self
            .queue
            .peek_auto_next()
            .and_then(|pos| self.queue.at(pos).map(|&item| (pos, item)));
        match next.and_then(|(pos, item)| self.source_of(item).map(|s| (pos, item, s))) {
            Some((pos, item, source)) => {
                let token = self.new_token();
                self.pending_next.insert(token, (pos, item));
                self.engine.set_next(Some((token, source)));
            }
            None => self.engine.set_next(None),
        }
    }

    /// The engine moved on to a follow-up track by itself.
    fn follow_engine(&mut self, token: u64) {
        let Some((pos, item)) = self.pending_next.remove(&token) else {
            return;
        };
        // The queue may have been reshuffled since: find the item again if needed.
        let pos = if self.queue.at(pos) == Some(&item) {
            Some(pos)
        } else {
            let len = self.queue.in_play_order().count();
            (0..len).find(|&p| self.queue.at(p) == Some(&item))
        };
        if let Some(pos) = pos {
            self.queue.jump_to(pos);
        }
        self.current_token = Some(token);
        self.pending_next.clear();
        self.infos.retain(|&t, _| t == token);
        self.send_next();
        self.on_track_changed();
    }

    fn tick(&mut self) {
        let Some(window) = self.window() else { return };
        let mut refresh = false;
        for event in self.engine.poll() {
            match event {
                EngineEvent::TrackInfo { token, info } => {
                    if let Some(index) = self.item_for(token)
                        && let Some(slot) = index.checked_sub(self.catalog.tracks.len())
                        && let Some(e) = self.externals.get_mut(slot)
                    {
                        if let Some(t) = &info.title {
                            e.title.clone_from(t);
                        }
                        if let Some(a) = &info.artist {
                            e.artist.clone_from(a);
                        }
                        e.duration = info.duration_secs;
                    }
                    if Some(token) == self.current_token {
                        self.failures = 0;
                    }
                    self.infos.insert(token, info);
                    refresh = true;
                }
                EngineEvent::TrackError { token, message } => {
                    tracing::warn!(token, %message, "could not play track");
                    if Some(token) == self.current_token {
                        self.skip_failed();
                        refresh = true;
                    }
                }
                EngineEvent::Output(info) => {
                    self.output = Some(info);
                    refresh = true;
                }
                EngineEvent::OutputError(message) => {
                    tracing::warn!(%message, "audio output problem");
                }
                EngineEvent::Devices(devices) => {
                    self.devices = devices;
                    self.refresh_devices(&window);
                }
                EngineEvent::Segment(_) | EngineEvent::End { .. } => {}
            }
        }

        let now = self.engine.now();
        if let Some(token) = now.token
            && Some(token) != self.current_token
            && self.pending_next.contains_key(&token)
        {
            self.follow_engine(token);
        }
        if now.token.is_some() && now.token == self.current_token {
            self.position = now.position_secs;
            if now.ended && !self.ended {
                self.ended = true;
                self.playing = false;
                refresh = true;
            }
        }

        let telemetry = self.engine.telemetry();
        let p = window.global::<PlayerState>();
        p.set_buffer_ms(telemetry.buffered_ms.min(i32::MAX as u32) as i32);
        p.set_underruns(telemetry.underruns.min(i32::MAX as u64) as i32);
        if refresh {
            self.refresh_player(&window);
        } else {
            self.refresh_position(&window);
        }
    }

    /// Queue item a token refers to (current or a pending follow-up).
    fn item_for(&self, token: u64) -> Option<usize> {
        if Some(token) == self.current_token {
            return self.queue.current().copied();
        }
        self.pending_next.get(&token).map(|&(_, item)| item)
    }

    /// The current track could not be opened: move on, but stop after a full lap of failures.
    fn skip_failed(&mut self) {
        self.failures += 1;
        let len = self.queue.in_play_order().count();
        if self.failures < len && self.queue.advance(false).is_some() {
            self.start_current(0.0);
        } else {
            self.failures = 0;
            self.engine.stop();
            self.playing = false;
            self.ended = true;
        }
    }

    fn play_track(&mut self, id: &str) {
        let Some(index) = self.track_index(id) else {
            tracing::warn!(id, "unknown track");
            return;
        };
        let queue = if index < self.catalog.tracks.len() {
            self.catalog.radio_for(index)
        } else {
            vec![index]
        };
        self.queue.replace(queue, 0);
        self.start_current(0.0);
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
        self.queue.set_shuffle(shuffle);
        let start = if shuffle {
            (self.started.elapsed().subsec_nanos() as usize) % tracks.len()
        } else {
            0
        };
        self.queue.replace(tracks, start);
        self.start_current(0.0);
    }

    fn toggle_play(&mut self) {
        if self.queue.current().is_none() {
            return;
        }
        if self.ended {
            let from = if self.position + 1.0 < self.duration_now() {
                self.position
            } else {
                0.0
            };
            self.start_current(from);
            return;
        }
        self.playing = !self.playing;
        self.engine.set_paused(!self.playing);
        if let Some(w) = self.window() {
            self.refresh_position(&w);
        }
    }

    fn duration_now(&self) -> f64 {
        self.queue.current().map_or(0.0, |&i| self.duration_of(i))
    }

    fn next(&mut self) {
        if self.queue.advance(false).is_some() {
            self.start_current(0.0);
        }
    }

    fn previous(&mut self) {
        if self.position > RESTART_THRESHOLD_SECS {
            self.seek(0.0);
            return;
        }
        let before = self.queue.position();
        self.queue.previous();
        if self.queue.position() == before {
            self.seek(0.0);
        } else {
            self.start_current(0.0);
        }
    }

    fn seek(&mut self, seconds: f64) {
        let seconds = seconds.clamp(0.0, self.duration_now().max(0.0));
        if self.ended {
            self.start_current(seconds);
            self.playing = true;
        } else {
            self.engine.seek(seconds);
            self.position = seconds;
        }
        if let Some(w) = self.window() {
            self.refresh_position(&w);
        }
    }

    fn jump_to(&mut self, position: usize) {
        if self.queue.jump_to(position).is_some() {
            self.start_current(0.0);
        }
    }

    fn toggle_shuffle(&mut self) {
        let on = !self.queue.shuffle();
        self.queue.set_shuffle(on);
        self.send_next();
        if let Some(w) = self.window() {
            self.refresh_player(&w);
        }
    }

    fn cycle_repeat(&mut self) {
        let mode = self.queue.repeat().next();
        self.queue.set_repeat(mode);
        self.send_next();
        if let Some(w) = self.window() {
            w.global::<PlayerState>().set_repeat_mode(mode.as_index());
        }
    }

    fn apply_volume(&self) {
        self.engine
            .set_volume(if self.muted { 0.0 } else { self.volume });
        if let Some(w) = self.window() {
            let p = w.global::<PlayerState>();
            p.set_volume(self.volume);
            p.set_muted(self.muted);
        }
    }

    fn select_device(&mut self, index: i32) {
        let id = usize::try_from(index)
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| self.devices.get(i))
            .map(|d| d.id.clone());
        self.device = id.clone();
        self.engine.select_device(id);
        if let Some(w) = self.window() {
            self.refresh_devices(&w);
        }
    }

    fn toggle_like(&mut self, id: &str) {
        let Some(index) = self.track_index(id) else {
            return;
        };
        if !self.liked.remove(&index) {
            self.liked.insert(index);
        }
        if let Some(w) = self.window() {
            self.refresh_track_lists(&w);
        }
    }

    fn eq_changed(&self) {
        self.engine.set_eq(&self.eq);
        if let Some(w) = self.window() {
            self.refresh_eq(&w);
        }
    }
}

/// "48 kHz", "44.1 kHz".
fn khz(rate: u32) -> String {
    if rate.is_multiple_of(1000) {
        format!("{} kHz", rate / 1000)
    } else {
        format!("{:.1} kHz", f64::from(rate) / 1000.0)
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
    on!(player, on_toggle_play, |c| { c.toggle_play() });
    on!(player, on_next, |c| { c.next() });
    on!(player, on_previous, |c| { c.previous() });
    on!(player, on_seek, |c, seconds: f32| {
        c.seek(f64::from(seconds))
    });
    on!(player, on_play_queue_index, |c, index: i32| {
        if let Ok(i) = usize::try_from(index) {
            c.jump_to(i);
        }
    });
    on!(player, on_toggle_shuffle, |c| { c.toggle_shuffle() });
    on!(player, on_cycle_repeat, |c| { c.cycle_repeat() });
    on!(player, on_set_volume, |c, volume: f32| {
        c.volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        c.muted = false;
        c.apply_volume();
    });
    on!(player, on_toggle_mute, |c| {
        c.muted = !c.muted;
        c.apply_volume();
    });
    on!(player, on_select_device, |c, index: i32| {
        c.select_device(index)
    });
    on!(player, on_refresh_devices, |c| {
        c.engine.refresh_devices()
    });
    on!(player, on_set_crossfade, |c, seconds: f32| {
        let seconds = if seconds.is_finite() {
            seconds.clamp(0.0, crate::audio::MAX_CROSSFADE_SECS).round()
        } else {
            0.0
        };
        c.engine.set_crossfade(seconds);
        if let Some(w) = c.window() {
            w.global::<PlayerState>().set_crossfade(seconds);
        }
    });

    // Equalizer
    on!(eq, on_set_band, |c, band: i32, gain: f32| {
        let result = usize::try_from(band)
            .map_err(|_| crate::audio::Error::NoSuchBand(usize::MAX))
            .and_then(|b| c.eq.set_band(b, gain));
        match result {
            Ok(()) => c.eq_changed(),
            Err(err) => tracing::warn!(%err, "ignored EQ edit"),
        }
    });
    on!(eq, on_select_preset, |c, index: i32| {
        if let Some(preset) = usize::try_from(index).ok().and_then(Preset::from_index) {
            c.eq.apply_preset(preset);
            c.eq_changed();
        }
    });
    on!(eq, on_set_preamp, |c, db: f32| {
        c.eq.set_preamp(db);
        c.engine.set_eq(&c.eq);
        if let Some(w) = c.window() {
            w.global::<EqState>().set_preamp(c.eq.preamp_db);
        }
    });
    on!(eq, on_set_enabled, |c, enabled: bool| {
        c.eq.enabled = enabled;
        c.engine.set_eq(&c.eq);
    });
}

#[cfg(test)]
mod tests {
    use super::{current_line, khz};

    #[test]
    fn finds_the_active_lyric_line() {
        let times = [0.0, 5.0, 10.0];
        assert_eq!(current_line(times.into_iter(), -1.0), -1);
        assert_eq!(current_line(times.into_iter(), 0.0), 0);
        assert_eq!(current_line(times.into_iter(), 7.5), 1);
        assert_eq!(current_line(times.into_iter(), 99.0), 2);
    }

    #[test]
    fn formats_sample_rates() {
        assert_eq!(khz(48_000), "48 kHz");
        assert_eq!(khz(44_100), "44.1 kHz");
        assert_eq!(khz(96_000), "96 kHz");
    }
}
