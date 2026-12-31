//! Reading the library from a slow stand-in for YouTube on this machine.

use std::time::Instant;

use serde_json::json;
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
};

use super::*;
use crate::storage::{OAuthToken, test_dir};

pub(super) const LATENCY: Duration = Duration::from_millis(60);
/// Parts of the liked songs, three songs each.
const LIKED_PARTS: usize = 5;

/// What was asked for, in order: a browse id, a continuation token, a video id, or the endpoint.
type Log = Arc<Mutex<Vec<String>>>;
/// What is answered with HTTP 500.
type Broken = Arc<Mutex<HashSet<String>>>;

fn song_tile(id: &str) -> Value {
    json!({"playlistVideoRenderer": {"videoId": id, "title": {"simpleText": id}}})
}

fn music_tile(id: &str, title: &str, artist: &str) -> Value {
    json!({"musicTwoRowItemRenderer": {
        "title": {"runs": [{"text": title}]}, "subtitle": {"runs": [{"text": artist}]},
        "thumbnailRenderer": {"musicThumbnailRenderer": {"thumbnail": {
            "thumbnails": [{"url": "https://img.example/cover"}]
        }}},
        "navigationEndpoint": {"browseEndpoint": {
            "browseId": format!("VL{id}"),
            "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {
                "pageType": "MUSIC_PAGE_TYPE_PLAYLIST"
            }}
        }}
    }})
}

fn answer(asked: &str) -> Value {
    let liked = |part: usize| {
        let songs: Vec<Value> = (0..3).map(|i| song_tile(&format!("l{part}-{i}"))).collect();
        let next = (part + 1 < LIKED_PARTS).then(
            || json!([{"nextContinuationData": {"continuation": format!("LM{}", part + 1)}}]),
        );
        json!({"contents": songs, "continuations": next})
    };
    match asked {
        "VLLM" => liked(0),
        "FEplaylist_aggregation" => json!({"contents": [
            {"gridPlaylistRenderer": {"playlistId": "PLmine", "title": {"simpleText": "Mine"}}},
        ]}),
        "FElibrary" => json!({"contents": [
            {"gridPlaylistRenderer": {"playlistId": "PLmine", "title": {"simpleText": "Mine"}}},
            {"gridPlaylistRenderer": {"playlistId": "RDyear", "title": {"simpleText": "2026 Recap"}}}
        ]}),
        "FEmusic_liked_playlists" => json!({"contents": [
            {"gridPlaylistRenderer": {"playlistId": "PLmine", "title": {"simpleText": "Mine"}}}
        ], "nextContinuationData": {"continuation": "more-saved"}}),
        "more-saved" => json!({"contents": [music_tile("PLsaved", "Saved", "Someone else")]}),
        "FEmusic_listening_review" => json!({"musicCarouselShelfRenderer": {"contents": [
            music_tile("RDyear", "2026 Recap", "Made for Lee"),
            music_tile("RDseason", "September–November Recap", "Made for Lee")
        ]}}),
        "playlist/get_add_to_playlist" => json!({"contents": [
            {"playlistAddToOptionRenderer": {"playlistId": "PLmine"}}
        ]}),
        // TV's rows, in parts.
        "FEwhat_to_watch" => tv_rows(&["For you"], Some("TV-H1")),
        "TV-H1" => tv_rows(&["For you 2"], None),
        "FEtopics_music" => tv_rows(&["Charts"], Some("TV-M1")),
        "TV-M1" => tv_rows(&["New"], None),
        // The public Home.
        "FEmusic_home" => web_rows("Public", Some("web-1")),
        "web-1" => web_rows("Public 2", None),
        "visitor_id" => json!({"responseContext": {"visitorData": "visitor"}}),
        _ => {
            if let Some(part) = asked.strip_prefix("LM").and_then(|n| n.parse().ok()) {
                liked(part)
            } else if let Some(seed) = asked.strip_prefix("related-") {
                web_rows(&format!("Like {seed}"), None)
            } else if asked.starts_with('l') {
                radio(asked)
            } else {
                json!({})
            }
        }
    }
}

fn tv_rows(titles: &[&str], next: Option<&str>) -> Value {
    let rows: Vec<Value> = titles
        .iter()
        .map(|title| {
            json!({"shelfRenderer": {
                "title": {"simpleText": title},
                "content": {"items": [{"tileRenderer": {
                    "contentType": "TILE_CONTENT_TYPE_PLAYLIST",
                    "contentId": format!("RDCLAK5uy_{title}"),
                    "metadata": {"tileMetadataRenderer": {"title": {"simpleText": title}}},
                }}]},
            }})
        })
        .collect();
    let next = next.map(|token| json!([{"nextContinuationData": {"continuation": token}}]));
    json!({"sectionListRenderer": {"contents": rows, "continuations": next}})
}

fn web_rows(title: &str, next: Option<&str>) -> Value {
    let text = |text: &str| json!({"runs": [{"text": text}]});
    let next = next.map(|token| json!([{"nextContinuationData": {"continuation": token}}]));
    json!({"sectionListRenderer": {
        "contents": [{"musicCarouselShelfRenderer": {
            "header": {"musicCarouselShelfBasicHeaderRenderer": {"title": text(title)}},
            "contents": [{"musicTwoRowItemRenderer": {
                "title": text(title),
                "navigationEndpoint": {"browseEndpoint": {
                    "browseId": "MPREb_album",
                    "browseEndpointContextSupportedConfigs": {
                        "browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}
                    },
                }},
            }}],
        }}],
        "continuations": next,
    }})
}

/// The answer to `next` for a song: itself, two more, and where the related rows are.
fn radio(seed: &str) -> Value {
    let row = |id: String| {
        json!({"playlistPanelVideoRenderer": {
            "videoId": id,
            "title": {"runs": [{"text": id}]},
            "longBylineText": {"runs": [{"text": "Artist"}]},
        }})
    };
    json!({
        "playlistPanelRenderer": {"contents": [
            row(seed.to_owned()), row(format!("r{seed}-1")), row(format!("r{seed}-2")),
        ]},
        "tabs": [{"browseEndpoint": {
            "browseId": format!("related-{seed}"),
            "browseEndpointContextSupportedConfigs": {
                "browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_TRACK_RELATED"}
            },
        }}],
    })
}

/// A query parameter of the request line; `None` without one. (Lower case, like the headers.)
fn query<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    let line = headers.lines().next()?;
    let (_, query) = line.split(' ').nth(1)?.split_once('?')?;
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value)
}

/// Answer the requests of one connection.
async fn serve(mut stream: TcpStream, log: Log, broken: Broken) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    loop {
        let head = loop {
            if let Some(end) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                break end + 4;
            }
            if stream.read_buf(&mut buffer).await? == 0 {
                return Ok(());
            }
        };
        let headers = String::from_utf8_lossy(&buffer[..head]).to_lowercase();
        let length: usize = headers
            .lines()
            .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
            .unwrap_or(0);
        while buffer.len() < head + length {
            stream.read_buf(&mut buffer).await?;
        }
        let request: Value = serde_json::from_slice(&buffer[head..head + length])?;
        let endpoint = headers
            .split_once("/youtubei/v1/")
            .and_then(|(_, rest)| rest.split(['?', ' ']).next())
            .unwrap_or_default();
        let asked = str_at(&request, "/browseId")
            .or_else(|| str_at(&request, "/continuation"))
            .or_else(|| str_at(&request, "/videoId"))
            .or_else(|| query(&headers, "continuation"))
            .unwrap_or(endpoint)
            .to_owned();
        lock(&log).push(asked.clone());
        buffer.drain(..head + length);
        tokio::time::sleep(LATENCY).await;
        let body = answer(&asked).to_string();
        let fails = lock(&broken).contains(&asked);
        let status = if fails { "500 Oops" } else { "200 OK" };
        let head = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all((head + &body).as_bytes()).await?;
    }
}

pub(super) struct Fixture {
    pub paths: AppPaths,
    pub store: Arc<Store>,
    origin: String,
    pub log: Log,
    pub broken: Broken,
}

impl Fixture {
    pub async fn new(name: &str) -> Self {
        let dir = test_dir(name);
        let paths = AppPaths {
            config_dir: dir.clone(),
            cache_dir: dir.clone(),
            shared_presets_dir: dir.join("presets"),
        };
        TokenStore::new(paths.oauth_file())
            .save(&OAuthToken {
                access_token: "access".into(),
                refresh_token: "refresh".into(),
                expires_at: u64::MAX,
                scope: String::new(),
            })
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let log = Log::default();
        let served = Arc::clone(&log);
        let broken = Broken::default();
        let fails = Arc::clone(&broken);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(serve(stream, Arc::clone(&served), Arc::clone(&fails)));
            }
        });
        Self {
            store: Arc::new(Store::open(&dir.join("neiro.redb")).unwrap()),
            paths,
            origin,
            log,
            broken,
        }
    }

    /// Neiro as after a start, signed in.
    pub async fn start(&self) -> Arc<YtMusic> {
        self.start_as(true, None).await
    }

    pub async fn start_as(&self, signed_in: bool, disk: Option<DiskCache>) -> Arc<YtMusic> {
        let store = Some(Arc::clone(&self.store));
        let mut yt = YtMusic::new(&self.paths, Locale::default(), disk, store).unwrap();
        yt.innertube.origin = Some(self.origin.clone());
        let yt = Arc::new(yt);
        assert_eq!(yt.restore().await, signed_in);
        yt
    }
}

/// The parts in a few words, and when each came.
async fn read(yt: &YtMusic) -> Vec<(String, Duration)> {
    let started = Instant::now();
    let parts = Mutex::new(Vec::new());
    let end = yt
        .library(|part| {
            let line = match &part {
                LibraryPart::Playlists { cards, own, extent } => {
                    let own = own.as_ref().map(HashSet::len);
                    format!("playlists {extent:?} {} {own:?}", cards.len())
                }
                LibraryPart::Liked { songs, extent } => format!("liked {extent:?} {}", songs.len()),
            };
            lock(&parts).push((line, started.elapsed()));
        })
        .await;
    assert!(end.playlists.is_ok() && end.liked.is_ok(), "{end:?}");
    parts.into_inner().unwrap()
}

fn at(parts: &[(String, Duration)], line: &str) -> usize {
    parts
        .iter()
        .position(|(l, _)| l == line)
        .unwrap_or_else(|| panic!("no {line:?} in {parts:?}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_library_is_shown_part_by_part_and_from_the_saved_copy_next_time() {
    let fixture = Fixture::new("library").await;
    let yt = fixture.start().await;
    // As at the start: Home wants the same lists at the same time.
    let (parts, home) = join(read(&yt), yt.newest_likes()).await;
    assert_eq!(home.unwrap().len(), 3);

    let first = at(&parts, "liked Part 3");
    let whole = at(&parts, "liked Whole 15");
    let playlists = at(&parts, "playlists Whole 4 Some(1)");
    // Neither list waits for the other, nor the first songs for the last.
    assert!(first < playlists && playlists < whole, "{parts:?}");
    assert!(!parts.iter().any(|(line, _)| line.contains("Saved")));
    let asked = std::mem::take(&mut *lock(&fixture.log));
    for once in ["VLLM", "FEplaylist_aggregation", "visitor_id"] {
        let times = asked.iter().filter(|a| *a == once).count();
        assert_eq!(times, 1, "{once} in {asked:?}");
    }

    // The next start. The copies are written in the background: give them a moment.
    for _ in 0..100 {
        let list: Option<Vec<Song>> = fixture.store.personal(&saved_list_key(LIKED)).unwrap();
        let cards: Option<Vec<Card>> = fixture.store.personal(SAVED_PLAYLISTS).unwrap();
        if list.is_some() && cards.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let yt = fixture.start().await;
    let parts = read(&yt).await;
    for saved in ["liked Saved 15", "playlists Saved 4 None"] {
        let (_, after) = parts[at(&parts, saved)];
        assert!(after < LATENCY, "{saved} after {after:?}");
    }

    // Nothing is left once the account is gone.
    yt.forget_library().await;
    let yt = fixture.start().await;
    let parts = read(&yt).await;
    assert!(!parts.iter().any(|(line, _)| line.contains("Saved")));
    let _ = std::fs::remove_dir_all(&fixture.paths.config_dir);
}

#[tokio::test]
async fn saved_playlists_and_recaps_are_visible_but_only_mine_is_editable() {
    let fixture = Fixture::new("library-saved").await;
    let yt = fixture.start().await;
    let result = Mutex::new(None);
    let end = yt
        .library(|part| {
            if let LibraryPart::Playlists {
                cards,
                own,
                extent: Extent::Whole,
            } = part
            {
                *lock(&result) = Some((cards, own));
            }
        })
        .await;
    assert!(end.playlists.is_ok());
    let (cards, own) = result.into_inner().unwrap().unwrap();
    assert_eq!(own, Some(HashSet::from(["TV:VLPLmine".into()])));
    let ids: Vec<_> = cards.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "TV:VLPLmine",
            "TV:VLRDyear",
            "TV:VLPLsaved",
            "TV:VLRDseason"
        ]
    );
    assert_eq!(cards[2].subtitle, "Someone else");
    assert_eq!(cards[2].kind, CardKind::Playlist);
    assert_eq!(cards[1].title, "2026 Recap");
    assert_eq!(cards[3].title, "September–November Recap");
    for card in [&cards[1], &cards[3]] {
        assert_eq!(card.kind, CardKind::Recap);
        assert_eq!(card.subtitle, "Made for Lee");
        assert_eq!(card.thumbnail.as_deref(), Some("https://img.example/cover"));
    }
    let _ = std::fs::remove_dir_all(&fixture.paths.config_dir);
}

#[tokio::test]
async fn playlist_pages_pass_the_song_limit_and_stop_on_a_repeated_cursor() {
    let fixture = Fixture::new("library-many").await;
    let yt = fixture.start().await;
    for i in 0..=MAX_PAGES {
        let key = if i == 0 {
            "FEplaylist_aggregation".to_owned()
        } else {
            format!("cursor{i}")
        };
        let mut page = tv::tiles(&music_tile(&format!("PL{i}"), "Saved", "Lee"));
        page.continuation = Some(Continuation::Token(format!(
            "cursor{}",
            (i + 1).min(MAX_PAGES)
        )));
        yt.recent
            .get_or_ask(&key, async { Ok(page) })
            .await
            .unwrap();
    }
    let (cards, whole) = yt.account_playlists(|_| ()).await.unwrap();
    assert!(!whole);
    assert_eq!(
        cards
            .iter()
            .filter(|c| c.id == format!("TV:VLPL{MAX_PAGES}"))
            .count(),
        1
    );
    let _ = std::fs::remove_dir_all(&fixture.paths.config_dir);
}
