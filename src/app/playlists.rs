//! Which of the account's playlists hold which songs (the status badges), and the dialog that
//! changes that. Nothing here is written to disk: it is all about the account.

use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::Arc,
};

use futures_util::{StreamExt as _, stream};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{
    ui::{LoadState, NoticeKind, PlaylistChoice, PlaylistState},
    ytm::model::{Card, editable_playlist},
};

use super::{Controller, Msg};

/// Playlists read at the same time.
const PARALLEL: usize = 3;

/// A playlist of the account that songs can be put into.
#[derive(Debug, Clone, PartialEq)]
struct Playlist {
    /// The id of its library tile (`TV:VLPL…`).
    id: String,
    title: String,
}

#[derive(Default)]
pub(super) struct Memberships {
    playlists: Vec<Playlist>,
    /// Whether the list of playlists arrived; `None` while it has not been answered.
    listed: Option<bool>,
    /// Playlist → the videos in it, for those that have been read.
    videos: HashMap<String, HashSet<String>>,
    /// Playlists that could not be read.
    failed: HashSet<String>,
    /// Changes made since the playlists were last asked for: an answer may not have them yet.
    edits: HashMap<(String, String), bool>,
}

impl Memberships {
    /// The library arrived; `None` if its playlists did not.
    fn list(&mut self, cards: Option<&[Card]>) {
        let Some(cards) = cards else {
            // What was listed before stays.
            self.listed = Some(self.listed == Some(true));
            return;
        };
        self.listed = Some(true);
        self.playlists = cards
            .iter()
            .filter(|c| editable_playlist(&c.id).is_some())
            .map(|c| Playlist {
                id: c.id.clone(),
                title: c.title.clone(),
            })
            .collect();
        let playlists = &self.playlists;
        self.videos
            .retain(|id, _| playlists.iter().any(|p| &p.id == id));
        self.failed.clear();
        self.edits.clear();
    }

    fn knows(&self, playlist: &str) -> bool {
        self.playlists.iter().any(|p| p.id == playlist)
    }

    /// What a playlist holds, or `None` if it could not be read.
    fn loaded(&mut self, playlist: &str, videos: Option<HashSet<String>>) {
        if !self.knows(playlist) {
            return;
        }
        let Some(mut videos) = videos else {
            self.failed.insert(playlist.to_owned());
            return;
        };
        for ((edited, video), &member) in &self.edits {
            if edited != playlist {
                continue;
            }
            if member {
                videos.insert(video.clone());
            } else {
                videos.remove(video);
            }
        }
        self.failed.remove(playlist);
        self.videos.insert(playlist.to_owned(), videos);
    }

    fn set(&mut self, playlist: &str, video: &str, member: bool) {
        self.edits
            .insert((playlist.to_owned(), video.to_owned()), member);
        if let Some(videos) = self.videos.get_mut(playlist) {
            if member {
                videos.insert(video.to_owned());
            } else {
                videos.remove(video);
            }
        }
    }

    /// Whether any of the playlists read so far holds the video.
    pub fn contains(&self, video: &str) -> bool {
        self.videos.values().any(|videos| videos.contains(video))
    }

    /// The dialog's row for a playlist and a video.
    fn choice(&self, playlist: &Playlist, video: &str) -> PlaylistChoice {
        let videos = self.videos.get(&playlist.id);
        let state = match videos {
            Some(_) => LoadState::Ready,
            None if self.failed.contains(&playlist.id) => LoadState::Failed,
            None => LoadState::Loading,
        };
        PlaylistChoice {
            id: playlist.id.as_str().into(),
            title: playlist.title.as_str().into(),
            checked: videos.is_some_and(|v| v.contains(video)),
            state,
        }
    }

    fn state(&self) -> LoadState {
        match self.listed {
            Some(true) => LoadState::Ready,
            Some(false) => LoadState::Failed,
            None => LoadState::Loading,
        }
    }
}

/// The open "Add to playlists" dialog.
struct Dialog {
    video_id: String,
    rows: Rc<VecModel<PlaylistChoice>>,
    /// Rows the user has set, with what they were before; only these differences are saved.
    changes: HashMap<String, bool>,
}

#[derive(Default)]
pub(super) struct Playlists {
    pub known: Memberships,
    /// Bumped whenever the playlists are asked for again: older answers are dropped.
    generation: u64,
    reading: Option<tokio::task::JoinHandle<()>>,
    dialog: Option<Dialog>,
}

impl Playlists {
    fn stop_reading(&mut self) {
        if let Some(task) = self.reading.take() {
            task.abort();
        }
        self.generation += 1;
    }
}

impl Controller {
    fn set_playlist_ui(&self, set: impl FnOnce(PlaylistState<'_>)) {
        if let Some(window) = self.window() {
            set(window.global::<PlaylistState>());
        }
    }

    /// The library arrived (or its playlists did not): read what each playlist holds.
    pub(super) fn on_playlists(&mut self, cards: Option<&[Card]>) {
        self.playlists.stop_reading();
        self.playlists.known.list(cards);
        if cards.is_some() {
            let ids: Vec<String> = self
                .playlists
                .known
                .playlists
                .iter()
                .map(|p| p.id.clone())
                .collect();
            let generation = self.playlists.generation;
            let (yt, tx) = (Arc::clone(&self.yt), self.tx.clone());
            self.playlists.reading = Some(self.runtime.spawn(async move {
                let mut answers = stream::iter(ids)
                    .map(|id| {
                        let yt = Arc::clone(&yt);
                        async move {
                            let result = yt.playlist_videos(&id).await;
                            (id, result)
                        }
                    })
                    .buffer_unordered(PARALLEL);
                while let Some((id, result)) = answers.next().await {
                    let videos = result
                        .inspect_err(|err| tracing::warn!(%err, "could not read a playlist"))
                        .ok();
                    // The receiver only disappears when the app is closing.
                    let _ = tx.send(Msg::PlaylistVideos {
                        generation,
                        id,
                        videos,
                    });
                }
            }));
        }
        self.apply_status();
        self.fill_playlist_dialog();
    }

    pub(super) fn on_playlist_videos(
        &mut self,
        generation: u64,
        id: &str,
        videos: Option<HashSet<String>>,
    ) {
        if generation != self.playlists.generation {
            return;
        }
        self.playlists.known.loaded(id, videos);
        self.apply_status();
        self.refresh_playlist_dialog();
    }

    /// A playlist page was read: it says what the playlist holds now.
    pub(super) fn on_playlist_page(&mut self, id: &str, videos: HashSet<String>) {
        if self.playlists.known.knows(id) {
            self.playlists.known.loaded(id, Some(videos));
            self.apply_status();
            self.refresh_playlist_dialog();
        }
    }

    /// Signed out: forget every playlist.
    pub(super) fn clear_playlists(&mut self) {
        self.playlists.stop_reading();
        self.playlists.known = Memberships::default();
        self.close_playlist_dialog();
    }

    pub(super) fn open_playlist_dialog(&mut self, id: &str) {
        let Some(song) = self.tracks.index_of(id).and_then(|i| self.tracks.song(i)) else {
            return;
        };
        let (video_id, title) = (song.video_id.clone(), song.title.clone());
        if !self.yt.session().is_signed_in() {
            self.sign_in();
            return;
        }
        self.playlists.dialog = Some(Dialog {
            video_id,
            rows: Rc::new(VecModel::default()),
            changes: HashMap::new(),
        });
        self.set_playlist_ui(|ui| {
            ui.set_track_title(title.into());
            ui.set_dialog_open(true);
        });
        if self.playlists.known.listed == Some(false) {
            self.retry_playlists();
        } else {
            self.fill_playlist_dialog();
        }
    }

    pub(super) fn retry_playlists(&mut self) {
        self.playlists.known.listed = None;
        self.fill_playlist_dialog();
        self.load_library();
    }

    /// Build the dialog's rows from the list of playlists.
    fn fill_playlist_dialog(&mut self) {
        let Some(dialog) = &mut self.playlists.dialog else {
            return;
        };
        let known = &self.playlists.known;
        dialog.changes.clear();
        dialog.rows = Rc::new(VecModel::from(
            known
                .playlists
                .iter()
                .map(|p| known.choice(p, &dialog.video_id))
                .collect::<Vec<_>>(),
        ));
        let (rows, state) = (Rc::clone(&dialog.rows), known.state());
        self.set_playlist_ui(|ui| {
            ui.set_choices(ModelRc::from(rows));
            ui.set_state(state);
            ui.set_changed(false);
        });
    }

    /// More playlists were read: tick the rows the user has not touched.
    fn refresh_playlist_dialog(&mut self) {
        let Some(dialog) = &self.playlists.dialog else {
            return;
        };
        let known = &self.playlists.known;
        for (row, playlist) in known.playlists.iter().enumerate() {
            if !dialog.changes.contains_key(&playlist.id) {
                dialog
                    .rows
                    .set_row_data(row, known.choice(playlist, &dialog.video_id));
            }
        }
    }

    pub(super) fn toggle_playlist(&mut self, row: i32, checked: bool) {
        let (Some(dialog), Ok(row)) = (&mut self.playlists.dialog, usize::try_from(row)) else {
            return;
        };
        let Some(mut choice) = dialog.rows.row_data(row) else {
            return;
        };
        // Also called when the box merely follows the model.
        if choice.checked == checked || choice.state != LoadState::Ready {
            return;
        }
        let id = choice.id.to_string();
        // Back to what it was: no change any more.
        if dialog.changes.remove(&id).is_none() {
            dialog.changes.insert(id, choice.checked);
        }
        choice.checked = checked;
        dialog.rows.set_row_data(row, choice);
        let changed = !dialog.changes.is_empty();
        self.set_playlist_ui(|ui| ui.set_changed(changed));
    }

    pub(super) fn close_playlist_dialog(&mut self) {
        self.playlists.dialog = None;
        self.set_playlist_ui(|ui| {
            ui.set_dialog_open(false);
            ui.set_choices(ModelRc::default());
        });
    }

    /// Show the changes at once, send them, undo what YouTube refuses.
    pub(super) fn save_playlists(&mut self) {
        let Some(dialog) = self.playlists.dialog.take() else {
            return;
        };
        let edits: Vec<(String, bool)> = dialog
            .changes
            .into_iter()
            .map(|(id, before)| (id, !before))
            .collect();
        self.close_playlist_dialog();
        for (id, add) in &edits {
            self.playlists.known.set(id, &dialog.video_id, *add);
        }
        self.apply_status();
        let (yt, tx) = (Arc::clone(&self.yt), self.tx.clone());
        let video_id = dialog.video_id;
        self.runtime.spawn(async move {
            // One after another: they are edits of the same account.
            for (id, add) in edits {
                let Some(playlist_id) = editable_playlist(&id) else {
                    continue;
                };
                let result = yt.set_in_playlist(playlist_id, &video_id, add).await;
                let _ = tx.send(Msg::PlaylistSaved {
                    id,
                    video_id: video_id.clone(),
                    add,
                    result: result.map_err(|e| e.to_string()),
                });
            }
        });
    }

    pub(super) fn on_playlist_saved(
        &mut self,
        id: &str,
        video_id: &str,
        add: bool,
        result: Result<(), String>,
    ) {
        if !self.yt.session().is_signed_in() {
            return;
        }
        match result {
            Ok(()) => self.edit_playlist_page(id, video_id, add),
            Err(err) => {
                tracing::warn!(%err, "could not change a playlist");
                self.playlists.known.set(id, video_id, !add);
                self.apply_status();
                let title = self
                    .playlists
                    .known
                    .playlists
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.title.clone())
                    .unwrap_or_default();
                self.notice(NoticeKind::PlaylistFailed, &title, &err);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::ytm::model::CardKind;

    use super::*;

    fn card(id: &str) -> Card {
        Card {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            thumbnail: None,
            kind: CardKind::Playlist,
        }
    }

    fn videos(ids: &[&str]) -> Option<HashSet<String>> {
        Some(ids.iter().map(|&id| id.to_owned()).collect())
    }

    #[test]
    fn a_row_is_ticked_once_its_playlist_has_been_read() {
        let mut known = Memberships::default();
        assert_eq!(known.state(), LoadState::Loading);
        known.list(Some(&[
            card("TV:VLPLa"),
            card("TV:VLRDmix"),
            card("TV:VLPLb"),
        ]));
        assert_eq!(known.state(), LoadState::Ready);
        assert_eq!(known.playlists.len(), 2);

        let a = known.playlists[0].clone();
        assert_eq!(known.choice(&a, "v").state, LoadState::Loading);
        known.loaded("TV:VLPLa", videos(&["v"]));
        assert!(known.choice(&a, "v").checked);
        assert!(known.contains("v") && !known.contains("w"));

        known.loaded("TV:VLPLb", None);
        let b = known.playlists[1].clone();
        assert_eq!(known.choice(&b, "v").state, LoadState::Failed);
    }

    #[test]
    fn an_answer_from_before_an_edit_does_not_undo_it() {
        let mut known = Memberships::default();
        known.list(Some(&[card("TV:VLPLa")]));
        known.loaded("TV:VLPLa", videos(&["old"]));
        known.set("TV:VLPLa", "new", true);
        known.set("TV:VLPLa", "old", false);
        known.loaded("TV:VLPLa", videos(&["old"]));
        assert!(known.contains("new") && !known.contains("old"));
    }

    #[test]
    fn a_playlist_that_is_gone_no_longer_counts() {
        let mut known = Memberships::default();
        known.list(Some(&[card("TV:VLPLa")]));
        known.loaded("TV:VLPLa", videos(&["v"]));
        known.list(None);
        assert!(known.contains("v"));
        known.list(Some(&[]));
        assert!(!known.contains("v"));

        let mut never = Memberships::default();
        never.list(None);
        assert_eq!(never.state(), LoadState::Failed);
    }
}
