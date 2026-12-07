//! Filtering and sorting a long track list. The result is the same track indices in another
//! order, so a row on screen always plays the track it shows. Pure.

use crate::ytm::model::Song;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Order {
    /// As YouTube lists it (liked songs: newest first).
    #[default]
    Listed,
    Reversed,
    Title,
    Artist,
    /// Shortest first; unknown lengths last.
    Duration,
}

impl Order {
    /// The sort menu's entry, in the order `ListFilter` shows them.
    pub fn from_index(index: i32) -> Self {
        match index {
            1 => Self::Reversed,
            2 => Self::Title,
            3 => Self::Artist,
            4 => Self::Duration,
            _ => Self::Listed,
        }
    }
}

/// A track list and how it is being looked at.
#[derive(Debug, Default)]
pub(super) struct Listing {
    /// Every track, as YouTube lists them.
    pub songs: Vec<usize>,
    /// What is on screen: filtered and sorted.
    pub shown: Vec<usize>,
    pub query: String,
    pub order: Order,
}

impl Listing {
    /// Recompute `shown`; `song` looks a track index up.
    pub fn arrange<'a>(&mut self, song: impl Fn(usize) -> Option<&'a Song>) {
        let query = fold(&self.query);
        let words: Vec<&str> = query.split_whitespace().collect();
        let mut shown: Vec<usize> = self
            .songs
            .iter()
            .copied()
            .filter(|&index| {
                words.is_empty()
                    || song(index).is_some_and(|s| {
                        let (title, artists) = (fold(&s.title), fold(&s.artists));
                        words
                            .iter()
                            .all(|word| title.contains(word) || artists.contains(word))
                    })
            })
            .collect();
        let title = |index: &usize| song(*index).map(|s| fold(&s.title));
        match self.order {
            Order::Listed => {}
            Order::Reversed => shown.reverse(),
            Order::Title => shown.sort_by_cached_key(title),
            Order::Artist => shown
                .sort_by_cached_key(|index| (song(*index).map(|s| fold(&s.artists)), title(index))),
            Order::Duration => shown.sort_by_key(|&index| {
                song(index)
                    .and_then(|s| s.duration_secs)
                    .unwrap_or(u32::MAX)
            }),
        }
        self.shown = shown;
    }
}

/// Lower case without accents, so "sarki" finds "Şarkı" and "istanbul" finds "İstanbul".
fn fold(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        // "İ" lowercases to "i" and a combining dot.
        .filter(|&c| c != '\u{307}')
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' => 'a',
            'ç' | 'ć' | 'č' => 'c',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'ğ' => 'g',
            'ı' | 'í' | 'ì' | 'î' | 'ï' => 'i',
            'ñ' => 'n',
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' => 'o',
            'ş' | 'ś' | 'š' => 's',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            other => other,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn songs() -> Vec<Song> {
        let song = |title: &str, artists: &str, secs| Song {
            title: title.into(),
            artists: artists.into(),
            duration_secs: secs,
            ..Song::default()
        };
        vec![
            song("Şarkı", "Nil Aras", Some(200)),
            song("Harbour", "İpek Su", None),
            song("evening", "Deniz Kor", Some(90)),
        ]
    }

    fn shown(query: &str, order: Order) -> Vec<usize> {
        let songs = songs();
        let mut list = Listing {
            songs: vec![0, 1, 2],
            query: query.into(),
            order,
            ..Listing::default()
        };
        list.arrange(|i| songs.get(i));
        list.shown
    }

    #[test]
    fn filters_by_title_or_artist_ignoring_case_and_accents() {
        assert_eq!(shown("", Order::Listed), [0, 1, 2]);
        assert_eq!(shown("sarki", Order::Listed), [0]);
        assert_eq!(shown("ipek", Order::Listed), [1]);
        assert_eq!(shown("KOR eve", Order::Listed), [2]);
        assert_eq!(shown("nothing", Order::Listed), [0usize; 0]);
    }

    #[test]
    fn sorts_without_losing_which_track_a_row_is() {
        assert_eq!(shown("", Order::Reversed), [2, 1, 0]);
        assert_eq!(shown("", Order::Title), [2, 1, 0]);
        assert_eq!(shown("", Order::Artist), [2, 1, 0]);
        assert_eq!(shown("", Order::Duration), [2, 0, 1]);
        assert_eq!(shown("r", Order::Duration), [2, 0, 1]);
    }
}
