//! The tracks the UI knows about, and the Slint models showing them. Rows are updated in place
//! when artwork arrives or a like changes, so lists keep their scroll position.

use std::{
    collections::HashMap,
    rc::{Rc, Weak},
};

use slint::{Image, Model, ModelRc, SharedString, VecModel};

use crate::{
    audio::Source,
    ui::{self, CardData, CardKind, ShelfData, ShelfKind, TrackData},
    ytm::model::{self, Card, Item, Shelf, Song},
};

use super::{
    Controller,
    covers::{CARD, ROW},
};

pub(super) fn shelf_kind(kind: model::ShelfKind) -> ShelfKind {
    match kind {
        model::ShelfKind::Server => ShelfKind::Server,
        model::ShelfKind::QuickPicks => ShelfKind::QuickPicks,
        model::ShelfKind::Mixes => ShelfKind::Mixes,
        model::ShelfKind::Liked => ShelfKind::Liked,
        model::ShelfKind::Playlists => ShelfKind::Playlists,
    }
}

/// A file or URL opened from the command line.
pub(super) struct External {
    pub source: Source,
    pub title: String,
    pub artist: String,
    pub duration: Option<f64>,
}

pub(super) enum Entry {
    Song(Song),
    External(External),
}

/// Every track seen this session; the queue and the lists hold indices into it.
#[derive(Default)]
pub(super) struct Tracks {
    entries: Vec<Entry>,
    by_video: HashMap<String, usize>,
}

impl Tracks {
    /// The index of `song`, remembering anything new it says about itself.
    pub fn add_song(&mut self, song: &Song) -> usize {
        if let Some(&index) = self.by_video.get(&song.video_id) {
            if let Some(Entry::Song(known)) = self.entries.get_mut(index) {
                merge(known, song);
            }
            return index;
        }
        let index = self.entries.len();
        self.entries.push(Entry::Song(song.clone()));
        self.by_video.insert(song.video_id.clone(), index);
        index
    }

    pub fn add_songs(&mut self, songs: &[Song]) -> Vec<usize> {
        songs.iter().map(|s| self.add_song(s)).collect()
    }

    pub fn add(&mut self, entry: Entry) -> usize {
        match entry {
            Entry::Song(song) => self.add_song(&song),
            Entry::External(external) => self.add_external(external),
        }
    }

    pub fn add_external(&mut self, external: External) -> usize {
        self.entries.push(Entry::External(external));
        self.entries.len() - 1
    }

    pub fn get(&self, index: usize) -> Option<&Entry> {
        self.entries.get(index)
    }

    pub fn get_mut(&mut self, index: usize) -> Option<&mut Entry> {
        self.entries.get_mut(index)
    }

    pub fn song(&self, index: usize) -> Option<&Song> {
        match self.entries.get(index)? {
            Entry::Song(song) => Some(song),
            Entry::External(_) => None,
        }
    }

    /// The id the UI uses: the video id, or `ext:<index>`.
    pub fn index_of(&self, ui_id: &str) -> Option<usize> {
        match ui_id.strip_prefix("ext:") {
            Some(index) => index
                .parse()
                .ok()
                .filter(|&i| matches!(self.entries.get(i), Some(Entry::External(_)))),
            None => self.by_video.get(ui_id).copied(),
        }
    }

    fn thumbnail_of(&self, ui_id: &str) -> Option<&str> {
        self.song(*self.by_video.get(ui_id)?)?.thumbnail.as_deref()
    }
}

/// Take over fields the new description has and the old one lacks.
fn merge(known: &mut Song, new: &Song) {
    let text = |old: &mut String, new: &String| {
        if old.is_empty() {
            old.clone_from(new);
        }
    };
    text(&mut known.artists, &new.artists);
    text(&mut known.album, &new.album);
    known.artist_id = known.artist_id.take().or_else(|| new.artist_id.clone());
    known.album_id = known.album_id.take().or_else(|| new.album_id.clone());
    known.duration_secs = known.duration_secs.or(new.duration_secs);
    known.thumbnail = known.thumbnail.take().or_else(|| new.thumbnail.clone());
    known.explicit |= new.explicit;
}

/// Models currently alive somewhere in the UI.
#[derive(Default)]
pub(super) struct Bound {
    tracks: Vec<Weak<VecModel<TrackData>>>,
    cards: Vec<Weak<VecModel<CardData>>>,
    /// Card id → what the card said, for artwork updates and page headers.
    pub card_info: HashMap<String, Card>,
}

impl Bound {
    fn tracks(&mut self, rows: Vec<TrackData>) -> ModelRc<TrackData> {
        let model = Rc::new(VecModel::from(rows));
        self.tracks.retain(|m| m.strong_count() > 0);
        self.tracks.push(Rc::downgrade(&model));
        ModelRc::from(model)
    }

    fn cards(&mut self, rows: Vec<CardData>) -> ModelRc<CardData> {
        let model = Rc::new(VecModel::from(rows));
        self.cards.retain(|m| m.strong_count() > 0);
        self.cards.push(Rc::downgrade(&model));
        ModelRc::from(model)
    }
}

fn update_rows<T: Clone + 'static>(
    models: &[Weak<VecModel<T>>],
    mut change: impl FnMut(&mut T) -> bool,
) {
    for model in models.iter().filter_map(Weak::upgrade) {
        for row in 0..model.row_count() {
            if let Some(mut data) = model.row_data(row)
                && change(&mut data)
            {
                model.set_row_data(row, data);
            }
        }
    }
}

impl Controller {
    /// A row for track `index`; `art` is its artwork at the wanted size.
    pub(super) fn track_row(&self, index: usize, art: Image) -> TrackData {
        let duration =
            |secs: Option<f64>| secs.map_or_else(SharedString::new, |d| ui::format_time(d).into());
        match self.tracks.get(index) {
            Some(Entry::Song(s)) => TrackData {
                id: s.video_id.as_str().into(),
                title: s.title.as_str().into(),
                artist: s.artists.as_str().into(),
                album: s.album.as_str().into(),
                duration: duration(s.duration_secs.map(f64::from)),
                cover: art,
                explicit: s.explicit,
                liked: self.liked.contains(&s.video_id),
                in_playlist: self.playlists.known.contains(&s.video_id),
                online: true,
                offline: self.offline.cached.contains(&s.video_id),
                kept: self.offline.kept.contains(&s.video_id),
                artist_id: s.artist_id.as_deref().unwrap_or_default().into(),
                album_id: s.album_id.as_deref().unwrap_or_default().into(),
            },
            Some(Entry::External(e)) => TrackData {
                id: format!("ext:{index}").into(),
                title: e.title.as_str().into(),
                artist: e.artist.as_str().into(),
                duration: duration(e.duration),
                ..TrackData::default()
            },
            None => TrackData::default(),
        }
    }

    pub(super) fn art(&mut self, thumbnail: Option<&str>, size: u32) -> Image {
        thumbnail.map_or_else(Image::default, |url| {
            self.covers.image(&model::sized_thumbnail(url, size))
        })
    }

    pub(super) fn tracks_model(&mut self, indices: &[usize]) -> ModelRc<TrackData> {
        let rows = indices
            .iter()
            .map(|&index| {
                let url = self.tracks.song(index).and_then(|s| s.thumbnail.clone());
                let art = self.art(url.as_deref(), ROW);
                self.track_row(index, art)
            })
            .collect();
        self.bound.tracks(rows)
    }

    pub(super) fn card_row(&mut self, card: &Card, size: u32) -> CardData {
        self.bound.card_info.insert(card.id.clone(), card.clone());
        CardData {
            id: card.id.as_str().into(),
            title: card.title.as_str().into(),
            subtitle: card.subtitle.as_str().into(),
            keepable: self.cache.is_some() && card.kind != model::CardKind::Artist,
            kept: self.offline.lists.contains(&card.id),
            cover: self.art(card.thumbnail.as_deref(), size),
            kind: match card.kind {
                model::CardKind::Album => CardKind::Album,
                model::CardKind::Playlist => CardKind::Playlist,
                model::CardKind::Artist => CardKind::Artist,
            },
        }
    }

    pub(super) fn cards_model<'a>(
        &mut self,
        cards: impl IntoIterator<Item = &'a Card>,
    ) -> ModelRc<CardData> {
        let rows = cards.into_iter().map(|c| self.card_row(c, CARD)).collect();
        self.bound.cards(rows)
    }

    pub(super) fn shelves_model(&mut self, shelves: &[Shelf]) -> ModelRc<ShelfData> {
        let rows: Vec<ShelfData> = shelves
            .iter()
            .filter(|shelf| !shelf.items.is_empty())
            .map(|shelf| {
                let mut songs = Vec::new();
                let mut cards = Vec::new();
                for item in &shelf.items {
                    match item {
                        Item::Song(song) => songs.push(self.tracks.add_song(song)),
                        Item::Card(card) => cards.push(card),
                    }
                }
                ShelfData {
                    title: shelf.title.as_str().into(),
                    strapline: shelf.strapline.as_str().into(),
                    personal: shelf.personal,
                    kind: shelf_kind(shelf.kind),
                    songs: self.tracks_model(&songs),
                    cards: self.cards_model(cards),
                }
            })
            .collect();
        ModelRc::new(VecModel::from(rows))
    }

    /// Artwork `url` has arrived: put it into every row that asked for it.
    pub(super) fn apply_cover(&mut self, url: &str, image: &Image) {
        let wanted = |thumbnail: Option<&str>, size: u32| {
            thumbnail.is_some_and(|t| model::sized_thumbnail(t, size) == url)
        };
        update_rows(&self.bound.tracks, |row| {
            let hit = wanted(self.tracks.thumbnail_of(&row.id), ROW);
            if hit {
                row.cover = image.clone();
            }
            hit
        });
        let info = &self.bound.card_info;
        update_rows(&self.bound.cards, |row| {
            let hit = wanted(
                info.get(row.id.as_str())
                    .and_then(|c| c.thumbnail.as_deref()),
                CARD,
            );
            if hit {
                row.cover = image.clone();
            }
            hit
        });
    }

    /// Likes, playlists or the cache changed: update the hearts, badges and marks.
    pub(super) fn apply_status(&self) {
        update_rows(&self.bound.tracks, |row| {
            let id = row.id.as_str();
            let new = (
                self.liked.contains(id),
                self.playlists.known.contains(id),
                self.offline.cached.contains(id),
                self.offline.kept.contains(id),
            );
            let changed = (row.liked, row.in_playlist, row.offline, row.kept) != new;
            (row.liked, row.in_playlist, row.offline, row.kept) = new;
            changed
        });
        update_rows(&self.bound.cards, |row| {
            let kept = self.offline.lists.contains(row.id.as_str());
            let changed = row.kept != kept;
            row.kept = kept;
            changed
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, album: &str, secs: Option<u32>) -> Song {
        Song {
            video_id: id.into(),
            title: "T".into(),
            album: album.into(),
            duration_secs: secs,
            ..Song::default()
        }
    }

    #[test]
    fn a_song_is_stored_once_and_gains_details() {
        let mut tracks = Tracks::default();
        let first = tracks.add_song(&song("abc", "", None));
        let again = tracks.add_song(&song("abc", "Album", Some(5)));
        assert_eq!(first, again);
        let known = tracks.song(first).unwrap();
        assert_eq!(
            (known.album.as_str(), known.duration_secs),
            ("Album", Some(5))
        );
        assert_eq!(tracks.index_of("abc"), Some(first));
        assert_eq!(tracks.index_of("ext:0"), None);

        let file = tracks.add_external(External {
            source: Source::from_arg("/tmp/a.opus"),
            title: "a".into(),
            artist: String::new(),
            duration: None,
        });
        assert_eq!(tracks.index_of(&format!("ext:{file}")), Some(file));
    }
}
