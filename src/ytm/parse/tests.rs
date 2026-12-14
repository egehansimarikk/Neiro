//! Fixtures are invented; only the structure mirrors InnerTube.

use serde_json::{Value, json};

use super::*;

fn linked(text: &str, id: &str, page_type: &str) -> Value {
    json!({"text": text, "navigationEndpoint": browse(id, page_type)})
}

fn browse(id: &str, page_type: &str) -> Value {
    json!({"browseEndpoint": {"browseId": id, "browseEndpointContextSupportedConfigs":
        {"browseEndpointContextMusicConfig": {"pageType": page_type}}}})
}

fn dot() -> Value {
    json!({"text": " • "})
}

fn column(runs: Vec<Value>) -> Value {
    json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}})
}

fn thumbs(name: &str) -> Value {
    json!({"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
        {"url": format!("https://img.example/{name}=w60-h60")},
        {"url": format!("https://img.example/{name}=w120-h120")}
    ]}}})
}

fn song_row(id: &str, title: &str) -> Value {
    json!({"musicResponsiveListItemRenderer": {
        "thumbnail": thumbs(id),
        "badges": [{"musicInlineBadgeRenderer": {"icon": {"iconType": "MUSIC_EXPLICIT_BADGE"}}}],
        "playlistItemData": {"videoId": id},
        "flexColumns": [
            column(vec![json!({"text": title})]),
            column(vec![
                json!({"text": "Song"}), dot(),
                linked("Nil Aras", "UCartist", "MUSIC_PAGE_TYPE_ARTIST"), dot(),
                linked("Paper Tides", "MPREb_album", "MUSIC_PAGE_TYPE_ALBUM"), dot(),
                json!({"text": "3:05"}),
            ]),
            column(vec![json!({"text": "12K plays"})]),
        ]
    }})
}

fn tile(title: &str, endpoint: Value) -> Value {
    json!({"musicTwoRowItemRenderer": {
        "title": {"runs": [{"text": title}]},
        "subtitle": {"runs": [{"text": "Playlist"}, dot(), {"text": "Neiro Tests"}]},
        "thumbnailRenderer": thumbs("tile"),
        "navigationEndpoint": endpoint
    }})
}

fn carousel(title: &str, contents: Vec<Value>) -> Value {
    json!({"musicCarouselShelfRenderer": {
        "header": {"musicCarouselShelfBasicHeaderRenderer": {
            "title": {"runs": [{"text": title}]},
            "strapline": {"runs": [{"text": "FOR YOU"}]}
        }},
        "contents": contents
    }})
}

#[test]
fn parses_durations() {
    assert_eq!(duration("3:15"), Some(195));
    assert_eq!(duration("1:02:03"), Some(3723));
    assert_eq!(duration("2014"), None);
    assert_eq!(duration("12K plays"), None);
    assert_eq!(duration("a:b"), None);
}

#[test]
fn reads_a_song_row() {
    let row = song_row("vid00000001", "Harbour Song");
    let Some(Item::Song(song)) = list_item(&row["musicResponsiveListItemRenderer"]) else {
        panic!("not a song");
    };
    assert_eq!(song.video_id, "vid00000001");
    assert_eq!(song.title, "Harbour Song");
    assert_eq!(song.artists, "Nil Aras");
    assert_eq!(song.artist_id.as_deref(), Some("UCartist"));
    assert_eq!(song.album, "Paper Tides");
    assert_eq!(song.album_id.as_deref(), Some("MPREb_album"));
    assert_eq!(song.duration_secs, Some(185));
    assert!(song.explicit);
    assert_eq!(
        song.thumbnail.as_deref(),
        Some("https://img.example/vid00000001=w120-h120")
    );
}

#[test]
fn reads_a_feed_with_cards_songs_and_continuation() {
    let root = json!({"contents": {"sectionListRenderer": {
        "contents": [
            carousel("Mixes", vec![
                tile("Evening", browse("VLPLtest", "MUSIC_PAGE_TYPE_PLAYLIST")),
                tile("Radio", json!({"watchPlaylistEndpoint": {"playlistId": "RDtest"}})),
                tile("A video", json!({"watchEndpoint": {"videoId": "vid00000002"}})),
                tile("A podcast", browse("MPSPx", "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE")),
            ]),
            carousel("Quick picks", vec![song_row("vid00000003", "Third")]),
            carousel("Empty", vec![]),
        ],
        "continuations": [{"nextContinuationData": {"continuation": "MORE"}}]
    }}});
    let feed = feed(&root);
    assert_eq!(feed.continuation, Some(Continuation::Legacy("MORE".into())));
    assert_eq!(feed.shelves.len(), 2);
    assert_eq!(feed.shelves[0].title, "Mixes");
    assert_eq!(feed.shelves[0].strapline, "FOR YOU");
    let ids: Vec<&str> = feed.shelves[0]
        .items
        .iter()
        .map(|i| match i {
            Item::Card(c) => c.id.as_str(),
            Item::Song(s) => s.video_id.as_str(),
        })
        .collect();
    assert_eq!(ids, ["VLPLtest", "RD:RDtest", "vid00000002"]);
}

#[test]
fn reads_search_results_including_the_top_card() {
    let root = json!({"contents": [
        {"musicCardShelfRenderer": {
            "title": {"runs": [linked("Nil Aras", "UCartist", "MUSIC_PAGE_TYPE_ARTIST")]},
            "subtitle": {"runs": [{"text": "Artist"}]},
            "thumbnail": thumbs("artist"),
            "contents": [{"musicResponsiveListItemRenderer": {
                "playlistItemData": {"videoId": "vid00000004"},
                "flexColumns": [
                    column(vec![json!({"text": "Top"})]),
                    column(vec![json!({"text": "Song"}), dot(), json!({"text": "2:00"})]),
                ]
            }}]
        }},
        {"itemSectionRenderer": {"contents": [song_row("vid00000005", "Fifth")]}},
    ]});
    let items = search(&root);
    assert_eq!(items.len(), 3);
    assert!(matches!(&items[0], Item::Card(c) if c.kind == CardKind::Artist));
    assert!(matches!(&items[1], Item::Song(s) if s.artists == "Nil Aras"
        && s.duration_secs == Some(120)));
    assert!(matches!(&items[2], Item::Song(s) if s.video_id == "vid00000005"));
}

#[test]
fn album_rows_inherit_the_header() {
    let root = json!({"contents": {"twoColumnBrowseResultsRenderer": {
        "tabs": [{"musicResponsiveHeaderRenderer": {
            "title": {"runs": [{"text": "Paper Tides"}]},
            "straplineTextOne": {"runs": [linked("Nil Aras", "UCartist", "MUSIC_PAGE_TYPE_ARTIST")]},
            "subtitle": {"runs": [{"text": "Album"}, dot(), {"text": "2031"}]},
            "description": {"musicDescriptionShelfRenderer": {"description": {"runs": [{"text": "Made up."}]}}},
            "thumbnail": thumbs("cover")
        }}],
        "secondaryContents": {"sectionListRenderer": {"contents": [
            {"musicShelfRenderer": {"contents": [{"musicResponsiveListItemRenderer": {
                "playlistItemData": {"videoId": "vid00000006"},
                "flexColumns": [column(vec![json!({"text": "One"})]), column(vec![])],
                "fixedColumns": [{"musicResponsiveListItemFixedColumnRenderer": {"text": {"runs": [{"text": "4:00"}]}}}]
            }}]}},
            carousel("Related", vec![tile("Other", browse("MPREb_other", "MUSIC_PAGE_TYPE_ALBUM"))]),
        ]}}
    }}});
    let page = page(&root, "MPREb_album");
    assert_eq!(page.title, "Paper Tides");
    assert_eq!(page.subtitle, "Nil Aras • Album • 2031");
    assert_eq!(page.description, "Made up.");
    assert!(!page.is_artist);
    assert_eq!(page.songs.len(), 1);
    let song = &page.songs[0];
    assert_eq!(song.artists, "Nil Aras");
    assert_eq!(song.album, "Paper Tides");
    assert_eq!(song.duration_secs, Some(240));
    assert_eq!(song.thumbnail, page.thumbnail);
    assert_eq!(page.shelves.len(), 1);
}

#[test]
fn playlist_pages_and_their_continuations() {
    let token = json!({"continuationItemRenderer": {"continuationEndpoint":
        {"continuationCommand": {"token": "NEXT"}}}});
    let root = json!({"contents": {"musicPlaylistShelfRenderer": {
        "contents": [song_row("vid00000007", "Seven"), token]
    }}});
    let page = page(&root, "VLPLtest");
    assert_eq!(page.songs.len(), 1);
    assert_eq!(page.continuation, Some(Continuation::Token("NEXT".into())));

    let more = json!({"onResponseReceivedActions": [{"appendContinuationItemsAction":
        {"continuationItems": [song_row("vid00000008", "Eight")]}}]});
    let (songs, next) = more_songs(&more);
    assert_eq!(songs.len(), 1);
    assert_eq!(next, None);
}

#[test]
fn reads_a_watch_queue_without_duplicate_versions() {
    let video = |id: &str| {
        json!({"playlistPanelVideoRenderer": {
            "videoId": id,
            "title": {"runs": [{"text": id}]},
            "lengthText": {"runs": [{"text": "1:30"}]},
            "longBylineText": {"runs": [{"text": "Nil Aras"}, dot(), {"text": "2031"}]}
        }})
    };
    let root = json!({"musicQueueRenderer": {"content": {"playlistPanelRenderer": {
        "contents": [
            video("vid00000009"),
            {"playlistPanelVideoWrapperRenderer": {
                "primaryRenderer": video("vid00000010"),
                "counterpart": [{"counterpartRenderer": video("vid00000011")}]
            }},
            {"automixPreviewVideoRenderer": {"content": video("vid00000012")}},
        ],
        "continuations": [{"nextRadioContinuationData": {"continuation": "RADIO"}}]
    }}}});
    let radio = radio(&root);
    let ids: Vec<&str> = radio.songs.iter().map(|s| s.video_id.as_str()).collect();
    assert_eq!(ids, ["vid00000009", "vid00000010"]);
    assert_eq!(radio.songs[0].artists, "Nil Aras");
    assert_eq!(radio.songs[0].duration_secs, Some(90));
    assert_eq!(
        radio.continuation,
        Some(Continuation::Legacy("RADIO".into()))
    );
}

#[test]
fn a_radio_prefers_album_audio_and_names_its_automix() {
    let video = |id: &str, kind: &str| {
        json!({"playlistPanelVideoRenderer": {
            "videoId": id,
            "title": {"runs": [{"text": id}]},
            "navigationEndpoint": {"watchEndpoint": {"watchEndpointMusicSupportedConfigs":
                {"watchEndpointMusicConfig": {"musicVideoType": kind}}}}
        }})
    };
    let root = json!({"playlistPanelRenderer": {"contents": [
        {"playlistPanelVideoWrapperRenderer": {
            "primaryRenderer": video("vid00000020", "MUSIC_VIDEO_TYPE_OMV"),
            "counterpart": [{"counterpartRenderer":
                video("vid00000021", "MUSIC_VIDEO_TYPE_ATV")}]
        }},
        {"automixPreviewVideoRenderer": {"content": {"automixPlaylistVideoRenderer": {
            "navigationEndpoint": {"watchPlaylistEndpoint": {"playlistId": "RDAMPLtest"}}
        }}}}
    ]}});
    let radio = radio(&root);
    assert_eq!(radio.songs.len(), 1);
    assert_eq!(radio.songs[0].video_id, "vid00000021");
    assert_eq!(radio.automix.as_deref(), Some("RDAMPLtest"));
}

#[test]
fn reads_both_kinds_of_lyrics() {
    let watch = json!({"tabs": [
        {"tabRenderer": {"endpoint": browse("MPLYtest", "MUSIC_PAGE_TYPE_TRACK_LYRICS")}}
    ]});
    assert_eq!(lyrics_tab(&watch).as_deref(), Some("MPLYtest"));
    assert_eq!(lyrics_tab(&json!({})), None);

    let timed = json!({"model": {"timedLyricsData": [
        {"lyricLine": "first", "cueRange": {"startTimeMilliseconds": "80"}},
        {"lyricLine": "second", "cueRange": {"startTimeMilliseconds": "2500"}},
    ], "sourceMessage": "Source: Example"}});
    let lyrics = timed_lyrics(&timed).expect("timed lyrics");
    assert!(lyrics.is_synced());
    assert_eq!(lyrics.lines[1].start_ms, Some(2500));
    assert_eq!(lyrics.source, "Source: Example");
    assert!(timed_lyrics(&json!({})).is_none());

    let plain = json!({"musicDescriptionShelfRenderer": {
        "description": {"runs": [{"text": "a\r\nb\n\nc"}]},
        "footer": {"runs": [{"text": "Source: Example"}]}
    }});
    let lyrics = plain_lyrics(&plain).expect("plain lyrics");
    assert!(!lyrics.is_synced());
    assert_eq!(lyrics.lines.len(), 4);
    assert_eq!(lyrics.lines[0].text, "a");
}

/// Checks the parsers against saved real responses (not in the repository):
/// `NEIRO_TEST_RESPONSES=<dir> cargo test parses_saved_responses -- --ignored --nocapture`.
#[test]
#[ignore = "needs saved InnerTube responses"]
fn parses_saved_responses() {
    let dir = std::path::PathBuf::from(
        std::env::var_os("NEIRO_TEST_RESPONSES").expect("set NEIRO_TEST_RESPONSES"),
    );
    let load = |name: &str| -> Value {
        let bytes = std::fs::read(dir.join(format!("{name}.json"))).expect(name);
        serde_json::from_slice(&bytes).expect(name)
    };
    let summary = |shelves: &[Shelf]| {
        shelves
            .iter()
            .map(|s| (s.title.clone(), s.items.len()))
            .collect::<Vec<_>>()
    };
    for name in ["home", "explore"] {
        let feed = feed(&load(name));
        println!(
            "{name}: {:?} more={}",
            summary(&feed.shelves),
            feed.continuation.is_some()
        );
        assert!(!feed.shelves.is_empty());
    }
    for name in [
        "search_all",
        "search_songs",
        "search_albums",
        "search_artists",
        "search_playlists",
    ] {
        let items = search(&load(name));
        println!("{name}: {} items, first {:?}", items.len(), items.first());
        assert!(!items.is_empty());
    }
    for (name, id) in [("album", "MPREb_x"), ("playlist", "VLx"), ("artist", "UCx")] {
        let p = page(&load(name), id);
        println!(
            "{name}: {:?} / {:?} songs={} first={:?} shelves={:?} more={}",
            p.title,
            p.subtitle,
            p.songs.len(),
            p.songs.first(),
            summary(&p.shelves),
            p.continuation.is_some()
        );
        assert!(!p.title.is_empty() && !p.songs.is_empty() && p.thumbnail.is_some());
    }
    let queue = radio(&load("radio"));
    println!(
        "radio: {} songs, first {:?}, more={}",
        queue.songs.len(),
        queue.songs.first(),
        queue.continuation.is_some()
    );
    assert!(queue.songs.len() > 5);
    assert!(lyrics_tab(&load("watch")).is_some());
    let timed = timed_lyrics(&load("lyrics_timed")).expect("timed");
    println!("timed: {} lines, {:?}", timed.lines.len(), timed.source);
    let plain = plain_lyrics(&load("lyrics_plain")).expect("plain");
    println!("plain: {} lines, {:?}", plain.lines.len(), plain.source);
}

#[test]
fn reads_the_account_from_either_menu() {
    let menu = json!({"actions": [{"openPopupAction": {"popup": {"multiPageMenuRenderer": {
        "header": {"activeAccountHeaderRenderer": {
            "accountName": {"runs": [{"text": "Deniz Örnek"}]},
            "accountPhoto": {"thumbnails": [
                {"url": "//yt3.example/small"}, {"url": "//yt3.example/large"}
            ]}
        }}
    }}}}]});
    let account = account(&menu).unwrap();
    assert_eq!(account.name, "Deniz Örnek");
    assert_eq!(account.avatar.as_deref(), Some("https://yt3.example/large"));

    let list = json!({"contents": [{"accountSectionListRenderer": {"contents": [
        {"accountItemSectionRenderer": {"contents": [
            {"accountItem": {"accountName": {"simpleText": "Other"}, "isSelected": false}},
            {"accountItem": {"accountName": {"simpleText": "Chosen"}, "isSelected": true}}
        ]}}
    ]}}]});
    let chosen = super::account(&list).unwrap();
    assert_eq!((chosen.name.as_str(), chosen.avatar), ("Chosen", None));
    assert!(super::account(&json!({})).is_none());
}

#[test]
fn skips_german_labels_when_looking_for_the_artist() {
    let runs = [
        json!({"text": "Titel"}),
        dot(),
        json!({"text": "12.000 Wiedergaben"}),
        dot(),
        json!({"text": "Die Beispielband"}),
        dot(),
        json!({"text": "3:05"}),
    ];
    assert_eq!(byline(&runs).artists, "Die Beispielband");
}
