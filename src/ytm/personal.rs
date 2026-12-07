//! The rows of the signed-in feeds that come from the account's own collection: which liked songs
//! to ask about, and what to make of the answers. Pure; the requests are in [`super::api`].

use std::collections::HashSet;

use super::model::{Card, CardKind, Item, Shelf, ShelfKind, Song};

/// Liked songs a Home gets a mix for.
pub const MIXES: usize = 6;
/// Songs in a row (the UI shows no more).
const ROW: usize = 12;
const PLAYLISTS: usize = 30;
/// Artists named under a mix.
const MIX_ARTISTS: usize = 3;

/// A liked song and the radio that follows it.
#[derive(Debug, Clone, Default)]
pub struct Station {
    pub seed: Song,
    pub songs: Vec<Song>,
    /// Browse id of what YouTube Music relates to the seed.
    pub related: Option<String>,
}

fn row(kind: ShelfKind, items: Vec<Item>) -> Option<Shelf> {
    (!items.is_empty()).then(|| Shelf {
        items,
        personal: true,
        kind,
        ..Shelf::default()
    })
}

/// The songs to ask about: the newest likes, one per artist first so that the mixes differ.
/// `liked` is newest first.
pub fn seeds(liked: &[Song], count: usize) -> Vec<Song> {
    let mut artists = HashSet::new();
    let (mut seeds, others): (Vec<&Song>, Vec<&Song>) = liked
        .iter()
        .partition(|song| artists.insert(song.artists.as_str()));
    seeds.extend(others);
    seeds.into_iter().take(count).cloned().collect()
}

/// Songs not liked yet, taken from the radios in turn.
pub fn quick_picks(stations: &[Station], liked: &[Song]) -> Option<Shelf> {
    let mut seen: HashSet<&str> = liked.iter().map(|s| s.video_id.as_str()).collect();
    let longest = stations.iter().map(|s| s.songs.len()).max().unwrap_or(0);
    let items = (0..longest)
        .flat_map(|i| stations.iter().filter_map(move |s| s.songs.get(i)))
        .filter(|song| seen.insert(song.video_id.as_str()))
        .take(ROW)
        .cloned()
        .map(Item::Song)
        .collect();
    row(ShelfKind::QuickPicks, items)
}

/// One tile per radio, named after its seed.
fn mix(station: &Station) -> Option<Card> {
    if station.songs.is_empty() {
        return None;
    }
    // The radio starts with the seed itself, with square artwork where there is some.
    let seed = station
        .songs
        .iter()
        .find(|s| s.video_id == station.seed.video_id)
        .unwrap_or(&station.seed);
    let mut named = HashSet::new();
    let artists: Vec<&str> = station
        .songs
        .iter()
        .map(|s| s.artists.as_str())
        .filter(|a| !a.is_empty() && named.insert(*a))
        .take(MIX_ARTISTS)
        .collect();
    Some(Card {
        id: format!("RD:RDAMVM{}", station.seed.video_id),
        title: seed.title.clone(),
        subtitle: artists.join(", "),
        thumbnail: seed
            .thumbnail
            .clone()
            .or_else(|| station.seed.thumbnail.clone()),
        kind: CardKind::Playlist,
    })
}

pub fn mixes(stations: &[Station]) -> Option<Shelf> {
    let items = stations.iter().filter_map(mix).map(Item::Card).collect();
    row(ShelfKind::Mixes, items)
}

pub fn liked_row(liked: &[Song]) -> Option<Shelf> {
    let items = liked.iter().take(ROW).cloned().map(Item::Song).collect();
    row(ShelfKind::Liked, items)
}

pub fn playlist_row(playlists: Vec<Card>) -> Option<Shelf> {
    let items = playlists
        .into_iter()
        .take(PLAYLISTS)
        .map(Item::Card)
        .collect();
    row(ShelfKind::Playlists, items)
}

/// Mark rows related to `seed` as the account's, and say which song they come from.
pub fn because_of(seed: &Song, mut rows: Vec<Shelf>) -> Vec<Shelf> {
    for shelf in &mut rows {
        shelf.personal = true;
        if shelf.strapline.is_empty() {
            shelf.strapline.clone_from(&seed.title);
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(id: &str, artists: &str) -> Song {
        Song {
            video_id: id.into(),
            title: format!("Title {id}"),
            artists: artists.into(),
            ..Song::default()
        }
    }

    fn ids(shelf: &Shelf) -> Vec<&str> {
        shelf
            .items
            .iter()
            .map(|item| match item {
                Item::Song(s) => s.video_id.as_str(),
                Item::Card(c) => c.id.as_str(),
            })
            .collect()
    }

    #[test]
    fn seeds_prefer_different_artists() {
        let liked = [song("a", "One"), song("b", "One"), song("c", "Two")];
        let picked: Vec<String> = seeds(&liked, 3).into_iter().map(|s| s.video_id).collect();
        assert_eq!(picked, ["a", "c", "b"]);
        assert_eq!(seeds(&liked, 1).len(), 1);
        assert!(seeds(&[], 3).is_empty());
    }

    #[test]
    fn builds_quick_picks_and_mixes_from_the_radios() {
        let liked = [song("a", "One"), song("b", "Two")];
        let stations = [
            Station {
                seed: liked[0].clone(),
                songs: vec![song("a", "One"), song("x", "Three"), song("y", "Four")],
                related: None,
            },
            Station {
                seed: liked[1].clone(),
                songs: vec![song("b", "Two"), song("z", "Two"), song("x", "Three")],
                related: None,
            },
        ];
        // Liked songs and repeats are left out; the radios take turns.
        let picks = quick_picks(&stations, &liked).unwrap();
        assert_eq!(ids(&picks), ["x", "z", "y"]);
        assert_eq!(picks.kind, ShelfKind::QuickPicks);

        let mixes = mixes(&stations).unwrap();
        assert_eq!(ids(&mixes), ["RD:RDAMVMa", "RD:RDAMVMb"]);
        let Item::Card(first) = &mixes.items[0] else {
            panic!("a mix is a tile");
        };
        assert_eq!(first.title, "Title a");
        assert_eq!(first.subtitle, "One, Three, Four");
    }

    #[test]
    fn empty_sources_make_no_rows() {
        assert!(quick_picks(&[], &[]).is_none());
        assert!(mixes(&[Station::default()]).is_none());
        assert!(liked_row(&[]).is_none());
        assert!(playlist_row(Vec::new()).is_none());
    }

    #[test]
    fn related_rows_say_which_song_they_come_from() {
        let rows = because_of(&song("a", "One"), vec![Shelf::default()]);
        assert_eq!(rows[0].strapline, "Title a");
        assert!(rows[0].personal);
    }
}
