//! Home, Explore, search, album / playlist / artist pages and the library: request, then fill
//! the models when the answer arrives.

use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    ui::{AppState, CardData, LoadState, Page, PageData, SearchFilter},
    ytm::{
        self, Library, YtMusic,
        model::{self, Card, CardKind, Feed, Item, Radio, Shelf, ShelfKind, editable_playlist},
    },
};

use super::{
    Controller, Msg,
    covers::LARGE,
    listing::{Listing, Order},
    models::shelf_kind,
};

/// Search this long after the last keystroke.
const TYPING_PAUSE: Duration = Duration::from_millis(350);
/// Pages kept for going back without reloading.
const PAGE_CACHE: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FeedKind {
    Home,
    Explore,
}

/// Where "back" returns to.
#[derive(Debug, Clone, PartialEq)]
enum View {
    Tab(Page),
    Detail(String),
}

#[derive(Default)]
pub(super) struct Content {
    home_loaded: bool,
    pub explore_requested: bool,
    /// Bumped on every change of language: older answers are dropped.
    pub feeds_generation: u64,
    query: String,
    filter: model::SearchFilter,
    search_due: Option<Instant>,
    search_generation: u64,
    detail_id: String,
    history: Vec<View>,
    pages: HashMap<String, model::Page>,
    /// The page's track list and the liked songs, as filtered and sorted.
    detail: Listing,
    pub liked: Listing,
    pub hero: Option<Card>,
    library_requested: bool,
    /// The tiles of the library's playlists.
    library: Vec<Card>,
}

impl Content {
    pub fn detail_id(&self) -> &str {
        &self.detail_id
    }

    /// The songs of a page that has been loaded.
    pub fn page_songs(&self, id: &str) -> Option<Vec<model::Song>> {
        self.pages.get(id).map(|page| page.songs.clone())
    }
}

fn search_filter(filter: SearchFilter) -> model::SearchFilter {
    match filter {
        SearchFilter::All => model::SearchFilter::All,
        SearchFilter::Songs => model::SearchFilter::Songs,
        SearchFilter::Albums => model::SearchFilter::Albums,
        SearchFilter::Artists => model::SearchFilter::Artists,
        SearchFilter::Playlists => model::SearchFilter::Playlists,
    }
}

/// The songs behind a tile, for opening a mix or playing any tile.
pub(super) async fn collection(yt: &YtMusic, id: &str) -> Result<Radio, ytm::Error> {
    if let Some(playlist_id) = id.strip_prefix("RD:") {
        return yt.playlist_radio(playlist_id).await;
    }
    Ok(Radio {
        songs: yt.page(id).await?.songs,
        continuation: None,
        ..Radio::default()
    })
}

/// Pages whose track list can be filtered and sorted: playlists and mixes.
fn is_playlist(id: &str) -> bool {
    ["VL", "TV:VL", "RD:"]
        .iter()
        .any(|prefix| id.starts_with(prefix))
}

/// The liked songs, which are listed newest first.
fn is_liked_list(id: &str) -> bool {
    matches!(id, "VLLM" | "TV:VLLM")
}

/// Take the first tile of the first row of tiles as the banner, with the row it came from. The
/// account's list of playlists stays whole.
fn take_hero(shelves: &mut [Shelf]) -> Option<(ShelfKind, String, Card)> {
    for shelf in shelves {
        if shelf.kind == ShelfKind::Playlists {
            continue;
        }
        let first = shelf
            .items
            .iter()
            .position(|item| matches!(item, Item::Card(c) if c.kind != CardKind::Artist));
        if let Some(position) = first
            && let Item::Card(card) = shelf.items.remove(position)
        {
            return Some((shelf.kind, shelf.title.clone(), card));
        }
    }
    None
}

impl Controller {
    fn set_app(&self, set: impl FnOnce(AppState<'_>)) {
        if let Some(window) = self.window() {
            set(window.global::<AppState>());
        }
    }

    // ── Feeds ───────────────────────────────────────────────────────────────

    pub(super) fn load_feed(&mut self, kind: FeedKind) {
        let generation = self.content.feeds_generation;
        match kind {
            FeedKind::Home => self.set_app(|app| app.set_home_state(LoadState::Loading)),
            FeedKind::Explore => self.content.explore_requested = true,
        }
        let yt = Arc::clone(&self.yt);
        self.spawn(async move {
            let result = match kind {
                FeedKind::Home => yt.home().await,
                FeedKind::Explore => yt.explore().await,
            };
            Msg::Feed {
                kind,
                generation,
                result: result.map_err(|e| e.to_string()),
            }
        });
    }

    pub(super) fn on_feed(
        &mut self,
        kind: FeedKind,
        generation: u64,
        result: Result<Feed, String>,
    ) {
        if generation != self.content.feeds_generation {
            return;
        }
        let mut feed = match result {
            Ok(feed) => feed,
            Err(err) => {
                tracing::warn!(%err, ?kind, "could not load the feed");
                match kind {
                    FeedKind::Home if !self.content.home_loaded => {
                        self.set_app(|app| app.set_home_state(LoadState::Failed));
                    }
                    // What was there stays; only the spinner goes.
                    FeedKind::Home => self.set_app(|app| app.set_home_state(LoadState::Ready)),
                    FeedKind::Explore => self.content.explore_requested = false,
                }
                return;
            }
        };
        match kind {
            FeedKind::Home => {
                self.content.home_loaded = true;
                let hero = take_hero(&mut feed.shelves);
                let (row, overline, card) = hero
                    .map_or((ShelfKind::Server, String::new(), None), |(k, t, c)| {
                        (k, t, Some(c))
                    });
                let data = card
                    .as_ref()
                    .map_or_else(CardData::default, |c| self.card_row(c, LARGE));
                self.content.hero = card;
                let shelves = self.shelves_model(&feed.shelves);
                self.set_app(|app| {
                    app.set_hero(data);
                    app.set_hero_kind(shelf_kind(row));
                    app.set_hero_overline(overline.into());
                    app.set_home_shelves(shelves);
                    app.set_home_state(LoadState::Ready);
                });
            }
            FeedKind::Explore => {
                let shelves = self.shelves_model(&feed.shelves);
                self.set_app(|app| app.set_explore_shelves(shelves));
            }
        }
    }

    // ── Search ──────────────────────────────────────────────────────────────

    pub(super) fn search_changed(&mut self, query: &str, filter: SearchFilter) {
        let query = query.trim().to_owned();
        let filter = search_filter(filter);
        let filter_changed = filter != self.content.filter;
        self.content.query = query;
        self.content.filter = filter;
        self.content.search_generation += 1;
        if self.content.query.is_empty() {
            self.content.search_due = None;
            self.show_results(Vec::new());
            self.set_app(|app| app.set_search_state(LoadState::Idle));
            return;
        }
        // A tapped filter or mood tile need not wait like typing does.
        let pause = if filter_changed {
            Duration::ZERO
        } else {
            TYPING_PAUSE
        };
        self.content.search_due = Some(Instant::now() + pause);
        self.show_results(Vec::new());
        self.set_app(|app| app.set_search_state(LoadState::Loading));
    }

    pub(super) fn tick_search(&mut self) {
        if !self
            .content
            .search_due
            .is_some_and(|due| due <= Instant::now())
        {
            return;
        }
        self.content.search_due = None;
        let (query, filter) = (self.content.query.clone(), self.content.filter);
        let generation = self.content.search_generation;
        let yt = Arc::clone(&self.yt);
        self.spawn(async move {
            Msg::Search {
                generation,
                result: yt.search(&query, filter).await.map_err(|e| e.to_string()),
            }
        });
    }

    fn show_results(&mut self, items: Vec<Item>) {
        let mut songs = Vec::new();
        let (mut albums, mut artists, mut playlists) = (Vec::new(), Vec::new(), Vec::new());
        for item in items {
            match item {
                Item::Song(song) => songs.push(self.tracks.add_song(&song)),
                Item::Card(card) => match card.kind {
                    CardKind::Album => albums.push(card),
                    CardKind::Artist => artists.push(card),
                    CardKind::Playlist => playlists.push(card),
                },
            }
        }
        let songs = self.tracks_model(&songs);
        let albums = self.cards_model(&albums);
        let artists = self.cards_model(&artists);
        let playlists = self.cards_model(&playlists);
        self.set_app(|app| {
            app.set_song_results(songs);
            app.set_album_results(albums);
            app.set_artist_results(artists);
            app.set_playlist_results(playlists);
        });
    }

    pub(super) fn on_search(&mut self, generation: u64, result: Result<Vec<Item>, String>) {
        if generation != self.content.search_generation {
            return;
        }
        match result {
            Ok(items) => {
                self.show_results(items);
                self.set_app(|app| app.set_search_state(LoadState::Ready));
            }
            Err(err) => {
                tracing::warn!(%err, "search failed");
                self.set_app(|app| app.set_search_state(LoadState::Failed));
            }
        }
    }

    // ── Pages ───────────────────────────────────────────────────────────────

    /// What is on screen now, to come back to.
    fn current_view(&self) -> Option<View> {
        let page = self.window()?.global::<AppState>().get_page();
        Some(if page == Page::Detail {
            View::Detail(self.content.detail_id.clone())
        } else {
            View::Tab(page)
        })
    }

    pub(super) fn open_page(&mut self, id: &str) {
        if id.is_empty() {
            return;
        }
        let view = self.current_view();
        if view != Some(View::Detail(id.to_owned())) {
            self.content.history.extend(view);
        }
        self.show_page(id);
    }

    fn show_page(&mut self, id: &str) {
        // Another list is looked at afresh; reloading the same one keeps the filter.
        if self.content.detail_id != id {
            self.content.detail = Listing::default();
            self.set_app(|app| {
                app.set_detail_filter("".into());
                app.set_detail_sort(0);
            });
        }
        self.content.detail_id = id.to_owned();
        self.show_detail_kept();
        let (filterable, recency) = (is_playlist(id), is_liked_list(id));
        self.set_app(|app| {
            app.set_detail_filterable(filterable);
            app.set_detail_recency(recency);
            app.set_page(Page::Detail);
        });
        if let Some(page) = self.content.pages.get(id).cloned() {
            self.fill_detail(&page);
            return;
        }
        self.content.detail.songs.clear();
        self.content.detail.shown.clear();
        self.set_app(|app| {
            app.set_detail_total(0);
            app.set_detail_state(LoadState::Loading);
            app.set_detail(PageData::default());
            app.set_detail_songs(ModelRc::new(VecModel::default()));
            app.set_detail_shelves(ModelRc::new(VecModel::default()));
        });
        let (yt, id) = (Arc::clone(&self.yt), id.to_owned());
        self.spawn(async move {
            let result = if id.starts_with("RD:") {
                collection(&yt, &id).await.map(|radio| model::Page {
                    songs: radio.songs,
                    ..model::Page::default()
                })
            } else {
                yt.page(&id).await
            };
            Msg::Detail {
                result: result.map_err(|e| e.to_string()),
                id,
            }
        });
    }

    pub(super) fn on_detail(&mut self, id: &str, result: Result<model::Page, String>) {
        match result {
            Ok(mut page) => {
                // Mixes and private playlists come without a header: use the tile's.
                if let Some(card) = self.bound.card_info.get(id) {
                    if page.title.is_empty() {
                        page.title.clone_from(&card.title);
                        page.subtitle.clone_from(&card.subtitle);
                    }
                    page.thumbnail = page.thumbnail.or_else(|| card.thumbnail.clone());
                }
                if self.content.pages.len() >= PAGE_CACHE {
                    self.content.pages.clear();
                }
                self.content.pages.insert(id.to_owned(), page.clone());
                if editable_playlist(id).is_some() {
                    let videos = page.songs.iter().map(|s| s.video_id.clone()).collect();
                    self.on_playlist_page(id, videos);
                }
                if id == self.content.detail_id {
                    self.fill_detail(&page);
                }
            }
            Err(err) => {
                tracing::warn!(%err, id, "could not load the page");
                if id == self.content.detail_id {
                    self.set_app(|app| app.set_detail_state(LoadState::Failed));
                }
            }
        }
    }

    fn detail_data(&mut self, page: &model::Page) -> PageData {
        PageData {
            title: page.title.as_str().into(),
            subtitle: page.subtitle.as_str().into(),
            description: page.description.as_str().into(),
            cover: self.art(page.thumbnail.as_deref(), LARGE),
            is_artist: page.is_artist,
        }
    }

    fn fill_detail(&mut self, page: &model::Page) {
        let data = self.detail_data(page);
        self.content.detail.songs = self.tracks.add_songs(&page.songs);
        self.show_detail_songs();
        let shelves = self.shelves_model(&page.shelves);
        self.set_app(|app| {
            app.set_detail(data);
            app.set_detail_shelves(shelves);
            app.set_detail_state(LoadState::Ready);
        });
    }

    /// Filter and sort the page's track list.
    fn show_detail_songs(&mut self) {
        let tracks = &self.tracks;
        self.content.detail.arrange(|i| tracks.song(i));
        let total = self.content.detail.songs.len();
        let shown = self.content.detail.shown.clone();
        let songs = self.tracks_model(&shown);
        self.set_app(|app| {
            app.set_detail_total(i32::try_from(total).unwrap_or(i32::MAX));
            app.set_detail_songs(songs);
        });
    }

    /// The filter text or the sort order of a list changed.
    pub(super) fn list_changed(&mut self, list: &str) {
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        match list {
            "detail" => {
                self.content.detail.query = app.get_detail_filter().into();
                self.content.detail.order = Order::from_index(app.get_detail_sort());
                self.show_detail_songs();
            }
            "liked" => {
                self.content.liked.query = app.get_liked_filter().into();
                self.content.liked.order = Order::from_index(app.get_liked_sort());
                self.refresh_liked();
            }
            _ => {}
        }
    }

    /// A song was put into a playlist or taken out: its page, if kept, says so too.
    pub(super) fn edit_playlist_page(&mut self, id: &str, video_id: &str, add: bool) {
        let song = self
            .tracks
            .index_of(video_id)
            .and_then(|i| self.tracks.song(i))
            .cloned();
        let Some(page) = self.content.pages.get_mut(id) else {
            return;
        };
        if !add {
            page.songs.retain(|s| s.video_id != video_id);
        } else if let Some(song) = song
            && page.songs.iter().all(|s| s.video_id != video_id)
        {
            page.songs.push(song);
        }
        let page = page.clone();
        if id == self.content.detail_id {
            self.fill_detail(&page);
        }
    }

    /// Artwork arrived for the banner or the page header.
    pub(super) fn apply_header_cover(&mut self, url: &str) {
        let wanted = |t: Option<&str>| t.is_some_and(|t| model::sized_thumbnail(t, LARGE) == url);
        if let Some(card) = self.content.hero.clone()
            && wanted(card.thumbnail.as_deref())
        {
            let data = self.card_row(&card, LARGE);
            self.set_app(|app| app.set_hero(data));
        }
        if let Some(page) = self.content.pages.get(&self.content.detail_id).cloned()
            && wanted(page.thumbnail.as_deref())
        {
            let data = self.detail_data(&page);
            self.set_app(|app| app.set_detail(data));
        }
    }

    pub(super) fn back(&mut self) {
        match self.content.history.pop() {
            Some(View::Detail(id)) => self.show_page(&id),
            Some(View::Tab(page)) => self.set_app(|app| app.set_page(page)),
            None => self.set_app(|app| app.set_page(Page::Home)),
        }
    }

    pub(super) fn page_shown(&mut self, page: Page) {
        if page != Page::Detail {
            self.content.history.clear();
        }
        match page {
            Page::Explore if !self.content.explore_requested => self.load_feed(FeedKind::Explore),
            Page::Library if !self.content.library_requested => self.load_library(),
            Page::Audio => self.request_cache_size(),
            _ => {}
        }
    }

    pub(super) fn reload(&mut self, page: Page) {
        match page {
            Page::Home => self.load_feed(FeedKind::Home),
            Page::Explore => self.load_feed(FeedKind::Explore),
            Page::Library => self.load_library(),
            Page::Detail => {
                let id = self.content.detail_id.clone();
                self.content.pages.remove(&id);
                self.show_page(&id);
            }
            Page::Audio => {}
        }
    }

    /// Take the feeds off the screen, so a signed-out account's do not linger if the next
    /// request fails.
    pub(super) fn clear_feeds(&mut self) {
        self.content.home_loaded = false;
        self.content.hero = None;
        self.content.pages.clear();
        self.set_app(|app| {
            app.set_hero(CardData::default());
            app.set_hero_overline("".into());
            app.set_home_shelves(ModelRc::new(VecModel::default()));
            app.set_explore_shelves(ModelRc::new(VecModel::default()));
        });
    }

    /// The language or the account changed: everything with server-side titles is stale.
    pub(super) fn reload_content(&mut self) {
        self.content.feeds_generation += 1;
        self.content.pages.clear();
        self.content.explore_requested = false;
        self.load_feed(FeedKind::Home);
        self.load_feed(FeedKind::Explore);
    }

    // ── Playing lists and tiles ─────────────────────────────────────────────

    /// `index` is the row to start at, or negative to shuffle.
    pub(super) fn play_list(&mut self, list: &str, index: i32) {
        // What is on screen is what gets queued, in that order.
        let indices = match list {
            "detail" => self.content.detail.shown.clone(),
            "liked" => self.content.liked.shown.clone(),
            "offline" => self.offline.songs.clone(),
            _ => return,
        };
        self.play_indices(indices, usize::try_from(index).ok());
    }

    pub(super) fn play_card(&mut self, id: &str, shuffle: bool) {
        self.player.generation += 1;
        let generation = self.player.generation;
        let (yt, id) = (Arc::clone(&self.yt), id.to_owned());
        self.spawn(async move {
            Msg::Collection {
                generation,
                shuffle,
                radio_after: id.starts_with("UC"),
                result: collection(&yt, &id).await.map_err(|e| e.to_string()),
            }
        });
    }

    // ── Library ─────────────────────────────────────────────────────────────

    pub(super) fn load_library(&mut self) {
        if !self.yt.session().is_signed_in() {
            return;
        }
        self.content.library_requested = true;
        self.set_app(|app| app.set_library_state(LoadState::Loading));
        let yt = Arc::clone(&self.yt);
        self.spawn(async move { Msg::Library(yt.library().await.map_err(|e| e.to_string())) });
    }

    pub(super) fn on_library(&mut self, result: Result<Library, String>) {
        if !self.yt.session().is_signed_in() {
            // The sign-in was revoked, or the user signed out while this was loading.
            self.on_signed_out();
            return;
        }
        match result {
            Ok(library) => {
                self.liked = library.liked.iter().map(|s| s.video_id.clone()).collect();
                self.content.liked.songs = self.tracks.add_songs(&library.liked);
                let playlists = self.playlists.with_unlisted(library.playlists);
                self.content.library.clone_from(&playlists);
                self.show_library_playlists();
                self.set_app(|app| app.set_library_state(LoadState::Ready));
                self.refresh_liked();
                let own = self.playlists.own(library.own_playlists);
                self.on_playlists(
                    (!library.playlists_missing).then_some(&playlists),
                    own.as_ref(),
                );
                self.refresh_player();
            }
            Err(err) => {
                tracing::warn!(%err, "could not load the library");
                self.set_app(|app| app.set_library_state(LoadState::Failed));
                self.on_playlists(None, None);
            }
        }
    }

    fn show_library_playlists(&mut self) {
        let cards = std::mem::take(&mut self.content.library);
        let playlists = self.cards_model(&cards);
        self.content.library = cards;
        self.set_app(|app| app.set_library_playlists(playlists));
    }

    /// A playlist was just made: show its tile first.
    pub(super) fn add_library_playlist(&mut self, card: Card) {
        self.content.library.retain(|c| c.id != card.id);
        self.content.library.insert(0, card);
        self.show_library_playlists();
    }

    pub(super) fn refresh_liked(&mut self) {
        let tracks = &self.tracks;
        self.content.liked.arrange(|i| tracks.song(i));
        let total = self.content.liked.songs.len();
        let shown = self.content.liked.shown.clone();
        let songs = self.tracks_model(&shown);
        self.set_app(|app| {
            app.set_liked_total(i32::try_from(total).unwrap_or(i32::MAX));
            app.set_liked_songs(songs);
        });
    }

    /// Keep the "Liked songs" list in step with a heart that was toggled.
    pub(super) fn set_in_liked_list(&mut self, index: usize, liked: bool) {
        self.content.liked.songs.retain(|&i| i != index);
        if liked {
            self.content.liked.songs.insert(0, index);
        }
        self.refresh_liked();
    }

    pub(super) fn clear_library(&mut self) {
        self.content.library_requested = false;
        self.content.liked = Listing::default();
        self.content.library.clear();
        self.content.pages.retain(|id, _| !id.starts_with("TV:"));
        self.set_app(|app| {
            app.set_library_playlists(ModelRc::new(VecModel::default()));
            app.set_liked_songs(ModelRc::new(VecModel::default()));
            app.set_liked_total(0);
            app.set_liked_filter("".into());
            app.set_liked_sort(0);
            app.set_library_state(LoadState::Idle);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn card(id: &str, kind: CardKind) -> Item {
        Item::Card(Card {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            thumbnail: None,
            kind,
        })
    }

    #[test]
    fn only_playlists_and_mixes_can_be_filtered() {
        for id in ["VLPLa", "TV:VLPLa", "TV:VLLM", "RD:RDAMVMx"] {
            assert!(is_playlist(id), "{id}");
        }
        assert!(!is_playlist("MPREb_album"));
        assert!(!is_playlist("UCartist"));
        assert!(is_liked_list("TV:VLLM") && !is_liked_list("TV:VLPLa"));
    }

    #[test]
    fn the_banner_is_the_first_playable_tile_and_is_not_repeated() {
        let mut shelves = vec![Shelf {
            title: "Mixes".into(),
            items: vec![
                card("UCx", CardKind::Artist),
                card("VLy", CardKind::Playlist),
            ],
            ..Shelf::default()
        }];
        let (_, overline, hero) = take_hero(&mut shelves).unwrap();
        assert_eq!((overline.as_str(), hero.id.as_str()), ("Mixes", "VLy"));
        assert_eq!(shelves[0].items.len(), 1);
        assert!(take_hero(&mut shelves).is_none());
    }

    #[test]
    fn the_banner_does_not_take_one_of_the_users_playlists() {
        let row = |kind, id| Shelf {
            kind,
            items: vec![card(id, CardKind::Playlist)],
            ..Shelf::default()
        };
        let mut shelves = vec![
            row(ShelfKind::Playlists, "TV:VLmine"),
            row(ShelfKind::Mixes, "RD:x"),
        ];
        let (kind, _, hero) = take_hero(&mut shelves).unwrap();
        assert_eq!((kind, hero.id.as_str()), (ShelfKind::Mixes, "RD:x"));
        assert_eq!(shelves[0].items.len(), 1);
    }
}
