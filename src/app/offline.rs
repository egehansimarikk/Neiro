//! The disk cache as the user sees it: what is on disk and what is kept offline, the download
//! worker's plan, and the audio limit.

use std::{
    collections::HashSet,
    sync::Arc,
    time::{Duration, Instant},
};

use crossbeam::channel::Sender;
use slint::ComponentHandle;
use tokio::{runtime::Handle, sync::watch};

use crate::{
    audio::CachedFile,
    player::{PlayQueue, RepeatMode},
    storage::{BlockReader, Cache, TrackMeta, TrackRecord},
    ui::{AppState, PlayerState},
    ytm::{YtMusic, model::Song},
};

use super::{
    Controller, Msg,
    content::{LIKED_PAGE, collection},
    prefetch::{self, Fetcher, Job, Plan},
};

/// How many of the songs coming up are downloaded ahead.
const AHEAD: usize = 3;
/// A dragged slider is left alone this long before anything is evicted for it.
const LIMIT_SETTLES: Duration = Duration::from_secs(2);
const MIB: u64 = 1024 * 1024;

impl CachedFile for BlockReader {
    fn size(&self) -> u64 {
        BlockReader::size(self)
    }
}

pub(super) fn meta_of(song: &Song) -> TrackMeta {
    TrackMeta {
        title: song.title.clone(),
        artists: song.artists.clone(),
        album: song.album.clone(),
        artist_id: song.artist_id.clone(),
        album_id: song.album_id.clone(),
        duration_secs: song.duration_secs,
        thumbnail: song.thumbnail.clone(),
        explicit: song.explicit,
    }
}

fn song_of(record: &TrackRecord) -> Song {
    let meta = record.meta.clone();
    Song {
        video_id: record.video_id.clone(),
        title: meta.title,
        artists: meta.artists,
        album: meta.album,
        artist_id: meta.artist_id,
        album_id: meta.album_id,
        duration_secs: meta.duration_secs,
        thumbnail: meta.thumbnail,
        explicit: meta.explicit,
    }
}

fn job(song: &Song) -> Job {
    Job {
        video_id: song.video_id.clone(),
        meta: meta_of(song),
    }
}

/// The items that play after the current one, soonest first.
fn upcoming<T: Copy + PartialEq>(queue: &PlayQueue<T>, count: usize) -> Vec<T> {
    let len = queue.in_play_order().count();
    let Some(position) = queue.position() else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for step in 1..len {
        let mut at = position + step;
        if at >= len {
            if queue.repeat() == RepeatMode::Off {
                break;
            }
            at -= len;
        }
        if let Some(&item) = queue.at(at)
            && queue.current() != Some(&item)
            && !items.contains(&item)
        {
            items.push(item);
            if items.len() == count {
                break;
            }
        }
    }
    items
}

struct Downloads {
    yt: Arc<YtMusic>,
    tx: Sender<Msg>,
}

impl Fetcher for Downloads {
    async fn has(&self, video_id: &str) -> bool {
        self.yt.has_audio(video_id).await
    }

    async fn fetch(&self, video_id: &str) -> Option<Vec<u8>> {
        self.yt
            .download_audio(video_id)
            .await
            .inspect_err(|err| tracing::debug!(%err, video_id, "could not download ahead"))
            .ok()
    }

    async fn store(&self, job: &Job, bytes: Vec<u8>) -> bool {
        let (yt, job) = (Arc::clone(&self.yt), job.clone());
        let id = job.video_id.clone();
        let stored =
            tokio::task::spawn_blocking(move || yt.store_audio(&job.video_id, &job.meta, &bytes));
        if stored.await.is_err() {
            return false;
        }
        // The receiver only disappears when the app is closing.
        let _ = self.tx.send(Msg::CacheChanged);
        // Any copy: a Premium account may only have been given the 128 kbps stream this time.
        self.yt.has_any_audio(&id).await
    }
}

/// What the last look at the cache index found.
pub(super) struct Offline {
    plan: watch::Sender<Plan>,
    /// Kept tracks that still need downloading.
    wanted: Arc<Vec<Job>>,
    pub cached: HashSet<String>,
    pub kept: HashSet<String>,
    /// Page / tile ids of the playlists and albums kept.
    pub lists: HashSet<String>,
    /// The tracks playable without the network, as listed.
    pub songs: Vec<usize>,
    /// Set once the saved sign-in is known: downloading before that would ignore the account.
    pub ready: bool,
    /// Bumped on sign-out: a list asked for before is not kept after.
    epoch: u64,
    attempt: u64,
    loading: bool,
    stale: bool,
    pub limit_mb: i32,
    limit_due: Option<Instant>,
    /// The engine token whose play has been counted.
    counted: Option<u64>,
}

impl Offline {
    pub fn start(
        runtime: &Handle,
        yt: &Arc<YtMusic>,
        tx: &Sender<Msg>,
        cache: Option<&Cache>,
    ) -> Self {
        let (plan, plans) = watch::channel(Plan::default());
        if cache.is_some() {
            let downloads = Downloads {
                yt: Arc::clone(yt),
                tx: tx.clone(),
            };
            runtime.spawn(prefetch::run(downloads, plans));
        }
        Self {
            plan,
            wanted: Arc::default(),
            cached: HashSet::new(),
            kept: HashSet::new(),
            lists: HashSet::new(),
            songs: Vec::new(),
            ready: false,
            epoch: 0,
            attempt: 0,
            loading: false,
            stale: false,
            limit_mb: 0,
            limit_due: None,
            counted: None,
        }
    }

    fn send(&self, new: Plan) {
        self.plan.send_if_modified(|plan| {
            let changed = plan.differs(&new);
            if changed {
                *plan = new;
            }
            changed
        });
    }

    /// What was stored before may be gone: the worker is to look again.
    pub fn look_again(&mut self) {
        self.attempt += 1;
    }

    /// Stop every download (signing out).
    pub fn stop(&mut self) {
        self.ready = false;
        self.epoch += 1;
        self.wanted = Arc::default();
        self.send(Plan::default());
    }
}

impl Controller {
    /// Ask the index what is there (on the blocking pool; answered by [`Msg::Offline`]).
    pub(super) fn request_offline(&mut self) {
        let Some(cache) = self.cache.clone() else {
            return;
        };
        if self.offline.loading {
            self.offline.stale = true;
            return;
        }
        self.offline.loading = true;
        self.spawn(async move {
            let read = tokio::task::spawn_blocking(move || {
                let records = cache.tracks().inspect_err(|err| {
                    tracing::warn!(%err, "could not read the cached tracks");
                });
                (records.unwrap_or_default(), cache.usage())
            });
            let (records, bytes) = read.await.unwrap_or_default();
            Msg::Offline { records, bytes }
        });
    }

    pub(super) fn on_offline(&mut self, mut records: Vec<TrackRecord>, bytes: u64) {
        self.offline.loading = false;
        if std::mem::take(&mut self.offline.stale) {
            self.request_offline();
        }
        self.on_cache_size(bytes);

        let ids = |wanted: fn(&TrackRecord) -> bool| {
            records
                .iter()
                .filter(|r| wanted(r))
                .map(|r| r.video_id.clone())
                .collect::<HashSet<_>>()
        };
        self.offline.cached = ids(|r| r.cached);
        self.offline.kept = ids(TrackRecord::kept);
        self.offline.lists = records.iter().flat_map(|r| r.lists.clone()).collect();

        records.retain(|r| (r.cached || r.kept()) && !r.meta.title.is_empty());
        records.sort_by_cached_key(|r| (r.meta.title.to_lowercase(), r.video_id.clone()));
        let kept_bytes: u64 = records
            .iter()
            .filter(|r| r.cached && r.kept())
            .map(|r| r.size)
            .sum();
        let wanted: Vec<Job> = records
            .iter()
            .filter(|r| r.kept() && !r.cached)
            .map(|r| job(&song_of(r)))
            .collect();
        if *self.offline.wanted != wanted {
            self.offline.wanted = Arc::new(wanted);
        }
        let songs: Vec<usize> = records
            .iter()
            .filter(|r| r.cached)
            .map(|r| self.tracks.add_song(&song_of(r)))
            .collect();
        let relisted = songs != self.offline.songs;
        self.offline.songs = songs;

        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        if relisted {
            let shown = self.offline.songs.clone();
            if let Some(songs) = self.long_tracks_model("offline", &app.get_offline_songs(), &shown)
            {
                app.set_offline_songs(songs);
            }
        }
        app.set_kept_mb(kept_bytes.div_ceil(MIB).try_into().unwrap_or(i32::MAX));
        self.apply_status();
        self.show_detail_kept();
        let player = window.global::<PlayerState>();
        let mut current = player.get_current();
        let id = current.id.as_str();
        current.offline = self.offline.cached.contains(id);
        current.kept = self.offline.kept.contains(id);
        player.set_current(current);
    }

    pub(super) fn keep_track(&mut self, id: &str, keep: bool) {
        let Some(song) = self
            .tracks
            .index_of(id)
            .and_then(|i| self.tracks.song(i))
            .cloned()
        else {
            return;
        };
        self.change_kept(move |cache| {
            if keep {
                cache.pin(&[(&song.video_id, &meta_of(&song))], None)
            } else {
                cache.unpin(&song.video_id)
            }
        });
    }

    /// Keep a playlist, album or mix (by its page id, or `liked`) offline, or stop to.
    pub(super) fn keep_list(&mut self, id: &str, keep: bool) {
        let id = id.to_owned();
        if !keep {
            self.change_kept(move |cache| cache.unpin_list(&id));
            return;
        }
        // A list still being read is asked for as a whole.
        let known = if id == "liked" {
            self.content.all_liked().map(|songs| {
                songs
                    .iter()
                    .filter_map(|&i| self.tracks.song(i).cloned())
                    .collect()
            })
        } else {
            self.content.page_songs(&id)
        };
        match known {
            Some(songs) => self.pin_list(id, songs),
            None => {
                let (yt, epoch) = (Arc::clone(&self.yt), self.offline.epoch);
                self.spawn(async move {
                    let page = if id == "liked" { LIKED_PAGE } else { &id };
                    let result = collection(&yt, page).await;
                    Msg::ListToKeep {
                        epoch,
                        result: result.map(|r| r.songs).map_err(|e| e.to_string()),
                        id,
                    }
                });
            }
        }
    }

    pub(super) fn on_list_to_keep(
        &mut self,
        epoch: u64,
        id: String,
        result: Result<Vec<Song>, String>,
    ) {
        if epoch != self.offline.epoch {
            return;
        }
        match result {
            Ok(songs) => self.pin_list(id, songs),
            Err(err) => self.notice(crate::ui::NoticeKind::Request, "", &err),
        }
    }

    fn pin_list(&mut self, id: String, songs: Vec<Song>) {
        self.change_kept(move |cache| {
            let jobs: Vec<Job> = songs.iter().map(job).collect();
            let tracks: Vec<(&str, &TrackMeta)> = jobs
                .iter()
                .map(|j| (j.video_id.as_str(), &j.meta))
                .collect();
            cache.pin(&tracks, Some(&id))
        });
    }

    fn change_kept(
        &mut self,
        change: impl FnOnce(&Cache) -> Result<(), crate::storage::Error> + Send + 'static,
    ) {
        let Some(cache) = self.cache.clone() else {
            return;
        };
        // Asking again is a reason to try what failed again.
        self.offline.attempt += 1;
        let tx = self.tx.clone();
        self.runtime.spawn_blocking(move || {
            if let Err(err) = change(&cache) {
                tracing::warn!(%err, "could not change what is kept offline");
            }
            // The receiver only disappears when the app is closing.
            let _ = tx.send(Msg::CacheChanged);
        });
    }

    /// Whether the page on screen can be kept, and whether it is.
    pub(super) fn show_detail_kept(&self) {
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        let id = self.content.detail_id();
        app.set_detail_id(id.into());
        app.set_detail_can_keep(self.cache.is_some() && !id.starts_with("UC"));
        app.set_detail_kept(self.offline.lists.contains(id));
        app.set_liked_kept(self.offline.lists.contains("liked"));
    }

    fn plan_downloads(&mut self) {
        if !self.offline.ready {
            return;
        }
        let Some(window) = self.window() else { return };
        // Nothing is fetched for a restored queue before it plays.
        let ahead = window.global::<AppState>().get_prefetch() && !self.player.is_unloaded();
        let next = if ahead {
            upcoming(&self.player.queue, AHEAD)
                .into_iter()
                .filter_map(|i| self.tracks.song(i).map(job))
                .collect()
        } else {
            Vec::new()
        };
        self.offline.send(Plan {
            next,
            kept: Arc::clone(&self.offline.wanted),
            hold: self.player.is_opening(),
            attempt: self.offline.attempt,
        });
    }

    /// Called on every tick: the plan follows the queue, the limit the slider.
    pub(super) fn sync_offline(&mut self) {
        self.plan_downloads();
        let (Some(window), Some(cache)) = (self.window(), self.cache.clone()) else {
            return;
        };
        let limit = window.global::<AppState>().get_cache_limit_mb();
        if limit != self.offline.limit_mb {
            self.offline.limit_mb = limit;
            self.offline.limit_due = Some(Instant::now() + LIMIT_SETTLES);
        }
        if self.offline.limit_due.is_some_and(|t| t <= Instant::now()) {
            self.offline.limit_due = None;
            let (limit, tx) = (self.offline.limit_mb, self.tx.clone());
            let trimmed = cache.clone();
            self.runtime.spawn_blocking(move || {
                trimmed.set_audio_limit(u64::try_from(limit).unwrap_or(0) * MIB);
                if let Err(err) = trimmed.trim() {
                    tracing::warn!(%err, "could not shrink the cache");
                }
                // The receiver only disappears when the app is closing.
                let _ = tx.send(Msg::CacheChanged);
            });
        }
        if let Some((token, song)) = self.player.opened_song(&self.tracks)
            && self.offline.counted != Some(token)
        {
            self.offline.counted = Some(token);
            let (video_id, meta) = (song.video_id.clone(), meta_of(song));
            self.runtime.spawn_blocking(move || {
                if let Err(err) = cache.played(&video_id, &meta) {
                    tracing::debug!(%err, "could not count the play");
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_songs_follow_the_play_order_without_repeats() {
        let mut queue = PlayQueue::new(1);
        queue.replace(vec![10, 11, 12, 13, 14], 3);
        assert_eq!(upcoming(&queue, 3), [14]);
        queue.set_repeat(RepeatMode::All);
        assert_eq!(upcoming(&queue, 3), [14, 10, 11]);
        queue.replace(vec![1, 2, 1, 2], 0);
        assert_eq!(upcoming(&queue, 3), [2]);
        queue.replace(Vec::new(), 0);
        assert!(upcoming(&queue, 3).is_empty());
    }
}
