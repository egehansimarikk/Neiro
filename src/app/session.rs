//! The playback session: what was playing, where, the queue and the open panels. Saved while
//! Neiro runs, and brought back paused on the next start. Volume, mute and repeat are settings
//! (`settings.rs`) and come back with those.
//!
//! Every snapshot is taken on the UI thread and written by one thread in the order taken, so a
//! periodic save can never overwrite a newer one, not even the last one on exit.

use std::{
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use slint::ComponentHandle;

use crate::{
    audio::Source,
    player::Arrangement,
    storage::{self, Store, Writer},
    ui::{AppState, AppWindow, PlayerState},
    ytm::model::Song,
};

use super::{
    Controller,
    models::{Entry, External},
};

/// Database keys. The queue has its own: it can be long and rarely changes, while the rest is
/// written every few seconds. Both are written in one transaction.
const STATE_KEY: &str = "playback_session";
const QUEUE_KEY: &str = "playback_queue";
/// Raised only for a change older versions would misread; new fields just take their defaults.
const VERSION: u32 = 1;
/// How often mere progress (position, lyrics scrolling) is written.
const PROGRESS_EVERY: Duration = Duration::from_secs(5);
/// How far the position may run ahead of the clock before it counts as a seek.
const JUMP_SLACK: Duration = Duration::from_secs(1);
/// A song saved this close to its end starts over.
const NEAR_END_MS: u64 = 3000;

/// What the side drawer shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Panel {
    #[default]
    None,
    NowPlaying,
    Lyrics,
    Queue,
    Equalizer,
}

impl Panel {
    fn shown(open: bool, tab: i32) -> Self {
        match (open, tab) {
            (false, _) => Self::None,
            (true, 1) => Self::Lyrics,
            (true, 2) => Self::Queue,
            (true, 3) => Self::Equalizer,
            (true, _) => Self::NowPlaying,
        }
    }

    /// `AppState.side-tab`, unless the drawer is closed.
    fn tab(self) -> Option<i32> {
        match self {
            Self::None => None,
            Self::NowPlaying => Some(0),
            Self::Lyrics => Some(1),
            Self::Queue => Some(2),
            Self::Equalizer => Some(3),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct PlaybackSessionState {
    version: u32,
    /// The current track's position in play order.
    queue_index: Option<usize>,
    position_ms: u64,
    /// 0 = unknown.
    duration_ms: u64,
    panel: Panel,
    /// The full-window Now Playing view, and its side: 0 lyrics, 1 up next.
    now_playing_open: bool,
    now_playing_tab: i32,
    /// How far unsynced lyrics are scrolled, 0..1: their height depends on the window. Synced
    /// ones follow `position_ms`.
    lyrics_scroll_offset: f32,
    /// The radio was cleared from this queue by hand: it is not to come back by itself.
    radio_cleared: bool,
    /// Stored under a key of its own.
    #[serde(skip)]
    queue: Arc<SessionQueue>,
}

impl Default for PlaybackSessionState {
    fn default() -> Self {
        Self {
            version: VERSION,
            queue_index: None,
            position_ms: 0,
            duration_ms: 0,
            panel: Panel::None,
            now_playing_open: false,
            now_playing_tab: 0,
            lyrics_scroll_offset: 0.0,
            radio_cleared: false,
            queue: Arc::default(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct SessionQueue {
    tracks: Vec<SessionTrack>,
    arrangement: Arrangement,
}

/// A YouTube song (`video_id`), or something opened from the command line (`file` / `url`).
/// Never a stream address: those expire, and are looked up again on play.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
struct SessionTrack {
    video_id: String,
    file: Option<PathBuf>,
    url: Option<String>,
    title: String,
    artists: String,
    artist_id: Option<String>,
    album: String,
    album_id: Option<String>,
    duration_ms: Option<u64>,
    thumbnail: Option<String>,
    explicit: bool,
}

impl SessionTrack {
    fn of(entry: &Entry) -> Self {
        match entry {
            Entry::Song(song) => Self {
                video_id: song.video_id.clone(),
                title: song.title.clone(),
                artists: song.artists.clone(),
                artist_id: song.artist_id.clone(),
                album: song.album.clone(),
                album_id: song.album_id.clone(),
                duration_ms: song.duration_secs.map(|s| u64::from(s) * 1000),
                thumbnail: song.thumbnail.clone(),
                explicit: song.explicit,
                ..Self::default()
            },
            Entry::External(external) => {
                let mut track = Self {
                    title: external.title.clone(),
                    artists: external.artist.clone(),
                    duration_ms: external.duration.map(to_ms),
                    ..Self::default()
                };
                match &external.source {
                    // The next start may be from another directory.
                    Source::File(path) => {
                        track.file =
                            Some(std::path::absolute(path).unwrap_or_else(|_| path.clone()));
                    }
                    Source::Url(url) => track.url = Some(url.clone()),
                    // YouTube songs are entries of their own.
                    Source::Remote(_) => {}
                    #[cfg(test)]
                    Source::Synth { .. } => {}
                }
                track
            }
        }
    }

    /// `None` if it does not say what to play.
    fn into_entry(self) -> Option<Entry> {
        if !self.video_id.is_empty() {
            return Some(Entry::Song(Song {
                video_id: self.video_id,
                title: self.title,
                artists: self.artists,
                artist_id: self.artist_id,
                album: self.album,
                album_id: self.album_id,
                duration_secs: self.duration_ms.map(to_whole_secs),
                thumbnail: self.thumbnail,
                explicit: self.explicit,
            }));
        }
        let source = self
            .file
            .map(Source::File)
            .or_else(|| self.url.map(Source::Url))?;
        Some(Entry::External(External {
            source,
            title: self.title,
            artist: self.artists,
            duration: self.duration_ms.map(to_secs),
        }))
    }
}

fn to_ms(secs: f64) -> u64 {
    // A float cast saturates, and makes 0 of NaN and negative numbers.
    (secs * 1000.0).round() as u64
}

fn to_secs(ms: u64) -> f64 {
    ms as f64 / 1000.0
}

fn to_whole_secs(ms: u64) -> u32 {
    u32::try_from((ms + 500) / 1000).unwrap_or(u32::MAX)
}

impl PlaybackSessionState {
    /// The last session; `None` if there is none this version can read.
    pub fn load(store: &Store) -> Option<Self> {
        let read = || -> Result<Option<Self>, storage::Error> {
            let Some(mut state) = store.get::<Self>(STATE_KEY)? else {
                return Ok(None);
            };
            if state.version > VERSION {
                tracing::info!(
                    version = state.version,
                    "the last session is of a newer Neiro"
                );
                return Ok(None);
            }
            state.queue = Arc::new(store.get(QUEUE_KEY)?.unwrap_or_default());
            Ok(Some(state))
        };
        read()
            .inspect_err(|err| tracing::warn!(%err, "could not read the last session"))
            .ok()
            .flatten()
    }

    /// Where to go on, in seconds: not in the last moments of a song, which starts over.
    fn resume_secs(&self) -> f64 {
        let ends = self.duration_ms > 0
            && self.position_ms.saturating_add(NEAR_END_MS) >= self.duration_ms;
        if ends { 0.0 } else { to_secs(self.position_ms) }
    }

    /// Without what changes all the time by itself or while scrolling.
    fn settled(&self) -> Self {
        Self {
            position_ms: 0,
            lyrics_scroll_offset: 0.0,
            ..self.clone()
        }
    }
}

/// Start the thread that writes sessions. The queue is only written when it is another one.
pub(super) fn writer(store: Arc<Store>) -> Result<Writer<PlaybackSessionState>, storage::Error> {
    let mut written: Option<Arc<SessionQueue>> = None;
    Writer::with(store, move |store, state: &PlaybackSessionState| {
        let mut values = vec![(STATE_KEY, serde_json::to_vec(state)?)];
        let same = written
            .as_ref()
            .is_some_and(|queue| Arc::ptr_eq(queue, &state.queue));
        if !same {
            values.push((QUEUE_KEY, serde_json::to_vec(&*state.queue)?));
        }
        store.put_all(&values)?;
        written = Some(Arc::clone(&state.queue));
        Ok(())
    })
}

/// A session as last handed to the storage thread.
struct Saved {
    state: PlaybackSessionState,
    playing: bool,
    at: Instant,
}

impl Saved {
    /// Whether what is there now is to be written: at once after anything the user would notice
    /// (track, pause, seek, queue, panels), mere progress only every so often.
    fn is_outdated(&self, now: &Self, closing: bool) -> bool {
        self.playing != now.playing
            || self.state.settled() != now.state.settled()
            || self.jumped(now)
            || (self.state != now.state
                && (closing || now.at.duration_since(self.at) >= PROGRESS_EVERY))
    }

    /// Whether the position is not where playing on would have taken it. Told by the position
    /// itself: after a seek the engine still reports the old one for a moment.
    fn jumped(&self, now: &Self) -> bool {
        let played = if now.playing {
            now.at.duration_since(self.at) + JUMP_SLACK
        } else {
            Duration::ZERO
        };
        let (from, to) = (self.state.position_ms, now.state.position_ms);
        to < from || u128::from(to - from) > played.as_millis()
    }
}

pub(super) struct Session {
    writer: Option<Writer<PlaybackSessionState>>,
    saved: Option<Saved>,
    /// The queue as last put together, and the revision it was then.
    queue: Arc<SessionQueue>,
    revision: Option<u64>,
    /// `Playback::generation` when the user signed out: what was queued with the account is not
    /// written any more.
    withheld: Option<u64>,
}

impl Session {
    pub fn new(writer: Option<Writer<PlaybackSessionState>>) -> Self {
        Self {
            writer,
            saved: None,
            queue: Arc::default(),
            revision: None,
            withheld: None,
        }
    }

    /// A queued track has another title or length than before.
    pub fn tracks_changed(&mut self) {
        self.revision = None;
    }

    /// Take no more sessions: the last one is written now, without waiting for it.
    pub fn close(&mut self) {
        if let Some(writer) = &mut self.writer {
            writer.close();
        }
    }
}

impl Controller {
    /// Bring the last session back: the panels, and (unless something else is about to play) the
    /// queue and its current track, paused. Nothing is streamed until the user plays or seeks.
    pub(super) fn restore_playback(
        &mut self,
        window: &AppWindow,
        state: PlaybackSessionState,
        with_queue: bool,
    ) {
        let app = window.global::<AppState>();
        if let Some(tab) = state.panel.tab() {
            app.set_side_tab(tab);
            app.set_side_open(true);
        }
        app.set_now_playing_tab(state.now_playing_tab.clamp(0, 1));
        app.set_now_playing_open(state.now_playing_open);

        let Some(position) = state.queue_index.filter(|_| with_queue) else {
            return;
        };
        let SessionQueue {
            tracks,
            arrangement,
        } = (*state.queue).clone();
        let entries: Option<Vec<Entry>> =
            tracks.into_iter().map(SessionTrack::into_entry).collect();
        let indices = entries.map(|entries| {
            entries
                .into_iter()
                .map(|entry| self.tracks.add(entry))
                .collect::<Vec<_>>()
        });
        let restored = indices
            .is_some_and(|indices| self.player.queue.restore(indices, arrangement, position));
        if !restored {
            tracing::warn!("the last session's queue is damaged");
            return;
        }
        if state.duration_ms > 0 {
            self.know_duration(to_secs(state.duration_ms));
        }
        self.show_unloaded(state.resume_secs(), state.radio_cleared);
        // After the lyrics were asked for, which starts at their top.
        if state.lyrics_scroll_offset.is_finite() {
            window
                .global::<PlayerState>()
                .set_lyrics_scroll(state.lyrics_scroll_offset.clamp(0.0, 1.0));
        }
    }

    /// The user signed out: forget the saved queue, and do not save it again.
    pub(super) fn forget_playback(&mut self) {
        self.session.withheld = Some(self.player.generation);
        self.save_playback(false);
    }

    fn session_queue(&mut self) -> Arc<SessionQueue> {
        let revision = self.player.queue.revision();
        if self.session.revision != Some(revision) {
            let queue = &self.player.queue;
            let tracks = queue.items().iter().map(|&index| {
                self.tracks
                    .get(index)
                    .map(SessionTrack::of)
                    .unwrap_or_default()
            });
            self.session.queue = Arc::new(SessionQueue {
                tracks: tracks.collect(),
                arrangement: queue.arrangement(),
            });
            self.session.revision = Some(revision);
        }
        Arc::clone(&self.session.queue)
    }

    fn playback_session(&mut self, window: &AppWindow) -> PlaybackSessionState {
        let app = window.global::<AppState>();
        let panels = PlaybackSessionState {
            panel: Panel::shown(app.get_side_open(), app.get_side_tab()),
            now_playing_open: app.get_now_playing_open(),
            now_playing_tab: app.get_now_playing_tab(),
            ..PlaybackSessionState::default()
        };
        if self.session.withheld == Some(self.player.generation) {
            return panels;
        }
        let scroll = window.global::<PlayerState>().get_lyrics_scroll();
        PlaybackSessionState {
            queue_index: self.player.queue.position(),
            position_ms: to_ms(self.player.position()),
            duration_ms: to_ms(self.duration_now()),
            lyrics_scroll_offset: if scroll.is_finite() { scroll } else { 0.0 },
            radio_cleared: self.player.radio_cleared(),
            queue: self.session_queue(),
            ..panels
        }
    }

    /// Hand the session to the storage thread if it is worth writing. Called on every tick, and
    /// with `closing` once more on exit.
    pub(super) fn save_playback(&mut self, closing: bool) {
        if self.session.writer.is_none() {
            return;
        }
        let Some(window) = self.window() else { return };
        let now = Saved {
            state: self.playback_session(&window),
            playing: self.player.is_playing(),
            at: Instant::now(),
        };
        let session = &mut self.session;
        if session
            .saved
            .as_ref()
            .is_none_or(|saved| saved.is_outdated(&now, closing))
        {
            if let Some(writer) = &session.writer {
                writer.save(now.state.clone());
            }
            session.saved = Some(now);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{player::PlayQueue, storage::test_dir};

    use super::*;

    fn song(id: &str) -> Entry {
        Entry::Song(Song {
            video_id: id.into(),
            title: format!("Title {id}"),
            artists: "Artist".into(),
            duration_secs: Some(200),
            thumbnail: Some("https://example.org/a.jpg".into()),
            ..Song::default()
        })
    }

    fn state(position_ms: u64) -> PlaybackSessionState {
        let mut queue = PlayQueue::new(3);
        queue.replace(vec![0, 1, 2], 1);
        PlaybackSessionState {
            queue_index: Some(1),
            position_ms,
            duration_ms: 200_000,
            panel: Panel::Lyrics,
            lyrics_scroll_offset: 0.25,
            queue: Arc::new(SessionQueue {
                tracks: ["a", "b", "c"]
                    .iter()
                    .map(|id| SessionTrack::of(&song(id)))
                    .collect(),
                arrangement: queue.arrangement(),
            }),
            ..PlaybackSessionState::default()
        }
    }

    fn saved(state: PlaybackSessionState, at: Instant) -> Saved {
        Saved {
            state,
            playing: true,
            at,
        }
    }

    #[test]
    fn the_last_session_given_is_the_one_read_back() {
        let dir = test_dir("session");
        let path = dir.join("neiro.redb");
        let last = state(83_250);
        {
            let store = Arc::new(Store::open(&path).unwrap());
            assert_eq!(PlaybackSessionState::load(&store), None);
            let mut writer = writer(Arc::clone(&store)).unwrap();
            for position in 0..50 {
                writer.save(state(position));
            }
            // As on exit: closed right after the last snapshot, with others still pending.
            writer.save(last.clone());
            writer.close();
        }
        let store = Arc::new(Store::open(&path).unwrap());
        assert_eq!(PlaybackSessionState::load(&store), Some(last.clone()));

        // Progress alone leaves the stored queue in place.
        {
            let writer = writer(Arc::clone(&store)).unwrap();
            writer.save(last.clone());
            std::thread::sleep(Duration::from_millis(400));
            store.put(QUEUE_KEY, &"untouched").unwrap();
            writer.save(PlaybackSessionState {
                position_ms: 90_000,
                ..last
            });
        }
        assert_eq!(
            store.get::<String>(QUEUE_KEY).unwrap().as_deref(),
            Some("untouched")
        );
        let progress = PlaybackSessionState::load(&store).unwrap();
        assert_eq!(progress.position_ms, 90_000);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn other_versions_are_read_as_far_as_they_can_be() {
        let dir = test_dir("session-versions");
        let store = Store::open(&dir.join("neiro.redb")).unwrap();
        let put = |json: serde_json::Value| store.put(STATE_KEY, &json).unwrap();
        // Fields it lacks take their defaults, fields it has too many are skipped.
        put(serde_json::json!({ "version": 1, "position_ms": 5, "mood": "blue" }));
        let old = PlaybackSessionState::load(&store).unwrap();
        assert_eq!((old.position_ms, old.queue_index), (5, None));
        assert_eq!(old.panel, Panel::None);
        put(serde_json::json!({ "version": VERSION + 1, "position_ms": 5 }));
        assert_eq!(PlaybackSessionState::load(&store), None);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_song_about_to_end_starts_over() {
        assert_eq!(state(83_250).resume_secs(), 83.25);
        assert_eq!(state(196_999).resume_secs(), 196.999);
        assert_eq!(state(197_000).resume_secs(), 0.0);
        assert_eq!(state(250_000).resume_secs(), 0.0);
        let unknown = PlaybackSessionState {
            duration_ms: 0,
            ..state(83_250)
        };
        assert_eq!(unknown.resume_secs(), 83.25);
    }

    #[test]
    fn progress_is_written_seldom_and_everything_else_at_once() {
        let start = Instant::now();
        let soon = start + Duration::from_millis(100);
        let later = start + PROGRESS_EVERY;
        let before = saved(state(1000), start);
        assert!(!before.is_outdated(&saved(state(1100), soon), false));
        assert!(before.is_outdated(&saved(state(6000), later), false));
        // Exit does not wait; nothing new is never written.
        assert!(before.is_outdated(&saved(state(1100), soon), true));
        assert!(!before.is_outdated(&saved(state(1000), later), true));

        let changes: [fn(&mut Saved); 7] = [
            |s| s.playing = false,
            |s| s.state.position_ms = 999,
            |s| s.state.position_ms = 11_000,
            |s| s.state.queue_index = Some(2),
            |s| s.state.panel = Panel::Queue,
            |s| s.state.now_playing_open = true,
            |s| s.state.queue = Arc::default(),
        ];
        for (i, change) in changes.into_iter().enumerate() {
            let mut now = saved(state(1100), soon);
            change(&mut now);
            assert!(before.is_outdated(&now, false), "change {i}");
        }

        // While paused, the position only moves when the user moves it.
        let paused = |position, at| Saved {
            playing: false,
            ..saved(state(position), at)
        };
        assert!(!paused(1000, start).is_outdated(&paused(1000, later), false));
        assert!(paused(1000, start).is_outdated(&paused(1100, soon), false));
    }

    #[test]
    fn files_and_songs_survive_and_streams_are_not_kept() {
        let back = SessionTrack::of(&song("abc")).into_entry();
        assert!(matches!(
            back,
            Some(Entry::Song(s)) if s.video_id == "abc" && s.duration_secs == Some(200)
        ));

        let file = SessionTrack::of(&Entry::External(External {
            source: Source::File("music/a.flac".into()),
            title: "a".into(),
            artist: String::new(),
            duration: Some(12.5),
        }));
        assert!(file.file.as_ref().is_some_and(|path| path.is_absolute()));
        assert!(matches!(
            file.into_entry(),
            Some(Entry::External(e)) if e.duration == Some(12.5)
        ));
        assert!(SessionTrack::default().into_entry().is_none());
    }

    #[test]
    fn panels_map_to_drawer_tabs_and_back() {
        for tab in 0..4 {
            assert_eq!(Panel::shown(true, tab).tab(), Some(tab));
            assert_eq!(Panel::shown(false, tab), Panel::None);
        }
    }
}
