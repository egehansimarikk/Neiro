//! What the application asks of YouTube Music.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use futures_util::{
    future::{join, join_all, join4},
    stream::{FuturesOrdered, StreamExt},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value};

use super::{
    Error,
    auth::{BrowserCookie, BrowserLink, BrowserSession, Session},
    clients::{ANDROID_MUSIC, TV, WEB_REMIX},
    download,
    innertube::{Auth, InnerTube, Locale, PlaylistWrite},
    json::str_at,
    lists::{self, Extent, Kept, MAX_PAGES, Recent},
    lyrics,
    model::{
        Account, Card, CardKind, Continuation, Feed, Item, Lyrics, Page, Privacy, Radio,
        SearchFilter, Shelf, Song, editable_playlist,
    },
    parse,
    personal::{self, HomeReading, HomeRows, Source, Station},
    solver::Solver,
    stream::{self, Cache, Streams},
    tv,
};
use crate::storage::{
    AppPaths, BlockReader, Cache as DiskCache, CacheKey, CacheKind, PrivateFile, Store, TokenStore,
    TrackMeta,
};

/// Extra Home sections to load after the first response.
const HOME_CONTINUATIONS: usize = 3;
/// Extra rows of the account's TV recommendations.
const TV_CONTINUATIONS: usize = 2;
/// TV's personalised pages: the general Home (only its music is taken) and the Music section.
/// YouTube Music's own `FEmusic_home` is answered with HTTP 400 here.
const TV_HOME: &str = "FEwhat_to_watch";
const TV_MUSIC: &str = "FEtopics_music";
/// Liked songs the signed-in Explore asks for related music about.
const EXPLORE_SEEDS: usize = 2;
/// How many of the newest likes are asked about for Home's related row, should one fail.
const RELATED_TRIES: usize = 2;
/// The liked songs.
const LIKED: &str = "VLLM";
/// Set to a directory to save signed-in responses there when debugging the TV parser.
const DUMP_VAR: &str = "NEIRO_DUMP_TV";

/// How long cached answers are used without asking again. When asking fails, older ones still
/// serve.
pub const HOME_TTL: Duration = Duration::from_secs(60 * 60);
const PAGE_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const LYRICS_TTL: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The signed-in user's collection, as it comes in.
#[derive(Debug, Clone, PartialEq)]
pub enum LibraryPart {
    Playlists {
        cards: Vec<Card>,
        /// The tile ids of the playlists that are the account's own, and so can be changed; the
        /// others were saved from someone else. Only with [`Extent::Whole`], and `None` when
        /// YouTube did not say.
        own: Option<HashSet<String>>,
        extent: Extent,
    },
    Liked {
        songs: Vec<Song>,
        extent: Extent,
    },
}

/// How reading the library ended. Parts may have been shown before a failure.
#[derive(Debug)]
pub struct LibraryEnd {
    pub playlists: Result<(), Error>,
    pub liked: Result<(), Error>,
}

/// Where the copies of the account's lists are kept.
const SAVED_PLAYLISTS: &str = "playlists";
const SAVED_LIST: &str = "list/";
const SAVED_HOME: &str = "home";

/// The signed-in Home as it was the last time.
#[derive(Debug, Serialize, Deserialize)]
struct SavedHome {
    /// The language (and country) its titles came in.
    locale: String,
    rows: HomeRows,
}

/// A part of one of TV's personalised pages.
struct TvRows {
    shelves: Vec<Shelf>,
    next: Option<Continuation>,
    /// What the answer was made of, if there were no rows in it: the API's own names only,
    /// nothing of the account's.
    outline: Option<String>,
}

fn saved_list_key(browse_id: &str) -> String {
    format!("{SAVED_LIST}{browse_id}")
}

/// Preserve server order across overlapping sources. A review card has the
/// personalised artwork and byline missing from some library tiles.
#[derive(Default)]
struct LibraryCards {
    cards: Vec<Card>,
    positions: HashMap<String, usize>,
}

impl LibraryCards {
    fn merge(&mut self, cards: &[Card], review: bool) -> bool {
        let mut changed = false;
        for card in cards {
            if matches!(card.id.as_str(), "TV:VLLM" | "TV:VLLL") {
                continue;
            }
            if let Some(&index) = self.positions.get(&card.id) {
                let old = &mut self.cards[index];
                if review || (old.kind != CardKind::Recap && card.kind == CardKind::Recap) {
                    old.kind = CardKind::Recap;
                    if !card.subtitle.is_empty() {
                        old.subtitle.clone_from(&card.subtitle);
                    }
                    if card.thumbnail.is_some() {
                        old.thumbnail.clone_from(&card.thumbnail);
                    }
                    changed = true;
                }
            } else {
                let mut card = card.clone();
                if review {
                    card.kind = CardKind::Recap;
                }
                self.positions.insert(card.id.clone(), self.cards.len());
                self.cards.push(card);
                changed = true;
            }
        }
        changed
    }
}

/// What is kept about the signed-in account between runs, until sign-out.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
struct Remembered {
    account: Option<Account>,
    /// Whether it gets Premium streams; unknown until a stream has been asked for. (Not the
    /// `premium` of earlier builds, which was `false` whenever the TV request failed.)
    gets_premium: Option<bool>,
}

pub struct YtMusic {
    http: reqwest::Client,
    innertube: InnerTube,
    session: Arc<Session>,
    /// Cookies for changing playlists, if the user connected a browser.
    browser: BrowserSession,
    solver: Solver,
    streams: Cache,
    account_file: PrivateFile,
    remembered: Mutex<Remembered>,
    /// The account's lists: what was just read, and the last complete copies.
    recent: Recent<tv::Tiles>,
    kept: Arc<Kept>,
    /// What Home and Explore both ask about: the radios of liked songs, and TV's rows.
    stations: Recent<Station>,
    tv_rows: Recent<TvRows>,
    /// Anonymous feeds, pages and lyrics (never the account's), and complete audio streams.
    disk: Option<DiskCache>,
    /// What cached audio is sealed with; without it no audio is cached.
    audio_key: Option<CacheKey>,
    /// Videos that failed to play: their cached copy is not to be trusted.
    distrusted: Mutex<HashSet<String>>,
    /// Videos whose cached copy was handed out to be played.
    from_disk: Mutex<HashSet<String>>,
}

fn body(key: &str, value: &str) -> Map<String, Value> {
    let mut map = Map::new();
    map.insert(key.into(), value.into());
    map
}

/// The body of a `browse/edit_playlist` request that puts a video in, or takes it out.
fn playlist_edit(playlist_id: &str, video_id: &str, add: bool) -> Map<String, Value> {
    let action = if add {
        // A song that is there already is not added twice.
        serde_json::json!({
            "action": "ACTION_ADD_VIDEO",
            "addedVideoId": video_id,
            "dedupeOption": "DEDUPE_OPTION_SKIP",
        })
    } else {
        serde_json::json!({
            "action": "ACTION_REMOVE_VIDEO_BY_VIDEO_ID",
            "removedVideoId": video_id,
        })
    };
    let mut request = body("playlistId", playlist_id);
    request.insert("actions".into(), Value::Array(vec![action]));
    request
}

/// The body of a `playlist/create` request.
fn playlist_creation(title: &str, description: &str, privacy: Privacy) -> Map<String, Value> {
    let privacy = match privacy {
        Privacy::Private => "PRIVATE",
        Privacy::Unlisted => "UNLISTED",
        Privacy::Public => "PUBLIC",
    };
    let mut request = body("title", title);
    if !description.is_empty() {
        request.insert("description".into(), description.into());
    }
    request.insert("privacyStatus".into(), privacy.into());
    request
}

/// The new playlist's id (`PL…`) in the answer to `playlist/create`.
fn created_playlist(response: &Value) -> Option<String> {
    str_at(response, "/playlistId")
        .map(|id| id.strip_prefix("VL").unwrap_or(id))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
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

/// Signed in, only the account's own feed is ever shown, even when it is empty or could not be
/// loaded. The public one is for signed-out use, including a sign-in found to be revoked on the
/// way.
async fn own_or_public(
    signed_in: impl Fn() -> bool,
    own: impl Future<Output = Result<Feed, Error>>,
    public: impl Future<Output = Result<Feed, Error>>,
) -> Result<Feed, Error> {
    if signed_in() {
        let feed = own.await;
        if signed_in() {
            return feed;
        }
    }
    public.await
}

/// What a signed-in feed could not get. The rows that did arrive are shown; with none at all,
/// the first failure is the answer.
#[derive(Default)]
struct Misses(Option<Error>);

impl Misses {
    fn add(&mut self, what: &str, err: Error) {
        tracing::warn!(%err, what, "part of the account's feed is missing");
        self.0.get_or_insert(err);
    }

    fn take<T: Default>(&mut self, what: &str, result: Result<T, Error>) -> T {
        result.unwrap_or_else(|err| {
            self.add(what, err);
            T::default()
        })
    }

    fn finish(self, shelves: Vec<Shelf>) -> Result<Feed, Error> {
        match self.0 {
            Some(err) if shelves.is_empty() => Err(err),
            _ => Ok(Feed {
                shelves,
                continuation: None,
            }),
        }
    }
}

fn has_rows(feed: &Feed) -> bool {
    !feed.shelves.is_empty()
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
    pub fn new(
        paths: &AppPaths,
        locale: Locale,
        disk: Option<DiskCache>,
        store: Option<Arc<Store>>,
    ) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        let token_store = TokenStore::new(paths.oauth_file());
        let session = Arc::new(Session::new(http.clone(), token_store));
        let audio_key = disk.as_ref().and_then(|_| {
            CacheKey::load_or_create(&paths.cache_key_file())
                .inspect_err(|err| tracing::warn!(?err, "audio will not be cached"))
                .ok()
        });
        Ok(Self {
            innertube: InnerTube::new(http.clone(), Arc::clone(&session), locale),
            session,
            browser: BrowserSession::new(paths.browser_file()),
            solver: Solver::new(http.clone(), paths.player_cache_dir()),
            http,
            streams: Cache::default(),
            account_file: PrivateFile::new(paths.account_file()),
            remembered: Mutex::default(),
            recent: Recent::default(),
            kept: Arc::new(Kept::new(store)),
            stations: Recent::default(),
            tv_rows: Recent::default(),
            disk,
            audio_key,
            distrusted: Mutex::default(),
            from_disk: Mutex::default(),
        })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn set_locale(&self, locale: Locale) {
        self.innertube.set_locale(locale);
        // Titles and subtitles come in the language they were asked for in.
        self.forget_recent();
    }

    /// A `WEB_REMIX` request. Always anonymous: Google refuses the OAuth token there.
    async fn web(&self, endpoint: &str, body: Map<String, Value>) -> Result<Value, Error> {
        self.innertube
            .call(&WEB_REMIX, endpoint, body, Auth::Anonymous)
            .await
    }

    /// Fetch the part of a list that `continuation` points to.
    async fn web_more(&self, endpoint: &str, continuation: &Continuation) -> Result<Value, Error> {
        match continuation {
            Continuation::Token(token) => self.web(endpoint, body("continuation", token)).await,
            Continuation::Legacy(token) => {
                self.innertube
                    .call_with_query(
                        &WEB_REMIX,
                        endpoint,
                        Map::new(),
                        &[("ctoken", token), ("continuation", token), ("type", "next")],
                        Auth::Anonymous,
                    )
                    .await
            }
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
        self.cached_until(name, ttl, keep, |_| (), fetch).await
    }

    /// The same; `meanwhile` gets a cached answer that is too old, before `fetch` starts.
    async fn cached_until<T>(
        &self,
        name: &str,
        ttl: Duration,
        keep: impl Fn(&T) -> bool,
        meanwhile: impl FnOnce(&T),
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
        if let Some(old) = &old {
            meanwhile(old);
        }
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

    /// Home: the account's own when signed in, else the public one. `show` gets the saved copy
    /// first, then the parts of the new one that change something; the answer is all of it.
    pub async fn home(&self, show: impl Fn(Feed, Extent)) -> Result<Feed, Error> {
        let signed_in = || self.session.is_signed_in();
        own_or_public(
            signed_in,
            self.personal_home(&show),
            self.public_home(&show),
        )
        .await
    }

    async fn public_home(&self, show: impl Fn(Feed, Extent)) -> Result<Feed, Error> {
        // The start of the new one would take rows of the old one away until the rest is there.
        let old_shown = AtomicBool::new(false);
        let meanwhile = |old: &Feed| {
            old_shown.store(true, Ordering::Relaxed);
            show(old.clone(), Extent::Saved);
        };
        let fetch = self.fetch_feed("FEmusic_home", HOME_CONTINUATIONS, |feed| {
            if !old_shown.load(Ordering::Relaxed) {
                show(feed.clone(), Extent::Part);
            }
        });
        self.cached_until("home", HOME_TTL, has_rows, meanwhile, fetch)
            .await
    }

    pub async fn explore(&self) -> Result<Feed, Error> {
        let fetch = self.fetch_feed("FEmusic_explore", 0, |_| ());
        let public = self.cached("explore", PAGE_TTL, has_rows, fetch);
        let signed_in = || self.session.is_signed_in();
        own_or_public(signed_in, self.personal_explore(), public).await
    }

    /// `show` gets what there is whenever there is more to wait for.
    async fn fetch_feed(
        &self,
        browse_id: &str,
        continuations: usize,
        show: impl Fn(&Feed),
    ) -> Result<Feed, Error> {
        let response = self.web("browse", body("browseId", browse_id)).await?;
        let mut feed = parse::feed(&response);
        for _ in 0..continuations {
            let Some(next) = feed.continuation.take() else {
                break;
            };
            show(&feed);
            // The first sections are worth showing even if a later part fails.
            match self.web_more("browse", &next).await {
                Ok(response) => {
                    let more = parse::feed(&response);
                    feed.shelves.extend(more.shelves);
                    feed.continuation = more.continuation;
                }
                Err(err) => tracing::debug!(%err, "could not load more of the feed"),
            }
        }
        Ok(feed)
    }

    /// The rows of one of TV's personalised pages, and whether those are all. `show` gets those
    /// read so far whenever there is more to wait for.
    async fn tv_shelves(
        &self,
        browse_id: &str,
        music_only: bool,
        show: impl Fn(&[Shelf]),
    ) -> Result<(Vec<Shelf>, bool), Error> {
        let mut asked = ("browseId", browse_id.to_owned());
        let mut shelves = Vec::new();
        let mut first_outline = None;
        for page in 0..=TV_CONTINUATIONS {
            let ask = async {
                let (key, value) = &asked;
                let response = self
                    .innertube
                    .call(&TV, "browse", body(key, value), Auth::Account)
                    .await?;
                dump(&format!("tv-{browse_id}-feed-{page}"), &response);
                let (shelves, next) = tv::shelves(&response, music_only);
                let outline = shelves.is_empty().then(|| tv::outline(&response));
                Ok(TvRows {
                    shelves,
                    next,
                    outline,
                })
            };
            let rows = match self.tv_rows.get_or_ask(&asked.1, ask).await {
                Ok(rows) => rows,
                Err(err) if page == 0 => return Err(err),
                Err(err) => {
                    tracing::debug!(%err, "could not load more recommendations");
                    return Ok((shelves, false));
                }
            };
            if page == 0 {
                first_outline.clone_from(&rows.outline);
            }
            shelves.extend_from_slice(&rows.shelves);
            let Some(Continuation::Token(token) | Continuation::Legacy(token)) = &rows.next else {
                break;
            };
            if page < TV_CONTINUATIONS && !shelves.is_empty() {
                show(&shelves);
            }
            asked = ("continuation", token.clone());
        }
        if shelves.is_empty()
            && let Some(outline) = first_outline
        {
            tracing::warn!(browse_id, music_only, %outline, "no rows in the TV page");
        }
        Ok((shelves, true))
    }

    // ── Signed-in feeds ─────────────────────────────────────────────────────
    // Nothing here goes through the metadata cache: it is all about the account. The lists are
    // those the library reads at the same time (see `lists::Recent`), and Home is kept where the
    // lists are, until sign-out (see `lists::Kept`).

    /// The newest liked songs (the first part of the list).
    async fn newest_likes(&self) -> Result<Vec<Song>, Error> {
        Ok(self.first_part(LIKED).await?.songs.clone())
    }

    /// The radio of a liked song. Asked anonymously, like every `WEB_REMIX` request.
    async fn station(&self, seed: &Song) -> Result<Arc<Station>, Error> {
        let ask = async {
            let mix = format!("RDAMVM{}", seed.video_id);
            let response = self.next(Some(&seed.video_id), Some(&mix)).await?;
            Ok(Station {
                songs: parse::radio(&response).songs,
                related: parse::related_tab(&response),
                seed: seed.clone(),
            })
        };
        self.stations.get_or_ask(&seed.video_id, ask).await
    }

    /// Songs, artists and playlists YouTube Music relates to a station's seed.
    async fn related(&self, station: &Station) -> Result<Vec<Shelf>, Error> {
        let Some(browse_id) = &station.related else {
            return Ok(Vec::new());
        };
        let response = self.web("browse", body("browseId", browse_id)).await?;
        Ok(personal::because_of(
            &station.seed,
            parse::feed(&response).shelves,
        ))
    }

    /// What the titles of a saved Home depend on.
    fn home_locale(&self) -> String {
        let Locale { hl, gl } = self.innertube.locale();
        format!("{hl}-{gl}")
    }

    /// Quick picks and mixes from the radios of liked songs, the likes and playlists themselves,
    /// what is related to the newest like, then the TV client's recommendations. Each is asked for
    /// as soon as what it depends on is known, and shown when it is there.
    async fn personal_home(&self, show: impl Fn(Feed, Extent)) -> Result<Feed, Error> {
        let epoch = self.kept.epoch();
        let locale = self.home_locale();
        let feed = |rows: &HomeRows| Feed {
            shelves: rows.shelves(),
            continuation: None,
        };
        // Not after the sign-in was found to be revoked on the way.
        let show = |feed: Feed, extent| {
            if self.session.is_signed_in() {
                show(feed, extent);
            }
        };
        let saved: Option<SavedHome> = self.kept.load(SAVED_HOME.to_owned()).await;
        let saved = saved.filter(|saved| saved.locale == locale);
        let saved = saved.map(|saved| saved.rows).unwrap_or_default();
        let before = feed(&saved);
        if has_rows(&before) {
            show(before, Extent::Saved);
        }

        let home = Mutex::new(HomeReading::new(saved));
        let misses = Mutex::new(Misses::default());
        let put = |source, rows, whole| {
            // Held while showing, so that the parts are shown in the order they are put in.
            let mut home = lock(&home);
            if home.put(source, rows, whole) {
                show(feed(home.rows()), Extent::Part);
            }
        };
        let miss = |what: &str, err| lock(&misses).add(what, err);

        let from_likes = async {
            let liked = match self.newest_likes().await {
                Ok(liked) => liked,
                Err(err) => return miss("liked songs", err),
            };
            put(
                Source::Likes,
                personal::liked_row(&liked).into_iter().collect(),
                true,
            );
            let seeds = personal::seeds(&liked, personal::MIXES);
            let radios = async {
                let mut stations = Vec::new();
                for station in join_all(seeds.iter().map(|seed| self.station(seed))).await {
                    match station {
                        Ok(station) => stations.push(Station::clone(&station)),
                        Err(err) => miss("a radio", err),
                    }
                }
                if !stations.is_empty() || seeds.is_empty() {
                    let rows = [
                        personal::quick_picks(&stations, &liked),
                        personal::mixes(&stations),
                    ];
                    put(Source::Radios, rows.into_iter().flatten().collect(), true);
                }
            };
            // Needs the first radio only: the answer `radios` is waiting for too.
            let related = async {
                for seed in seeds.iter().take(RELATED_TRIES) {
                    let Ok(station) = self.station(seed).await else {
                        continue;
                    };
                    return match self.related(&station).await {
                        Ok(rows) => put(Source::Related, rows, true),
                        Err(err) => miss("related music", err),
                    };
                }
                if seeds.is_empty() {
                    put(Source::Related, Vec::new(), true);
                }
            };
            join(radios, related).await;
        };
        let playlists = async {
            let row = |cards| personal::playlist_row(cards).into_iter().collect();
            let part = |cards| put(Source::Playlists, row(cards), false);
            match self.account_playlists(part).await {
                Ok((cards, whole)) => put(Source::Playlists, row(cards), whole),
                Err(err) => miss("playlists", err),
            }
        };
        let tv = async |browse_id, source, music_only| {
            let part = |rows: &[Shelf]| put(source, rows.to_vec(), false);
            match self.tv_shelves(browse_id, music_only, part).await {
                Ok((rows, whole)) => put(source, rows, whole),
                Err(err) => miss(browse_id, err),
            }
        };
        join4(
            from_likes,
            playlists,
            tv(TV_HOME, Source::ForYou, true),
            tv(TV_MUSIC, Source::Music, false),
        )
        .await;

        let home = home.into_inner().unwrap_or_else(PoisonError::into_inner);
        let misses = misses.into_inner().unwrap_or_else(PoisonError::into_inner);
        let now = feed(home.rows());
        if home.answered {
            // Not titles of two languages, if it was changed on the way.
            if self.home_locale() == locale {
                let rows = home.rows().clone();
                self.kept
                    .save(epoch, SAVED_HOME.to_owned(), SavedHome { locale, rows });
            }
        } else if has_rows(&now) {
            // Only what was saved: no news is not an answer.
            return misses.0.map_or(Ok(now), Err);
        }
        misses.finish(now.shelves)
    }

    /// What is related to liked songs Home did not take its related rows from, then the TV
    /// client's Music section.
    async fn personal_explore(&self) -> Result<Feed, Error> {
        let discoveries = async {
            let liked = self.newest_likes().await;
            let mut seeds =
                personal::seeds(liked.as_deref().unwrap_or_default(), EXPLORE_SEEDS + 1);
            // The first is Home's, unless it is the only one.
            if seeds.len() > 1 {
                seeds.remove(0);
            }
            let rows = join_all(seeds.iter().map(|seed| async {
                let station = self.station(seed).await?;
                self.related(&station).await
            }))
            .await;
            (liked, rows)
        };
        let music = self.tv_shelves(TV_MUSIC, false, |_| ());
        let ((liked, rows), music) = join(discoveries, music).await;

        let mut misses = Misses::default();
        misses.take("liked songs", liked);
        let mut shelves = Vec::new();
        for row in rows {
            shelves.extend(misses.take("related music", row));
        }
        shelves.extend(misses.take(TV_MUSIC, music).0);
        misses.finish(shelves)
    }

    pub async fn search(&self, query: &str, filter: SearchFilter) -> Result<Vec<Item>, Error> {
        let mut request = body("query", query);
        if let Some(params) = search_params(filter) {
            request.insert("params".into(), params.into());
        }
        Ok(parse::search(&self.web("search", request).await?))
    }

    /// An album, artist or playlist page; `TV:` ids are read with the account.
    pub async fn page(&self, id: &str) -> Result<Page, Error> {
        self.page_in_parts(id, |_, _| ()).await
    }

    /// The same, showing what there is of it while it is being read.
    pub async fn page_in_parts(
        &self,
        id: &str,
        mut show: impl FnMut(Page, Extent),
    ) -> Result<Page, Error> {
        if let Some(browse_id) = id.strip_prefix("TV:") {
            let page = |songs| Page {
                songs,
                ..Page::default()
            };
            let songs = self
                .account_songs(browse_id, |songs, extent| show(page(songs), extent))
                .await?;
            return Ok(page(songs));
        }
        let name = format!("page/{id}");
        let whole = |page: &Page| page.continuation.is_none();
        let fetch = self.fetch_page(id, |page| show(page, Extent::Part));
        let page = self.cached(&name, PAGE_TTL, whole, fetch).await?;
        let extent = if whole(&page) {
            Extent::Whole
        } else {
            Extent::Part
        };
        show(page.clone(), extent);
        Ok(page)
    }

    /// Keeps the continuation if a later part of the list failed.
    async fn fetch_page(&self, id: &str, mut show: impl FnMut(Page)) -> Result<Page, Error> {
        let response = self.web("browse", body("browseId", id)).await?;
        let mut page = parse::page(&response, id);
        if page.title.is_empty() && page.songs.is_empty() && page.shelves.is_empty() {
            return Err(Error::Parse("the page is empty"));
        }
        for _ in 0..MAX_PAGES {
            let Some(next) = page.continuation.take() else {
                break;
            };
            show(page.clone());
            match self.web_more("browse", &next).await {
                Ok(response) => {
                    let (songs, next) = parse::more_songs(&response);
                    if songs.is_empty() {
                        break;
                    }
                    page.songs.extend(songs);
                    page.continuation = next;
                }
                Err(err) => {
                    tracing::debug!(%err, "could not load the whole playlist");
                    page.continuation = Some(next);
                    return Ok(page);
                }
            }
        }
        // As much of a very long list as Neiro reads.
        page.continuation = None;
        Ok(page)
    }

    // ── Queue and lyrics ────────────────────────────────────────────────────

    async fn next(
        &self,
        video_id: Option<&str>,
        playlist_id: Option<&str>,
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
        self.web("next", request).await
    }

    /// The radio that follows a song (the song itself comes first).
    pub async fn song_radio(&self, video_id: &str) -> Result<Radio, Error> {
        let mix = format!("RDAMVM{video_id}");
        let response = self.next(Some(video_id), Some(&mix)).await?;
        Ok(parse::radio(&response))
    }

    /// A mix or playlist as a watch queue.
    pub async fn playlist_radio(&self, playlist_id: &str) -> Result<Radio, Error> {
        // A song's own mix (as on the signed-in Home) is asked for together with the song.
        if let Some(video_id) = playlist_id.strip_prefix("RDAMVM") {
            return self.song_radio(video_id).await;
        }
        let response = self.next(None, Some(playlist_id)).await?;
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
        let response = self.web_more("next", continuation).await?;
        Ok(parse::radio(&response))
    }

    /// Synced lyrics if there are any, else plain ones, else `None`. YouTube Music is asked
    /// first, and LRCLIB when its lyrics are not synced.
    pub async fn lyrics(&self, song: &Song) -> Result<Option<Lyrics>, Error> {
        let video_id = &song.video_id;
        // "No lyrics" is asked again next time: they may be added.
        let found = |lyrics: &Option<Lyrics>| lyrics.is_some();
        let name = format!("lyrics/{video_id}");
        let youtube = self
            .cached(&name, LYRICS_TTL, found, self.fetch_lyrics(video_id))
            .await;
        if matches!(&youtube, Ok(Some(own)) if own.is_synced()) {
            return youtube;
        }
        let name = format!("lrclib/{video_id}");
        let other = self
            .cached(&name, LYRICS_TTL, found, lyrics::lrclib(&self.http, song))
            .await;
        lyrics::prefer(youtube, other)
    }

    async fn fetch_lyrics(&self, video_id: &str) -> Result<Option<Lyrics>, Error> {
        let watch = self.next(Some(video_id), None).await?;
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

    /// One part of an account's list: `key` is `browseId` or `continuation`. Asked for only once
    /// if several want it at about the same time.
    async fn tv_browse(&self, key: &str, value: &str, name: &str) -> Result<Arc<tv::Tiles>, Error> {
        let ask = async {
            let response = self
                .innertube
                .call(&TV, "browse", body(key, value), Auth::Account)
                .await?;
            dump(name, &response);
            Ok(tv::tiles(&response))
        };
        self.recent.get_or_ask(value, ask).await
    }

    async fn first_part(&self, browse_id: &str) -> Result<Arc<tv::Tiles>, Error> {
        self.tv_browse("browseId", browse_id, &format!("tv-{browse_id}"))
            .await
    }

    /// The part of the list `browse_id` behind a continuation token.
    async fn later_part(
        &self,
        browse_id: &str,
        token: String,
        page: usize,
    ) -> Result<Arc<tv::Tiles>, Error> {
        let name = format!("tv-{browse_id}-{page}");
        self.tv_browse("continuation", &token, &name).await
    }

    /// Read the account's lists and feeds anew the next time (a refresh by hand).
    pub fn forget_recent(&self) {
        self.recent.forget();
        self.stations.forget();
        self.tv_rows.forget();
    }

    /// The account is gone: delete the copies of its lists and its Home.
    pub async fn forget_library(&self) {
        self.forget_recent();
        let kept = Arc::clone(&self.kept);
        if let Err(err) = tokio::task::spawn_blocking(move || kept.forget()).await {
            tracing::warn!(%err, "could not delete the saved lists");
        }
    }

    /// The video ids in one of the account's playlists, by its tile's id.
    pub async fn playlist_videos(&self, card_id: &str) -> Result<HashSet<String>, Error> {
        let browse_id = card_id.strip_prefix("TV:").unwrap_or(card_id);
        let songs = self.account_songs(browse_id, |_, _| ()).await?;
        Ok(songs.into_iter().map(|s| s.video_id).collect())
    }

    /// A request that changes the account's playlists: made with the connected browser's
    /// session, because Google refuses these to the OAuth token.
    async fn playlist_write(
        &self,
        write: PlaylistWrite,
        request: Map<String, Value>,
    ) -> Result<Value, Error> {
        if !self.session.is_signed_in() {
            return Err(Error::SignedOut);
        }
        let cookie = self.browser.cookie().ok_or(Error::NoBrowserSession)?;
        match self.innertube.write_playlist(write, request, &cookie).await {
            Err(Error::Status { status: 401, .. }) => {
                self.browser.refused(&cookie);
                Err(Error::BrowserExpired)
            }
            answer => answer,
        }
    }

    // ── Browser session ─────────────────────────────────────────────────────

    pub fn browser_link(&self) -> BrowserLink {
        self.browser.link()
    }

    /// Keep a browser's `Cookie` header for changing playlists; `source` names the browser, and
    /// is empty for a pasted one. Nothing is sent anywhere yet.
    pub async fn connect_browser(
        self: &Arc<Self>,
        header: &str,
        source: &str,
    ) -> Result<(), Error> {
        let cookie = BrowserCookie::parse(header, source).ok_or(Error::BrowserCookie)?;
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            this.browser.connect(cookie, || this.session.is_signed_in())
        })
        .await
        .map_err(|e| Error::OAuth(e.to_string()))?
    }

    /// Blocking.
    fn forget_browser(&self) {
        if let Err(err) = self.browser.forget() {
            tracing::warn!(%err, "could not delete the browser session");
        }
    }

    pub async fn disconnect_browser(self: &Arc<Self>) {
        let this = Arc::clone(self);
        if let Err(err) = tokio::task::spawn_blocking(move || this.forget_browser()).await {
            tracing::warn!(%err, "could not disconnect the browser");
        }
    }

    /// The account's own playlists, as tile ids: those YouTube offers to add a video to. The
    /// library also lists playlists saved from others. `None` if that could not be found out.
    async fn own_playlists(&self, video_id: &str) -> Option<HashSet<String>> {
        let mut request = Map::new();
        request.insert("videoIds".into(), serde_json::json!([video_id]));
        let response = self
            .innertube
            .call(&TV, "playlist/get_add_to_playlist", request, Auth::Account)
            .await
            .inspect_err(|err| tracing::warn!(%err, "could not ask which playlists are yours"))
            .ok()?;
        dump("tv-get-add-to-playlist", &response);
        let own = tv::add_to_options(&response);
        if own.is_none() {
            let outline = tv::outline(&response);
            tracing::warn!(%outline, "no playlists in the add-to-playlist answer");
        }
        own
    }

    /// Make a new, empty playlist on the account. Returns its id (`PL…`).
    pub async fn create_playlist(
        &self,
        title: &str,
        description: &str,
        privacy: Privacy,
    ) -> Result<String, Error> {
        let request = playlist_creation(title, description, privacy);
        let response = self.playlist_write(PlaylistWrite::Create, request).await?;
        self.recent.forget();
        dump("playlist-create", &response);
        created_playlist(&response).ok_or(Error::Parse("no id for the new playlist"))
    }

    /// Put a video into one of the account's playlists (`playlist_id` is `PL…`), or take it out.
    pub async fn set_in_playlist(
        &self,
        playlist_id: &str,
        video_id: &str,
        add: bool,
    ) -> Result<(), Error> {
        let request = playlist_edit(playlist_id, video_id, add);
        let response = self.playlist_write(PlaylistWrite::Edit, request).await?;
        self.recent.forget();
        if str_at(&response, "/status") != Some("STATUS_SUCCEEDED") {
            return Err(Error::EditRefused);
        }
        Ok(())
    }

    /// Every song of a playlist read with the account. `show` gets the saved copy first, then
    /// what has been read so far, then the whole list, which is saved.
    async fn account_songs(
        &self,
        browse_id: &str,
        mut show: impl FnMut(Vec<Song>, Extent),
    ) -> Result<Vec<Song>, Error> {
        let epoch = self.kept.epoch();
        let key = saved_list_key(browse_id);
        if let Some(saved) = self.kept.load(key.clone()).await {
            show(saved, Extent::Saved);
        }
        let (songs, whole) = lists::read_on(
            self.first_part(browse_id).await?,
            |tiles| &tiles.songs,
            |token, page| self.later_part(browse_id, token, page),
            |songs| show(songs.to_vec(), Extent::Part),
        )
        .await;
        if whole {
            self.kept.save(epoch, key, songs.clone());
            show(songs.clone(), Extent::Whole);
        } else {
            show(songs.clone(), Extent::Part);
        }
        Ok(songs)
    }

    /// The library's playlists, and whether those are all. `show` gets those read so far.
    async fn account_playlists(
        &self,
        mut show: impl FnMut(Vec<Card>),
    ) -> Result<(Vec<Card>, bool), Error> {
        // A nonempty aggregation can contain only created playlists. Ask the other
        // sources concurrently, keeping the aggregation's order and each source's cursor.
        const REVIEW: &str = "FEmusic_listening_review";
        const SOURCES: [&str; 4] = [
            "FEplaylist_aggregation",
            "FElibrary",
            "FEmusic_liked_playlists",
            REVIEW,
        ];
        let mut starts: FuturesOrdered<_> = SOURCES
            .into_iter()
            .map(|id| async move { (id, self.first_part(id).await) })
            .collect();
        let mut all = LibraryCards::default();
        let mut whole = true;
        let mut error = None;
        while let Some((id, result)) = starts.next().await {
            let mut tiles = match result {
                Ok(tiles) => tiles,
                Err(err) => {
                    tracing::debug!(id, %err, "playlist source unavailable");
                    // Music-specific pages are not supported by every TV client.
                    if id != "FEplaylist_aggregation"
                        && matches!(
                            err,
                            Error::Status {
                                status: 400 | 403 | 404,
                                ..
                            }
                        )
                    {
                        continue;
                    }
                    whole = false;
                    error = Some(err);
                    continue;
                }
            };
            // A playlist collection has no fixed page limit. An empty page may
            // still point at more cards. Never save a cyclic or interrupted list.
            let mut seen = HashSet::new();
            loop {
                if all.merge(&tiles.playlists, id == REVIEW) {
                    show(all.cards.clone());
                }
                let Some(Continuation::Token(token) | Continuation::Legacy(token)) =
                    &tiles.continuation
                else {
                    break;
                };
                if !seen.insert(token.clone()) {
                    whole = false;
                    break;
                }
                match self.later_part(id, token.clone(), seen.len()).await {
                    Ok(next) => tiles = next,
                    Err(err) => {
                        whole = false;
                        error = Some(err);
                        break;
                    }
                }
            }
        }
        if all.cards.is_empty()
            && let Some(err) = error
        {
            return Err(err);
        }
        Ok((all.cards, whole))
    }

    /// Any video of the first playlist that may be the account's, to ask about.
    async fn a_video(&self, playlists: &[Card]) -> Option<String> {
        let card = playlists
            .iter()
            .find(|c| editable_playlist(&c.id).is_some())?;
        self.playlist_videos(&card.id)
            .await
            .ok()?
            .into_iter()
            .next()
    }

    /// Read the library: playlists and liked songs at the same time, each shown as it comes in,
    /// the saved copies first.
    pub async fn library(&self, show: impl Fn(LibraryPart)) -> LibraryEnd {
        let (found, a_liked_song) = tokio::sync::oneshot::channel();
        let liked = async {
            // Dropped at the latest when the list has been read: then there is no liked song.
            let mut found = Some(found);
            let show = |songs: Vec<Song>, extent| {
                if let Some(song) = songs.first()
                    && let Some(found) = found.take()
                {
                    // Nobody waits any more if the playlists failed.
                    let _ = found.send(song.video_id.clone());
                }
                show(LibraryPart::Liked { songs, extent });
            };
            self.account_songs(LIKED, show).await.map(|_| ())
        };
        let playlists = async {
            let epoch = self.kept.epoch();
            let part = |cards, own, extent| show(LibraryPart::Playlists { cards, own, extent });
            let saved: Option<Vec<Card>> = self.kept.load(SAVED_PLAYLISTS.to_owned()).await;
            if let Some(saved) = &saved {
                part(saved.clone(), None, Extent::Saved);
            }
            let (mut cards, whole) = self
                .account_playlists(|cards| part(cards, None, Extent::Part))
                .await?;
            if !whole && let Some(saved) = &saved {
                // A missing source can leave holes anywhere in the merged list.
                let mut merged = LibraryCards::default();
                merged.merge(&cards, false);
                merged.merge(saved, false);
                cards = merged.cards;
            }
            // Which are the account's own takes another request; the tiles need not wait for it.
            part(cards.clone(), None, Extent::Part);
            if whole {
                self.kept
                    .save(epoch, SAVED_PLAYLISTS.to_owned(), cards.clone());
                let listed: HashSet<String> = cards
                    .iter()
                    .filter_map(|c| c.id.strip_prefix("TV:"))
                    .chain([LIKED])
                    .map(saved_list_key)
                    .collect();
                self.kept.retain(epoch, move |key| {
                    !key.starts_with(SAVED_LIST) || listed.contains(key)
                });
            }
            let video_id = match a_liked_song.await {
                Ok(video_id) => Some(video_id),
                Err(_) => self.a_video(&cards).await,
            };
            let own = match video_id {
                Some(video_id) => self.own_playlists(&video_id).await,
                None => None,
            };
            part(cards, own, Extent::Whole);
            Ok(())
        };
        let (liked, playlists) = join(liked, playlists).await;
        LibraryEnd { playlists, liked }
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
        self.recent.forget();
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
        if !self.session.is_signed_in() {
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

    /// Read the saved sign-in. Returns whether there is one.
    pub async fn restore(self: &Arc<Self>) -> bool {
        let signed_in = self.session.restore().await.unwrap_or_else(|err| {
            tracing::warn!(%err, "could not read the saved sign-in");
            false
        });
        let this = Arc::clone(self);
        let read = tokio::task::spawn_blocking(move || {
            if !signed_in {
                this.forget_account();
                this.forget_browser();
                this.kept.forget();
            } else {
                let saved = this.account_file.load().ok().flatten();
                *this.remembered() = saved.unwrap_or_default();
                if let Err(err) = this.browser.load() {
                    tracing::warn!(%err, "could not read the browser session");
                }
            }
        });
        if let Err(err) = read.await {
            tracing::warn!(%err, "could not read the saved account");
        }
        signed_in
    }

    /// Fetch what the first stream would otherwise wait for: the visitor id and, signed in, the
    /// prepared player script.
    pub async fn prepare(&self) {
        if let Err(err) = self.innertube.ensure_visitor().await {
            tracing::debug!(%err, "no visitor id yet");
        }
        if self.session.is_signed_in()
            && let Err(err) = self.solver.prepare().await
        {
            tracing::warn!(%err, "could not prepare the player script");
        }
    }

    /// The OAuth sign-in just succeeded.
    pub fn signed_in(&self) {
        self.streams.clear();
    }

    /// Delete everything that identifies the user: token, name, browser session.
    pub async fn sign_out(self: &Arc<Self>) -> Result<(), Error> {
        let result = self.session.sign_out().await;
        self.streams.clear();
        self.forget_recent();
        let this = Arc::clone(self);
        let forget = move || {
            this.forget_account();
            this.forget_browser();
            this.kept.forget();
            // What was kept says what the account listens to.
            if let Some(disk) = &this.disk
                && let Err(err) = disk.forget_tracks()
            {
                tracing::warn!(%err, "could not delete the cached tracks");
            }
        };
        if let Err(err) = tokio::task::spawn_blocking(forget).await {
            tracing::warn!(%err, "could not forget the account");
        }
        result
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
        let account = self.tv_account().await?;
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
        let known = self.remembered().gets_premium;
        let premium = known == Some(true) || stream::is_premium(&url);
        if self.session.is_signed_in() && known != Some(premium) {
            let this = Arc::clone(self);
            tokio::task::spawn_blocking(move || this.remember(|r| r.gets_premium = Some(premium)));
        }
        Ok(url)
    }

    /// Look up the URL of the song that comes next, so that it starts without waiting.
    pub async fn prefetch_stream(self: &Arc<Self>, video_id: &str) {
        // A cached song is played from the disk: nothing to ask for.
        if self.has_audio(video_id).await {
            return;
        }
        if let Err(err) = self.stream_url(video_id).await {
            tracing::debug!(%err, video_id, "could not look up the next stream ahead");
        }
    }

    /// Playing failed: the URL expired (or the network changed), or the cached copy is damaged.
    pub fn forget_stream(&self, video_id: &str) {
        self.streams.forget(video_id);
        // Only a copy that was played is suspect; a kept one survives a failing network.
        if lock(&self.from_disk).remove(video_id) {
            lock(&self.distrusted).insert(video_id.to_owned());
        }
    }

    /// Whether playing this video would find a copy on disk.
    pub async fn has_audio(self: &Arc<Self>, video_id: &str) -> bool {
        self.find_audio(video_id, self.account_only()).await
    }

    /// Like [`YtMusic::has_audio`], counting copies only good enough for when offline.
    pub async fn has_any_audio(self: &Arc<Self>, video_id: &str) -> bool {
        self.find_audio(video_id, false).await
    }

    async fn find_audio(self: &Arc<Self>, video_id: &str, account_only: bool) -> bool {
        let (this, id) = (Arc::clone(self), video_id.to_owned());
        let found = tokio::task::spawn_blocking(move || {
            !lock(&this.distrusted).contains(&id) && this.open_audio(&id, account_only).is_some()
        });
        found.await.unwrap_or(false)
    }

    // The four below touch the disk: call them off the UI thread.

    pub fn cached_audio(&self, video_id: &str) -> Option<BlockReader> {
        if lock(&self.distrusted).remove(video_id) {
            self.discard_audio(video_id);
            return None;
        }
        let copy = self.open_audio(video_id, self.account_only())?;
        lock(&self.from_disk).insert(video_id.to_owned());
        Some(copy)
    }

    /// Any copy, for when there is no stream to be had.
    pub fn offline_audio(&self, video_id: &str) -> Option<BlockReader> {
        let copy = self.open_audio(video_id, false)?;
        lock(&self.from_disk).insert(video_id.to_owned());
        Some(copy)
    }

    /// Whether only the account's copies are good enough while online.
    fn account_only(&self) -> bool {
        self.session.is_signed_in() && self.remembered().gets_premium != Some(false)
    }

    /// The first readable copy; unreadable ones are removed.
    fn open_audio(&self, video_id: &str, account_only: bool) -> Option<BlockReader> {
        let (disk, key) = (self.disk.as_ref()?, self.audio_key.as_ref()?);
        audio_keys(video_id, account_only).iter().find_map(|name| {
            let path = disk.path(CacheKind::Audio, name)?;
            BlockReader::open(&path, key.clone())
                .inspect_err(|err| {
                    tracing::warn!(%err, video_id, "removing an unreadable cached stream");
                    disk.remove(CacheKind::Audio, name);
                })
                .ok()
        })
    }

    pub fn store_audio(&self, video_id: &str, meta: &TrackMeta, bytes: &[u8]) {
        let (Some(disk), Some(key)) = (&self.disk, &self.audio_key) else {
            return;
        };
        let name = if self.streams.is_account(video_id) {
            account_audio_key(video_id)
        } else {
            video_id.to_owned()
        };
        let stored = key
            .seal(bytes)
            .map_err(|err| err.to_string())
            .and_then(|sealed| {
                disk.store_track(video_id, meta, &name, &sealed, bytes.len() as u64)
                    .map_err(|err| err.to_string())
            });
        if let Err(err) = stored {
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

    /// The whole stream of a video, in memory, to be cached ahead of playing it. Dropping the
    /// future stops the download.
    pub async fn download_audio(self: &Arc<Self>, video_id: &str) -> Result<Vec<u8>, Error> {
        let url = self.stream_url(video_id).await?;
        let result = download::whole(&self.http, &url).await;
        // Only a refusal says something about the URL; a network that is down does not.
        if matches!(result, Err(Error::Status { .. })) {
            self.streams.forget(video_id);
        }
        result
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod home_tests;
#[cfg(test)]
mod library_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_playlist_edit_adds_or_removes_one_video() {
        let add = Value::Object(playlist_edit("PLmine", "vid00000001", true));
        assert_eq!(add["playlistId"], "PLmine");
        assert_eq!(add["actions"][0]["action"], "ACTION_ADD_VIDEO");
        assert_eq!(add["actions"][0]["addedVideoId"], "vid00000001");
        assert_eq!(add["actions"][0]["dedupeOption"], "DEDUPE_OPTION_SKIP");

        let remove = Value::Object(playlist_edit("PLmine", "vid00000001", false));
        assert_eq!(
            remove["actions"],
            serde_json::json!([{
                "action": "ACTION_REMOVE_VIDEO_BY_VIDEO_ID",
                "removedVideoId": "vid00000001",
            }])
        );
    }

    #[test]
    fn the_library_lists_each_playlist_once_and_no_automatic_likes() {
        let card = |id: &str| Card {
            id: id.into(),
            title: id.into(),
            subtitle: String::new(),
            thumbnail: None,
            kind: super::super::model::CardKind::Playlist,
        };
        let cards = ["TV:VLLM", "TV:VLPLa", "TV:VLLL", "TV:VLPLb", "TV:VLPLa"].map(card);
        let mut merged = LibraryCards::default();
        merged.merge(&cards, false);
        let ids: Vec<String> = merged.cards.into_iter().map(|c| c.id).collect();
        assert_eq!(ids, ["TV:VLPLa", "TV:VLPLb"]);
    }

    #[test]
    fn a_new_playlist_says_who_can_see_it() {
        let request = Value::Object(playlist_creation("Road", "", Privacy::default()));
        assert_eq!(
            request,
            serde_json::json!({
                "title": "Road",
                "privacyStatus": "PRIVATE",
            })
        );
        for (privacy, status) in [(Privacy::Unlisted, "UNLISTED"), (Privacy::Public, "PUBLIC")] {
            let request = playlist_creation("Road", "Songs", privacy);
            assert_eq!(request["privacyStatus"], status);
            assert_eq!(request["description"], "Songs");
        }
    }

    #[test]
    fn the_new_playlists_id_comes_without_vl() {
        for id in ["PLnew", "VLPLnew"] {
            let response = serde_json::json!({ "playlistId": id });
            assert_eq!(created_playlist(&response).as_deref(), Some("PLnew"));
        }
        assert_eq!(created_playlist(&serde_json::json!({})), None);
        assert_eq!(
            created_playlist(&serde_json::json!({ "playlistId": "VL" })),
            None
        );
    }

    #[test]
    fn a_possibly_premium_account_is_not_served_an_older_copy() {
        assert_eq!(audio_keys("v", true), ["account:v"]);
        assert_eq!(audio_keys("v", false), ["account:v", "v"]);
    }

    fn shelf(title: &str) -> Shelf {
        Shelf {
            title: title.into(),
            ..Shelf::default()
        }
    }

    fn titles(shelves: &[Shelf]) -> Vec<&str> {
        shelves.iter().map(|s| s.title.as_str()).collect()
    }

    fn feed(title: &str) -> Result<Feed, Error> {
        Ok(Feed {
            shelves: vec![shelf(title)],
            continuation: None,
        })
    }

    #[tokio::test]
    async fn signed_in_the_public_feed_is_never_asked_for() {
        let unasked = || async { panic!("the public feed must not be asked for") };

        let own = own_or_public(|| true, async { feed("Mine") }, unasked())
            .await
            .unwrap();
        assert_eq!(titles(&own.shelves), ["Mine"]);

        let nothing = async { Ok(Feed::default()) };
        let empty = own_or_public(|| true, nothing, unasked()).await.unwrap();
        assert!(empty.shelves.is_empty());

        let failure = async { Err(Error::Parse("offline")) };
        assert!(own_or_public(|| true, failure, unasked()).await.is_err());
    }

    #[tokio::test]
    async fn signed_out_or_revoked_on_the_way_gets_the_public_feed() {
        let unused = async { panic!("there is no account to ask about") };
        let signed_out = own_or_public(|| false, unused, async { feed("Charts") })
            .await
            .unwrap();
        assert_eq!(titles(&signed_out.shelves), ["Charts"]);

        let signed_in = std::cell::Cell::new(true);
        let revoked = async {
            signed_in.set(false);
            Err(Error::SignedOut)
        };
        let public = own_or_public(|| signed_in.get(), revoked, async { feed("Charts") })
            .await
            .unwrap();
        assert_eq!(titles(&public.shelves), ["Charts"]);
    }

    #[test]
    fn only_a_feed_with_nothing_to_show_fails() {
        let mut misses = Misses::default();
        let rows: Vec<Shelf> = misses.take("rows", Err(Error::Parse("offline")));
        assert!(misses.finish(rows).is_err());

        let mut misses = Misses::default();
        misses.take::<Vec<Shelf>>("rows", Err(Error::Parse("offline")));
        assert_eq!(misses.finish(vec![shelf("Mine")]).unwrap().shelves.len(), 1);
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
            shared_presets_dir: dir.join("presets"),
        };
        let yt = Arc::new(YtMusic::new(&paths, Locale::default(), None, None).unwrap());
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
