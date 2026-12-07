//! Time-synced lyrics from LRCLIB (<https://lrclib.net>), asked when YouTube Music has only plain
//! ones or none. The request carries the song's title, artists and length, nothing of the account.

use std::time::Duration;

use serde::Deserialize;

use super::{
    Error,
    model::{LyricLine, Lyrics, Song},
};

const ENDPOINT: &str = "https://lrclib.net/api/get";
const USER_AGENT: &str = concat!("neiro/", env!("CARGO_PKG_VERSION"));
/// Shown under the lyrics as their source.
const SOURCE: &str = "LRCLIB";
const TIMEOUT: Duration = Duration::from_secs(10);
/// LRCLIB refuses lengths outside 1..=3600 seconds.
const MAX_SECS: u32 = 3600;
/// A timed line without words: an instrumental stretch.
const REST: &str = "♪";
/// Words that mark a bracketed part of a video's title as not part of the song's name.
const VIDEO_WORDS: [&str; 5] = ["official", "video", "audio", "lyric", "visualizer"];

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    synced_lyrics: Option<String>,
    plain_lyrics: Option<String>,
}

/// "Song (Official Video)" → "Song".
fn song_name(title: &str) -> String {
    let mut name = title.to_owned();
    for (open, close) in [('(', ')'), ('[', ']')] {
        let mut from = 0;
        while let Some(start) = name[from..].find(open).map(|i| i + from) {
            let Some(end) = name[start..].find(close).map(|i| i + start) else {
                break;
            };
            let inside = name[start + 1..end].to_lowercase();
            if VIDEO_WORDS.iter().any(|w| inside.contains(w)) {
                name.replace_range(start..=end, "");
                from = start;
            } else {
                from = end + 1;
            }
        }
    }
    name.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// "A, B & C" → "A".
fn first_artist(artists: &str) -> &str {
    let end = [", ", " & "]
        .iter()
        .filter_map(|separator| artists.find(separator))
        .min()
        .unwrap_or(artists.len());
    &artists[..end]
}

/// What to ask for, in order: the song as YouTube names it, then simplified.
fn attempts(song: &Song) -> Vec<(String, String)> {
    let exact = (song.artists.clone(), song.title.clone());
    let plain = (
        first_artist(&song.artists).to_owned(),
        song_name(&song.title),
    );
    [exact, plain]
        .into_iter()
        .enumerate()
        .filter(|(i, (artist, title))| {
            // LRCLIB needs both; the second try must differ from the first.
            !artist.is_empty()
                && !title.is_empty()
                && (*i == 0 || (artist, title) != (&song.artists, &song.title))
        })
        .map(|(_, attempt)| attempt)
        .collect()
}

/// `mm:ss`, `mm:ss.xx` or `mm:ss.xxx` in milliseconds.
fn timestamp(tag: &str) -> Option<u32> {
    let (minutes, rest) = tag.split_once(':')?;
    let (seconds, fraction) = rest.split_once('.').unwrap_or((rest, ""));
    let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
    if minutes.is_empty() || seconds.is_empty() || !digits(minutes) || !digits(seconds) {
        return None;
    }
    if fraction.len() > 3 || !digits(fraction) {
        return None;
    }
    let fraction: u32 = format!("{fraction:0<3}").parse().ok()?;
    minutes
        .parse::<u32>()
        .ok()?
        .checked_mul(60)?
        .checked_add(seconds.parse().ok()?)?
        .checked_mul(1000)?
        .checked_add(fraction)
}

/// Drop the `<mm:ss.xx>` word timings of enhanced LRC.
fn words(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        let tag = rest[start + 1..]
            .find('>')
            .filter(|&len| timestamp(&rest[start + 1..start + 1 + len]).is_some());
        match tag {
            Some(len) => {
                out.push_str(&rest[..start]);
                rest = &rest[start + len + 2..];
            }
            None => {
                out.push_str(&rest[..=start]);
                rest = &rest[start + 1..];
            }
        }
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The timed lines of an `.lrc` text, in time order. Lines may carry several times; `[offset:…]`
/// shifts them all (positive: sooner), other tags are skipped.
fn parse_lrc(text: &str) -> Vec<LyricLine> {
    let mut offset: i64 = 0;
    let mut lines: Vec<(u32, String)> = Vec::new();
    for line in text.lines() {
        let mut rest = line.trim_start();
        let mut times = Vec::new();
        while let Some((tag, after)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
            if let Some(ms) = timestamp(tag) {
                times.push(ms);
            } else if let Some(value) = tag.strip_prefix("offset:") {
                offset = value.trim().parse().unwrap_or(0);
            } else if times.is_empty() && tag.contains(':') {
                // "[ar: …]" and the like.
            } else {
                // "[Chorus]" after a time is part of the words.
                break;
            }
            rest = after.trim_start();
        }
        let text = words(rest);
        lines.extend(times.into_iter().map(|ms| (ms, text.clone())));
    }
    lines.sort_by_key(|&(ms, _)| ms);
    lines
        .into_iter()
        .map(|(ms, text)| LyricLine {
            start_ms: Some(u32::try_from((i64::from(ms) - offset).max(0)).unwrap_or(u32::MAX)),
            text: if text.is_empty() { REST.into() } else { text },
        })
        .collect()
}

fn lyrics_of(record: &Record) -> Option<Lyrics> {
    let mut lines = record
        .synced_lyrics
        .as_deref()
        .map(parse_lrc)
        .unwrap_or_default();
    if lines.is_empty() {
        lines = record
            .plain_lyrics
            .as_deref()
            .unwrap_or_default()
            .lines()
            .map(|l| LyricLine {
                start_ms: None,
                text: l.trim_end().to_owned(),
            })
            .collect();
    }
    (!lines.is_empty()).then(|| Lyrics {
        lines,
        source: SOURCE.into(),
    })
}

async fn ask(
    http: &reqwest::Client,
    artist: &str,
    title: &str,
    duration_secs: Option<u32>,
) -> Result<Option<Lyrics>, Error> {
    let duration = duration_secs
        .filter(|d| (1..=MAX_SECS).contains(d))
        .map(|d| d.to_string());
    let mut query = vec![("artist_name", artist), ("track_name", title)];
    if let Some(duration) = &duration {
        query.push(("duration", duration));
    }
    let response = http
        .get(ENDPOINT)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .query(&query)
        .timeout(TIMEOUT)
        .send()
        .await?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let body = response.error_for_status()?.bytes().await?;
    let record: Record =
        serde_json::from_slice(&body).map_err(|_| Error::Parse("an LRCLIB record"))?;
    Ok(lyrics_of(&record))
}

/// What LRCLIB has for a song: synced lyrics if any of the attempts finds them, else plain ones.
pub async fn lrclib(http: &reqwest::Client, song: &Song) -> Result<Option<Lyrics>, Error> {
    let mut plain = None;
    for (artist, title) in attempts(song) {
        match ask(http, &artist, &title, song.duration_secs).await? {
            Some(lyrics) if lyrics.is_synced() => return Ok(Some(lyrics)),
            other => plain = plain.or(other),
        }
    }
    Ok(plain)
}

/// Which answer to show when YouTube's was not synced: synced beats plain, and YouTube's plain
/// lyrics beat LRCLIB's. YouTube's failure stands only if LRCLIB has nothing.
pub fn prefer(
    youtube: Result<Option<Lyrics>, Error>,
    other: Result<Option<Lyrics>, Error>,
) -> Result<Option<Lyrics>, Error> {
    let other = other.unwrap_or_else(|err| {
        tracing::debug!(%err, "no lyrics from LRCLIB");
        None
    });
    match other {
        Some(lyrics) if lyrics.is_synced() => Ok(Some(lyrics)),
        other => match youtube {
            Ok(own) => Ok(own.or(other)),
            Err(err) => other.map(Some).ok_or(err),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn times(lines: &[LyricLine]) -> Vec<(u32, &str)> {
        lines
            .iter()
            .map(|l| (l.start_ms.unwrap(), l.text.as_str()))
            .collect()
    }

    #[test]
    fn reads_lrc_with_tags_repeats_and_word_timings() {
        let lrc = "[ar: Nobody]\n[length: 03:00]\n[00:12.50] <00:12.50>Paper <00:13.00> lanterns\n\
                   [01:00.000][00:30] [Chorus]\n[00:45.1]\nnot a timed line\n[00:50.00] a <b> c";
        assert_eq!(
            times(&parse_lrc(lrc)),
            [
                (12_500, "Paper lanterns"),
                (30_000, "[Chorus]"),
                (45_100, REST),
                (50_000, "a <b> c"),
                (60_000, "[Chorus]"),
            ]
        );
    }

    #[test]
    fn applies_the_offset_without_going_negative() {
        let lines = parse_lrc("[offset:+1500]\n[00:01.00]one\n[00:10.00]ten");
        assert_eq!(times(&lines), [(0, "one"), (8_500, "ten")]);
        let lines = parse_lrc("[offset:-250]\n[00:01.00]one");
        assert_eq!(times(&lines), [(1_250, "one")]);
    }

    #[test]
    fn refuses_things_that_are_not_times() {
        for tag in ["ar:x", "1:xx", ":10", "00:10.1234", "00", "99999999:00"] {
            assert_eq!(timestamp(tag), None, "{tag}");
        }
        assert_eq!(timestamp("2:03.4"), Some(123_400));
    }

    #[test]
    fn reads_a_record_preferring_synced_lines() {
        let record: Record = serde_json::from_str(
            r#"{ "id": 1, "instrumental": false,
                 "plainLyrics": "a\nb", "syncedLyrics": "[00:01.00] a\n[00:02.00] b" }"#,
        )
        .unwrap();
        let lyrics = lyrics_of(&record).unwrap();
        assert!(lyrics.is_synced());
        assert_eq!(lyrics.source, SOURCE);

        let plain: Record =
            serde_json::from_str(r#"{ "plainLyrics": "a\nb", "syncedLyrics": null }"#).unwrap();
        let lyrics = lyrics_of(&plain).unwrap();
        assert!(!lyrics.is_synced());
        assert_eq!(lyrics.lines.len(), 2);

        let instrumental: Record =
            serde_json::from_str(r#"{ "instrumental": true, "plainLyrics": null }"#).unwrap();
        assert!(lyrics_of(&instrumental).is_none());
    }

    #[test]
    fn tries_the_given_names_then_simpler_ones() {
        let mut song = Song {
            artists: "Mira Vale, Ode & Kestrel".into(),
            title: "Glass Harbour (Official Video) [4K Lyric Visualizer]".into(),
            ..Song::default()
        };
        assert_eq!(
            attempts(&song),
            [
                (song.artists.clone(), song.title.clone()),
                ("Mira Vale".into(), "Glass Harbour".into()),
            ]
        );
        song.artists = "Ode".into();
        song.title = "Tide (Reprise)".into();
        assert_eq!(attempts(&song).len(), 1);
        song.artists.clear();
        assert!(attempts(&song).is_empty());
    }

    #[test]
    fn synced_beats_plain_and_youtube_plain_beats_other_plain() {
        let lyrics = |synced: bool, text: &str| Lyrics {
            lines: vec![LyricLine {
                start_ms: synced.then_some(0),
                text: text.into(),
            }],
            source: String::new(),
        };
        let text = |r: Result<Option<Lyrics>, Error>| r.unwrap().unwrap().lines[0].text.clone();
        let youtube = || Ok(Some(lyrics(false, "yt")));
        assert_eq!(
            text(prefer(youtube(), Ok(Some(lyrics(true, "lrc"))))),
            "lrc"
        );
        assert_eq!(
            text(prefer(youtube(), Ok(Some(lyrics(false, "lrc"))))),
            "yt"
        );
        assert_eq!(text(prefer(youtube(), Err(Error::Parse("x")))), "yt");
        assert_eq!(
            text(prefer(Ok(None), Ok(Some(lyrics(false, "lrc"))))),
            "lrc"
        );
        assert!(prefer(Ok(None), Ok(None)).unwrap().is_none());
        assert!(prefer(Err(Error::SignedOut), Ok(None)).is_err());
        assert_eq!(
            text(prefer(Err(Error::SignedOut), Ok(Some(lyrics(true, "lrc"))))),
            "lrc"
        );
    }

    /// `NEIRO_LIVE_LRCLIB="artist|title|seconds" cargo test asks_lrclib -- --ignored --nocapture`
    #[tokio::test]
    #[ignore = "asks lrclib.net"]
    async fn asks_lrclib() {
        let Ok(spec) = std::env::var("NEIRO_LIVE_LRCLIB") else {
            return;
        };
        let mut parts = spec.split('|');
        let song = Song {
            artists: parts.next().unwrap_or_default().into(),
            title: parts.next().unwrap_or_default().into(),
            duration_secs: parts.next().and_then(|s| s.parse().ok()),
            ..Song::default()
        };
        let found = lrclib(&reqwest::Client::new(), &song).await.unwrap();
        println!(
            "synced: {:?}, lines: {:?}",
            found.as_ref().map(Lyrics::is_synced),
            found.map(|l| l.lines.len())
        );
    }
}
