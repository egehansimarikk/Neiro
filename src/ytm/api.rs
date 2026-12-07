//! What the application asks of YouTube Music.

use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::Duration,
};

use futures_util::future::join;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use super::{
    Error,
    auth::Session,
    clients::{ANDROID_MUSIC, TV, WEB_REMIX},
    cookies::{Cookies, Jar},
    innertube::{Auth, InnerTube, Locale},
    model::{
        Account, Card, Continuation, Feed, Item, Lyrics, Page, Radio, SearchFilter, Shelf, Song,
    },
    parse,
    solver::Solver,
    stream::{self, Cache, Streams},
    tv,
};
use crate::storage::{AppPaths, Cache as DiskCache, CacheKind, PrivateFile, TokenStore};

/// Extra Home sections to load after the first response.
const HOME_CONTINUATIONS: usize = 3;
/// Extra rows of the account's TV recommendations.
const TV_CONTINUATIONS: usize = 2;
/// TV's personalised pages: the general Home (only its music is taken) and the Music section.
const TV_HOME: &str = "FEwhat_to_watch";
const TV_MUSIC: &str = "FEtopics_music";
/// Continuation requests for one playlist or the liked songs (about 100 songs each).
const MAX_PAGES: usize = 20;
/// Set to a directory to save signed-in responses there when debugging the TV parser.
const DUMP_VAR: &str = "NEIRO_DUMP_TV";

/// How long cached answers are used without asking again. When asking fails, older ones still
/// serve.
const HOME_TTL: Duration = Duration::from_secs(60 * 60);
const PAGE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const LYRICS_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The signed-in user's collection.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Library {
    pub playlists: Vec<Card>,
    pub liked: Vec<Song>,
}

/// What is kept about the signed-in account between runs, until sign-out.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Remembered {
    account: Option<Account>,
    /// Whether it gets Premium streams; unknown until a stream has been asked for.
    premium: Option<bool>,
}

pub struct YtMusic {
    http: reqwest::Client,
    innertube: InnerTube,
    session: Arc<Session>,
    solver: Solver,
    streams: Cache,
    cookies: Jar,
    account_file: PrivateFile,
    remembered: Mutex<Remembered>,
    /// Anonymous feeds, pages and lyrics (never the account's), and complete audio streams.
    disk: Option<DiskCache>,
    /// Videos that failed to play: their cached copy is not to be trusted.
    distrusted: Mutex<HashSet<String>>,
}

fn body(key: &str, value: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(key.into(), value.into());
    map
}

fn search_params(filter: SearchFilter) -> Option<&'static str> {
    match filter {
        SearchFilter::All => None,
        SearchFilter::Songs => Some("EgWKAQIIAWoMEA4QChADEAQQCRAF"),
        SearchFilter::Albums => Some("EgWKAQIYAWoMEA4QChADEAQQCRAF"),
        SearchFilter::Artists => Some("EgWKAQIgAWoMEA4QChADEAQQCRAF"),
        SearchFilter::Playlists => Some("EgeKAQQoAEABagwQDhAKEAMQBBAJEAU%3D"),
    }
}

/// The keys under which a cached copy of a video's audio may be used, best first. Copies fetched
/// with the account are kept apart: an account that gets (or may get) Premium streams must not be
/// served an older 128 kbps one.
fn audio_keys(video_id: &str, account_only: bool) -> Vec<String> {
    let account = account_audio_key(video_id);
    if account_only {
        vec![account]
    } else {
        vec![account, video_id.to_owned()]
    }
}

fn account_audio_key(video_id: &str) -> String {
    format!("account:{video_id}")
}

/// Personal rows first, then the ones everybody gets. Fails only if there is nothing to show.
fn merge(personal: Vec<Shelf>, public: Result<Feed, Error>) -> Result<Feed, Error> {
    let mut feed = match public {
        Ok(feed) => feed,
        Err(err) if personal.is_empty() => return Err(err),
        Err(err) => {
            tracing::warn!(%err, "showing only the account's recommendations");
            Feed::default()
        }
    };
    let mut shelves = personal;
    shelves.append(&mut feed.shelves);
    feed.shelves = shelves;
    Ok(feed)
}

fn dump(name: &str, response: &Value) {
    let Some(dir) = std::env::var_os(DUMP_VAR).map(PathBuf::from) else {
        return;
    };
    let path = dir.join(format!("{name}.json"));
    if let Err(err) = std::fs::write(&path, response.to_string()) {
        tracing::warn!(%err, path = %path.display(), "could not dump the response");
    }
}

impl YtMusic {
    pub fn new(paths: &AppPaths, locale: Locale, disk: Option<DiskCache>) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        let token_store = TokenStore::new(paths.oauth_file());
        let session = Arc::new(Session::new(http.clone(), token_store));
        Ok(Self {
            innertube: InnerTube::new(http.clone(), Arc::clone(&session), locale),
            session,
            solver: Solver::new(http.clone(), paths.player_cache_dir()),
            http,
            streams: Cache::default(),
            cookies: Jar::new(PrivateFile::new(paths.cookies_file())),
            account_file: PrivateFile::new(paths.account_file()),
            remembered: Mutex::default(),
            disk,
            distrusted: Mutex::default(),
        })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn set_locale(&self, locale: Locale) {
        self.innertube.set_locale(locale);
    }

    async fn web(&self, endpoint: &str, body: Map<String, Value>) -> Result<Value, Error> {
        self.web_as(endpoint, body, None).await
    }

    /// A `WEB_REMIX` request, as the cookies' owner if there are any.
    async fn web_as(
        &self,
        endpoint: &str,
        body: Map<String, Value>,
        cookies: Option<&Cookies>,
    ) -> Result<Value, Error> {
        let auth = cookies.map_or(Auth::Anonymous, Auth::Cookies);
        self.innertube.call(&WEB_REMIX, endpoint, body, auth).await
    }

    /// Fetch the part of a list that `continuation` points to.
    async fn web_more(
        &self,
        endpoint: &str,
        continuation: &Continuation,
        cookies: Option<&Cookies>,
    ) -> Result<Value, Error> {
        match continuation {
            Continuation::Token(token) => {
                self.web_as(endpoint, body("continuation", token), cookies)
                    .await
            }
            Continuation::Legacy(token) => {
                let auth = cookies.map_or(Auth::Anonymous, Auth::Cookies);
                self.innertube
                    .call_with_query(
                        &WEB_REMIX,
                        endpoint,
                        Map::new(),
                        &[("ctoken", token), ("continuation", token), ("type", "next")],
                        auth,
                    )
                    .await
            }
        }
    }

    /// A response asked with cookies, unless YouTube no longer takes them for a sign-in.
    fn check_cookies(&self, response: Result<Value, Error>) -> Result<Value, Error> {
        let rejected = match &response {
            Ok(value) => parse::logged_in(value) == Some(false),
            Err(Error::Status { status, .. }) => matches!(status, 401 | 403),
            Err(_) => return response,
        };
        self.cookies.set_rejected(rejected);
        if rejected {
            Err(Error::CookiesRejected)
        } else {
            response
        }
    }

    // ── Metadata cache ──────────────────────────────────────────────────────

    /// The cached answer for `name` if younger than `ttl`, else `fetch`'s (cached when `keep`
    /// says it is worth it), else an old cached one.
    async fn cached<T>(
        &self,
        name: &str,
        ttl: Duration,
        keep: impl Fn(&T) -> bool,
        fetch: impl Future<Output = Result<T, Error>>,
    ) -> Result<T, Error>
    where
        T: Serialize + DeserializeOwned + Send + 'static,
    {
        let Some(disk) = self.disk.clone() else {
            return fetch.await;
        };
        // Server titles come in the UI's language.
        let Locale { hl, gl } = self.innertube.locale();
        let key = format!("{hl}-{gl}/{name}");
        let old = {
            let (disk, key) = (disk.clone(), key.clone());
            tokio::task::spawn_blocking(move || {
                let (bytes, age) = disk.read(CacheKind::Metadata, &key)?;
                Some((serde_json::from_slice::<T>(&bytes).ok()?, age))
            })
            .await
            .unwrap_or(None)
        };
        let old = match old {
            Some((value, age)) if age < ttl => return Ok(value),
            other => other.map(|(value, _)| value),
        };
        match fetch.await {
            Ok(value) => {
                if keep(&value)
                    && let Ok(bytes) = serde_json::to_vec(&value)
                {
                    tokio::task::spawn_blocking(move || {
                        if let Err(err) = disk.write(CacheKind::Metadata, &key, &bytes) {
                            tracing::debug!(%err, "could not cache the answer");
                        }
                    });
                }
                Ok(value)
            }
            Err(err) => match old {
                Some(value) => {
                    tracing::debug!(%err, name, "using an older cached answer");
                    Ok(value)
                }
                None => Err(err),
            },
        }
    }

    // ── Browsing ────────────────────────────────────────────────────────────

    /// Home. With cookies it is the user's own YouTube Music Home; with only the OAuth sign-in,
    /// the account's TV recommendations above the public one.
    pub async fn home(&self) -> Result<Feed, Error> {
        if let Some(feed) = self.cookie_feed("FEmusic_home", HOME_CONTINUATIONS).await {
            return Ok(feed);
        }
        let has_rows = |feed: &Feed| !feed.shelves.is_empty();
        let public = self.cached(
            "home",
            HOME_TTL,
            has_rows,
            self.fetch_feed("FEmusic_home", HOME_CONTINUATIONS, None),
        );
        let (public, personal) = join(public, self.tv_home()).await;
        merge(personal, public)
    }

    pub async fn explore(&self) -> Result<Feed, Error> {
        if let Some(feed) = self.cookie_feed("FEmusic_explore", 0).await {
            return Ok(feed);
        }
        let has_rows = |feed: &Feed| !feed.shelves.is_empty();
        let public = self.cached(
            "explore",
            PAGE_TTL,
            has_rows,
            self.fetch_feed("FEmusic_explore", 0, None),
        );
        let (public, personal) = join(public, self.tv_explore()).await;
        merge(personal, public)
    }

    /// The feed as the cookies' owner sees it. `None` without cookies or when that fails. Never
    /// cached on disk.
    async fn cookie_feed(&self, browse_id: &str, more: usize) -> Option<Feed> {
        let cookies = self.cookies.current()?;
        match self.fetch_feed(browse_id, more, Some(&cookies)).await {
            Ok(feed) if !feed.shelves.is_empty() => Some(feed),
            Ok(_) => {
                tracing::warn!(browse_id, "the personal feed is empty");
                None
            }
            Err(err) => {
                tracing::warn!(%err, browse_id, "could not load the personal feed");
                None
            }
        }
    }

    async fn fetch_feed(
        &self,
        browse_id: &str,
        continuations: usize,
        cookies: Option<&Cookies>,
    ) -> Result<Feed, Error> {
        let mut response = self
            .web_as("browse", body("browseId", browse_id), cookies)
            .await;
        if cookies.is_some() {
            response = self.check_cookies(response);
        }
        let mut feed = parse::feed(&response?);
        for _ in 0..continuations {
            let Some(next) = feed.continuation.take() else {
                break;
            };
            // The first sections are worth showing even if a later part fails.
            match self.web_more("browse", &next, cookies).await {
                Ok(response) => {
                    let more = parse::feed(&response);
                    feed.shelves.extend(more.shelves);
                    feed.continuation = more.continuation;
                }
                Err(err) => tracing::debug!(%err, "could not load more of the feed"),
            }
        }
        if cookies.is_some() {
            for shelf in &mut feed.shelves {
                shelf.personal = true;
            }
        }
        Ok(feed)
    }

    /// The rows of one of TV's personalised pages.
    async fn tv_shelves(&self, browse_id: &str, music_only: bool) -> Result<Vec<Shelf>, Error> {
        let mut request = body("browseId", browse_id);
        let mut shelves = Vec::new();
        for page in 0..=TV_CONTINUATIONS {
            let response = self
                .innertube
                .call(&TV, "browse", request, Auth::Account)
                .await;
            let response = match response {
                Ok(response) => response,
                Err(err) if page == 0 => return Err(err),
                Err(err) => {
                    tracing::debug!(%err, "could not load more recommendations");
                    break;
                }
            };
            dump(&format!("tv-{browse_id}-feed-{page}"), &response);
            let (more, next) = tv::shelves(&response, music_only);
            shelves.extend(more);
            let Some(Continuation::Token(token) | Continuation::Legacy(token)) = next else {
                break;
            };
            request = body("continuation", &token);
        }
        Ok(shelves)
    }

    async fn tv_shelves_or_nothing(&self, browse_id: &str, music_only: bool) -> Vec<Shelf> {
        if !self.session.is_signed_in() {
            return Vec::new();
        }
        self.tv_shelves(browse_id, music_only)
            .await
            .unwrap_or_else(|err| {
                tracing::warn!(%err, browse_id, "no recommendations from the account");
                Vec::new()
            })
    }

    /// Music from the account's TV Home, else the TV Music section.
    async fn tv_home(&self) -> Vec<Shelf> {
        let shelves = self.tv_shelves_or_nothing(TV_HOME, true).await;
        if shelves.is_empty() {
            self.tv_shelves_or_nothing(TV_MUSIC, false).await
        } else {
            shelves
        }
    }

    async fn tv_explore(&self) -> Vec<Shelf> {
        self.tv_shelves_or_nothing(TV_MUSIC, false).await
    }

    pub async fn search(&self, query: &str, filter: SearchFilter) -> Result<Vec<Item>, Error> {
        let mut request = body("query", query);
        if let Some(params) = search_params(filter) {
            request.insert("params".into(), params.into());
        }
        Ok(parse::search(&self.web("search", request).await?))
    }

    /// An album, artist or playlist page; `TV:` ids are read with the account. With cookies,
    /// playlists are read as their owner (private ones, personal mixes) and not cached.
    pub async fn page(&self, id: &str) -> Result<Page, Error> {
        if let Some(browse_id) = id.strip_prefix("TV:") {
            let songs = self.account_songs(browse_id).await?;
            return Ok(Page {
                songs,
                ..Page::default()
            });
        }
        if id.starts_with("VL")
            && let Some(cookies) = self.cookies.current()
        {
            match self.fetch_page(id, Some(&cookies)).await {
                Ok(page) => return Ok(page),
                Err(err) => tracing::warn!(%err, id, "could not load the page with the cookies"),
            }
        }
        let name = format!("page/{id}");
        self.cached(&name, PAGE_TTL, |_| true, self.fetch_page(id, None))
            .await
    }

    async fn fetch_page(&self, id: &str, cookies: Option<&Cookies>) -> Result<Page, Error> {
        let response = self.web_as("browse", body("browseId", id), cookies).await?;
        let mut page = parse::page(&response, id);
        if page.title.is_empty() && page.songs.is_empty() && page.shelves.is_empty() {
            return Err(Error::Parse("the page is empty"));
        }
        for _ in 0..MAX_PAGES {
            let Some(next) = page.continuation.take() else {
                break;
            };
            match self.web_more("browse", &next, cookies).await {
                Ok(response) => {
                    let (songs, next) = parse::more_songs(&response);
                    if songs.is_empty() {
                        break;
                    }
                    page.songs.extend(songs);
                    page.continuation = next;
                }
                Err(err) => tracing::debug!(%err, "could not load the whole playlist"),
            }
        }
        Ok(page)
    }

    // ── Queue and lyrics ────────────────────────────────────────────────────

    async fn next(
        &self,
        video_id: Option<&str>,
        playlist_id: Option<&str>,
        cookies: Option<&Cookies>,
    ) -> Result<Value, Error> {
        let mut request = Map::new();
        request.insert("isAudioOnly".into(), true.into());
        request.insert("enablePersistentPlaylistPanel".into(), true.into());
        if let Some(video_id) = video_id {
            request.insert("videoId".into(), video_id.into());
        }
        if let Some(playlist_id) = playlist_id {
            request.insert("playlistId".into(), playlist_id.into());
        }
        self.web_as("next", request, cookies).await
    }

    /// The radio that follows a song (the song itself comes first).
    pub async fn song_radio(&self, video_id: &str) -> Result<Radio, Error> {
        let mix = format!("RDAMVM{video_id}");
        let response = self.next(Some(video_id), Some(&mix), None).await?;
        Ok(parse::radio(&response))
    }

    /// A mix or playlist as a watch queue.
    pub async fn playlist_radio(&self, playlist_id: &str) -> Result<Radio, Error> {
        let cookies = self.cookies.current();
        let response = self
            .next(None, Some(playlist_id), cookies.as_deref())
            .await?;
        let radio = parse::radio(&response);
        // "My Mix" of a video is only listed for its owner; the video's own radio is close.
        match playlist_id.strip_prefix("RDMM") {
            Some(video_id) if radio.songs.is_empty() && video_id.len() == 11 => {
                self.song_radio(video_id).await
            }
            _ => Ok(radio),
        }
    }

    pub async fn more_radio(&self, continuation: &Continuation) -> Result<Radio, Error> {
        let cookies = self.cookies.current();
        let response = self
            .web_more("next", continuation, cookies.as_deref())
            .await?;
        Ok(parse::radio(&response))
    }

    /// Synced lyrics if there are any, else plain ones, else `None`.
    pub async fn lyrics(&self, video_id: &str) -> Result<Option<Lyrics>, Error> {
        let name = format!("lyrics/{video_id}");
        // "No lyrics" is asked again next time: they may be added.
        let found = |lyrics: &Option<Lyrics>| lyrics.is_some();
        self.cached(&name, LYRICS_TTL, found, self.fetch_lyrics(video_id))
            .await
    }

    async fn fetch_lyrics(&self, video_id: &str) -> Result<Option<Lyrics>, Error> {
        let watch = self.next(Some(video_id), None, None).await?;
        let Some(browse_id) = parse::lyrics_tab(&watch) else {
            return Ok(None);
        };
        let timed = self
            .innertube
            .call(
                &ANDROID_MUSIC,
                "browse",
                body("browseId", &browse_id),
                Auth::Anonymous,
            )
            .await;
        match timed {
            Ok(response) => {
                if let Some(lyrics) = parse::timed_lyrics(&response) {
                    return Ok(Some(lyrics));
                }
            }
            Err(err) => tracing::debug!(%err, "no synced lyrics"),
        }
        let plain = self.web("browse", body("browseId", &browse_id)).await?;
        Ok(parse::plain_lyrics(&plain))
    }

    // ── Account (TV client) ─────────────────────────────────────────────────

    async fn tv_browse(&self, request: Map<String, Value>, name: &str) -> Result<tv::Tiles, Error> {
        let response = self
            .innertube
            .call(&TV, "browse", request, Auth::Account)
            .await?;
        dump(name, &response);
        Ok(tv::tiles(&response))
    }

    /// Every song of a playlist read with the account.
    async fn account_songs(&self, browse_id: &str) -> Result<Vec<Song>, Error> {
        let name = format!("tv-{browse_id}");
        let mut tiles = self.tv_browse(body("browseId", browse_id), &name).await?;
        let mut songs = std::mem::take(&mut tiles.songs);
        for page in 1..MAX_PAGES {
            let Some(Continuation::Token(token) | Continuation::Legacy(token)) =
                tiles.continuation.take()
            else {
                break;
            };
            let name = format!("{name}-{page}");
            match self.tv_browse(body("continuation", &token), &name).await {
                Ok(more) if !more.songs.is_empty() => {
                    songs.extend(more.songs.iter().cloned());
                    tiles = more;
                }
                Ok(_) => break,
                Err(err) => {
                    tracing::debug!(%err, "could not load the whole playlist");
                    break;
                }
            }
        }
        Ok(songs)
    }

    async fn account_playlists(&self) -> Result<Vec<Card>, Error> {
        let mut last_error = None;
        // The dedicated playlists feed first, the general library page if that is empty.
        for browse_id in ["FEplaylist_aggregation", "FElibrary"] {
            let name = format!("tv-{browse_id}");
            match self.tv_browse(body("browseId", browse_id), &name).await {
                Ok(tiles) if !tiles.playlists.is_empty() => {
                    let mut playlists = tiles.playlists;
                    // "Liked music" and "Liked videos" have their own tab.
                    playlists.retain(|c| !matches!(c.id.as_str(), "TV:VLLM" | "TV:VLLL"));
                    playlists.dedup_by(|a, b| a.id == b.id);
                    return Ok(playlists);
                }
                Ok(_) => tracing::warn!(browse_id, "no playlists found in the response"),
                Err(err) => last_error = Some(err),
            }
        }
        last_error.map_or_else(|| Ok(Vec::new()), Err)
    }

    pub async fn library(&self) -> Result<Library, Error> {
        let (playlists, liked) = (
            self.account_playlists().await,
            self.account_songs("VLLM").await,
        );
        match (playlists, liked) {
            (Err(err), Err(_)) => Err(err),
            (playlists, liked) => Ok(Library {
                playlists: playlists.unwrap_or_else(|err| {
                    tracing::warn!(%err, "could not load playlists");
                    Vec::new()
                }),
                liked: liked.unwrap_or_else(|err| {
                    tracing::warn!(%err, "could not load liked songs");
                    Vec::new()
                }),
            }),
        }
    }

    pub async fn set_liked(&self, video_id: &str, liked: bool) -> Result<(), Error> {
        let mut request = Map::new();
        request.insert("target".into(), serde_json::json!({ "videoId": video_id }));
        let endpoint = if liked {
            "like/like"
        } else {
            "like/removelike"
        };
        self.innertube
            .call(&TV, endpoint, request, Auth::Account)
            .await?;
        Ok(())
    }

    // ── Sign-in state ───────────────────────────────────────────────────────

    fn remembered(&self) -> MutexGuard<'_, Remembered> {
        self.remembered
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Change what is remembered about the account and write it out, unless nobody is signed in
    /// any more. Blocking.
    fn remember(&self, change: impl FnOnce(&mut Remembered)) {
        let mut remembered = self.remembered();
        if !self.session.is_signed_in() && self.cookies.current().is_none() {
            return;
        }
        let before = remembered.clone();
        change(&mut remembered);
        if *remembered != before
            && let Err(err) = self.account_file.save(&*remembered)
        {
            tracing::debug!(%err, "could not remember the account");
        }
    }

    /// Blocking.
    fn forget_account(&self) {
        let mut remembered = self.remembered();
        *remembered = Remembered::default();
        if let Err(err) = self.account_file.delete() {
            tracing::warn!(%err, "could not delete the remembered account");
        }
    }

    /// Read the saved sign-in and cookies. Returns whether the OAuth sign-in is there.
    pub async fn restore(self: &Arc<Self>) -> bool {
        let signed_in = self.session.restore().await.unwrap_or_else(|err| {
            tracing::warn!(%err, "could not read the saved sign-in");
            false
        });
        let this = Arc::clone(self);
        let read = tokio::task::spawn_blocking(move || {
            if let Err(err) = this.cookies.restore() {
                tracing::warn!(%err, "could not read the saved cookies");
            }
            if !signed_in && this.cookies.current().is_none() {
                this.forget_account();
            } else {
                let saved = this.account_file.load().ok().flatten();
                *this.remembered() = saved.unwrap_or_default();
            }
        });
        if let Err(err) = read.await {
            tracing::warn!(%err, "could not read the saved account");
        }
        signed_in
    }

    /// The OAuth sign-in just succeeded.
    pub fn signed_in(&self) {
        self.streams.clear();
    }

    /// Delete everything that identifies the user: cookies, token, name.
    pub async fn sign_out(self: &Arc<Self>) -> Result<(), Error> {
        // The cookies first: revoking the token waits on the network.
        self.remove_cookies().await;
        let result = self.session.sign_out().await;
        self.streams.clear();
        let this = Arc::clone(self);
        if let Err(err) = tokio::task::spawn_blocking(move || this.forget_account()).await {
            tracing::warn!(%err, "could not forget the account");
        }
        result
    }

    pub fn has_cookies(&self) -> bool {
        self.cookies.current().is_some()
    }

    pub fn cookies_rejected(&self) -> bool {
        self.cookies.rejected()
    }

    /// Read a `cookies.txt` export or a copied `Cookie` header, ask YouTube whose it is, and
    /// keep it if it is somebody's.
    pub async fn import_cookies(self: &Arc<Self>, text: &str) -> Result<(), Error> {
        let cookies = Cookies::parse(text)?;
        let response = self
            .innertube
            .call(
                &WEB_REMIX,
                "account/account_menu",
                Map::new(),
                Auth::Cookies(&cookies),
            )
            .await;
        let account = match response {
            Ok(response) => parse::account(&response).ok_or(Error::CookiesRejected)?,
            Err(Error::Status {
                status: 401 | 403, ..
            }) => return Err(Error::CookiesRejected),
            Err(err) => return Err(err),
        };
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            this.cookies.save(cookies)?;
            // The OAuth account's name stays if there is one.
            if !this.session.is_signed_in() {
                this.remember(|r| r.account = Some(account));
            }
            Ok::<_, Error>(())
        })
        .await
        .map_err(|e| Error::OAuth(e.to_string()))??;
        Ok(())
    }

    pub async fn remove_cookies(self: &Arc<Self>) {
        let this = Arc::clone(self);
        let removed = tokio::task::spawn_blocking(move || {
            if let Err(err) = this.cookies.clear() {
                tracing::warn!(%err, "could not delete the cookies");
            }
            // The name may have been theirs; it is asked again if still signed in.
            if this.session.is_signed_in() {
                this.remember(|r| r.account = None);
            } else {
                this.forget_account();
            }
        });
        if let Err(err) = removed.await {
            tracing::warn!(%err, "could not remove the cookies");
        }
    }

    /// The name and picture from the last time, without asking.
    pub fn cached_account(&self) -> Option<Account> {
        self.remembered().account.clone()
    }

    async fn tv_account(&self) -> Result<Account, Error> {
        let mut failure = Error::Parse("no account in the response");
        // Not every TV version answers the menu; the account list names the selected one too.
        for endpoint in ["account/account_menu", "account/accounts_list"] {
            match self
                .innertube
                .call(&TV, endpoint, Map::new(), Auth::Account)
                .await
            {
                Ok(response) => {
                    dump(&endpoint.replace('/', "-"), &response);
                    if let Some(account) = parse::account(&response) {
                        return Ok(account);
                    }
                }
                Err(err) => failure = err,
            }
        }
        Err(failure)
    }

    /// Ask who is signed in, and remember the answer.
    pub async fn account(self: &Arc<Self>) -> Result<Account, Error> {
        let account = if self.session.is_signed_in() {
            self.tv_account().await?
        } else {
            let cookies = self.cookies.current().ok_or(Error::SignedOut)?;
            let response = self
                .web_as("account/account_menu", Map::new(), Some(&cookies))
                .await;
            let response = self.check_cookies(response)?;
            parse::account(&response).ok_or(Error::Parse("no account in the response"))?
        };
        let (this, kept) = (Arc::clone(self), account.clone());
        tokio::task::spawn_blocking(move || this.remember(|r| r.account = Some(kept)))
            .await
            .map_err(|e| Error::OAuth(e.to_string()))?;
        Ok(account)
    }

    // ── Streams ─────────────────────────────────────────────────────────────

    pub async fn stream_url(self: &Arc<Self>, video_id: &str) -> Result<String, Error> {
        let url = Streams {
            http: &self.http,
            innertube: &self.innertube,
            solver: &self.solver,
            cache: &self.streams,
            signed_in: self.session.is_signed_in(),
        }
        .resolve(video_id)
        .await?;
        // One track without a 256 kbps version does not make the account a free one again.
        let known = self.remembered().premium;
        let premium = known == Some(true) || stream::is_premium(&url);
        if self.session.is_signed_in() && known != Some(premium) {
            let this = Arc::clone(self);
            tokio::task::spawn_blocking(move || this.remember(|r| r.premium = Some(premium)));
        }
        Ok(url)
    }

    /// Playing failed: the URL expired (or the network changed), or the cached copy is damaged.
    pub fn forget_stream(&self, video_id: &str) {
        self.streams.forget(video_id);
        self.distrusted().insert(video_id.to_owned());
    }

    fn distrusted(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.distrusted
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    // The three below touch the disk: call them off the UI thread.

    pub fn cached_audio(&self, video_id: &str) -> Option<PathBuf> {
        if self.distrusted().remove(video_id) {
            self.discard_audio(video_id);
            return None;
        }
        let disk = self.disk.as_ref()?;
        let account_only = self.session.is_signed_in() && self.remembered().premium != Some(false);
        audio_keys(video_id, account_only)
            .iter()
            .find_map(|key| disk.path(CacheKind::Audio, key))
    }

    pub fn store_audio(&self, video_id: &str, bytes: &[u8]) {
        let key = if self.streams.is_account(video_id) {
            account_audio_key(video_id)
        } else {
            video_id.to_owned()
        };
        if let Some(disk) = &self.disk
            && let Err(err) = disk.write(CacheKind::Audio, &key, bytes)
        {
            tracing::debug!(%err, "could not cache the stream");
        }
    }

    pub fn discard_audio(&self, video_id: &str) {
        if let Some(disk) = &self.disk {
            for key in audio_keys(video_id, false) {
                disk.remove(CacheKind::Audio, &key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_possibly_premium_account_is_not_served_an_older_copy() {
        assert_eq!(audio_keys("v", true), ["account:v"]);
        assert_eq!(audio_keys("v", false), ["account:v", "v"]);
    }

    #[test]
    fn personal_rows_come_first_and_survive_a_failed_public_feed() {
        let shelf = |title: &str| Shelf {
            title: title.into(),
            ..Shelf::default()
        };
        let public = Feed {
            shelves: vec![shelf("Charts")],
            continuation: None,
        };
        let titles =
            |feed: Feed| -> Vec<String> { feed.shelves.into_iter().map(|s| s.title).collect() };
        let both = merge(vec![shelf("Mine")], Ok(public)).unwrap();
        assert_eq!(titles(both), ["Mine", "Charts"]);
        let offline = merge(vec![shelf("Mine")], Err(Error::Parse("down"))).unwrap();
        assert_eq!(titles(offline), ["Mine"]);
        assert!(merge(Vec::new(), Err(Error::Parse("down"))).is_err());
    }

    /// Live check against YouTube, for the maintainer to run:
    /// `NEIRO_LIVE=<video id> cargo test resolves_and_reads_a_live_stream -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "talks to YouTube"]
    async fn resolves_and_reads_a_live_stream() {
        let video_id = std::env::var("NEIRO_LIVE").expect("set NEIRO_LIVE to a video id");
        let dir = std::env::temp_dir().join(format!("neiro-live-test-{}", std::process::id()));
        let paths = AppPaths {
            config_dir: dir.clone(),
            cache_dir: dir.clone(),
        };
        let yt = Arc::new(YtMusic::new(&paths, Locale::default(), None).unwrap());
        let url = yt.stream_url(&video_id).await.unwrap();
        let size: u64 = reqwest::Url::parse(&url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "clen")
            .map_or(2_000_000, |(_, v)| v.parse().unwrap());
        // The start and the middle: a throttled or PO-token-gated URL fails the second.
        for start in [0, size / 2] {
            let response = reqwest::Client::new()
                .get(&url)
                .header("Range", format!("bytes={start}-{}", start + 65_535))
                .send()
                .await
                .unwrap();
            println!("bytes {start}..: HTTP {}", response.status());
            assert!(response.status().is_success());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
