//! `WEB_REMIX` (and `ANDROID_MUSIC` lyrics) responses → [`super::model`].
//!
//! The parsers are tolerant: an item that cannot be understood is skipped, never an error,
//! because YouTube mixes new renderer types into old pages all the time.

use serde_json::Value;

use super::{
    json::{at, find, str_at, text, text_at, walk},
    model::{
        Account, Card, CardKind, Continuation, Feed, Item, LyricLine, Lyrics, Page, Radio, Shelf,
        Song,
    },
};

const SEPARATOR: &str = "•";
/// Words YouTube Music puts first in a byline to name the item type (en, tr, de).
const TYPE_WORDS: [&str; 7] = ["Song", "Video", "Şarkı", "Titel", "Album", "Single", "EP"];
/// How a play or view count ends (en, tr, de).
const COUNT_WORDS: [&str; 7] = [
    "plays",
    "views",
    "audience",
    "çalma",
    "görüntüleme",
    "Wiedergaben",
    "Aufrufe",
];

// ── Small pieces ────────────────────────────────────────────────────────────

/// "3:15" or "1:02:03" → seconds.
pub fn duration(s: &str) -> Option<u32> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    parts.iter().try_fold(0u32, |total, part| {
        let n: u32 = part.parse().ok()?;
        total.checked_mul(60)?.checked_add(n)
    })
}

fn page_type(endpoint: &Value) -> Option<&str> {
    str_at(
        endpoint,
        "/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
    )
}

fn card_kind(page_type: &str) -> Option<CardKind> {
    match page_type {
        "MUSIC_PAGE_TYPE_ALBUM" | "MUSIC_PAGE_TYPE_AUDIOBOOK" => Some(CardKind::Album),
        "MUSIC_PAGE_TYPE_PLAYLIST" => Some(CardKind::Playlist),
        "MUSIC_PAGE_TYPE_ARTIST"
        | "MUSIC_PAGE_TYPE_USER_CHANNEL"
        | "MUSIC_PAGE_TYPE_LIBRARY_ARTIST" => Some(CardKind::Artist),
        _ => None,
    }
}

/// The largest thumbnail below `value` (they are listed smallest first).
fn thumbnail(value: Option<&Value>) -> Option<String> {
    let list = find(value?, "thumbnails")?.as_array()?;
    let url = list.last()?.get("url")?.as_str()?;
    Some(if url.starts_with("//") {
        format!("https:{url}")
    } else {
        url.to_owned()
    })
}

fn is_explicit(item: &Value) -> bool {
    ["badges", "subtitleBadges"].iter().any(|key| {
        item.get(*key)
            .and_then(Value::as_array)
            .is_some_and(|badges| {
                badges.iter().any(|b| {
                    str_at(b, "/musicInlineBadgeRenderer/icon/iconType")
                        == Some("MUSIC_EXPLICIT_BADGE")
                })
            })
    })
}

#[derive(Default)]
struct Byline {
    artists: String,
    artist_id: Option<String>,
    album: String,
    album_id: Option<String>,
    duration_secs: Option<u32>,
}

/// Read "Artist & Artist • Album • 3:15" (with navigation links on the names).
fn byline(runs: &[Value]) -> Byline {
    let mut out = Byline::default();
    let mut unlinked = Vec::new();
    for segment in runs.split(|r| str_at(r, "/text").is_some_and(|t| t.trim() == SEPARATOR)) {
        let words: String = segment.iter().filter_map(|r| str_at(r, "/text")).collect();
        let words = words.trim();
        if words.is_empty() {
            continue;
        }
        let link = |kind: CardKind| {
            segment.iter().find_map(|r| {
                let endpoint = r.get("navigationEndpoint")?;
                (card_kind(page_type(endpoint)?) == Some(kind))
                    .then(|| str_at(endpoint, "/browseEndpoint/browseId"))
                    .flatten()
            })
        };
        if let Some(id) = link(CardKind::Artist) {
            out.artists = words.to_owned();
            out.artist_id = Some(id.to_owned());
        } else if let Some(id) = link(CardKind::Album) {
            out.album = words.to_owned();
            out.album_id = Some(id.to_owned());
        } else if let Some(secs) = duration(words) {
            out.duration_secs = Some(secs);
        } else {
            unlinked.push(words.to_owned());
        }
    }
    if out.artists.is_empty() {
        // Not every artist has a channel: take the first segment that is not a label, a
        // play count or a year.
        out.artists = unlinked
            .into_iter()
            .find(|s| {
                let year = s.len() == 4 && s.chars().all(|c| c.is_ascii_digit());
                let count = COUNT_WORDS.iter().any(|w| s.ends_with(w));
                !TYPE_WORDS.contains(&s.as_str()) && !year && !count
            })
            .unwrap_or_default();
    }
    out
}

fn song_from(video_id: &str, title: String, line: Byline) -> Song {
    Song {
        video_id: video_id.to_owned(),
        title,
        artists: line.artists,
        artist_id: line.artist_id,
        album: line.album,
        album_id: line.album_id,
        duration_secs: line.duration_secs,
        thumbnail: None,
        explicit: false,
    }
}

// ── Item renderers ──────────────────────────────────────────────────────────

fn flex_column(item: &Value, index: usize) -> Option<&Value> {
    at(
        item,
        &format!("/flexColumns/{index}/musicResponsiveListItemFlexColumnRenderer/text"),
    )
}

/// `musicResponsiveListItemRenderer`: a row in a list (song, or a link to a page).
pub fn list_item(item: &Value) -> Option<Item> {
    let title = flex_column(item, 0).and_then(text)?;
    let art = thumbnail(item.get("thumbnail"));

    if let Some(endpoint) = item.get("navigationEndpoint")
        && let Some(kind) = page_type(endpoint).and_then(card_kind)
        && let Some(id) = str_at(endpoint, "/browseEndpoint/browseId")
    {
        return Some(Item::Card(Card {
            id: id.to_owned(),
            title,
            subtitle: flex_column(item, 1).and_then(text).unwrap_or_default(),
            thumbnail: art,
            kind,
        }));
    }

    let video_id = str_at(item, "/playlistItemData/videoId")
        .or_else(|| {
            str_at(
                item,
                "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/videoId",
            )
        })
        .or_else(|| {
            str_at(
                item,
                "/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/videoId",
            )
        })?;

    // Columns 1.. together form the byline; put separators between them.
    let mut runs = Vec::new();
    let columns = item.get("flexColumns").and_then(Value::as_array)?.len();
    for column in 1..columns {
        if let Some(more) = flex_column(item, column)
            .and_then(|t| t.get("runs"))
            .and_then(Value::as_array)
        {
            if !runs.is_empty() {
                runs.push(serde_json::json!({ "text": SEPARATOR }));
            }
            runs.extend(more.iter().cloned());
        }
    }
    let mut song = song_from(video_id, title, byline(&runs));
    if let Some(fixed) = at(
        item,
        "/fixedColumns/0/musicResponsiveListItemFixedColumnRenderer/text",
    )
    .and_then(text)
    {
        song.duration_secs = duration(&fixed).or(song.duration_secs);
    }
    song.thumbnail = art;
    song.explicit = is_explicit(item);
    Some(Item::Song(song))
}

/// `musicTwoRowItemRenderer`: a tile in a carousel or grid.
pub fn two_row(item: &Value) -> Option<Item> {
    let title = item.get("title").and_then(text)?;
    let subtitle = text_at(item, "/subtitle");
    let art = thumbnail(item.get("thumbnailRenderer"));
    let endpoint = item.get("navigationEndpoint")?;

    if let Some(video_id) = str_at(endpoint, "/watchEndpoint/videoId") {
        let runs = at(item, "/subtitle/runs")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let mut song = song_from(video_id, title, byline(runs));
        song.thumbnail = art;
        song.explicit = is_explicit(item);
        return Some(Item::Song(song));
    }
    let (id, kind) = if let Some(id) = str_at(endpoint, "/watchPlaylistEndpoint/playlistId") {
        (format!("RD:{id}"), CardKind::Playlist)
    } else {
        let kind = card_kind(page_type(endpoint)?)?;
        (
            str_at(endpoint, "/browseEndpoint/browseId")?.to_owned(),
            kind,
        )
    };
    Some(Item::Card(Card {
        id,
        title,
        subtitle,
        thumbnail: art,
        kind,
    }))
}

/// `playlistPanelVideoRenderer`: a row of the watch queue.
fn panel_video(item: &Value) -> Option<Song> {
    let video_id = str_at(item, "/videoId")?;
    let title = item.get("title").and_then(text)?;
    let runs = at(item, "/longBylineText/runs")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let mut song = song_from(video_id, title, byline(runs));
    song.duration_secs = duration(&text_at(item, "/lengthText")).or(song.duration_secs);
    song.thumbnail = thumbnail(item.get("thumbnail"));
    song.explicit = is_explicit(item);
    Some(song)
}

/// Every list item and tile below `value`, in order.
fn items(value: &Value) -> Vec<Item> {
    let mut out = Vec::new();
    walk(value, &mut |key, v| {
        let item = match key {
            "musicResponsiveListItemRenderer" => list_item(v),
            "musicTwoRowItemRenderer" => two_row(v),
            _ => return false,
        };
        out.extend(item);
        true
    });
    out
}

fn songs(value: &Value) -> Vec<Song> {
    items(value)
        .into_iter()
        .filter_map(|i| match i {
            Item::Song(s) => Some(s),
            Item::Card(_) => None,
        })
        .collect()
}

// ── Continuations ───────────────────────────────────────────────────────────

/// `continuationItemRenderer` token or `continuations[0].next…ContinuationData` of `value`.
fn continuation(value: &Value) -> Option<Continuation> {
    let legacy = value
        .get("continuations")
        .and_then(|c| c.get(0))
        .and_then(|c| find(c, "continuation"))
        .and_then(Value::as_str)
        .map(|c| Continuation::Legacy(c.to_owned()));
    let token = || {
        let item = find(value, "continuationItemRenderer")?;
        find(item, "token")
            .and_then(Value::as_str)
            .map(|t| Continuation::Token(t.to_owned()))
    };
    legacy.or_else(token)
}

// ── Pages ───────────────────────────────────────────────────────────────────

fn shelf(key: &str, value: &Value) -> Option<Shelf> {
    let (title, strapline) = match key {
        "musicCarouselShelfRenderer" | "musicImmersiveCarouselShelfRenderer" => {
            let header = find(
                value.get("header")?,
                "musicCarouselShelfBasicHeaderRenderer",
            )?;
            (text_at(header, "/title"), text_at(header, "/strapline"))
        }
        "musicShelfRenderer" | "gridRenderer" => (text_at(value, "/title"), String::new()),
        _ => return None,
    };
    let items = items(value);
    (!items.is_empty()).then_some(Shelf {
        title,
        strapline,
        items,
        personal: false,
        ..Shelf::default()
    })
}

fn shelves(value: &Value) -> Vec<Shelf> {
    let mut out = Vec::new();
    walk(value, &mut |key, v| {
        if matches!(
            key,
            "musicCarouselShelfRenderer"
                | "musicImmersiveCarouselShelfRenderer"
                | "musicShelfRenderer"
                | "gridRenderer"
        ) {
            out.extend(shelf(key, v));
            true
        } else {
            false
        }
    });
    out
}

/// Home / Explore, first response or continuation.
pub fn feed(root: &Value) -> Feed {
    let list = find(root, "sectionListRenderer").or_else(|| find(root, "sectionListContinuation"));
    Feed {
        shelves: shelves(root),
        continuation: list
            .and_then(|l| l.get("continuations"))
            .and_then(|c| c.get(0))
            .and_then(|c| find(c, "continuation"))
            .and_then(Value::as_str)
            .map(|c| Continuation::Legacy(c.to_owned())),
    }
}

/// Search results in ranking order: songs and links to albums, artists and playlists.
pub fn search(root: &Value) -> Vec<Item> {
    let mut out = Vec::new();
    walk(root, &mut |key, v| match key {
        "musicCardShelfRenderer" => {
            out.extend(top_result(v));
            // The rows under the top result are ordinary list items.
            if let Some(rows) = v.get("contents") {
                let owner = text_at(v, "/title");
                out.extend(items(rows).into_iter().map(|mut item| {
                    if let Item::Song(song) = &mut item
                        && song.artists.is_empty()
                    {
                        song.artists.clone_from(&owner);
                    }
                    item
                }));
            }
            true
        }
        "musicResponsiveListItemRenderer" => {
            out.extend(list_item(v));
            true
        }
        _ => false,
    });
    out
}

fn top_result(card: &Value) -> Option<Item> {
    let title = card.get("title").and_then(text)?;
    let endpoint = at(card, "/title/runs/0/navigationEndpoint")?;
    let art = thumbnail(card.get("thumbnail"));
    if let Some(video_id) = str_at(endpoint, "/watchEndpoint/videoId") {
        let runs = at(card, "/subtitle/runs")
            .and_then(Value::as_array)
            .map_or(&[][..], Vec::as_slice);
        let mut song = song_from(video_id, title, byline(runs));
        song.thumbnail = art;
        return Some(Item::Song(song));
    }
    Some(Item::Card(Card {
        id: str_at(endpoint, "/browseEndpoint/browseId")?.to_owned(),
        title,
        subtitle: text_at(card, "/subtitle"),
        thumbnail: art,
        kind: card_kind(page_type(endpoint)?)?,
    }))
}

fn join_non_empty(parts: impl IntoIterator<Item = String>) -> String {
    parts
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" • ")
}

/// An album, playlist or artist page. `browse_id` tells which one was asked for.
pub fn page(root: &Value, browse_id: &str) -> Page {
    let mut page = Page::default();
    let header = [
        "musicResponsiveHeaderRenderer",
        "musicImmersiveHeaderRenderer",
        "musicVisualHeaderRenderer",
        "musicDetailHeaderRenderer",
    ]
    .iter()
    .find_map(|k| find(root, k));

    let mut artist = String::new();
    let mut artist_id = None;
    if let Some(h) = header {
        page.title = text_at(h, "/title");
        artist = text_at(h, "/straplineTextOne");
        artist_id = str_at(
            h,
            "/straplineTextOne/runs/0/navigationEndpoint/browseEndpoint/browseId",
        )
        .map(str::to_owned);
        page.subtitle = join_non_empty([
            artist.clone(),
            text_at(h, "/subtitle"),
            text_at(h, "/secondSubtitle"),
            text_at(h, "/monthlyListenerCount"),
        ]);
        page.description = h
            .get("description")
            .map(|d| {
                text(d).unwrap_or_else(|| find(d, "description").and_then(text).unwrap_or_default())
            })
            .unwrap_or_default();
        page.thumbnail = thumbnail(h.get("thumbnail").or_else(|| h.get("foregroundThumbnail")));
    }
    page.is_artist = browse_id.starts_with("UC");
    let is_album = browse_id.starts_with("MPRE");

    walk(root, &mut |key, v| match key {
        "musicPlaylistShelfRenderer" => {
            page.songs.extend(songs(v));
            page.continuation = continuation(v);
            true
        }
        // The album track list, or an artist's "Top songs".
        "musicShelfRenderer" if page.songs.is_empty() => {
            page.songs = songs(v);
            if page.songs.is_empty() {
                page.shelves.extend(shelf(key, v));
            }
            true
        }
        "musicCarouselShelfRenderer" | "musicShelfRenderer" | "gridRenderer" => {
            page.shelves.extend(shelf(key, v));
            true
        }
        _ => false,
    });

    if is_album {
        // Album rows carry neither artwork nor album, and often no artist.
        for song in &mut page.songs {
            if song.artists.is_empty() {
                song.artists.clone_from(&artist);
                song.artist_id.clone_from(&artist_id);
            }
            song.album.clone_from(&page.title);
            song.album_id = Some(browse_id.to_owned());
            if song.thumbnail.is_none() {
                song.thumbnail.clone_from(&page.thumbnail);
            }
        }
    }
    page
}

/// More rows of a long playlist.
pub fn more_songs(root: &Value) -> (Vec<Song>, Option<Continuation>) {
    let next = find(root, "musicPlaylistShelfContinuation")
        .and_then(continuation)
        .or_else(|| continuation(root));
    (songs(root), next)
}

/// Whether a queue row is the album's audio rather than a music video.
fn is_album_audio(row: &Value) -> bool {
    let kind = "/navigationEndpoint/watchEndpoint/watchEndpointMusicSupportedConfigs\
                /watchEndpointMusicConfig/musicVideoType";
    str_at(row, kind) == Some("MUSIC_VIDEO_TYPE_ATV")
}

/// A wrapper offers the audio and the video version of a song: the album audio if either is
/// that, else the primary one.
fn preferred_version(wrapper: &Value) -> Option<&Value> {
    let primary = at(wrapper, "/primaryRenderer/playlistPanelVideoRenderer")?;
    if is_album_audio(primary) {
        return Some(primary);
    }
    let audio = wrapper
        .get("counterpart")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| at(c, "/counterpartRenderer/playlistPanelVideoRenderer"))
        .find(|row| is_album_audio(row));
    Some(audio.unwrap_or(primary))
}

/// A watch queue: first `next` response or a continuation of it.
pub fn radio(root: &Value) -> Radio {
    let Some(panel) =
        find(root, "playlistPanelRenderer").or_else(|| find(root, "playlistPanelContinuation"))
    else {
        return Radio::default();
    };
    let mut songs = Vec::new();
    let mut automix = None;
    walk(panel, &mut |key, v| match key {
        // One of the two versions only.
        "playlistPanelVideoWrapperRenderer" => {
            songs.extend(preferred_version(v).and_then(panel_video));
            true
        }
        "playlistPanelVideoRenderer" => {
            songs.extend(panel_video(v));
            true
        }
        // The "Autoplay" preview is not part of the queue, but names what would play next.
        "automixPreviewVideoRenderer" => {
            automix = find(v, "watchPlaylistEndpoint")
                .and_then(|e| str_at(e, "/playlistId"))
                .map(str::to_owned);
            true
        }
        _ => false,
    });
    Radio {
        songs,
        continuation: continuation(panel),
        automix,
    }
}

// ── Account ─────────────────────────────────────────────────────────────────

fn account_from(value: &Value) -> Option<Account> {
    let name = text_at(value, "/accountName");
    (!name.is_empty()).then(|| Account {
        name,
        avatar: thumbnail(value.get("accountPhoto")),
    })
}

/// The signed-in account in an `account/account_menu` response (`WEB_REMIX` or TV), or the
/// selected one of TV's `account/accounts_list`.
pub fn account(root: &Value) -> Option<Account> {
    let mut found = None;
    walk(root, &mut |key, v| {
        let candidate = match key {
            "activeAccountHeaderRenderer" => true,
            "accountItem" | "accountItemRenderer" => {
                v.get("isSelected").and_then(Value::as_bool) == Some(true)
            }
            _ => return false,
        };
        if candidate && found.is_none() {
            found = account_from(v);
        }
        true
    });
    found
}

// ── Lyrics ──────────────────────────────────────────────────────────────────

/// The browse id of the "Lyrics" tab in a `next` response.
pub fn lyrics_tab(root: &Value) -> Option<String> {
    tab(root, "MUSIC_PAGE_TYPE_TRACK_LYRICS")
}

/// The browse id of the "Related" tab in a `next` response.
pub fn related_tab(root: &Value) -> Option<String> {
    tab(root, "MUSIC_PAGE_TYPE_TRACK_RELATED")
}

fn tab(root: &Value, wanted: &str) -> Option<String> {
    let mut id = None;
    walk(root, &mut |key, v| {
        if key != "browseEndpoint" || id.is_some() {
            return false;
        }
        let kind = str_at(
            v,
            "/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
        );
        if kind == Some(wanted) {
            id = str_at(v, "/browseId").map(str::to_owned);
        }
        true
    });
    id
}

/// Time-synced lyrics (`ANDROID_MUSIC` browse response).
pub fn timed_lyrics(root: &Value) -> Option<Lyrics> {
    let data = find(root, "timedLyricsData")?.as_array()?;
    let lines: Vec<LyricLine> = data
        .iter()
        .filter_map(|line| {
            let start = find(line, "startTimeMilliseconds")?;
            let start_ms = start
                .as_str()
                .and_then(|s| s.parse().ok())
                .or_else(|| start.as_u64().and_then(|n| u32::try_from(n).ok()))?;
            Some(LyricLine {
                start_ms: Some(start_ms),
                text: str_at(line, "/lyricLine")?.to_owned(),
            })
        })
        .collect();
    let source = find(root, "sourceMessage")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    (!lines.is_empty()).then_some(Lyrics { lines, source })
}

/// Plain lyrics (`WEB_REMIX` browse response).
pub fn plain_lyrics(root: &Value) -> Option<Lyrics> {
    let shelf = find(root, "musicDescriptionShelfRenderer")?;
    let body = shelf.get("description").and_then(text)?;
    let lines: Vec<LyricLine> = body
        .lines()
        .map(|l| LyricLine {
            start_ms: None,
            text: l.trim_end().to_owned(),
        })
        .collect();
    (!lines.is_empty()).then(|| Lyrics {
        lines,
        source: text_at(shelf, "/footer"),
    })
}

#[cfg(test)]
mod tests;
