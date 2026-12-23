//! The play queue, the audio engine and everything about the current track: transport, radio
//! (autoplay), lyrics, artwork theming.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use crossbeam::channel::Sender;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{
    audio::{
        CachedFile, DeviceInfo, Engine, EngineEvent, OutputInfo, Remote, Resolve, ResolveFuture,
        Source, TrackInfo, eq::EqSettings,
    },
    player::{History, PlayQueue, RepeatMode},
    storage::{BlockReader, TrackMeta},
    ui::{self, AppWindow, LyricLine, LyricsState, NoticeKind, PlayerState},
    ytm::{
        YtMusic,
        model::{self, Continuation, Lyrics, Radio, Song},
    },
};

use super::{
    Controller, Msg,
    covers::{LARGE, ROW},
    models::{Entry, Tracks},
    offline::meta_of,
};

const WAVEFORM_BARS: usize = 96;
/// Bar height: streams and files have no precomputed waveform.
const FLAT_WAVEFORM: f32 = 0.35;
/// Going "previous" later than this restarts the current track instead.
const RESTART_THRESHOLD_SECS: f64 = 3.0;
/// Give up after this many tracks in a row could not be played.
const MAX_FAILURES: usize = 3;
/// Ask for more of a running radio when this few songs are left, the current one included.
const RADIO_LOW_WATER: usize = 5;
/// Start a radio after a queue that was not one when this few are left.
const AUTOPLAY_AT: usize = 2;
/// Give up after this many answers in a row that brought nothing new.
const MAX_DRY: u8 = 3;

/// Hands YouTube stream lookup and the disk cache to the engine's track threads.
struct Resolver {
    yt: Arc<YtMusic>,
    meta: TrackMeta,
    tx: Sender<Msg>,
}

fn boxed(copy: Option<BlockReader>) -> Option<Box<dyn CachedFile>> {
    copy.map(|c| Box::new(c) as Box<dyn CachedFile>)
}

impl Resolve for Resolver {
    fn resolve(&self, id: Arc<str>) -> ResolveFuture {
        let yt = Arc::clone(&self.yt);
        Box::pin(async move { yt.stream_url(&id).await.map_err(|e| e.to_string()) })
    }

    fn cached(&self, id: &str) -> Option<Box<dyn CachedFile>> {
        boxed(self.yt.cached_audio(id))
    }

    fn fallback(&self, id: &str) -> Option<Box<dyn CachedFile>> {
        boxed(self.yt.offline_audio(id))
    }

    fn store(&self, id: &str, bytes: &[u8]) {
        self.yt.store_audio(id, &self.meta, bytes);
        // The receiver only disappears when the app is closing.
        let _ = self.tx.send(Msg::CacheChanged);
    }

    fn discard(&self, id: &str) {
        self.yt.discard_audio(id);
    }
}

pub(super) struct Playback {
    pub queue: PlayQueue<usize>,
    pub engine: Engine,
    playing: bool,
    /// The queue ran out (or nothing was loaded yet): play starts the current track again.
    ended: bool,
    /// The current track is paused at `position` without the engine having it (it was restored
    /// from the last session): playing or seeking loads it. Implies `ended`.
    unloaded: bool,
    position: f64,
    /// The current track was `unloaded`, and is being opened where it was left.
    resuming: bool,
    next_token: u64,
    current_token: Option<u64>,
    /// Follow-up tracks handed to the engine: token → (play position, item).
    pending_next: HashMap<u64, (usize, usize)>,
    infos: HashMap<u64, TrackInfo>,
    /// Consecutive tracks that failed to open.
    failures: usize,
    /// The current track was already reopened with a fresh URL.
    retried: bool,
    output: Option<OutputInfo>,
    pub devices: Vec<DeviceInfo>,
    device: Option<String>,
    pub volume: f32,
    pub muted: bool,
    pub eq: EqSettings,
    /// Bumped whenever the user starts something else: late answers for it are dropped.
    pub generation: u64,
    /// Whether the radio goes on by itself (the "Autoplay Radio" setting).
    pub autoplay: bool,
    radio: Option<Continuation>,
    /// The playlist YouTube would autoplay after the queue.
    automix: Option<String>,
    radio_loading: bool,
    /// Identifies the request that is under way; answers to older ones are dropped.
    radio_request: u64,
    /// The radio queue was cleared by hand: nothing is added until something else is played.
    radio_cleared: bool,
    radio_dry: u8,
    /// The queue ran out while the radio was on its way: play it when it arrives.
    radio_awaited: bool,
    history: History,
    /// Video id the lyrics below belong to.
    lyrics_for: String,
    lyrics: Option<Lyrics>,
    lyrics_loading: bool,
}

impl Playback {
    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Nothing is loaded, and not because it waits to be resumed.
    pub fn is_ended(&self) -> bool {
        self.ended && !self.unloaded
    }

    pub fn is_unloaded(&self) -> bool {
        self.unloaded
    }

    pub fn radio_cleared(&self) -> bool {
        self.radio_cleared
    }

    /// The current track has been asked for and not opened yet.
    pub fn is_opening(&self) -> bool {
        self.playing
            && self
                .current_token
                .is_some_and(|t| !self.infos.contains_key(&t))
    }

    /// The current song once it has opened, with its engine token; a retry of it is left out.
    pub fn opened_song<'a>(&self, tracks: &'a Tracks) -> Option<(u64, &'a Song)> {
        let token = self.current_token?;
        if self.retried || !self.infos.contains_key(&token) {
            return None;
        }
        Some((token, tracks.song(*self.queue.current()?)?))
    }

    pub fn position(&self) -> f64 {
        self.position
    }

    /// The chosen output device; `None` follows the system default.
    pub fn device(&self) -> Option<&str> {
        self.device.as_deref()
    }

    pub fn restore_device(&mut self, id: String) {
        self.engine.select_device(Some(id.clone()));
        self.device = Some(id);
    }

    pub fn new(engine: Engine, volume: f32, seed: u64) -> Self {
        Self {
            queue: PlayQueue::new(seed),
            engine,
            playing: false,
            ended: true,
            unloaded: false,
            position: 0.0,
            resuming: false,
            next_token: 1,
            current_token: None,
            pending_next: HashMap::new(),
            infos: HashMap::new(),
            failures: 0,
            retried: false,
            output: None,
            devices: Vec::new(),
            device: None,
            volume,
            muted: false,
            eq: EqSettings::default(),
            generation: 0,
            autoplay: true,
            radio: None,
            automix: None,
            radio_loading: false,
            radio_request: 0,
            radio_cleared: false,
            radio_dry: 0,
            radio_awaited: false,
            history: History::default(),
            lyrics_for: String::new(),
            lyrics: None,
            lyrics_loading: false,
        }
    }
}

impl Controller {
    // ── Tracks ──────────────────────────────────────────────────────────────

    fn source_of(&self, index: usize) -> Option<Source> {
        match self.tracks.get(index)? {
            Entry::Song(song) => Some(Source::Remote(Remote::new(
                &song.video_id,
                Arc::new(Resolver {
                    yt: Arc::clone(&self.yt),
                    meta: meta_of(song),
                    tx: self.tx.clone(),
                }),
            ))),
            Entry::External(e) => Some(e.source.clone()),
        }
    }

    pub(super) fn current_index(&self) -> Option<usize> {
        self.player.queue.current().copied()
    }

    fn current_song(&self) -> Option<&Song> {
        self.tracks.song(self.current_index()?)
    }

    fn current_info(&self) -> Option<&TrackInfo> {
        self.player
            .current_token
            .and_then(|t| self.player.infos.get(&t))
    }

    pub(super) fn duration_of(&self, index: usize) -> f64 {
        let stated = match self.tracks.get(index) {
            Some(Entry::Song(s)) => s.duration_secs.map(f64::from),
            Some(Entry::External(e)) => e.duration,
            None => None,
        };
        // Lists do not always give a length; the opened stream does.
        stated
            .or_else(|| {
                (Some(index) == self.current_index())
                    .then(|| self.current_info()?.duration_secs)
                    .flatten()
            })
            .unwrap_or(0.0)
    }

    pub(super) fn duration_now(&self) -> f64 {
        self.current_index().map_or(0.0, |i| self.duration_of(i))
    }

    // ── Refreshers ──────────────────────────────────────────────────────────

    pub(super) fn refresh_devices(&self, window: &AppWindow) {
        let p = window.global::<PlayerState>();
        // "" is the system default; Slint shows it translated.
        let names: Vec<SharedString> = std::iter::once(SharedString::new())
            .chain(self.player.devices.iter().map(|d| d.name.as_str().into()))
            .collect();
        p.set_devices(ModelRc::new(VecModel::from(names)));
        let index = self
            .player
            .device
            .as_ref()
            .and_then(|id| self.player.devices.iter().position(|d| &d.id == id))
            .map_or(0, |i| i + 1);
        p.set_device_index(index as i32);
    }

    /// Everything that depends on the current track or the queue.
    pub(super) fn refresh_player(&mut self) {
        let Some(window) = self.window() else { return };
        let p = window.global::<PlayerState>();
        let current = self.current_index();
        p.set_has_track(current.is_some());
        let data = current.map(|index| {
            let url = self.tracks.song(index).and_then(|s| s.thumbnail.clone());
            // The small picture stands in until the large one arrives.
            let mut art = self.art(url.as_deref(), LARGE);
            if art.size().width == 0 {
                art = self.art(url.as_deref(), ROW);
            }
            self.track_row(index, art)
        });
        p.set_current(data.unwrap_or_default());
        p.set_backdrop(self.current_backdrop());
        let duration = self.duration_now();
        p.set_duration(duration as f32);
        p.set_duration_text(ui::format_time(duration).into());
        p.set_shuffle(self.player.queue.shuffle());
        p.set_repeat_mode(self.player.queue.repeat().as_index());
        let order: Vec<usize> = self.player.queue.in_play_order().copied().collect();
        p.set_queue(self.tracks_model(&order));
        p.set_queue_index(self.player.queue.position().map_or(-1, |i| i as i32));
        let radio_from = self.player.queue.appended_from();
        p.set_radio_start(radio_from.map_or(-1, |i| i as i32));
        let waveform = if current.is_some() {
            vec![FLAT_WAVEFORM; WAVEFORM_BARS]
        } else {
            Vec::new()
        };
        p.set_waveform(ModelRc::new(VecModel::from(waveform)));
        self.refresh_telemetry(&window);
        self.refresh_position(&window);
    }

    fn refresh_lyrics(&self) {
        let Some(window) = self.window() else { return };
        let p = window.global::<PlayerState>();
        let lyrics = self.player.lyrics.as_ref();
        let lines: Vec<LyricLine> = lyrics
            .map(|l| {
                l.lines
                    .iter()
                    .map(|line| LyricLine {
                        time: line.start_ms.map_or(0.0, |ms| ms as f32 / 1000.0),
                        text: line.text.as_str().into(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        p.set_lyrics(ModelRc::new(VecModel::from(lines)));
        p.set_lyrics_source(lyrics.map_or("", |l| l.source.as_str()).into());
        p.set_lyric_index(-1);
        p.set_lyrics_state(match lyrics {
            Some(l) if l.is_synced() => LyricsState::Synced,
            Some(_) => LyricsState::Plain,
            None if self.player.lyrics_loading => LyricsState::Loading,
            None => LyricsState::None,
        });
        self.refresh_position(&window);
    }

    fn refresh_telemetry(&self, window: &AppWindow) {
        let p = window.global::<PlayerState>();
        let info = self.current_info();
        let out_rate = self.player.output.as_ref().map(|o| o.rate);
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
        p.set_output_text(
            self.player
                .output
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
        let position = self.player.position;
        p.set_playing(self.player.playing);
        // Here, not with the telemetry: pausing and resuming must change it too.
        p.set_loading(self.player.playing && self.current_info().is_none());
        p.set_position(position as f32);
        p.set_position_text(ui::format_time(position).into());
        let lyric = self
            .player
            .lyrics
            .as_ref()
            .filter(|l| l.is_synced())
            .map_or(-1, |l| {
                current_line(
                    l.lines.iter().filter_map(|line| line.start_ms),
                    (position * 1000.0) as u32,
                )
            });
        if p.get_lyric_index() != lyric {
            p.set_lyric_index(lyric);
        }
    }

    fn on_track_changed(&mut self) {
        if let Some(id) = self.current_song().map(|s| s.video_id.clone()) {
            self.player.history.played(&id);
        }
        self.request_lyrics();
        self.refresh_player();
        self.apply_artwork_theme();
        self.replenish();
    }

    pub(super) fn apply_artwork_theme(&mut self) {
        if !self.dynamic_color {
            return;
        }
        let url = self.current_art_url();
        match url.as_deref().and_then(|u| self.covers.artwork(u)) {
            Some(art) => self.theme.transition_to_artwork(art.clone()),
            // A download is on its way: keep the colours until it arrives.
            None if url.is_some() => {}
            None => self.theme.transition_to_brand(),
        }
    }

    /// The blurred artwork behind the Now Playing view; blank until a picture is there.
    pub(super) fn current_backdrop(&self) -> slint::Image {
        let thumbnail = self.current_song().and_then(|s| s.thumbnail.as_deref());
        thumbnail
            .and_then(|url| {
                [LARGE, ROW]
                    .into_iter()
                    .find_map(|size| self.covers.backdrop(&model::sized_thumbnail(url, size)))
            })
            .unwrap_or_default()
    }

    pub(super) fn current_art_url(&self) -> Option<String> {
        let thumbnail = self.current_song()?.thumbnail.as_deref()?;
        Some(model::sized_thumbnail(thumbnail, LARGE))
    }

    // ── Lyrics and radio ────────────────────────────────────────────────────

    fn request_lyrics(&mut self) {
        let mut song = self.current_song().cloned().unwrap_or_default();
        // A list without lengths: the opened stream may know it by now.
        if song.duration_secs.is_none() {
            let known = self.current_info().and_then(|i| i.duration_secs);
            song.duration_secs = known.map(|d| d.round() as u32);
        }
        let video_id = song.video_id.clone();
        if video_id == self.player.lyrics_for {
            return;
        }
        self.player.lyrics_for.clone_from(&video_id);
        self.player.lyrics = None;
        if let Some(window) = self.window() {
            window.global::<PlayerState>().set_lyrics_scroll(0.0);
        }
        self.player.lyrics_loading = !video_id.is_empty();
        if !video_id.is_empty() {
            let yt = Arc::clone(&self.yt);
            self.spawn(async move {
                let result = yt.lyrics(&song).await.unwrap_or_else(|err| {
                    tracing::debug!(%err, "no lyrics");
                    None
                });
                Msg::Lyrics {
                    video_id,
                    lyrics: result,
                }
            });
        }
        self.refresh_lyrics();
    }

    pub(super) fn on_lyrics(&mut self, video_id: &str, lyrics: Option<Lyrics>) {
        if video_id == self.player.lyrics_for {
            self.player.lyrics = lyrics;
            self.player.lyrics_loading = false;
            self.refresh_lyrics();
        }
    }

    /// Add the radio's `songs` to the end of the queue, skipping what is already in it and
    /// what has played lately. Returns how many were added.
    fn append_radio(&mut self, songs: &[Song]) -> usize {
        let queued: HashSet<&str> = self
            .player
            .queue
            .in_play_order()
            .filter_map(|&i| Some(self.tracks.song(i)?.video_id.as_str()))
            .collect();
        let mut seen = HashSet::new();
        let fresh: Vec<Song> = songs
            .iter()
            .filter(|s| {
                !queued.contains(s.video_id.as_str())
                    && !self.player.history.contains(&s.video_id)
                    && seen.insert(s.video_id.as_str())
            })
            .cloned()
            .collect();
        let new = self.tracks.add_songs(&fresh);
        let added = new.len();
        if added > 0 {
            self.player.queue.append(new);
            self.send_next();
            self.refresh_player();
        }
        added
    }

    /// The list that plays was still being read, and goes on with `more`.
    pub(super) fn grow_playing(&mut self, more: Vec<usize>) {
        if !more.is_empty() {
            self.player.queue.grow(more);
            self.send_next();
            self.refresh_player();
        }
    }

    pub(super) fn on_radio(&mut self, request: u64, result: Result<Radio, String>) {
        if request != self.player.radio_request {
            return;
        }
        self.player.radio_loading = false;
        let awaited = std::mem::take(&mut self.player.radio_awaited);
        match result {
            Ok(radio) => {
                self.player.radio = radio.continuation;
                self.player.automix = radio.automix;
                if self.append_radio(&radio.songs) == 0 {
                    self.player.radio_dry += 1;
                    self.player.radio_awaited = awaited;
                    self.replenish();
                } else {
                    self.player.radio_dry = 0;
                    if awaited && self.player.queue.advance(true).is_some() {
                        self.start_current(0.0);
                    }
                }
            }
            // What plays still plays; there is just nothing after it.
            Err(err) => tracing::warn!(%err, "could not load the radio"),
        }
    }

    fn request_radio(
        &mut self,
        request: impl Future<Output = Result<Radio, crate::ytm::Error>> + Send + 'static,
    ) {
        self.player.radio_loading = true;
        self.player.radio_request += 1;
        let id = self.player.radio_request;
        self.spawn(async move {
            Msg::Radio {
                request: id,
                result: request.await.map_err(|e| e.to_string()),
            }
        });
    }

    /// Fetch what comes next, if autoplay is on and the queue is running low: more of the radio
    /// that is playing, else a radio after the queue's last song.
    fn replenish(&mut self) {
        let player = &self.player;
        if !player.autoplay
            || player.unloaded
            || player.radio_loading
            || player.radio_cleared
            || player.radio_dry >= MAX_DRY
        {
            return;
        }
        let Some(position) = player.queue.position() else {
            return;
        };
        let len = player.queue.in_play_order().count();
        let left = len.saturating_sub(position);
        if player.radio.is_some() {
            if left <= RADIO_LOW_WATER
                && let Some(continuation) = self.player.radio.take()
            {
                let yt = Arc::clone(&self.yt);
                self.request_radio(async move { yt.more_radio(&continuation).await });
            }
            return;
        }
        // A queue on repeat never ends; a lone song is still followed by its radio.
        if left > AUTOPLAY_AT || (player.queue.repeat() != RepeatMode::Off && len > 1) {
            return;
        }
        let last = len.checked_sub(1).and_then(|p| player.queue.at(p));
        let Some(video_id) = last.and_then(|&i| Some(self.tracks.song(i)?.video_id.clone())) else {
            return; // an opened file has no radio
        };
        let yt = Arc::clone(&self.yt);
        match self.player.automix.take() {
            Some(playlist) => self.request_radio(async move { yt.playlist_radio(&playlist).await }),
            None => self.request_radio(async move { yt.song_radio(&video_id).await }),
        }
    }

    pub(super) fn set_autoplay(&mut self, on: bool) {
        self.player.autoplay = on;
        if on {
            self.player.radio_cleared = false;
            self.player.radio_dry = 0;
            self.replenish();
        } else {
            self.drop_radio_request();
        }
    }

    fn drop_radio_request(&mut self) {
        self.player.radio_request += 1;
        self.player.radio_loading = false;
        self.player.radio_awaited = false;
    }

    /// Take the radio's upcoming songs out of the queue, and add none until something else is
    /// played.
    pub(super) fn clear_radio(&mut self) {
        self.drop_radio_request();
        self.player.radio = None;
        self.player.automix = None;
        self.player.radio_cleared = true;
        self.player.queue.remove_upcoming_appended();
        // Positions moved: what follows is told to the engine afresh.
        self.player.pending_next.clear();
        self.send_next();
        self.refresh_player();
    }

    // ── Starting playback ───────────────────────────────────────────────────

    /// Replace the queue. `start` is `None` to shuffle from a random song.
    pub(super) fn play_indices(&mut self, indices: Vec<usize>, start: Option<usize>) {
        if indices.is_empty() {
            return;
        }
        self.player.generation += 1;
        self.drop_radio_request();
        self.player.radio = None;
        self.player.automix = None;
        self.player.radio_cleared = false;
        self.player.radio_dry = 0;
        self.player.failures = 0;
        self.player.queue.set_shuffle(start.is_none());
        let start =
            start.unwrap_or_else(|| self.started.elapsed().subsec_nanos() as usize % indices.len());
        self.player.queue.replace(indices, start);
        self.start_current(0.0);
    }

    /// Play one track; with autoplay on, a YouTube song is followed by its radio.
    pub(super) fn play_track(&mut self, id: &str) {
        let Some(index) = self.tracks.index_of(id) else {
            tracing::warn!(id, "unknown track");
            return;
        };
        self.play_indices(vec![index], Some(0));
    }

    /// The songs of a tile that was told to play have arrived.
    pub(super) fn on_collection(
        &mut self,
        generation: u64,
        shuffle: bool,
        radio_after: bool,
        result: Result<Radio, String>,
    ) {
        if generation != self.player.generation {
            return;
        }
        let radio = match result {
            Ok(radio) if !radio.songs.is_empty() => radio,
            Ok(_) => return,
            Err(err) => {
                self.notice(NoticeKind::Request, "", &err);
                return;
            }
        };
        let indices = self.tracks.add_songs(&radio.songs);
        self.play_indices(indices, (!shuffle).then_some(0));
        self.player.radio = radio.continuation;
        self.player.automix = radio.automix;
        // An artist page only lists a handful of top songs: follow them with a radio.
        if radio_after
            && self.player.autoplay
            && !self.player.radio_loading
            && let Some(first) = radio.songs.first()
        {
            let (yt, video_id) = (Arc::clone(&self.yt), first.video_id.clone());
            self.request_radio(async move { yt.song_radio(&video_id).await });
        }
        self.replenish();
    }

    /// Show the queue's current track paused at `position`, and ask nobody for its audio yet.
    pub(super) fn show_unloaded(&mut self, position: f64, radio_cleared: bool) {
        self.player.radio_cleared = radio_cleared;
        self.unload(position);
        self.request_lyrics();
        self.refresh_player();
        self.apply_artwork_theme();
    }

    fn unload(&mut self, position: f64) {
        self.player.current_token = None;
        self.player.pending_next.clear();
        self.player.position = position;
        self.player.playing = false;
        self.player.ended = true;
        self.player.unloaded = true;
    }

    /// The current track's length, where its list did not say.
    pub(super) fn know_duration(&mut self, secs: f64) {
        let Some(index) = self.current_index() else {
            return;
        };
        match self.tracks.get_mut(index) {
            Some(Entry::Song(song)) if song.duration_secs.is_none() => {
                song.duration_secs = Some(secs.round() as u32);
            }
            Some(Entry::External(external)) if external.duration.is_none() => {
                external.duration = Some(secs);
            }
            _ => {}
        }
    }

    /// (Re)start the queue's current item at `start_secs`.
    fn start_current(&mut self, start_secs: f64) {
        self.load_current(start_secs, true);
    }

    /// Open the queue's current item at `start_secs`, playing or paused there.
    fn load_current(&mut self, start_secs: f64, playing: bool) {
        let Some(source) = self.current_index().and_then(|i| self.source_of(i)) else {
            return;
        };
        let token = self.new_token();
        self.player.engine.load(token, source, start_secs);
        if !playing {
            // After the load, which resumes unless a later pause is on record.
            self.player.engine.set_paused(true);
        }
        self.player.current_token = Some(token);
        self.player.pending_next.clear();
        self.player.infos.retain(|&t, _| t == token);
        self.player.position = start_secs;
        self.player.playing = playing;
        self.player.ended = false;
        self.player.retried = false;
        self.player.resuming = false;
        if std::mem::take(&mut self.player.unloaded)
            && self.player.lyrics.is_none()
            && !self.player.lyrics_loading
        {
            // Asked for at startup, perhaps before there was a network.
            self.player.lyrics_for.clear();
        }
        self.send_next();
        self.on_track_changed();
    }

    fn new_token(&mut self) -> u64 {
        self.player.next_token += 1;
        self.player.next_token
    }

    /// Tell the engine what follows the current track (gapless / crossfade).
    fn send_next(&mut self) {
        if self.player.unloaded {
            return; // or the engine would start with it
        }
        let next = self
            .player
            .queue
            .peek_auto_next()
            .and_then(|pos| self.player.queue.at(pos).map(|&item| (pos, item)));
        match next.and_then(|(pos, item)| self.source_of(item).map(|s| (pos, item, s))) {
            Some((pos, item, source)) => {
                // Keep the token (and the preloaded track) if the follow-up is unchanged.
                if self.player.pending_next.values().any(|&v| v == (pos, item)) {
                    return;
                }
                self.player.pending_next.clear();
                let token = self.new_token();
                self.player.pending_next.insert(token, (pos, item));
                self.player.engine.set_next(Some((token, source)));
                self.prefetch_next();
            }
            None => {
                self.player.pending_next.clear();
                self.player.engine.set_next(None);
            }
        }
    }

    /// Once the current track is open, fetch the follow-up's stream URL: the engine only opens
    /// it near the end, and a skip would have to wait for the lookup.
    fn prefetch_next(&self) {
        if self.current_info().is_none() {
            return;
        }
        let song = self
            .player
            .pending_next
            .values()
            .find_map(|&(_, item)| self.tracks.song(item));
        if let Some(song) = song {
            let (yt, video_id) = (Arc::clone(&self.yt), song.video_id.clone());
            self.runtime
                .spawn(async move { yt.prefetch_stream(&video_id).await });
        }
    }

    /// The engine moved on to a follow-up track by itself.
    fn follow_engine(&mut self, token: u64) {
        let Some((pos, item)) = self.player.pending_next.remove(&token) else {
            return;
        };
        // The queue may have been reshuffled since: find the item again if needed.
        let queue = &mut self.player.queue;
        let pos = if queue.at(pos) == Some(&item) {
            Some(pos)
        } else {
            let len = queue.in_play_order().count();
            (0..len).find(|&p| queue.at(p) == Some(&item))
        };
        if let Some(pos) = pos {
            queue.jump_to(pos);
        }
        self.player.current_token = Some(token);
        self.player.pending_next.clear();
        self.player.infos.retain(|&t, _| t == token);
        self.player.retried = false;
        self.player.failures = 0;
        self.send_next();
        self.on_track_changed();
    }

    // ── Engine events ───────────────────────────────────────────────────────

    pub(super) fn tick_engine(&mut self) {
        let Some(window) = self.window() else { return };
        let mut refresh = false;
        for event in self.player.engine.poll() {
            match event {
                EngineEvent::TrackInfo { token, info } => {
                    self.on_track_info(token, info);
                    refresh = true;
                }
                EngineEvent::TrackError { token, message } => {
                    tracing::warn!(token, %message, "could not play track");
                    if Some(token) == self.player.current_token {
                        self.on_track_failed(&message);
                    }
                }
                EngineEvent::Output(info) => {
                    self.player.output = Some(info);
                    refresh = true;
                }
                EngineEvent::OutputError(message) => {
                    tracing::warn!(%message, "audio output problem");
                }
                EngineEvent::Devices(devices) => {
                    self.player.devices = devices;
                    self.refresh_devices(&window);
                }
                EngineEvent::Segment(_) | EngineEvent::End { .. } => {}
            }
        }

        let now = self.player.engine.now();
        if let Some(token) = now.token
            && Some(token) != self.player.current_token
            && self.player.pending_next.contains_key(&token)
        {
            self.follow_engine(token);
        }
        if now.token.is_some() && now.token == self.player.current_token {
            self.player.position = now.position_secs;
            if now.ended && !self.player.ended {
                // The engine stops when the follow-up failed to open (or was not known in
                // time): carry on with the queue, which tries it again.
                if self.player.queue.advance(true).is_some() {
                    self.start_current(0.0);
                } else {
                    self.player.ended = true;
                    self.player.playing = false;
                    self.player.radio_awaited = self.player.radio_loading;
                    refresh = true;
                }
            }
        }

        let telemetry = self.player.engine.telemetry();
        let p = window.global::<PlayerState>();
        p.set_buffer_ms(telemetry.buffered_ms.min(i32::MAX as u32) as i32);
        p.set_underruns(telemetry.underruns.min(i32::MAX as u64) as i32);
        if refresh {
            self.refresh_player();
        } else {
            self.refresh_position(&window);
        }
    }

    fn on_track_info(&mut self, token: u64, info: TrackInfo) {
        let item = if Some(token) == self.player.current_token {
            self.current_index()
        } else {
            self.player.pending_next.get(&token).map(|&(_, item)| item)
        };
        if let Some(index) = item {
            match self.tracks.get_mut(index) {
                Some(Entry::External(e)) => {
                    if let Some(t) = &info.title {
                        e.title.clone_from(t);
                    }
                    if let Some(a) = &info.artist {
                        e.artist.clone_from(a);
                    }
                    e.duration = info.duration_secs;
                    self.session.tracks_changed();
                }
                Some(Entry::Song(s)) if s.duration_secs.is_none() => {
                    s.duration_secs = info.duration_secs.map(|d| d.round() as u32);
                }
                _ => {}
            }
        }
        if Some(token) == self.player.current_token {
            self.player.failures = 0;
            self.player.resuming = false;
        }
        self.player.infos.insert(token, info);
        if Some(token) == self.player.current_token {
            self.prefetch_next();
        }
    }

    fn on_track_failed(&mut self, message: &str) {
        // A stream URL can expire or die mid-song: look it up afresh, once.
        let video_id = self.current_song().map(|s| s.video_id.clone());
        if !self.player.retried
            && let Some(video_id) = &video_id
        {
            self.yt.forget_stream(video_id);
            let resuming = self.player.resuming;
            self.load_current(self.player.position, self.player.playing);
            self.player.resuming = resuming;
            self.player.retried = true;
            return;
        }
        let title = self
            .current_index()
            .map(|i| self.track_row(i, slint::Image::default()).title)
            .unwrap_or_default();
        self.notice(NoticeKind::Playback, &title, message);
        if !self.player.playing || self.player.resuming {
            // Paused stays paused, and a restored song that does not open (no network yet) is not
            // skipped, which would lose the place in it: playing tries it again.
            self.player.engine.stop();
            self.unload(self.player.position);
            self.refresh_player();
            return;
        }
        self.player.failures += 1;
        if self.player.failures < MAX_FAILURES && self.player.queue.advance(false).is_some() {
            self.start_current(0.0);
        } else {
            self.player.failures = 0;
            self.player.engine.stop();
            self.player.playing = false;
            self.player.ended = true;
            self.refresh_player();
        }
    }

    // ── Transport ───────────────────────────────────────────────────────────

    pub(super) fn toggle_play(&mut self) {
        if self.current_index().is_none() {
            return;
        }
        self.player.radio_awaited = false;
        if self.player.ended {
            let resumes = self.player.unloaded;
            let from = if resumes || self.player.position + 1.0 < self.duration_now() {
                self.player.position
            } else {
                0.0
            };
            self.start_current(from);
            self.player.resuming = resumes;
            return;
        }
        self.player.playing = !self.player.playing;
        self.player.engine.set_paused(!self.player.playing);
        if let Some(w) = self.window() {
            self.refresh_position(&w);
        }
    }

    pub(super) fn next(&mut self) {
        if self.player.queue.advance(false).is_some() {
            self.start_current(0.0);
        }
    }

    pub(super) fn previous(&mut self) {
        if self.player.position > RESTART_THRESHOLD_SECS {
            self.seek(0.0);
            return;
        }
        let before = self.player.queue.position();
        self.player.queue.previous();
        if self.player.queue.position() == before {
            self.seek(0.0);
        } else {
            self.start_current(0.0);
        }
    }

    pub(super) fn seek(&mut self, seconds: f64) {
        let seconds = seconds.clamp(0.0, self.duration_now().max(0.0));
        if self.player.unloaded {
            self.load_current(seconds, false);
            self.player.resuming = true;
        } else if self.player.ended {
            self.start_current(seconds);
        } else {
            self.player.engine.seek(seconds);
            self.player.position = seconds;
        }
        self.mpris.seeked(seconds);
        if let Some(w) = self.window() {
            self.refresh_position(&w);
        }
    }

    pub(super) fn jump_to(&mut self, position: usize) {
        if self.player.queue.jump_to(position).is_some() {
            self.start_current(0.0);
        }
    }

    pub(super) fn toggle_shuffle(&mut self) {
        let on = !self.player.queue.shuffle();
        self.player.queue.set_shuffle(on);
        self.send_next();
        self.refresh_player();
    }

    pub(super) fn cycle_repeat(&mut self) {
        self.set_repeat(self.player.queue.repeat().next());
    }

    pub(super) fn set_repeat(&mut self, mode: RepeatMode) {
        self.player.queue.set_repeat(mode);
        self.send_next();
        self.replenish();
        if let Some(w) = self.window() {
            w.global::<PlayerState>().set_repeat_mode(mode.as_index());
        }
    }

    pub(super) fn apply_volume(&self) {
        let player = &self.player;
        player
            .engine
            .set_volume(if player.muted { 0.0 } else { player.volume });
        if let Some(w) = self.window() {
            let p = w.global::<PlayerState>();
            p.set_volume(player.volume);
            p.set_muted(player.muted);
        }
    }

    pub(super) fn select_device(&mut self, index: i32) {
        let id = usize::try_from(index)
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| self.player.devices.get(i))
            .map(|d| d.id.clone());
        self.player.device.clone_from(&id);
        self.player.engine.select_device(id);
        if let Some(w) = self.window() {
            self.refresh_devices(&w);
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

/// Index of the lyric line active at `position_ms` (last line whose time has passed), or -1.
fn current_line(starts: impl Iterator<Item = u32>, position_ms: u32) -> i32 {
    starts.take_while(|&t| t <= position_ms).count() as i32 - 1
}

#[cfg(test)]
mod tests {
    use super::{current_line, khz};

    #[test]
    fn finds_the_active_lyric_line() {
        let times = [80, 5_000, 10_000];
        assert_eq!(current_line(times.into_iter(), 0), -1);
        assert_eq!(current_line(times.into_iter(), 80), 0);
        assert_eq!(current_line(times.into_iter(), 7_500), 1);
        assert_eq!(current_line(times.into_iter(), 99_000), 2);
    }

    #[test]
    fn formats_sample_rates() {
        assert_eq!(khz(48_000), "48 kHz");
        assert_eq!(khz(44_100), "44.1 kHz");
        assert_eq!(khz(96_000), "96 kHz");
    }
}
