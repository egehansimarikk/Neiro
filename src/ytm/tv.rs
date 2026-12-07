//! `TVHTML5` responses (the account's library). The TV app draws "tiles"; some lists still use
//! the older video / playlist renderers, so both are accepted wherever they appear.

use serde_json::Value;

use super::{
    json::{at, find, str_at, text, text_at, walk},
    model::{Card, CardKind, Continuation, Song},
    parse::duration,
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
    let id = id.strip_prefix("VL").unwrap_or(id);
    Card {
        id: format!("TV:VL{id}"),
        title,
        subtitle,
        thumbnail,
        kind: CardKind::Playlist,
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
        "tileRenderer" => {
            tile(v, &mut out);
            true
        }
        "playlistVideoRenderer" | "gridVideoRenderer" | "compactVideoRenderer" => {
            video(v, &mut out);
            true
        }
        "gridPlaylistRenderer" | "compactPlaylistRenderer" | "playlistRenderer" => {
            if let Some(id) = str_at(v, "/playlistId") {
                out.playlists.push(playlist_card(
                    id,
                    text_at(v, "/title"),
                    text_at(v, "/videoCountText"),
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
}
