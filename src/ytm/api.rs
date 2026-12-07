//! What the application asks of YouTube Music.

use std::{path::PathBuf, sync::Arc, time::Duration};

use serde_json::{Map, Value};

use super::{
    Error,
    auth::Session,
    clients::{ANDROID_MUSIC, TV, WEB_REMIX},
    innertube::{Auth, InnerTube, Locale},
    model::{Card, Continuation, Feed, Item, Lyrics, Page, Radio, SearchFilter, Song},
    parse,
    solver::Solver,
    stream::{Cache, Streams},
    tv,
};
use crate::storage::TokenStore;

/// Extra Home sections to load after the first response.
const HOME_CONTINUATIONS: usize = 3;
/// Continuation requests for one playlist or the liked songs (about 100 songs each).
const MAX_PAGES: usize = 20;
/// Set to a directory to save signed-in responses there when debugging the TV parser.
const DUMP_VAR: &str = "NEIRO_DUMP_TV";

/// The signed-in user's collection.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Library {
    pub playlists: Vec<Card>,
    pub liked: Vec<Song>,
}

pub struct YtMusic {
    innertube: InnerTube,
    session: Arc<Session>,
    solver: Solver,
    streams: Cache,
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
        token_store: TokenStore,
        player_cache: PathBuf,
        locale: Locale,
    ) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()?;
        let session = Arc::new(Session::new(http.clone(), token_store));
        Ok(Self {
            innertube: InnerTube::new(http.clone(), Arc::clone(&session), locale),
            session,
            solver: Solver::new(http, player_cache),
            streams: Cache::default(),
        })
    }

    pub fn session(&self) -> &Session {
        &self.session
    }

    pub fn set_locale(&self, locale: Locale) {
        self.innertube.set_locale(locale);
    }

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

    // ── Browsing (anonymous) ────────────────────────────────────────────────

    pub async fn home(&self) -> Result<Feed, Error> {
        let mut feed = parse::feed(&self.web("browse", body("browseId", "FEmusic_home")).await?);
        for _ in 0..HOME_CONTINUATIONS {
            let Some(next) = feed.continuation.take() else {
                break;
            };
            // The first sections are worth showing even if a later part fails.
            match self.web_more("browse", &next).await {
                Ok(response) => {
                    let more = parse::feed(&response);
                    feed.shelves.extend(more.shelves);
                    feed.continuation = more.continuation;
                }
                Err(err) => tracing::debug!(%err, "could not load more of Home"),
            }
        }
        Ok(feed)
    }

    pub async fn explore(&self) -> Result<Feed, Error> {
        let response = self
            .web("browse", body("browseId", "FEmusic_explore"))
            .await?;
        Ok(parse::feed(&response))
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
        if let Some(browse_id) = id.strip_prefix("TV:") {
            let songs = self.account_songs(browse_id).await?;
            return Ok(Page {
                songs,
                ..Page::default()
            });
        }
        let response = self.web("browse", body("browseId", id)).await?;
        let mut page = parse::page(&response, id);
        if page.title.is_empty() && page.songs.is_empty() && page.shelves.is_empty() {
            return Err(Error::Parse("the page is empty"));
        }
        for _ in 0..MAX_PAGES {
            let Some(next) = page.continuation.take() else {
                break;
            };
            match self.web_more("browse", &next).await {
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
        Ok(parse::radio(&self.next(Some(video_id), Some(&mix)).await?))
    }

    /// A mix or playlist as a watch queue.
    pub async fn playlist_radio(&self, playlist_id: &str) -> Result<Radio, Error> {
        Ok(parse::radio(&self.next(None, Some(playlist_id)).await?))
    }

    pub async fn more_radio(&self, continuation: &Continuation) -> Result<Radio, Error> {
        Ok(parse::radio(&self.web_more("next", continuation).await?))
    }

    /// Synced lyrics if there are any, else plain ones, else `None`.
    pub async fn lyrics(&self, video_id: &str) -> Result<Option<Lyrics>, Error> {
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

    // ── Streams ─────────────────────────────────────────────────────────────

    pub async fn stream_url(&self, video_id: &str) -> Result<String, Error> {
        Streams {
            innertube: &self.innertube,
            solver: &self.solver,
            cache: &self.streams,
            signed_in: self.session.is_signed_in(),
        }
        .resolve(video_id)
        .await
    }

    /// The cached URL stopped working (expired, or the network changed).
    pub fn forget_stream(&self, video_id: &str) {
        self.streams.forget(video_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Live check against YouTube, for the maintainer to run:
    /// `NEIRO_LIVE=<video id> cargo test resolves_and_reads_a_live_stream -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "talks to YouTube"]
    async fn resolves_and_reads_a_live_stream() {
        let video_id = std::env::var("NEIRO_LIVE").expect("set NEIRO_LIVE to a video id");
        let dir = std::env::temp_dir().join(format!("neiro-live-test-{}", std::process::id()));
        let yt = YtMusic::new(
            TokenStore::new(dir.join("oauth.json")),
            dir.join("player"),
            Locale::default(),
        )
        .unwrap();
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
