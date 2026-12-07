//! The desktop around the player: media controls (MPRIS) and the cache shown in Settings.

use slint::ComponentHandle;

use crate::{
    linux::mpris::{self, Command, Loop, Status},
    player::RepeatMode,
    ui::{AppState, NoticeKind},
    ytm::model,
};

use super::{Controller, Msg, covers::LARGE, models::Entry};

impl Controller {
    fn mpris_track(&self) -> Option<mpris::Track> {
        let index = self.current_index()?;
        let mut track = mpris::Track {
            id: index as u64,
            length_secs: self.duration_of(index),
            ..mpris::Track::default()
        };
        match self.tracks.get(index)? {
            Entry::Song(song) => {
                track.title.clone_from(&song.title);
                track.artist.clone_from(&song.artists);
                track.album.clone_from(&song.album);
                track.art_url = song
                    .thumbnail
                    .as_deref()
                    .map(|url| model::sized_thumbnail(url, LARGE))
                    .unwrap_or_default();
                track.url = format!("https://music.youtube.com/watch?v={}", song.video_id);
            }
            Entry::External(external) => {
                track.title.clone_from(&external.title);
                track.artist.clone_from(&external.artist);
            }
        }
        Some(track)
    }

    /// Show the desktop what is going on. Cheap when nothing changed.
    pub(super) fn sync_mpris(&self) {
        let queue = &self.player.queue;
        let track = self.mpris_track();
        let status = match &track {
            Some(_) if self.player.is_playing() => Status::Playing,
            Some(_) if !self.player.is_ended() => Status::Paused,
            _ => Status::Stopped,
        };
        let more_after = queue
            .position()
            .is_some_and(|p| p + 1 < queue.in_play_order().count());
        self.mpris.update(
            mpris::State {
                status,
                loop_mode: match queue.repeat() {
                    RepeatMode::Off => Loop::Off,
                    RepeatMode::All => Loop::Playlist,
                    RepeatMode::One => Loop::Track,
                },
                shuffle: queue.shuffle(),
                volume: if self.player.muted {
                    0.0
                } else {
                    f64::from(self.player.volume)
                },
                can_go_next: track.is_some() && (more_after || queue.repeat() != RepeatMode::Off),
                track,
            },
            self.player.position(),
        );
    }

    pub(super) fn on_media_command(&mut self, command: Command) {
        match command {
            Command::Play if !self.player.is_playing() => self.toggle_play(),
            Command::Pause if self.player.is_playing() => self.toggle_play(),
            Command::Play | Command::Pause => {}
            Command::PlayPause => self.toggle_play(),
            Command::Stop => {
                if self.player.is_playing() {
                    self.toggle_play();
                }
                if self.current_index().is_some() && !self.player.is_ended() {
                    self.seek(0.0);
                }
            }
            Command::Next => self.next(),
            Command::Previous => self.previous(),
            Command::SeekBy(offset) => {
                let target = self.player.position() + offset;
                let length = self.current_index().map_or(0.0, |i| self.duration_of(i));
                // The spec: seeking past the end acts like Next.
                if length > 0.0 && target > length {
                    self.next();
                } else {
                    self.seek(target);
                }
            }
            Command::SeekTo { track, secs } => {
                if self.current_index().map(|i| i as u64) == Some(track) {
                    self.seek(secs);
                }
            }
            Command::SetLoop(mode) => self.set_repeat(match mode {
                Loop::Off => RepeatMode::Off,
                Loop::Playlist => RepeatMode::All,
                Loop::Track => RepeatMode::One,
            }),
            Command::SetShuffle(on) => {
                if on != self.player.queue.shuffle() {
                    self.toggle_shuffle();
                }
            }
            Command::SetVolume(volume) => {
                self.player.volume = volume as f32;
                self.player.muted = false;
                self.apply_volume();
            }
            Command::Quit => {
                if let Err(err) = slint::quit_event_loop() {
                    tracing::warn!(%err, "could not quit");
                }
            }
        }
    }

    // ── Cache ───────────────────────────────────────────────────────────────

    /// Measure the cache (it may be busy writing, so not on this thread).
    pub(super) fn request_cache_size(&self) {
        let Some(cache) = self.cache.clone() else {
            return;
        };
        self.spawn(async move {
            let bytes = tokio::task::spawn_blocking(move || cache.usage()).await;
            Msg::CacheSize(bytes.unwrap_or(0))
        });
    }

    pub(super) fn on_cache_size(&self, bytes: u64) {
        if let Some(window) = self.window() {
            let megabytes = bytes.div_ceil(1_000_000).min(i32::MAX as u64);
            window.global::<AppState>().set_cache_mb(megabytes as i32);
        }
    }

    pub(super) fn clear_cache(&mut self) {
        let Some(cache) = self.cache.clone() else {
            return;
        };
        self.covers.forget_requests();
        let tx = self.tx.clone();
        self.runtime.spawn_blocking(move || {
            if let Err(err) = cache.clear() {
                // The receiver only disappears when the app is closing.
                let _ = tx.send(Msg::Failed(NoticeKind::Request, err.to_string()));
            }
            let _ = tx.send(Msg::CacheSize(cache.usage()));
        });
    }
}
