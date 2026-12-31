//! Home, Explore, search, album / playlist / artist pages and the library: request, then fill
//! the models when the answer arrives.

use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::{Duration, Instant},
};

use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{
    ui::{
        AppState, AuthState, CardData, LoadState, NoticeKind, Page, PageData, PlayerState,
        SearchFilter,
    },
    ytm::{
        self, LibraryPart, YtMusic,
        api::HOME_TTL,
        lists::{Extent, splice},
        model::{self, Card, CardKind, Feed, Item, Radio, Shelf, ShelfKind, editable_playlist},
    },
};

use super::{
    Controller, Msg,
    covers::LARGE,
    listing::{Listing, Order},
    models::{DETAIL, EXPLORE, HOME, shelf_kind},
    nav::History,
};

/// Search this long after the last keystroke.
const TYPING_PAUSE: Duration = Duration::from_millis(350);
/// The page id of the liked songs.
pub(super) const LIKED_PAGE: &str = "TV:VLLM";
/// Pages kept for going back without reloading.
const PAGE_CACHE: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FeedKind {
    Home,
    Explore,
}

/// A place "back" and "forward" lead to. A search is part of Explore.
#[derive(Debug, Clone, PartialEq)]
enum View {
    Tab(Page),
    Detail(String),
}

impl Default for View {
    /// What the app opens with.
    fn default() -> Self {
        Self::Tab(Page::Home)
    }
}

/// A page as read so far.
#[derive(Debug, Clone)]
struct Loaded {
    page: model::Page,
    /// Read to the end: opening it again asks nothing.
    whole: bool,
}

/// A queue made from a list that was still being read: it gets the rest when that arrives.
struct Growing {
    /// `liked`, or the page's id.
    list: String,
    /// `Playback::generation` of the queue.
    generation: u64,
    queued: Vec<usize>,
}

/// Reading the library.
#[derive(Default)]
struct LibraryLoad {
    /// Bumped when the account changes: older answers are dropped.
    generation: u64,
    running: bool,
    /// The liked songs on screen are all of them.
    liked_whole: bool,
    /// Hearts toggled since it began, which an answer may not know of yet.
    edits: HashMap<usize, bool>,
}

/// Reading Home.
#[derive(Default)]
struct HomeLoad {
    running: bool,
    /// Something of it is on screen.
    shown: bool,
    /// All of it is.
    whole: bool,
    /// When all of it was last read.
    read_at: Option<Instant>,
}

impl HomeLoad {
    /// Whether to put `extent` of Home on screen. What is there already is no older than a saved
    /// copy, and a whole Home does not shrink to the start of the next one.
    fn wants(&self, extent: Extent) -> bool {
        match extent {
            Extent::Saved => !self.shown,
            Extent::Part => !self.whole,
            Extent::Whole => true,
        }
    }

    /// Whether to read it anew when it is opened. One that never loaded has its own button.
    fn is_outdated(&self) -> bool {
        self.shown
            && !self.running
            && self
                .read_at
                .is_none_or(|read_at| read_at.elapsed() >= HOME_TTL)
    }
}

#[derive(Default)]
pub(super) struct Content {
    home: HomeLoad,
    pub explore_requested: bool,
    /// Bumped on every change of language: older answers are dropped.
    pub feeds_generation: u64,
    query: String,
    filter: model::SearchFilter,
    search_due: Option<Instant>,
    search_generation: u64,
    detail_id: String,
    history: History<View>,
    pages: HashMap<String, Loaded>,
    /// Pages being read, so that opening one again does not ask twice.
    loading: HashSet<String>,
    growing: Option<Growing>,
    /// The page's track list and the liked songs, as filtered and sorted.
    detail: Listing,
    pub liked: Listing,
    pub hero: Option<Card>,
    library_requested: bool,
    /// The tiles of the library's playlists.
    library: Vec<Card>,
    library_load: LibraryLoad,
}

impl Content {
    pub fn detail_id(&self) -> &str {
        &self.detail_id
    }

    /// The songs of a page that has been loaded to its end.
    pub fn page_songs(&self, id: &str) -> Option<Vec<model::Song>> {
        let loaded = self.pages.get(id).filter(|loaded| loaded.whole)?;
        Some(loaded.page.songs.clone())
    }

    /// The liked songs, once all of them are known.
    pub fn all_liked(&self) -> Option<&[usize]> {
        self.library_load.liked_whole.then_some(&self.liked.songs)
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

/// `list` with the hearts toggled in the meantime: a new one goes first.
fn with_edits(mut list: Vec<usize>, edits: &HashMap<usize, bool>) -> Vec<usize> {
    list.retain(|index| edits.get(index) != Some(&false));
    let missing = edits
        .iter()
        .filter(|&(index, &liked)| liked && !list.contains(index))
        .map(|(&index, _)| index);
    let mut all: Vec<usize> = missing.collect();
    all.append(&mut list);
    all
}

/// Whether the row the account's banner comes from is still on its way.
fn awaits_hero(shelves: &[Shelf], extent: Extent) -> bool {
    extent == Extent::Part
        && shelves.iter().any(|s| s.personal)
        && !shelves.iter().any(|s| s.kind == ShelfKind::Mixes)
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
            FeedKind::Home => {
                if self.content.home.running {
                    return;
                }
                self.content.home.running = true;
                // What is there stays in its place until something newer arrives.
                if !self.content.home.shown {
                    self.set_app(|app| app.set_home_state(LoadState::Loading));
                }
            }
            FeedKind::Explore => self.content.explore_requested = true,
        }
        let (yt, tx) = (Arc::clone(&self.yt), self.tx.clone());
        self.spawn(async move {
            let show = |feed, extent| {
                // The receiver only disappears when the app is closing.
                let _ = tx.send(Msg::FeedPart {
                    generation,
                    feed,
                    extent,
                });
            };
            let result = match kind {
                FeedKind::Home => yt.home(show).await,
                FeedKind::Explore => yt.explore().await,
            };
            Msg::Feed {
                kind,
                generation,
                result: result.map_err(|e| e.to_string()),
            }
        });
    }

    /// The saved Home, or what has been read of it so far.
    pub(super) fn on_home_part(&mut self, generation: u64, feed: Feed, extent: Extent) {
        if generation == self.content.feeds_generation
            && self.content.home.wants(extent)
            && !feed.shelves.is_empty()
        {
            self.show_home(feed, extent);
        }
    }

    /// Home, changing only what differs on screen.
    fn show_home(&mut self, mut feed: Feed, extent: Extent) {
        let hero = if awaits_hero(&feed.shelves, extent) {
            None
        } else {
            take_hero(&mut feed.shelves)
        };
        let (row, overline, card) = hero.map_or(
            (ShelfKind::Server, String::new(), None),
            |(kind, title, card)| (kind, title, Some(card)),
        );
        let data = card
            .as_ref()
            .map_or_else(CardData::default, |c| self.card_row(c, LARGE));
        self.content.hero = card;
        self.content.home.shown = true;
        self.content.home.whole = extent == Extent::Whole;
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        app.set_hero(data);
        app.set_hero_kind(shelf_kind(row));
        app.set_hero_overline(overline.into());
        if let Some(shelves) = self.shelves_model(HOME, &app.get_home_shelves(), &feed.shelves) {
            app.set_home_shelves(shelves);
        }
        app.set_home_state(LoadState::Ready);
    }

    /// Nothing more of a feed is coming.
    pub(super) fn on_feed(
        &mut self,
        kind: FeedKind,
        generation: u64,
        result: Result<Feed, String>,
    ) {
        if generation != self.content.feeds_generation {
            return;
        }
        if kind == FeedKind::Home {
            self.content.home.running = false;
            if self.sign_in_was_revoked() {
                self.on_signed_out();
                return;
            }
        }
        match (kind, result) {
            (FeedKind::Home, Ok(feed)) => {
                self.content.home.read_at = Some(Instant::now());
                self.show_home(feed, Extent::Whole);
            }
            (FeedKind::Explore, Ok(feed)) => {
                let Some(window) = self.window() else { return };
                let app = window.global::<AppState>();
                let on_screen = app.get_explore_shelves();
                if let Some(shelves) = self.shelves_model(EXPLORE, &on_screen, &feed.shelves) {
                    app.set_explore_shelves(shelves);
                }
            }
            (_, Err(err)) => {
                tracing::warn!(%err, ?kind, "could not load the feed");
                match kind {
                    // What was there stays.
                    FeedKind::Home if self.content.home.shown => self.content.home.read_at = None,
                    FeedKind::Home => self.set_app(|app| app.set_home_state(LoadState::Failed)),
                    FeedKind::Explore => self.content.explore_requested = false,
                }
            }
        }
    }

    /// The window shows an account that has gone since.
    fn sign_in_was_revoked(&self) -> bool {
        !self.yt.session().is_signed_in()
            && self
                .window()
                .is_some_and(|w| w.global::<AuthState>().get_signed_in())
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
                Item::Song(song) => songs.push(song),
                Item::Card(card) => match card.kind {
                    CardKind::Album => albums.push(card),
                    CardKind::Artist => artists.push(card),
                    CardKind::Playlist | CardKind::Recap => playlists.push(card),
                },
            }
        }
        let songs = self.found_songs_model(&songs);
        let albums = self.found_cards_model(&albums);
        let artists = self.found_cards_model(&artists);
        let playlists = self.found_cards_model(&playlists);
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

    pub(super) fn open_page(&mut self, id: &str) {
        if id.is_empty() {
            return;
        }
        self.content.history.visit(View::Detail(id.to_owned()));
        self.show_page(id);
    }

    fn show_page(&mut self, id: &str) {
        // Another list is looked at afresh; reloading the same one keeps the filter.
        if self.content.detail_id != id {
            self.content.detail = Listing::default();
            self.clear_detail_rows();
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
        if let Some(Loaded { page, whole }) = self.content.pages.get(id).cloned() {
            self.fill_detail(&page);
            if !whole {
                self.request_page(id);
            }
            return;
        }
        self.content.detail.songs.clear();
        self.content.detail.shown.clear();
        self.clear_detail_rows();
        self.set_app(|app| {
            app.set_detail_total(0);
            app.set_detail_state(LoadState::Loading);
            app.set_detail(PageData::default());
        });
        self.request_page(id);
    }

    /// Start the page's lists anew, so that they say what of them is on screen.
    fn clear_detail_rows(&mut self) {
        self.bound.forget_seen(DETAIL);
        self.set_app(|app| {
            app.set_detail_songs(ModelRc::new(VecModel::default()));
            app.set_detail_shelves(ModelRc::new(VecModel::default()));
        });
    }

    /// Read a page, unless that is being done already. Its parts arrive as [`Msg::Detail`].
    fn request_page(&mut self, id: &str) {
        if !self.content.loading.insert(id.to_owned()) {
            return;
        }
        let generation = self.content.feeds_generation;
        let (yt, id, tx) = (Arc::clone(&self.yt), id.to_owned(), self.tx.clone());
        self.spawn(async move {
            let show = |page, extent| {
                // The receiver only disappears when the app is closing.
                let _ = tx.send(Msg::Detail {
                    generation,
                    id: id.clone(),
                    page,
                    extent,
                });
            };
            let result = if id.starts_with("RD:") {
                collection(&yt, &id).await.map(|radio| {
                    let songs = radio.songs;
                    let page = model::Page {
                        songs,
                        ..model::Page::default()
                    };
                    show(page, Extent::Whole);
                })
            } else {
                yt.page_in_parts(&id, show).await.map(|_| ())
            };
            Msg::DetailDone {
                generation,
                result: result.map_err(|e| e.to_string()),
                id,
            }
        });
    }

    /// (A part of) a page was read.
    pub(super) fn on_detail(
        &mut self,
        generation: u64,
        id: &str,
        mut page: model::Page,
        extent: Extent,
    ) {
        if generation != self.content.feeds_generation {
            return;
        }
        // Mixes and private playlists come without a header: use the tile's.
        if let Some(card) = self.bound.card_info.get(id) {
            if page.title.is_empty() {
                page.title.clone_from(&card.title);
                page.subtitle.clone_from(&card.subtitle);
            }
            page.thumbnail = page.thumbnail.or_else(|| card.thumbnail.clone());
        }
        let before = self.content.pages.get(id).map(|loaded| &loaded.page);
        match (extent, before) {
            // What is there is no older than that.
            (Extent::Saved, Some(_)) => return,
            (Extent::Part, Some(before)) => {
                page.songs = splice(&page.songs, &before.songs, |s| s.video_id.as_str());
            }
            _ => {}
        }
        let changed = before != Some(&page);
        let whole = extent == Extent::Whole;
        if self.content.pages.len() >= PAGE_CACHE && before.is_none() {
            self.content.pages.clear();
        }
        let loaded = Loaded {
            page: page.clone(),
            whole,
        };
        self.content.pages.insert(id.to_owned(), loaded);
        if whole && editable_playlist(id).is_some() {
            let videos = page.songs.iter().map(|s| s.video_id.clone()).collect();
            self.on_playlist_page(id, videos);
        }
        if id == self.content.detail_id {
            if changed {
                self.fill_detail(&page);
            }
            let songs = self.content.detail.songs.clone();
            self.grow_queue(id, &songs, whole);
        }
    }

    /// Nothing more of a page is coming.
    pub(super) fn on_detail_done(&mut self, generation: u64, id: &str, result: Result<(), String>) {
        if generation != self.content.feeds_generation {
            return;
        }
        self.content.loading.remove(id);
        let Err(err) = result else { return };
        tracing::warn!(%err, id, "could not load the page");
        if id != self.content.detail_id {
            return;
        }
        if self.content.pages.contains_key(id) {
            // An older copy is on screen, and stays.
            self.notice(NoticeKind::Request, "", &err);
        } else {
            self.set_app(|app| app.set_detail_state(LoadState::Failed));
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
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        app.set_detail(data);
        if let Some(shelves) = self.shelves_model(DETAIL, &app.get_detail_shelves(), &page.shelves)
        {
            app.set_detail_shelves(shelves);
        }
        app.set_detail_state(LoadState::Ready);
    }

    /// Filter and sort the page's track list.
    fn show_detail_songs(&mut self) {
        let tracks = &self.tracks;
        self.content.detail.arrange(|i| tracks.song(i));
        let total = self.content.detail.songs.len();
        let shown = self.content.detail.shown.clone();
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        if let Some(songs) = self.long_tracks_model(DETAIL, &app.get_detail_songs(), &shown) {
            app.set_detail_songs(songs);
        }
        app.set_detail_total(i32::try_from(total).unwrap_or(i32::MAX));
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
        let Some(Loaded { page, .. }) = self.content.pages.get_mut(id) else {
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
        if let Some(Loaded { page, .. }) = self.content.pages.get(&self.content.detail_id).cloned()
            && wanted(page.thumbnail.as_deref())
        {
            let data = self.detail_data(&page);
            self.set_app(|app| app.set_detail(data));
        }
    }

    pub(super) fn back(&mut self) {
        let view = self.content.history.back().cloned();
        self.show_view(view);
    }

    pub(super) fn forward(&mut self) {
        let view = self.content.history.forward().cloned();
        self.show_view(view);
    }

    /// Show where a step through the history led, if there was one to take.
    fn show_view(&mut self, view: Option<View>) {
        match view {
            Some(View::Detail(id)) => self.show_page(&id),
            Some(View::Tab(page)) => self.set_app(|app| app.set_page(page)),
            None => {}
        }
    }

    pub(super) fn page_shown(&mut self, page: Page) {
        self.bound.page_shown(page);
        // The navigation rail sets the page itself. After a step back or forward, the page is
        // already where the history is, and this changes nothing.
        if page != Page::Detail {
            self.content.history.visit(View::Tab(page));
        }
        match page {
            Page::Home if self.content.home.is_outdated() => self.load_feed(FeedKind::Home),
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
            Page::Library => {
                if !self.content.library_load.running {
                    self.yt.forget_recent();
                }
                self.load_library();
            }
            Page::Detail => {
                let id = self.content.detail_id.clone();
                if !self.content.loading.contains(&id) {
                    self.yt.forget_recent();
                }
                self.content.pages.remove(&id);
                self.show_page(&id);
            }
            Page::Audio => {}
        }
    }

    /// Take the feeds off the screen, so a signed-out account's do not linger if the next
    /// request fails.
    pub(super) fn clear_feeds(&mut self) {
        self.content.home = HomeLoad::default();
        self.bound.forget_seen(HOME);
        self.bound.forget_seen(EXPLORE);
        self.content.hero = None;
        self.content.pages.clear();
        // No step leads to a page of the former account.
        self.content
            .history
            .retain(|view| matches!(view, View::Tab(_)));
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
        // The page on screen, if it was still on its way, has to be asked for again.
        let detail_id = self.content.detail_id.clone();
        let interrupted = self.content.loading.contains(&detail_id);
        self.content.loading.clear();
        if interrupted {
            self.request_page(&detail_id);
        }
        self.content.explore_requested = false;
        // The answer on its way will be dropped.
        self.content.home.running = false;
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
        let growing = self.still_loading(list).map(|list| (list, indices.clone()));
        self.play_indices(indices, usize::try_from(index).ok());
        self.content.growing = growing.map(|(list, queued)| Growing {
            list,
            generation: self.player.generation,
            queued,
        });
    }

    /// What [`Self::grow_queue`] will call `list`, if more of it is coming and it is shown as
    /// YouTube lists it, so that the rest belongs at the end.
    fn still_loading(&self, list: &str) -> Option<String> {
        let content = &self.content;
        let (name, listing, loading) = match list {
            "liked" => (
                list,
                &content.liked,
                content.library_load.running && !content.library_load.liked_whole,
            ),
            "detail" => {
                let id = content.detail_id.as_str();
                (id, &content.detail, content.loading.contains(id))
            }
            _ => return None,
        };
        let as_listed = listing.order == Order::Listed && listing.query.trim().is_empty();
        (loading && as_listed).then(|| name.to_owned())
    }

    /// More of `list` was read: if it is what plays, the rest is queued too.
    fn grow_queue(&mut self, list: &str, songs: &[usize], whole: bool) {
        let generation = self.player.generation;
        let Some(growing) = &mut self.content.growing else {
            return;
        };
        if growing.generation != generation {
            self.content.growing = None;
            return;
        }
        if growing.list != list {
            return;
        }
        let more = songs
            .strip_prefix(growing.queued.as_slice())
            .map(<[usize]>::to_vec)
            .unwrap_or_default();
        growing.queued.extend_from_slice(&more);
        if whole {
            self.content.growing = None;
        }
        self.grow_playing(more);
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

    /// Read the library, unless that is being done already. What is on screen stays until
    /// something newer arrives.
    pub(super) fn load_library(&mut self) {
        if !self.yt.session().is_signed_in() || self.content.library_load.running {
            return;
        }
        self.content.library_requested = true;
        let load = &mut self.content.library_load;
        load.running = true;
        load.edits.clear();
        let generation = load.generation;
        let state = |empty| {
            if empty {
                LoadState::Loading
            } else {
                LoadState::Ready
            }
        };
        let playlists = state(self.content.library.is_empty());
        let liked = state(self.content.liked.songs.is_empty());
        self.set_app(|app| {
            app.set_library_state(playlists);
            app.set_liked_state(liked);
            app.set_library_busy(true);
        });
        let (yt, tx) = (Arc::clone(&self.yt), self.tx.clone());
        self.spawn(async move {
            let end = yt
                .library(|part| {
                    // The receiver only disappears when the app is closing.
                    let _ = tx.send(Msg::Library { generation, part });
                })
                .await;
            Msg::LibraryDone {
                generation,
                playlists: end.playlists.map_err(|e| e.to_string()),
                liked: end.liked.map_err(|e| e.to_string()),
            }
        });
    }

    /// The account changed: what is on its way is about the one before.
    pub(super) fn drop_library_answers(&mut self) {
        self.content.library_load = LibraryLoad {
            generation: self.content.library_load.generation + 1,
            ..LibraryLoad::default()
        };
        self.set_app(|app| app.set_library_busy(false));
    }

    pub(super) fn on_library(&mut self, generation: u64, part: LibraryPart) {
        // A sign-in that was revoked is dealt with at the end.
        if generation != self.content.library_load.generation || !self.yt.session().is_signed_in() {
            return;
        }
        match part {
            LibraryPart::Playlists { cards, own, extent } => {
                self.show_playlists(cards, own, extent);
            }
            LibraryPart::Liked { songs, extent } => self.show_liked(&songs, extent),
        }
    }

    fn show_playlists(&mut self, cards: Vec<Card>, own: Option<HashSet<String>>, extent: Extent) {
        let shown = &self.content.library;
        let cards = match extent {
            Extent::Saved if !shown.is_empty() => return,
            Extent::Part => splice(&cards, shown, |c| c.id.as_str()),
            _ => cards,
        };
        let playlists = self.playlists.with_unlisted(cards);
        if self.content.library != playlists {
            self.content.library.clone_from(&playlists);
            self.show_library_playlists();
        }
        // An empty start may still be followed by something.
        if extent == Extent::Whole || !playlists.is_empty() {
            self.set_app(|app| app.set_library_state(LoadState::Ready));
        }
        if extent == Extent::Whole {
            let own = self.playlists.own(own);
            self.on_playlists(Some(&playlists), own.as_ref());
        }
    }

    fn show_liked(&mut self, songs: &[model::Song], extent: Extent) {
        if extent == Extent::Saved && !self.content.liked.songs.is_empty() {
            return;
        }
        let songs = self.tracks.add_songs(songs);
        let shown = &self.content.liked.songs;
        let songs = if extent == Extent::Part {
            splice(&songs, shown, |&index| index)
        } else {
            songs
        };
        let songs = with_edits(songs, &self.content.library_load.edits);
        let whole = extent == Extent::Whole;
        self.content.library_load.liked_whole = whole;
        if *shown != songs {
            self.liked = songs
                .iter()
                .filter_map(|&i| Some(self.tracks.song(i)?.video_id.clone()))
                .collect();
            self.content.liked.songs.clone_from(&songs);
            self.refresh_liked();
            self.apply_status();
            self.show_current_liked();
        }
        if whole || !songs.is_empty() {
            self.set_app(|app| app.set_liked_state(LoadState::Ready));
        }
        self.grow_queue("liked", &songs, whole);
    }

    /// The heart of the song in the player.
    fn show_current_liked(&self) {
        let Some(window) = self.window() else { return };
        let player = window.global::<PlayerState>();
        let mut current = player.get_current();
        let liked = self.liked.contains(current.id.as_str());
        if current.liked != liked {
            current.liked = liked;
            player.set_current(current);
        }
    }

    /// Nothing more of the library is coming.
    pub(super) fn on_library_done(
        &mut self,
        generation: u64,
        playlists: Result<(), String>,
        liked: Result<(), String>,
    ) {
        if generation != self.content.library_load.generation {
            return;
        }
        self.content.library_load.running = false;
        self.set_app(|app| app.set_library_busy(false));
        if !self.yt.session().is_signed_in() {
            // The sign-in was revoked, or the user signed out while this was loading.
            self.on_signed_out();
            return;
        }
        if let Err(err) = playlists {
            tracing::warn!(%err, "could not load the playlists");
            self.set_app(|app| app.set_library_state(LoadState::Failed));
            self.on_playlists(None, None);
        }
        if let Err(err) = liked {
            tracing::warn!(%err, "could not load the liked songs");
            self.set_app(|app| app.set_liked_state(LoadState::Failed));
        }
    }

    fn show_library_playlists(&mut self) {
        let cards = std::mem::take(&mut self.content.library);
        let recaps = self.cards_model(cards.iter().filter(|c| c.kind == CardKind::Recap));
        let playlists = self.cards_model(cards.iter().filter(|c| c.kind != CardKind::Recap));
        self.set_app(|app| app.set_library_recaps(recaps));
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
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        if let Some(songs) = self.long_tracks_model("liked", &app.get_liked_songs(), &shown) {
            app.set_liked_songs(songs);
        }
        app.set_liked_total(i32::try_from(total).unwrap_or(i32::MAX));
    }

    /// Keep the "Liked songs" list in step with a heart that was toggled.
    pub(super) fn set_in_liked_list(&mut self, index: usize, liked: bool) {
        if self.content.library_load.running {
            self.content.library_load.edits.insert(index, liked);
        }
        self.content.liked.songs.retain(|&i| i != index);
        if liked {
            self.content.liked.songs.insert(0, index);
        }
        self.refresh_liked();
    }

    pub(super) fn clear_library(&mut self) {
        self.content.library_requested = false;
        self.drop_library_answers();
        self.content.growing = None;
        self.content.liked = Listing::default();
        self.content.library.clear();
        self.content.pages.retain(|id, _| !id.starts_with("TV:"));
        self.set_app(|app| {
            app.set_library_recaps(ModelRc::default());
            app.set_library_playlists(ModelRc::new(VecModel::default()));
            app.set_liked_songs(ModelRc::new(VecModel::default()));
            app.set_liked_total(0);
            app.set_liked_filter("".into());
            app.set_liked_sort(0);
            app.set_library_state(LoadState::Idle);
            app.set_liked_state(LoadState::Idle);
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
    fn a_home_on_screen_is_not_replaced_by_less_of_it() {
        let mut home = HomeLoad::default();
        assert!(home.wants(Extent::Saved) && home.wants(Extent::Part));
        home.shown = true;
        assert!(!home.wants(Extent::Saved) && home.wants(Extent::Part));
        home.whole = true;
        assert!(!home.wants(Extent::Part) && home.wants(Extent::Whole));
    }

    #[test]
    fn opening_home_again_reads_it_anew_only_when_it_is_old() {
        let mut home = HomeLoad::default();
        // Nothing has been asked for yet, or it failed.
        assert!(!home.is_outdated());
        home.shown = true;
        assert!(home.is_outdated());
        home.running = true;
        assert!(!home.is_outdated());
        home.running = false;
        home.read_at = Some(Instant::now());
        assert!(!home.is_outdated());
        home.read_at = Instant::now().checked_sub(HOME_TTL);
        assert!(home.is_outdated());
    }

    #[test]
    fn the_banner_waits_for_the_mixes_but_not_on_the_public_home() {
        let row = |kind, personal| Shelf {
            kind,
            personal,
            ..Shelf::default()
        };
        let mut shelves = vec![row(ShelfKind::Liked, true), row(ShelfKind::Server, true)];
        assert!(awaits_hero(&shelves, Extent::Part));
        // There may be none at all.
        assert!(!awaits_hero(&shelves, Extent::Whole));
        shelves.push(row(ShelfKind::Mixes, true));
        assert!(!awaits_hero(&shelves, Extent::Part));
        assert!(!awaits_hero(&[row(ShelfKind::Server, false)], Extent::Part));
    }

    #[test]
    fn a_heart_toggled_while_loading_is_not_undone_by_the_answer() {
        let edits = HashMap::from([(9, true), (2, false), (3, true)]);
        assert_eq!(with_edits(vec![1, 2, 3], &edits), [9, 1, 3]);
        assert_eq!(with_edits(vec![1, 2], &HashMap::new()), [1, 2]);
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
