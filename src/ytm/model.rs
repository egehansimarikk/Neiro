//! Plain data returned by the YouTube Music backend. No wire format, no UI types; the
//! serialization derives are for the metadata cache.

use serde::{Deserialize, Serialize};

/// A playable track (a "song" or a music video).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Song {
    pub video_id: String,
    pub title: String,
    /// Display text, e.g. "A, B & C".
    pub artists: String,
    /// Channel id of the first linked artist.
    pub artist_id: Option<String>,
    pub album: String,
    pub album_id: Option<String>,
    pub duration_secs: Option<u32>,
    pub thumbnail: Option<String>,
    pub explicit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CardKind {
    Album,
    Playlist,
    Recap,
    Artist,
}

/// A tile that opens a page (album, playlist, artist).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Card {
    /// A browse id (`MPRE…`, `VL…`, `UC…`), or `RD:<playlist id>` for a mix that can only be
    /// played, or `TV:<browse id>` for something that needs the account to be read.
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub thumbnail: Option<String>,
    pub kind: CardKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Item {
    Song(Song),
    Card(Card),
}

/// What a row is. The rows Neiro puts together from the account's collection have no title of
/// their own: the UI names them in its language.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShelfKind {
    /// Titled by YouTube.
    #[default]
    Server,
    QuickPicks,
    Mixes,
    Liked,
    Playlists,
}

/// A titled row of a feed or page.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Shelf {
    pub title: String,
    /// Small line above the title ("Start radio from a song").
    pub strapline: String,
    pub items: Vec<Item>,
    /// Recommended for the signed-in account.
    #[serde(default)]
    pub personal: bool,
    #[serde(default)]
    pub kind: ShelfKind,
}

/// Who is signed in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    /// Profile picture address.
    pub avatar: Option<String>,
}

/// The playlist id behind a library tile's id, if songs can be put into that playlist: mixes,
/// albums and YouTube's automatic lists are not such.
pub fn editable_playlist(card_id: &str) -> Option<&str> {
    card_id
        .strip_prefix("TV:VL")
        .filter(|id| id.starts_with("PL"))
}

/// The library tile id of a playlist read with the account; `playlist_id` with or without `VL`.
pub fn account_playlist_card(playlist_id: &str) -> String {
    let id = playlist_id.strip_prefix("VL").unwrap_or(playlist_id);
    format!("TV:VL{id}")
}

/// Who can see a playlist.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Privacy {
    #[default]
    Private,
    /// Anyone with the link.
    Unlisted,
    Public,
}

/// How to ask for the next part of a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Continuation {
    /// `continuationCommand.token`, sent in the request body.
    Token(String),
    /// `nextContinuationData` / `nextRadioContinuationData`, sent as query parameters.
    Legacy(String),
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Feed {
    pub shelves: Vec<Shelf>,
    pub continuation: Option<Continuation>,
}

/// An album, playlist or artist page.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Page {
    pub title: String,
    pub subtitle: String,
    pub description: String,
    pub thumbnail: Option<String>,
    /// Round artwork (artist pages).
    pub is_artist: bool,
    /// The track list (album / playlist), or the artist's top songs.
    pub songs: Vec<Song>,
    pub shelves: Vec<Shelf>,
    pub continuation: Option<Continuation>,
}

/// Part of a watch queue ("radio").
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Radio {
    pub songs: Vec<Song>,
    pub continuation: Option<Continuation>,
    /// The playlist YouTube would autoplay after a queue that ends.
    pub automix: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LyricLine {
    /// `None` for plain (unsynced) lyrics.
    pub start_ms: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Lyrics {
    pub lines: Vec<LyricLine>,
    /// Attribution given by YouTube Music ("Source: …").
    pub source: String,
}

impl Lyrics {
    pub fn is_synced(&self) -> bool {
        !self.lines.is_empty() && self.lines.iter().all(|l| l.start_ms.is_some())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SearchFilter {
    #[default]
    All,
    Songs,
    Albums,
    Artists,
    Playlists,
}

/// Ask Google's image servers for a square of `size` pixels instead of the thumbnail's own
/// size. URLs from other hosts (video stills) are returned unchanged.
pub fn sized_thumbnail(url: &str, size: u32) -> String {
    let host_resizes = ["googleusercontent.com/", "ggpht.com/"]
        .iter()
        .any(|h| url.contains(h));
    let Some((base, options)) = url.rsplit_once('=').filter(|_| host_resizes) else {
        return url.to_owned();
    };
    if options.starts_with('w') {
        format!("{base}=w{size}-h{size}-l90-rj")
    } else if options.starts_with('s') {
        format!("{base}=s{size}")
    } else {
        url.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resizes_only_google_image_urls() {
        assert_eq!(
            sized_thumbnail("https://lh3.googleusercontent.com/abc=w60-h60-l90-rj", 544),
            "https://lh3.googleusercontent.com/abc=w544-h544-l90-rj"
        );
        assert_eq!(
            sized_thumbnail("https://yt3.ggpht.com/abc=s192", 96),
            "https://yt3.ggpht.com/abc=s96"
        );
        let still = "https://i.ytimg.com/vi/x/hqdefault.jpg?sqp=a&rs=b";
        assert_eq!(sized_thumbnail(still, 96), still);
    }

    #[test]
    fn only_real_playlists_can_be_edited() {
        assert_eq!(editable_playlist("TV:VLPLmine"), Some("PLmine"));
        for id in [
            "TV:VLLM",
            "TV:VLRDmix",
            "TV:VLOLAK5uy_a",
            "VLPLpublic",
            "RD:PLx",
        ] {
            assert_eq!(editable_playlist(id), None, "{id}");
        }
    }

    #[test]
    fn synced_means_every_line_has_a_time() {
        let mut lyrics = Lyrics::default();
        assert!(!lyrics.is_synced());
        lyrics.lines.push(LyricLine {
            start_ms: Some(0),
            text: "a".into(),
        });
        assert!(lyrics.is_synced());
        lyrics.lines.push(LyricLine {
            start_ms: None,
            text: "b".into(),
        });
        assert!(!lyrics.is_synced());
    }
}
