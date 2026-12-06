//! MOCK DATA for Milestone 1. Everything here is invented: artists, titles, lyrics, and the cover
//! art, which is generated procedurally. Replaced by the InnerTube backend in Milestone 3.

use std::collections::HashMap;

use slint::{Rgba8Pixel, SharedPixelBuffer};

use super::artwork::Artwork;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CollectionKind {
    Album,
    Playlist,
    Artist,
    Mix,
}

#[derive(Debug, Clone)]
pub struct Track {
    pub id: String,
    pub title: &'static str,
    pub artist: &'static str,
    pub album: &'static str,
    pub duration_secs: u32,
    pub explicit: bool,
    /// Lowercase search tags in English and Turkish (mood tiles search by these).
    pub tags: &'static [&'static str],
    pub codec: &'static str,
}

#[derive(Debug, Clone)]
pub struct Collection {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub kind: CollectionKind,
    /// Indices into `Catalog::tracks`.
    pub tracks: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LyricLine {
    pub time_secs: f32,
    pub text: &'static str,
}

/// (title, artist, album, seconds, explicit, tags)
type TrackSpec = (
    &'static str,
    &'static str,
    &'static str,
    u32,
    bool,
    &'static [&'static str],
);

const TRACKS: &[TrackSpec] = &[
    (
        "Glass Horizon",
        "Aurelia Vance",
        "Northern Static",
        214,
        false,
        &["chill", "sakin", "electronic", "elektronik"],
    ),
    (
        "Midnight Ferry",
        "The Paper Lanterns",
        "Harbour Lights",
        247,
        false,
        &["commute", "yolda", "chill", "sakin"],
    ),
    (
        "Kiraz Mevsimi",
        "Deniz Ateş",
        "Bahar Kayıtları",
        198,
        false,
        &["romance", "romantik", "chill", "sakin"],
    ),
    (
        "Static Bloom",
        "Nova Kestrel",
        "Northern Static",
        231,
        true,
        &["electronic", "elektronik", "energy", "enerji"],
    ),
    (
        "Low Tide Radio",
        "Marlow & the Echoes",
        "Harbour Lights",
        263,
        false,
        &["commute", "yolda", "focus", "odak"],
    ),
    (
        "Paper Moons",
        "Ilse Morrow",
        "Quiet Machines",
        189,
        false,
        &["sleep", "uyku", "chill", "sakin"],
    ),
    (
        "Anadolu Ekspresi",
        "Kervan Trio",
        "Bozkır Elektrik",
        305,
        false,
        &["anatolian rock", "anadolu rock", "energy", "enerji"],
    ),
    (
        "Velvet Circuit",
        "Kodachrome Kids",
        "Neon Almanac",
        222,
        true,
        &["party", "parti", "electronic", "elektronik"],
    ),
    (
        "Slow Orbit",
        "Juniper Hale",
        "Quiet Machines",
        276,
        false,
        &["focus", "odak", "sleep", "uyku"],
    ),
    (
        "Rain on Tin Roofs",
        "Shibuya Static",
        "Neon Almanac",
        208,
        false,
        &["chill", "sakin", "jazz", "caz"],
    ),
    (
        "Ember & Ash",
        "Coralie Stone",
        "Fireline",
        241,
        false,
        &["workout", "antrenman", "energy", "enerji"],
    ),
    (
        "Rüzgâr Gülü",
        "Elif Yalın",
        "Bahar Kayıtları",
        223,
        false,
        &["romance", "romantik", "commute", "yolda"],
    ),
    (
        "Brass Lanterns",
        "The Velvet Quorum",
        "After Hours, Vol. 2",
        318,
        false,
        &["jazz", "caz", "focus", "odak"],
    ),
    (
        "Sixteen Strings",
        "Ondine Ferrar",
        "Nocturnes for Nobody",
        352,
        false,
        &["classical", "klasik", "sleep", "uyku"],
    ),
    (
        "Pulse Theory",
        "Kodachrome Kids",
        "Fireline",
        196,
        true,
        &["workout", "antrenman", "party", "parti"],
    ),
    (
        "Bozkırda Gece",
        "Kervan Trio",
        "Bozkır Elektrik",
        284,
        false,
        &["anatolian rock", "anadolu rock", "focus", "odak"],
    ),
];

/// (id, title, subtitle, kind, track indices)
type CollectionSpec = (
    &'static str,
    &'static str,
    &'static str,
    CollectionKind,
    &'static [usize],
);

const MIXES: &[CollectionSpec] = &[
    (
        "mix:supermix",
        "My Supermix",
        "Aurelia Vance, Kervan Trio, Ilse Morrow and more",
        CollectionKind::Mix,
        &[0, 6, 5, 3, 10, 2, 8, 13],
    ),
    (
        "mix:discover",
        "Discover Mix",
        "New sounds picked for you",
        CollectionKind::Mix,
        &[12, 9, 14, 11, 1, 7],
    ),
    (
        "mix:focus",
        "Deep Focus Mix",
        "Juniper Hale, Marlow & the Echoes, The Velvet Quorum",
        CollectionKind::Mix,
        &[8, 4, 12, 13, 15],
    ),
    (
        "mix:night",
        "Night Drive Mix",
        "Kodachrome Kids, Shibuya Static, Nova Kestrel",
        CollectionKind::Mix,
        &[7, 9, 3, 1, 14],
    ),
    (
        "mix:anatolia",
        "Anatolian Mix",
        "Kervan Trio, Deniz Ateş, Elif Yalın",
        CollectionKind::Mix,
        &[6, 15, 2, 11],
    ),
];

const PLAYLISTS: &[CollectionSpec] = &[
    (
        "pl:mornings",
        "Slow Mornings",
        "Playlist · 6 songs",
        CollectionKind::Playlist,
        &[5, 0, 2, 8, 13, 11],
    ),
    (
        "pl:gym",
        "Gym Rotation",
        "Playlist · 4 songs",
        CollectionKind::Playlist,
        &[10, 14, 7, 3],
    ),
    (
        "pl:roadtrip",
        "Road Trip '26",
        "Playlist · 6 songs",
        CollectionKind::Playlist,
        &[1, 4, 6, 15, 11, 9],
    ),
    (
        "pl:study",
        "Study Session",
        "Playlist · 5 songs",
        CollectionKind::Playlist,
        &[8, 12, 13, 5, 4],
    ),
];

pub struct Catalog {
    pub tracks: Vec<Track>,
    pub albums: Vec<Collection>,
    pub artists: Vec<Collection>,
    pub mixes: Vec<Collection>,
    pub playlists: Vec<Collection>,
    covers: HashMap<String, Artwork>,
}

impl Catalog {
    pub fn generate() -> Self {
        let tracks: Vec<Track> = TRACKS
            .iter()
            .enumerate()
            .map(
                |(i, &(title, artist, album, duration_secs, explicit, tags))| Track {
                    id: format!("trk{i:02}"),
                    title,
                    artist,
                    album,
                    duration_secs,
                    explicit,
                    tags,
                    codec: if i % 3 == 2 {
                        "AAC 256 kbps"
                    } else {
                        "Opus 160 kbps"
                    },
                },
            )
            .collect();

        let albums = group_by(
            &tracks,
            |t| t.album,
            |name, members, tracks| Collection {
                id: format!("album:{name}"),
                title: name.to_owned(),
                subtitle: format!("{} · 2026", tracks[members[0]].artist),
                kind: CollectionKind::Album,
                tracks: members.to_vec(),
            },
        );
        let artists = group_by(&tracks, |t| t.artist, |name, _, _| name.to_owned()).into_iter();
        let artists = artists
            .map(|name| Collection {
                id: format!("artist:{name}"),
                subtitle: String::new(),
                kind: CollectionKind::Artist,
                tracks: (0..tracks.len())
                    .filter(|&i| tracks[i].artist == name)
                    .collect(),
                title: name,
            })
            .collect();

        let from_specs = |specs: &[CollectionSpec]| -> Vec<Collection> {
            specs
                .iter()
                .map(|&(id, title, subtitle, kind, members)| Collection {
                    id: id.to_owned(),
                    title: title.to_owned(),
                    subtitle: subtitle.to_owned(),
                    kind,
                    tracks: members
                        .iter()
                        .copied()
                        .filter(|&i| i < tracks.len())
                        .collect(),
                })
                .collect()
        };

        let mut catalog = Self {
            mixes: from_specs(MIXES),
            playlists: from_specs(PLAYLISTS),
            albums,
            artists,
            tracks,
            covers: HashMap::new(),
        };
        catalog.generate_covers();
        catalog
    }

    fn generate_covers(&mut self) {
        let keys: Vec<String> = self
            .albums
            .iter()
            .chain(&self.artists)
            .chain(&self.mixes)
            .chain(&self.playlists)
            .map(|c| c.id.clone())
            .collect();
        for key in keys {
            let art = Artwork::new(generate_cover(hash(&key), COVER_SIZE));
            self.covers.insert(key, art);
        }
    }

    /// Cover art for a collection id. Tracks use their album's cover.
    pub fn cover(&self, collection_id: &str) -> Option<&Artwork> {
        self.covers.get(collection_id)
    }

    pub fn track_cover(&self, track: usize) -> Option<&Artwork> {
        let track = self.tracks.get(track)?;
        self.cover(&format!("album:{}", track.album))
    }

    pub fn track_index(&self, id: &str) -> Option<usize> {
        self.tracks.iter().position(|t| t.id == id)
    }

    pub fn collection(&self, id: &str) -> Option<&Collection> {
        self.albums
            .iter()
            .chain(&self.artists)
            .chain(&self.mixes)
            .chain(&self.playlists)
            .find(|c| c.id == id)
    }

    /// "Radio" for a song: the song, then songs sharing a tag or the artist, then the rest.
    pub fn radio_for(&self, track: usize) -> Vec<usize> {
        let Some(seed) = self.tracks.get(track) else {
            return Vec::new();
        };
        let related =
            |t: &Track| t.artist == seed.artist || t.tags.iter().any(|g| seed.tags.contains(g));
        let mut queue = vec![track];
        queue.extend((0..self.tracks.len()).filter(|&i| i != track && related(&self.tracks[i])));
        queue.extend((0..self.tracks.len()).filter(|&i| i != track && !related(&self.tracks[i])));
        queue
    }

    /// Case-insensitive search over titles, artists, albums and tags.
    pub fn search(&self, query: &str) -> SearchResults {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return SearchResults::default();
        }
        let hit = |s: &str| s.to_lowercase().contains(&q);
        let songs = (0..self.tracks.len())
            .filter(|&i| {
                let t = &self.tracks[i];
                hit(t.title)
                    || hit(t.artist)
                    || hit(t.album)
                    || t.tags.iter().any(|g| hit(g) || q.contains(g))
            })
            .collect::<Vec<_>>();
        let albums = (0..self.albums.len())
            .filter(|&i| {
                let a = &self.albums[i];
                hit(&a.title) || hit(&a.subtitle) || a.tracks.iter().any(|t| songs.contains(t))
            })
            .collect();
        let artists = (0..self.artists.len())
            .filter(|&i| {
                hit(&self.artists[i].title)
                    || self.artists[i].tracks.iter().any(|t| songs.contains(t))
            })
            .collect();
        SearchResults {
            songs,
            albums,
            artists,
        }
    }

    /// Invented, timed lyric lines for a track (empty for some tracks, to show the empty state).
    pub fn lyrics(&self, track: usize) -> Vec<LyricLine> {
        let Some(t) = self.tracks.get(track) else {
            return Vec::new();
        };
        let seed = hash(&t.id);
        if seed % 7 == 3 {
            return Vec::new();
        }
        let count = 18;
        let start = 6.0_f32;
        let spacing = (t.duration_secs as f32 - start - 10.0) / count as f32;
        std::iter::once(LyricLine {
            time_secs: 0.0,
            text: "♪",
        })
        .chain((0..count).map(|i| LyricLine {
            time_secs: start + i as f32 * spacing,
            text: LYRIC_POOL[(seed as usize + i * 7) % LYRIC_POOL.len()],
        }))
        .collect()
    }

    /// Normalized waveform peaks (0..1) for the seek bar.
    pub fn waveform(&self, track: usize, bars: usize) -> Vec<f32> {
        let seed = self.tracks.get(track).map_or(1, |t| hash(&t.id));
        let mut rng = seed | 1;
        (0..bars)
            .map(|i| {
                let x = i as f32 / bars as f32;
                // Song-like envelope: quiet intro, louder choruses, fade out.
                let envelope = (x * std::f32::consts::PI).sin().powf(0.6)
                    * (0.75 + 0.25 * (x * 6.0 * std::f32::consts::PI + seed as f32).sin());
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let noise = (rng % 1000) as f32 / 1000.0;
                (0.12 + envelope * (0.55 + 0.45 * noise)).clamp(0.08, 1.0)
            })
            .collect()
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct SearchResults {
    pub songs: Vec<usize>,
    pub albums: Vec<usize>,
    pub artists: Vec<usize>,
}

fn group_by<K: PartialEq + Copy, R>(
    tracks: &[Track],
    key: impl Fn(&Track) -> K,
    make: impl Fn(K, &[usize], &[Track]) -> R,
) -> Vec<R> {
    let mut groups: Vec<(K, Vec<usize>)> = Vec::new();
    for (i, t) in tracks.iter().enumerate() {
        let k = key(t);
        match groups.iter_mut().find(|(g, _)| *g == k) {
            Some((_, members)) => members.push(i),
            None => groups.push((k, vec![i])),
        }
    }
    groups
        .iter()
        .map(|(k, members)| make(*k, members, tracks))
        .collect()
}

const LYRIC_POOL: &[&str] = &[
    "Streetlights hum a quiet tune",
    "I keep your echo in my coat",
    "We were paper boats on a silver sea",
    "Counting satellites until the morning",
    "Every colour bends a little slower here",
    "Hold the note, don't let it fade",
    "The city breathes in minor keys",
    "Tell me where the rivers go",
    "Static on the radio, your voice inside the noise",
    "We'll dance until the timbre changes",
    "Turn the dial and find the light",
    "Somewhere a door is left ajar",
    "Bir şarkı kaldı dudaklarımda",
    "Rüzgâr eser, ses değişir",
    "Gece uzun, yol daha uzun",
    "Lanterns drifting past the pier",
    "All the clocks are running sideways",
    "Say it softer, say it twice",
    "Neon letters spell your name",
    "Hearts in tune and out of time",
    "Yıldızları say benimle",
    "Let the chorus carry us home",
];

const COVER_SIZE: u32 = 192;

/// FNV-1a, for stable per-item variation.
fn hash(s: &str) -> u32 {
    s.bytes().fold(0x811C_9DC5_u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(0x0100_0193)
    })
}

/// HSL (h in turns, s/l in 0..1) → RGB.
fn hsl(h: f32, s: f32, l: f32) -> [f32; 3] {
    let a = s * l.min(1.0 - l);
    let f = |n: f32| {
        let k = (n + h.rem_euclid(1.0) * 12.0) % 12.0;
        l - a * (k - 3.0).min(9.0 - k).clamp(-1.0, 1.0)
    };
    [f(0.0), f(8.0), f(4.0)]
}

fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = ((x - e0) / (e1 - e0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Procedural cover art: a two-tone gradient with one of four motifs (sun, rings, waves, blobs).
fn generate_cover(seed: u32, size: u32) -> SharedPixelBuffer<Rgba8Pixel> {
    let hue = (seed % 360) as f32 / 360.0;
    let hue2 = hue + 0.08 + ((seed >> 9) % 30) as f32 / 360.0;
    let motif = (seed >> 3) % 4;
    let base_a = hsl(hue, 0.62, 0.46);
    let base_b = hsl(hue2, 0.55, 0.18);
    let accent = hsl(hue + 0.5, 0.70, 0.62);
    let light = hsl(hue, 0.85, 0.80);
    let (cx, cy) = (
        0.3 + ((seed >> 5) % 40) as f32 / 100.0,
        0.3 + ((seed >> 11) % 40) as f32 / 100.0,
    );

    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(size, size);
    let n = size as f32;
    for (i, px) in buffer.make_mut_slice().iter_mut().enumerate() {
        let x = (i as u32 % size) as f32 / n;
        let y = (i as u32 / size) as f32 / n;
        let g = ((x + y) * 0.5).clamp(0.0, 1.0);
        let mut c = [0.0; 3];
        for k in 0..3 {
            c[k] = base_a[k] * (1.0 - g) + base_b[k] * g;
        }
        let d = ((x - cx).powi(2) + (y - cy).powi(2)).sqrt();
        let (mix, colour) = match motif {
            0 => (1.0 - smoothstep(0.22, 0.235, d), light),
            1 => {
                let ring = ((d * 22.0).sin() * 0.5 + 0.5) * (1.0 - smoothstep(0.1, 0.55, d));
                (ring * 0.65, accent)
            }
            2 => {
                let wave = y - 0.55 - 0.08 * (x * 9.0 + (seed % 7) as f32).sin();
                (1.0 - smoothstep(0.0, 0.012, wave.abs() - 0.03), accent)
            }
            _ => {
                let d2 = ((x - (1.0 - cx)).powi(2) + (y - cy * 0.7).powi(2)).sqrt();
                let blob = (1.0 - smoothstep(0.15, 0.3, d)).max(1.0 - smoothstep(0.1, 0.22, d2));
                (blob * 0.8, if d < d2 { accent } else { light })
            }
        };
        // Subtle grain so the quantizer sees natural-looking variation.
        let grain = ((hash_u32(i as u32 ^ seed) % 16) as f32 - 8.0) / 255.0;
        let to_u8 = |v: f32| ((v + grain).clamp(0.0, 1.0) * 255.0).round() as u8;
        *px = Rgba8Pixel {
            r: to_u8(c[0] * (1.0 - mix) + colour[0] * mix),
            g: to_u8(c[1] * (1.0 - mix) + colour[1] * mix),
            b: to_u8(c[2] * (1.0 - mix) + colour[2] * mix),
            a: 255,
        };
    }
    buffer
}

fn hash_u32(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7FEB_352D);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846C_A68B);
    x ^ (x >> 16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_is_consistent() {
        let c = Catalog::generate();
        assert_eq!(c.tracks.len(), TRACKS.len());
        for i in 0..c.tracks.len() {
            assert!(c.track_cover(i).is_some(), "track {i} has no album cover");
        }
        for col in c
            .mixes
            .iter()
            .chain(&c.playlists)
            .chain(&c.albums)
            .chain(&c.artists)
        {
            assert!(!col.tracks.is_empty(), "{} is empty", col.id);
            assert!(c.cover(&col.id).is_some());
        }
    }

    #[test]
    fn search_matches_titles_artists_and_turkish_tags() {
        let c = Catalog::generate();
        let r = c.search("kervan");
        assert_eq!(r.songs.len(), 2);
        assert_eq!(r.artists.len(), 1);
        assert!(!c.search("Sakin").songs.is_empty());
        assert!(c.search("   ").songs.is_empty());
        assert!(c.search("zzzz-no-match").songs.is_empty());
    }

    #[test]
    fn radio_starts_with_the_seed_and_contains_every_track_once() {
        let c = Catalog::generate();
        let mut radio = c.radio_for(4);
        assert_eq!(radio[0], 4);
        radio.sort_unstable();
        assert_eq!(radio, (0..c.tracks.len()).collect::<Vec<_>>());
    }

    #[test]
    fn lyrics_are_sorted_and_fit_the_track() {
        let c = Catalog::generate();
        for i in 0..c.tracks.len() {
            let lines = c.lyrics(i);
            assert!(lines.windows(2).all(|w| w[0].time_secs < w[1].time_secs));
            assert!(
                lines
                    .iter()
                    .all(|l| l.time_secs < c.tracks[i].duration_secs as f32)
            );
        }
    }

    #[test]
    fn waveform_is_normalized() {
        let c = Catalog::generate();
        let w = c.waveform(0, 96);
        assert_eq!(w.len(), 96);
        assert!(w.iter().all(|v| (0.0..=1.0).contains(v)));
    }
}
