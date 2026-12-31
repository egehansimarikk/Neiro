//! The tracks the UI knows about, and the Slint models showing them. Rows are updated in place
//! when artwork arrives or a like changes, so lists keep their scroll position.

use std::{
    collections::HashMap,
    ops::Range,
    rc::{Rc, Weak},
};

use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use crate::{
    audio::Source,
    ui::{self, AppState, CardData, CardKind, Page, ShelfData, ShelfKind, TrackData},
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

/// The pages whose rows say what is near the screen, as the UI calls them. [`DETAIL`] is also the
/// track list of that page.
pub(super) const HOME: &str = "home";
pub(super) const EXPLORE: &str = "explore";
pub(super) const DETAIL: &str = "detail";

/// Rows of a long list whose artwork is fetched without waiting to hear what is on screen. A detail
/// page's header, and its other rows, may leave less room than that.
fn first_rows(list: &str) -> usize {
    if list == DETAIL { 0 } else { 24 }
}

/// The first rows of a page of tiles, likewise. Explore is read before it is opened, and starts
/// with the moods.
fn first_shelves(page: &str) -> usize {
    if page == HOME { 3 } else { 0 }
}
/// The tiles of each of [`first_shelves`] whose artwork is fetched.
const FIRST_TILES: usize = 8;

/// A list that differs in more rows than this is shown anew.
const MAX_ROW_CHANGES: usize = 64;

/// The songs of a feed's row that are shown (see `ShelfSection`).
const SHELF_SONGS: usize = 12;

/// A row of a list on screen.
trait Row: Clone + PartialEq {
    /// Whether it stands for the same thing, whatever else changed about it.
    fn is(&self, other: &Self) -> bool;
}

/// A row with artwork.
trait Pictured: Row {
    fn id(&self) -> &str;
    fn cover(&mut self) -> &mut Image;
    fn picture(&self) -> &Image;
}

macro_rules! pictured {
    ($($row:ty),*) => {$(
        impl Row for $row {
            fn is(&self, other: &Self) -> bool {
                self.id == other.id
            }
        }

        impl Pictured for $row {
            fn id(&self) -> &str {
                &self.id
            }

            fn cover(&mut self) -> &mut Image {
                &mut self.cover
            }

            fn picture(&self) -> &Image {
                &self.cover
            }
        }
    )*};
}
pictured!(TrackData, CardData);

impl Row for ShelfData {
    fn is(&self, other: &Self) -> bool {
        (self.kind, &self.title, &self.strapline) == (other.kind, &other.title, &other.strapline)
    }
}

/// Give the rows without artwork that of the same track or tile in `old`.
fn keep_artwork<T: Pictured>(old: &[T], new: &mut [T]) {
    let covers: HashMap<&str, &Image> = old
        .iter()
        .filter(|row| row.picture().size().width > 0)
        .map(|row| (row.id(), row.picture()))
        .collect();
    for row in new.iter_mut().filter(|row| row.picture().size().width == 0) {
        if let Some(&cover) = covers.get(row.id()) {
            *row.cover() = cover.clone();
        }
    }
}

/// Make `model`, which shows `old`, show `new`, touching only the rows that differ (told apart by
/// [`Row::is`]), so that the list keeps its place on screen. Gives `new` back if too much differs.
fn update_in_place<T: Row + 'static>(
    model: &VecModel<T>,
    old: &[T],
    mut new: Vec<T>,
) -> Result<(), Vec<T>> {
    let pairs = |(a, b): &(&T, &T)| a.is(b);
    let start = old.iter().zip(&new).take_while(pairs).count();
    let most = old.len().min(new.len()) - start;
    let end = old
        .iter()
        .rev()
        .zip(new.iter().rev())
        .take(most)
        .take_while(pairs)
        .count();
    let (gone, added) = (old.len() - start - end, new.len() - start - end);
    let appends = gone == 0 && end == 0;
    // An empty model may not be one that artwork is delivered to.
    if old.is_empty() || (!appends && gone + added > MAX_ROW_CHANGES) {
        return Err(new);
    }
    let new_end = new.split_off(start + added);
    let new_middle = new.split_off(start);
    let same = |first: usize, rows: Vec<T>| {
        for (row, data) in (first..).zip(rows) {
            if old.get(row) != Some(&data) {
                model.set_row_data(row, data);
            }
        }
    };
    same(old.len() - end, new_end);
    same(0, new);
    for _ in 0..gone {
        model.remove(start);
    }
    if appends {
        model.extend(new_middle);
    } else {
        for (row, data) in (start..).zip(new_middle) {
            model.insert(row, data);
        }
    }
    Ok(())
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
    /// The rows of the long lists last said to be on or near the screen.
    on_screen: HashMap<String, (i32, i32)>,
    /// For each page of tiles, its rows on or near the screen, with their tiles that are.
    shelves_on_screen: HashMap<String, Vec<(ShelfData, i32, i32)>>,
}

impl Bound {
    /// A row of `page` is on or near the screen with its tiles `first..=last`, or no longer is,
    /// when `last` is negative.
    fn shelf_seen(&mut self, page: &str, shelf: &ShelfData, first: i32, last: i32) {
        let seen = self.shelves_on_screen.entry(page.to_owned()).or_default();
        seen.retain(|(other, ..)| !same_models(other, shelf));
        if last >= 0 {
            seen.push((shelf.clone(), first, last));
        }
    }

    /// The rows of `page` ([`HOME`], [`EXPLORE`] or [`DETAIL`]) are replaced: none is on screen.
    pub fn forget_seen(&mut self, page: &str) {
        self.on_screen.remove(page);
        self.shelves_on_screen.remove(page);
    }

    /// Explore and the detail pages say anew what is on screen when they are opened again. Until
    /// then nothing of them is.
    pub fn page_shown(&mut self, page: Page) {
        for (name, its_page) in [(EXPLORE, Page::Explore), (DETAIL, Page::Detail)] {
            if page != its_page {
                self.forget_seen(name);
            }
        }
    }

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

/// Whether two rows show the same models. Titles do not tell: TV's rows may have none.
fn same_models(a: &ShelfData, b: &ShelfData) -> bool {
    a.songs == b.songs && a.cards == b.cards
}

/// Bring the model on screen up to date with `rows`, or give them back for a new one.
fn refresh_model<T: Pictured + 'static>(
    on_screen: &ModelRc<T>,
    mut rows: Vec<T>,
) -> Result<(), Vec<T>> {
    let old: Vec<T> = on_screen.iter().collect();
    if old.is_empty() && rows.is_empty() {
        return Ok(());
    }
    keep_artwork(&old, &mut rows);
    match on_screen.as_any().downcast_ref::<VecModel<T>>() {
        Some(model) => update_in_place(model, &old, rows),
        None => Err(rows),
    }
}

/// Look up the artwork (by row id) of the rows `rows` of a model, and show what is there.
/// The rest is shown when it arrives.
fn fetch_artwork<T: Pictured + 'static>(
    model: &ModelRc<T>,
    rows: Range<usize>,
    mut art: impl FnMut(&str) -> Image,
) {
    for row in rows.start..rows.end.min(model.row_count()) {
        let Some(mut data) = model.row_data(row) else {
            continue;
        };
        let image = art(data.id());
        if image.size().width > 0 && image != *data.picture() {
            *data.cover() = image;
            model.set_row_data(row, data);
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

    /// The model for a list that may be thousands of tracks long, or `None` when the one on
    /// screen has been brought up to date. Artwork is only fetched for its [`first_rows`]; for the
    /// others when they are on screen ([`Self::rows_shown`]).
    pub(super) fn long_tracks_model(
        &mut self,
        list: &str,
        on_screen: &ModelRc<TrackData>,
        indices: &[usize],
    ) -> Option<ModelRc<TrackData>> {
        let first_rows = first_rows(list);
        let mut rows: Vec<TrackData> = indices
            .iter()
            .enumerate()
            .map(|(row, &index)| {
                let url = self.tracks.song(index).and_then(|s| s.thumbnail.as_deref());
                let art = url.map_or_else(Image::default, |url| {
                    let url = model::sized_thumbnail(url, ROW);
                    if row < first_rows {
                        self.covers.image(&url)
                    } else {
                        self.covers.in_memory(&url)
                    }
                });
                self.track_row(index, art)
            })
            .collect();
        let old: Vec<TrackData> = on_screen.iter().collect();
        keep_artwork(&old, &mut rows);
        if let Some(model) = on_screen.as_any().downcast_ref::<VecModel<TrackData>>() {
            match update_in_place(model, &old, rows) {
                Ok(()) => {
                    // Other tracks may be in the rows on screen now.
                    if let Some(&(first, last)) = self.bound.on_screen.get(list) {
                        self.rows_shown(list, first, last);
                    }
                    return None;
                }
                Err(unused) => rows = unused,
            }
        }
        Some(self.bound.tracks(rows))
    }

    /// The rows `first..=last` of a long list are on screen or close to it: fetch the artwork
    /// they lack.
    pub(super) fn rows_shown(&mut self, list: &str, first: i32, last: i32) {
        self.bound.on_screen.insert(list.to_owned(), (first, last));
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        let model = match list {
            "liked" => app.get_liked_songs(),
            DETAIL => app.get_detail_songs(),
            "offline" => app.get_offline_songs(),
            "search" => app.get_song_results(),
            _ => return,
        };
        let row = |i: i32| usize::try_from(i).unwrap_or(0);
        for row in row(first)..model.row_count().min(row(last.saturating_add(1))) {
            let Some(mut data) = model.row_data(row).filter(|d| d.cover.size().width == 0) else {
                continue;
            };
            let url = self.tracks.thumbnail_of(&data.id).map(str::to_owned);
            data.cover = self.art(url.as_deref(), ROW);
            // Else it is put there when it arrives.
            if data.cover.size().width > 0 {
                model.set_row_data(row, data);
            }
        }
    }

    pub(super) fn card_row(&mut self, card: &Card, size: u32) -> CardData {
        let art = self.art(card.thumbnail.as_deref(), size);
        self.card_with(card, art)
    }

    fn card_with(&mut self, card: &Card, art: Image) -> CardData {
        self.bound.card_info.insert(card.id.clone(), card.clone());
        CardData {
            id: card.id.as_str().into(),
            title: card.title.as_str().into(),
            subtitle: card.subtitle.as_str().into(),
            keepable: self.cache.is_some() && card.kind != model::CardKind::Artist,
            kept: self.offline.lists.contains(&card.id),
            cover: art,
            kind: match card.kind {
                model::CardKind::Album => CardKind::Album,
                model::CardKind::Playlist | model::CardKind::Recap => CardKind::Playlist,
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

    /// The artwork at `size` if it is in memory; nothing is downloaded.
    fn art_in_memory(&self, thumbnail: Option<&str>, size: u32) -> Image {
        thumbnail.map_or_else(Image::default, |url| {
            self.covers.in_memory(&model::sized_thumbnail(url, size))
        })
    }

    /// A row for a song of a feed or a search, with its artwork if that is in memory.
    fn song_row(&mut self, song: &Song) -> TrackData {
        let index = self.tracks.add_song(song);
        let thumbnail = self.tracks.song(index).and_then(|s| s.thumbnail.as_deref());
        self.track_row(index, self.art_in_memory(thumbnail, ROW))
    }

    /// A tile, likewise.
    fn tile(&mut self, card: &Card) -> CardData {
        let art = self.art_in_memory(card.thumbnail.as_deref(), CARD);
        self.card_with(card, art)
    }

    /// The songs a search found. Their artwork is fetched once they are on screen
    /// ([`Self::rows_shown`]).
    pub(super) fn found_songs_model(&mut self, songs: &[Song]) -> ModelRc<TrackData> {
        let rows = songs.iter().map(|song| self.song_row(song)).collect();
        self.bound.tracks(rows)
    }

    /// The tiles a search found, likewise ([`Self::cards_shown`]).
    pub(super) fn found_cards_model(&mut self, cards: &[Card]) -> ModelRc<CardData> {
        let rows = cards.iter().map(|card| self.tile(card)).collect();
        self.bound.cards(rows)
    }

    /// The model for the rows of `page` ([`HOME`], [`EXPLORE`] or [`DETAIL`]), or `None` when the
    /// one on screen has been brought up to date: rows and tiles that stay keep their place and
    /// artwork. Artwork is only fetched for its [`first_shelves`]; for the others when they are on
    /// screen ([`Self::shelf_shown`]).
    pub(super) fn shelves_model(
        &mut self,
        page: &str,
        on_screen: &ModelRc<ShelfData>,
        shelves: &[Shelf],
    ) -> Option<ModelRc<ShelfData>> {
        let old: Vec<ShelfData> = on_screen.iter().collect();
        let mut unclaimed = old.clone();
        let mut rows: Vec<ShelfData> = Vec::with_capacity(shelves.len());
        // The rows on screen, as they were and as they are now.
        let mut seen = self
            .bound
            .shelves_on_screen
            .remove(page)
            .unwrap_or_default();
        let mut still_seen = Vec::with_capacity(seen.len());
        for shelf in shelves.iter().filter(|shelf| !shelf.items.is_empty()) {
            let mut row = ShelfData {
                title: shelf.title.as_str().into(),
                strapline: shelf.strapline.as_str().into(),
                personal: shelf.personal,
                kind: shelf_kind(shelf.kind),
                ..ShelfData::default()
            };
            let (mut songs, mut cards) = (Vec::new(), Vec::new());
            for item in &shelf.items {
                match item {
                    Item::Song(song) => songs.push(self.song_row(song)),
                    Item::Card(card) => cards.push(self.tile(card)),
                }
            }
            let before = unclaimed.iter().position(|other| other.is(&row));
            let before = before.map(|i| unclaimed.remove(i)).unwrap_or_default();
            row.songs = match refresh_model(&before.songs, songs) {
                Ok(()) => before.songs.clone(),
                Err(songs) => self.bound.tracks(songs),
            };
            row.cards = match refresh_model(&before.cards, cards) {
                Ok(()) => before.cards.clone(),
                Err(cards) => self.bound.cards(cards),
            };
            if let Some(i) = seen
                .iter()
                .position(|(shelf, ..)| same_models(shelf, &before))
            {
                let (_, first, last) = seen.swap_remove(i);
                still_seen.push((row.clone(), first, last));
            }
            rows.push(row);
        }
        let last = i32::try_from(FIRST_TILES).unwrap_or(i32::MAX) - 1;
        for row in rows.iter().take(first_shelves(page)) {
            self.fetch_shelf(row, 0, last);
        }
        // Other tiles may be in the places on screen now.
        for (row, first, last) in &still_seen {
            self.fetch_shelf(row, *first, *last);
        }
        self.bound
            .shelves_on_screen
            .insert(page.to_owned(), still_seen);
        if let Some(model) = on_screen.as_any().downcast_ref::<VecModel<ShelfData>>() {
            rows = update_in_place(model, &old, rows).err()?;
        }
        Some(ModelRc::new(VecModel::from(rows)))
    }

    /// Fetch the artwork of a row's songs and of its tiles `first..=last`.
    fn fetch_shelf(&mut self, shelf: &ShelfData, first: i32, last: i32) {
        fetch_artwork(&shelf.songs, 0..SHELF_SONGS, |id| {
            let url = self.tracks.thumbnail_of(id).map(str::to_owned);
            self.art(url.as_deref(), ROW)
        });
        self.fetch_tiles(&shelf.cards, first, last);
    }

    /// Fetch the artwork of the tiles `first..=last`.
    fn fetch_tiles(&mut self, cards: &ModelRc<CardData>, first: i32, last: i32) {
        let place = |i: i32| usize::try_from(i).unwrap_or(0);
        let tiles = place(first)..place(last.saturating_add(1));
        fetch_artwork(cards, tiles, |id| {
            let card = self.bound.card_info.get(id);
            let url = card.and_then(|c| c.thumbnail.clone());
            self.art(url.as_deref(), CARD)
        });
    }

    /// A row of `page` is on screen or close to it, and so are its tiles `first..=last`; or it no
    /// longer is, when `last` is negative.
    pub(super) fn shelf_shown(&mut self, page: &str, shelf: &ShelfData, first: i32, last: i32) {
        self.bound.shelf_seen(page, shelf, first, last);
        if last >= 0 {
            self.fetch_shelf(shelf, first, last);
        }
    }

    /// The tiles `first..=last` a search found are on screen or close to it.
    pub(super) fn cards_shown(&mut self, list: &str, first: i32, last: i32) {
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        let cards = match list {
            "albums" => app.get_album_results(),
            "artists" => app.get_artist_results(),
            "playlists" => app.get_playlist_results(),
            _ => return,
        };
        self.fetch_tiles(&cards, first, last);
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

    fn rows(ids: &[&str]) -> Vec<TrackData> {
        ids.iter()
            .map(|id| TrackData {
                id: (*id).into(),
                ..TrackData::default()
            })
            .collect()
    }

    #[test]
    fn a_list_is_updated_without_replacing_its_rows() {
        let art = Image::from_rgba8(slint::SharedPixelBuffer::new(4, 4));
        let mut before = rows(&["a", "b", "c", "d"]);
        for row in &mut before {
            row.cover = art.clone();
        }
        for ids in [
            &["a", "b", "c", "d"][..],
            &["new", "a", "b", "c", "d"],
            &["a", "d"],
            &["a", "x", "y", "d"],
            &["a", "b", "c", "d", "e", "f"],
            &["b", "c"],
            &[],
        ] {
            let model = VecModel::from(before.clone());
            let mut new = rows(ids);
            keep_artwork(&before, &mut new);
            assert!(update_in_place(&model, &before, new).is_ok());
            let shown: Vec<TrackData> = model.iter().collect();
            assert!(shown.iter().map(|r| r.id.as_str()).eq(ids.iter().copied()));
            for row in shown {
                let had = before.iter().any(|b| b.id == row.id);
                assert_eq!(row.cover.size().width > 0, had, "{} in {ids:?}", row.id);
            }
        }
    }

    #[test]
    fn a_new_shelf_leaves_the_others_as_they_are() {
        let tile = |id: &str| CardData {
            id: id.into(),
            ..CardData::default()
        };
        let shelf = |title: &str, tiles: &[&str]| ShelfData {
            title: title.into(),
            cards: ModelRc::new(VecModel::from_iter(tiles.iter().map(|id| tile(id)))),
            ..ShelfData::default()
        };
        // Two without a title, as TV's rows may be.
        let old = [shelf("Liked", &["a"]), shelf("", &["b"]), shelf("", &["c"])];
        assert!(!same_models(&old[1], &old[2]));
        let model = VecModel::from(old.to_vec());
        let mixes = shelf("Mixes", &["m"]);
        let new = vec![mixes, old[0].clone(), old[1].clone(), old[2].clone()];
        assert!(update_in_place(&model, &old, new).is_ok());
        let shown: Vec<ShelfData> = model.iter().collect();
        assert_eq!(shown[0].title, "Mixes");
        assert!(old.iter().zip(&shown[1..]).all(|(a, b)| same_models(a, b)));

        // A row's tiles change within the model that is on screen, and keep their artwork.
        let art = Image::from_rgba8(slint::SharedPixelBuffer::new(4, 4));
        fetch_artwork(&old[0].cards, 0..9, |_| art.clone());
        assert!(refresh_model(&old[0].cards, vec![tile("n"), tile("a")]).is_ok());
        let tiles: Vec<CardData> = shown[1].cards.iter().collect();
        assert_eq!((tiles[0].id.as_str(), tiles[1].id.as_str()), ("n", "a"));
        assert_eq!(tiles[0].cover.size().width, 0);
        assert_eq!(tiles[1].cover.size().width, 4);
        // Nothing in place of nothing is no change.
        assert!(refresh_model(&ModelRc::<CardData>::default(), Vec::new()).is_ok());
    }

    #[test]
    fn artwork_is_looked_up_only_for_the_tiles_near_the_screen() {
        let tiles = ["a", "b", "c", "d"].map(|id| CardData {
            id: id.into(),
            ..CardData::default()
        });
        let model = ModelRc::new(VecModel::from(tiles.to_vec()));
        let mut asked = Vec::new();
        fetch_artwork(&model, 1..3, |id| {
            asked.push(id.to_owned());
            Image::default()
        });
        assert_eq!(asked, ["b", "c"]);
    }

    #[test]
    fn only_home_and_the_library_fetch_artwork_before_it_is_seen() {
        assert_eq!(first_shelves(HOME), 3);
        assert_eq!((first_rows("liked"), first_rows("offline")), (24, 24));
        assert_eq!((first_shelves(EXPLORE), first_shelves(DETAIL)), (0, 0));
        assert_eq!(first_rows(DETAIL), 0);
    }

    #[test]
    fn what_is_near_the_screen_is_remembered_for_each_page() {
        let shelf = |id: &str| ShelfData {
            cards: ModelRc::new(VecModel::from(vec![CardData {
                id: id.into(),
                ..CardData::default()
            }])),
            ..ShelfData::default()
        };
        let (home, first, second) = (shelf("h"), shelf("a"), shelf("b"));
        let mut bound = Bound::default();
        bound.shelf_seen(HOME, &home, 0, 5);
        bound.shelf_seen(EXPLORE, &first, 0, 5);
        bound.shelf_seen(EXPLORE, &second, 0, 5);
        // Scrolled sideways, then out of sight.
        bound.shelf_seen(EXPLORE, &first, 2, 7);
        bound.shelf_seen(EXPLORE, &second, 0, -1);
        let seen = &bound.shelves_on_screen[EXPLORE];
        assert_eq!(seen.len(), 1);
        assert!(same_models(&seen[0].0, &first));
        assert_eq!((seen[0].1, seen[0].2), (2, 7));

        // Leaving a page forgets it, and its models with it. Home is refreshed behind the others.
        bound.on_screen.insert(DETAIL.into(), (0, 9));
        bound.page_shown(Page::Detail);
        assert!(!bound.shelves_on_screen.contains_key(EXPLORE));
        assert!(bound.on_screen.contains_key(DETAIL));
        bound.page_shown(Page::Explore);
        assert!(!bound.on_screen.contains_key(DETAIL));
        assert_eq!(bound.shelves_on_screen[HOME].len(), 1);
    }

    #[test]
    fn another_list_is_shown_anew_but_a_longer_one_is_not() {
        let ids: Vec<String> = (0..500).map(|i| i.to_string()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let model = VecModel::from(rows(&ids[..100]));
        assert!(update_in_place(&model, &rows(&ids[..100]), rows(&ids[..400])).is_ok());
        assert_eq!(model.row_count(), 400);
        let refused = update_in_place(&model, &rows(&ids[..400]), rows(&ids[200..]));
        assert_eq!(refused.unwrap_err().len(), 300);
        assert_eq!(model.row_count(), 400);
        assert!(update_in_place(&VecModel::default(), &[], rows(&ids[..1])).is_err());
    }
}
