//! `TVHTML5` responses (the account's library and recommendations). The TV app draws "tiles";
//! some lists still use the older video / playlist renderers, so both are accepted wherever they
//! appear.

use std::collections::{BTreeMap, HashSet};

use serde_json::Value;

use super::{
    json::{at, find, str_at, text, text_at, walk},
    model::{Card, CardKind, Continuation, Item, Shelf, Song, account_playlist_card},
    parse::{self, duration},
};

#[derive(Debug, Default, PartialEq)]
pub struct Tiles {
    pub songs: Vec<Song>,
    pub playlists: Vec<Card>,
    pub continuation: Option<Continuation>,
}

fn thumbnail(value: Option<&Value>) -> Option<String> {
    let list = find(value?, "thumbnails")?.as_array()?;
    list.last()?.get("url")?.as_str().map(str::to_owned)
}

/// Auto-generated artist channels are called "Name - Topic".
fn artist_name(channel: &str) -> String {
    channel
        .strip_suffix(" - Topic")
        .unwrap_or(channel)
        .to_owned()
}

fn playlist_card(id: &str, title: String, subtitle: String, thumbnail: Option<String>) -> Card {
    // A saved automatic Recap may also arrive outside the listening review.
    let recap = !id.trim_start_matches("VL").starts_with("PL")
        && title.split_whitespace().any(|word| {
            matches!(
                word.to_lowercase().as_str(),
                "recap" | "rückblick" | "özeti"
            )
        });
    Card {
        id: account_playlist_card(id),
        title,
        subtitle,
        thumbnail,
        kind: if recap {
            CardKind::Recap
        } else {
            CardKind::Playlist
        },
    }
}

fn tile(tile: &Value, out: &mut Tiles) {
    let Some(meta) = at(tile, "/metadata/tileMetadataRenderer") else {
        return;
    };
    let title = text_at(meta, "/title");
    if title.is_empty() {
        return;
    }
    // The text lines under the title: first the channel, then counts and ages.
    let mut lines = Vec::new();
    if let Some(list) = meta.get("lines") {
        walk(list, &mut |key, v| {
            if key == "text" {
                lines.extend(text(v).filter(|t| !t.is_empty() && t != "•"));
                true
            } else {
                false
            }
        });
    }
    let art = thumbnail(at(tile, "/header/tileHeaderRenderer"));
    let kind = str_at(tile, "/contentType").unwrap_or_default();
    let browse = str_at(tile, "/onSelectCommand/browseEndpoint/browseId");
    let playlist_id = browse
        .filter(|id| id.starts_with("VL"))
        .or_else(|| str_at(tile, "/onSelectCommand/watchPlaylistEndpoint/playlistId"))
        .or_else(|| {
            (kind == "TILE_CONTENT_TYPE_PLAYLIST")
                .then(|| str_at(tile, "/contentId"))
                .flatten()
        });
    if let Some(id) = playlist_id {
        out.playlists
            .push(playlist_card(id, title, lines.join(" • "), art));
        return;
    }
    let video_id = str_at(tile, "/onSelectCommand/watchEndpoint/videoId").or_else(|| {
        (kind == "TILE_CONTENT_TYPE_VIDEO")
            .then(|| str_at(tile, "/contentId"))
            .flatten()
    });
    let Some(video_id) = video_id else { return };
    let length = find(tile, "thumbnailOverlayTimeStatusRenderer")
        .map(|o| text_at(o, "/text"))
        .unwrap_or_default();
    out.songs.push(Song {
        video_id: video_id.to_owned(),
        title,
        artists: lines.first().map(|l| artist_name(l)).unwrap_or_default(),
        duration_secs: duration(&length),
        thumbnail: art,
        ..Song::default()
    });
}

fn video(item: &Value, out: &mut Tiles) {
    let Some(video_id) = str_at(item, "/videoId") else {
        return;
    };
    let title = text_at(item, "/title");
    if title.is_empty() {
        return;
    }
    let duration_secs = str_at(item, "/lengthSeconds")
        .and_then(|s| s.parse().ok())
        .or_else(|| duration(&text_at(item, "/lengthText")));
    out.songs.push(Song {
        video_id: video_id.to_owned(),
        title,
        artists: artist_name(&text_at(item, "/shortBylineText")),
        duration_secs,
        thumbnail: thumbnail(item.get("thumbnail")),
        ..Song::default()
    });
}

pub fn tiles(root: &Value) -> Tiles {
    let mut out = Tiles::default();
    walk(root, &mut |key, v| match key {
        "musicCarouselShelfRenderer" | "shelfRenderer" => {
            let title = if key == "shelfRenderer" {
                text_at(v, "/title")
            } else {
                text_at(v, "/header/musicCarouselShelfBasicHeaderRenderer/title")
            };
            if !matches!(
                title.to_lowercase().as_str(),
                "recaps"
                    | "your recaps"
                    | "özetler"
                    | "özetlerin"
                    | "rückblicke"
                    | "deine rückblicke"
            ) {
                return false;
            }
            // The shelf can supply the context when its cards say only the year or season.
            let mut shelf = tiles(v);
            for card in &mut shelf.playlists {
                card.kind = CardKind::Recap;
            }
            out.playlists.extend(shelf.playlists);
            out.songs.extend(shelf.songs);
            if shelf.continuation.is_some() {
                out.continuation = shelf.continuation;
            }
            true
        }
        "tileRenderer" => {
            tile(v, &mut out);
            true
        }
        "playlistVideoRenderer" | "gridVideoRenderer" | "compactVideoRenderer" => {
            video(v, &mut out);
            true
        }
        "musicTwoRowItemRenderer" | "musicResponsiveListItemRenderer" => {
            let parsed = if key == "musicTwoRowItemRenderer" {
                parse::two_row(v)
            } else {
                parse::list_item(v)
            };
            if let Some(Item::Card(card)) = parsed
                && card.kind == CardKind::Playlist
            {
                let id = card.id.strip_prefix("RD:").unwrap_or(&card.id);
                out.playlists
                    .push(playlist_card(id, card.title, card.subtitle, card.thumbnail));
            }
            true
        }
        "gridPlaylistRenderer" | "compactPlaylistRenderer" | "playlistRenderer" => {
            if let Some(id) = str_at(v, "/playlistId") {
                out.playlists.push(playlist_card(
                    id,
                    text_at(v, "/title"),
                    v.get("shortBylineText")
                        .and_then(text)
                        .unwrap_or_else(|| text_at(v, "/videoCountText")),
                    thumbnail(v.get("thumbnail")),
                ));
            }
            true
        }
        "nextContinuationData" => {
            if let Some(token) = str_at(v, "/continuation") {
                out.continuation = Some(Continuation::Token(token.to_owned()));
            }
            true
        }
        "continuationCommand" => {
            if let Some(token) = str_at(v, "/token") {
                out.continuation = Some(Continuation::Token(token.to_owned()));
            }
            true
        }
        _ => false,
    });
    out
}

/// The playlists of a `playlist/get_add_to_playlist` answer, as tile ids: the account's own.
/// `None` when it names none, which is more likely a layout not known here than an account
/// without playlists.
pub fn add_to_options(root: &Value) -> Option<HashSet<String>> {
    let mut found = HashSet::new();
    walk(root, &mut |key, v| {
        let option =
            key == "playlistAddToOptionRenderer" || v.get("containsSelectedVideos").is_some();
        if option
            && v.get("isEditable").and_then(Value::as_bool) != Some(false)
            && let Some(id) = str_at(v, "/playlistId")
        {
            found.insert(account_playlist_card(id));
        }
        false
    });
    (!found.is_empty()).then_some(found)
}

/// Marks YouTube puts on music: official artists and audio-only releases.
const MUSIC_BADGES: [&str; 3] = ["OFFICIAL_ARTIST", "VERIFIED_ARTIST", "AUDIO_BADGE"];
/// What labels write in the titles of their uploads, for tiles without any mark.
const MUSIC_TITLES: [&str; 5] = [
    "official music video",
    "official audio",
    "official lyric",
    "official video)",
    "official video]",
];

/// Whether a tile of the general (not music-only) Home is music: a mix, an album, something by
/// an artist channel, or an upload that calls itself a release.
fn is_music(tile: &Value) -> bool {
    let playlist = [
        "/contentId",
        "/onSelectCommand/browseEndpoint/browseId",
        "/onSelectCommand/watchEndpoint/playlistId",
        "/onSelectCommand/watchPlaylistEndpoint/playlistId",
    ]
    .iter()
    .filter_map(|pointer| str_at(tile, pointer))
    .any(|id| {
        let id = id.strip_prefix("VL").unwrap_or(id);
        // Mix ids start with "RD", generated albums with "OLAK5uy_". Video ids are 11 long.
        id.len() > 11 && (id.starts_with("RD") || id.starts_with("OLAK5uy_"))
    });
    if playlist {
        return true;
    }
    let title = text_at(tile, "/metadata/tileMetadataRenderer/title").to_lowercase();
    if MUSIC_TITLES.iter().any(|mark| title.contains(mark)) {
        return true;
    }
    let mut artist_channel = false;
    walk(tile, &mut |key, v| {
        if key == "text" {
            artist_channel |=
                text(v).is_some_and(|t| t.ends_with(" - Topic") || t.ends_with("VEVO"));
        }
        false
    });
    artist_channel || {
        let raw = tile.to_string();
        MUSIC_BADGES.iter().any(|badge| raw.contains(badge))
    }
}

/// A mix cannot be listed like a playlist, only played (`RD:`). The curated `RDCLAK…` lists can.
fn as_mix(mut card: Card) -> Card {
    if let Some(id) = card.id.strip_prefix("TV:VL")
        && id.starts_with("RD")
        && !id.starts_with("RDCLAK")
    {
        card.id = format!("RD:{id}");
    }
    card
}

fn shelf_items(shelf: &Value, music_only: bool) -> Vec<Item> {
    let mut found = Tiles::default();
    if music_only {
        walk(shelf, &mut |key, v| {
            if key == "tileRenderer" {
                if is_music(v) {
                    tile(v, &mut found);
                }
                true
            } else {
                false
            }
        });
    } else {
        found = tiles(shelf);
    }
    let cards = found.playlists.into_iter().map(as_mix).map(Item::Card);
    found
        .songs
        .into_iter()
        .map(Item::Song)
        .chain(cards)
        .collect()
}

/// The titled rows of a TV browse page, and how to get more rows. With `music_only`, anything
/// that does not look like music is left out.
pub fn shelves(root: &Value, music_only: bool) -> (Vec<Shelf>, Option<Continuation>) {
    let mut out = Vec::new();
    walk(root, &mut |key, v| {
        if key != "shelfRenderer" {
            return false;
        }
        let items = shelf_items(v, music_only);
        if !items.is_empty() {
            let title = [
                "/headerRenderer/shelfHeaderRenderer/title",
                "/headerRenderer/shelfHeaderRenderer/avatarLockup/avatarLockupRenderer/title",
                "/title",
            ]
            .iter()
            .map(|pointer| text_at(v, pointer))
            .find(|title| !title.is_empty())
            .unwrap_or_default();
            out.push(Shelf {
                title,
                strapline: String::new(),
                items,
                personal: true,
                ..Shelf::default()
            });
        }
        true
    });
    // The rows' own continuations scroll sideways; only the page's list gives more rows.
    let more = find(root, "sectionListRenderer")
        .or_else(|| find(root, "sectionListContinuation"))
        .and_then(|list| list.pointer("/continuations/0/nextContinuationData/continuation"))
        .and_then(Value::as_str)
        .map(|token| Continuation::Token(token.to_owned()));
    (out, more)
}

/// An API constant such as `TILE_CONTENT_TYPE_VIDEO`: never anything of the account's.
fn is_constant(s: &str) -> bool {
    s.contains('_')
        && s.bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// The renderers a page is made of, the kinds and badges of its tiles and what selecting them
/// does, with how often each occurs. Only the API's own names: for finding out why a page gave no
/// rows without logging anything of the account's.
pub fn outline(root: &Value) -> String {
    let mut counts = BTreeMap::<String, usize>::new();
    walk(root, &mut |key, v| {
        let mut count = |name: String| *counts.entry(name).or_default() += 1;
        if key.ends_with("Renderer") {
            count(key.to_owned());
        } else if matches!(key, "contentType" | "style" | "iconType") {
            if let Some(name) = v.as_str().filter(|s| is_constant(s)) {
                count(name.to_owned());
            }
        } else if key == "onSelectCommand"
            && let Some(command) = v.as_object()
        {
            for name in command.keys() {
                count(format!("onSelectCommand.{name}"));
            }
        }
        false
    });
    if counts.is_empty() {
        return "no renderers".to_owned();
    }
    let parts: Vec<String> = counts.iter().map(|(k, n)| format!("{k}×{n}")).collect();
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn reads_tiles_and_older_renderers() {
        let root = json!({"contents": [
            {"tileRenderer": {
                "contentType": "TILE_CONTENT_TYPE_VIDEO",
                "contentId": "vid00000001",
                "header": {"tileHeaderRenderer": {
                    "thumbnail": {"thumbnails": [{"url": "https://img.example/a"}]},
                    "thumbnailOverlays": [{"thumbnailOverlayTimeStatusRenderer": {"text": {"simpleText": "2:05"}}}]
                }},
                "metadata": {"tileMetadataRenderer": {
                    "title": {"simpleText": "Song"},
                    "lines": [{"lineRenderer": {"items": [
                        {"lineItemRenderer": {"text": {"runs": [{"text": "Nil Aras - Topic"}]}}}
                    ]}}]
                }}
            }},
            {"tileRenderer": {
                "onSelectCommand": {"browseEndpoint": {"browseId": "VLPLmine"}},
                "metadata": {"tileMetadataRenderer": {"title": {"simpleText": "Mine"}}}
            }},
            {"playlistVideoRenderer": {
                "videoId": "vid00000002",
                "title": {"runs": [{"text": "Older"}]},
                "lengthSeconds": "61"
            }},
            {"gridPlaylistRenderer": {"playlistId": "PLother", "title": {"simpleText": "Other"}}},
        ], "continuations": [{"nextContinuationData": {"continuation": "NEXT"}}]});
        let tiles = tiles(&root);
        assert_eq!(tiles.songs.len(), 2);
        assert_eq!(tiles.songs[0].artists, "Nil Aras");
        assert_eq!(tiles.songs[0].duration_secs, Some(125));
        assert_eq!(tiles.songs[1].duration_secs, Some(61));
        let ids: Vec<&str> = tiles.playlists.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["TV:VLPLmine", "TV:VLPLother"]);
        assert_eq!(tiles.continuation, Some(Continuation::Token("NEXT".into())));
    }

    fn named(title: &str, content_id: &str, kind: &str, channel: &str) -> Value {
        json!({"tileRenderer": {
            "contentType": kind,
            "contentId": content_id,
            "metadata": {"tileMetadataRenderer": {
                "title": {"simpleText": title},
                "lines": [{"lineRenderer": {"items": [
                    {"lineItemRenderer": {"text": {"simpleText": channel}}}
                ]}}]
            }}
        }})
    }

    #[test]
    fn a_recap_shelf_marks_only_its_own_playlists() {
        let playlist = |id, title| named(title, id, "TILE_CONTENT_TYPE_PLAYLIST", "Made for Lee");
        let root = json!({"contents": [
            {"shelfRenderer": {"title": {"simpleText": "Your Recaps"}, "content": [
                playlist("RDannual", "2026"), playlist("RDseason", "September–November")
            ]}},
            playlist("PLsaved", "My Recap"),
            playlist("RDautomatic", "2025 Recap")
        ]});
        let cards = tiles(&root).playlists;
        assert_eq!(cards.len(), 4);
        assert_eq!(cards[0].kind, CardKind::Recap);
        assert_eq!(cards[1].kind, CardKind::Recap);
        assert_eq!(cards[2].kind, CardKind::Playlist);
        assert_eq!(cards[3].kind, CardKind::Recap);
    }

    #[test]
    fn only_the_accounts_playlists_can_be_added_to() {
        let root = json!({"contents": [{"addToPlaylistRenderer": {"playlists": [
            {"playlistAddToOptionRenderer": {"playlistId": "PLmine", "containsSelectedVideos": "NONE"}},
            {"otherOptionRenderer": {"playlistId": "PLtoo", "containsSelectedVideos": "ALL"}},
            {"playlistAddToOptionRenderer": {"playlistId": "PLfollowed", "isEditable": false}},
            {"playlistAddToOptionRenderer": {"playlistId": "WL"}},
        ]}}], "playlistId": "PLelsewhere"});
        let own = add_to_options(&root).unwrap();
        let mut own: Vec<&str> = own.iter().map(String::as_str).collect();
        own.sort_unstable();
        assert_eq!(own, ["TV:VLPLmine", "TV:VLPLtoo", "TV:VLWL"]);
        assert_eq!(add_to_options(&json!({"contents": []})), None);
    }

    #[test]
    fn outlines_a_page_by_renderer_names_only() {
        let root = json!({"a": {"gridRenderer": {"items": [
            {"tileRenderer": {"title": "private"}},
            {"tileRenderer": {}}
        ]}}});
        assert_eq!(outline(&root), "gridRenderer×1 tileRenderer×2");
        let tile = json!({"tileRenderer": {
            "contentType": "TILE_CONTENT_TYPE_VIDEO",
            "style": "Not a constant",
            "onSelectCommand": {"watchEndpoint": {"videoId": "private0001"}}
        }});
        assert_eq!(
            outline(&tile),
            "TILE_CONTENT_TYPE_VIDEO×1 onSelectCommand.watchEndpoint×1 tileRenderer×1"
        );
        assert_eq!(outline(&json!({})), "no renderers");
    }

    #[test]
    fn reads_recommendation_rows_and_can_keep_only_music() {
        let video = "TILE_CONTENT_TYPE_VIDEO";
        let list = "TILE_CONTENT_TYPE_PLAYLIST";
        let root = json!({"contents": {"sectionListRenderer": {
            "contents": [
                {"shelfRenderer": {
                    "headerRenderer": {"shelfHeaderRenderer": {"title": {"simpleText": "For you"}}},
                    "content": {"horizontalListRenderer": {
                        "items": [
                            named("A mix", "RDMMvid00000001", list, "Mix"),
                            named("Curated", "RDCLAK5uy_abc", list, "YouTube Music"),
                            named("A song", "vid00000001", video, "Nil Aras - Topic"),
                            named("A talk show", "vid00000002", video, "Some Channel"),
                        ],
                        "continuations": [{"nextContinuationData": {"continuation": "SIDEWAYS"}}]
                    }}
                }},
                {"shelfRenderer": {
                    "title": {"runs": [{"text": "News"}]},
                    "content": {"horizontalListRenderer": {"items": [
                        named("Headlines", "vid00000003", video, "News Desk")
                    ]}}
                }}
            ],
            "continuations": [{"nextContinuationData": {"continuation": "DOWN"}}]
        }}});

        let (music, more) = shelves(&root, true);
        assert_eq!(more, Some(Continuation::Token("DOWN".into())));
        assert_eq!(music.len(), 1);
        assert_eq!(music[0].title, "For you");
        assert!(music[0].personal);
        let ids: Vec<&str> = music[0]
            .items
            .iter()
            .map(|item| match item {
                Item::Song(song) => song.video_id.as_str(),
                Item::Card(card) => card.id.as_str(),
            })
            .collect();
        assert_eq!(
            ids,
            ["vid00000001", "RD:RDMMvid00000001", "TV:VLRDCLAK5uy_abc"]
        );

        let (all, _) = shelves(&root, false);
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].items.len(), 4);
        assert_eq!(all[1].title, "News");
    }

    /// A tile as on the TV Home: a video with a duration, two text lines and perhaps a badge.
    fn home_tile(video_id: &str, title: &str, channel: &str, badge: Option<&str>) -> Value {
        let mut first = vec![json!({"lineItemRenderer": {"text": {"simpleText": channel}}})];
        if let Some(style) = badge {
            first.push(
                json!({"lineItemRenderer": {"badge": {"metadataBadgeRenderer": {
                    "style": style
                }}}}),
            );
        }
        json!({"tileRenderer": {
            "contentType": "TILE_CONTENT_TYPE_VIDEO",
            "contentId": video_id,
            "onSelectCommand": {"watchEndpoint": {"videoId": video_id}},
            "header": {"tileHeaderRenderer": {
                "thumbnail": {"thumbnails": [{"url": "https://img.example/t"}]},
                "thumbnailOverlays": [{"thumbnailOverlayTimeStatusRenderer": {
                    "text": {"simpleText": "3:00"}
                }}]
            }},
            "metadata": {"tileMetadataRenderer": {
                "title": {"simpleText": title},
                "lines": [
                    {"lineRenderer": {"items": first}},
                    {"lineRenderer": {"items": [
                        {"lineItemRenderer": {"text": {"simpleText": "10 views"}}}
                    ]}}
                ]
            }}
        }})
    }

    #[test]
    fn keeps_the_music_of_the_tv_home() {
        let tiles = [
            home_tile(
                "vid00000001",
                "Evening",
                "Nil Aras",
                Some("BADGE_STYLE_TYPE_VERIFIED_ARTIST"),
            ),
            home_tile(
                "vid00000002",
                "Tide (Official Music Video)",
                "Some Label",
                None,
            ),
            home_tile("vid00000003", "Harbour", "NilArasVEVO", None),
            home_tile(
                "vid00000004",
                "A game (Official Video Game Trailer)",
                "A Studio",
                None,
            ),
            home_tile(
                "vid00000005",
                "Cooking",
                "A Cook",
                Some("BADGE_STYLE_TYPE_VERIFIED"),
            ),
        ];
        let root = json!({"contents": {"tvBrowseRenderer": {"content": {
            "tvSurfaceContentRenderer": {"content": {"sectionListRenderer": {"contents": [
                {"shelfRenderer": {
                    "headerRenderer": {"shelfHeaderRenderer": {"avatarLockup": {
                        "avatarLockupRenderer": {"title": {"runs": [{"text": "Recommended"}]}}
                    }}},
                    "content": {"horizontalListRenderer": {"items": tiles}}
                }}
            ]}}}
        }}}});

        let (rows, _) = shelves(&root, true);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Recommended");
        let songs: Vec<(&str, &str, Option<u32>)> = rows[0]
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Song(s) => Some((s.video_id.as_str(), s.artists.as_str(), s.duration_secs)),
                Item::Card(_) => None,
            })
            .collect();
        assert_eq!(
            songs,
            [
                ("vid00000001", "Nil Aras", Some(180)),
                ("vid00000002", "Some Label", Some(180)),
                ("vid00000003", "NilArasVEVO", Some(180)),
            ]
        );
    }
}
