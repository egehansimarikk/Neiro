//! Reading Home from the slow stand-in for YouTube of [`super::library_tests`].

use std::time::Instant;

use futures_util::future::join3;

use super::{
    library_tests::{Fixture, LATENCY},
    *,
};
use crate::ytm::model::ShelfKind;

/// A row in one word: its title, or what it is.
fn names(feed: &Feed) -> Vec<String> {
    let name = |shelf: &Shelf| match shelf.kind {
        ShelfKind::Server => shelf.title.clone(),
        own => format!("{own:?}"),
    };
    feed.shelves.iter().map(name).collect()
}

struct Shown {
    extent: Extent,
    rows: Vec<String>,
    at: Duration,
}

/// What was shown on the way, and the answer.
async fn read(yt: &YtMusic) -> (Vec<Shown>, Result<Feed, Error>) {
    let started = Instant::now();
    let parts = Mutex::new(Vec::new());
    let end = yt
        .home(|feed, extent| {
            let (rows, at) = (names(&feed), started.elapsed());
            lock(&parts).push(Shown { extent, rows, at });
        })
        .await;
    (parts.into_inner().unwrap(), end)
}

async fn saved(fixture: &Fixture) -> SavedHome {
    for _ in 0..100 {
        if let Some(home) = fixture.store.personal(SAVED_HOME).unwrap() {
            return home;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("Home was not saved");
}

const ALL: [&str; 9] = [
    "QuickPicks",
    "Mixes",
    "Liked",
    "Playlists",
    "Like l0-0",
    "For you",
    "For you 2",
    "Charts",
    "New",
];

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn home_comes_in_parts_and_from_the_saved_copy_next_time() {
    let fixture = Fixture::new("home").await;
    let yt = fixture.start().await;
    // As at the start (and, with Explore open, after a change of language).
    let ((parts, end), library, explore) = join3(read(&yt), yt.library(|_| ()), yt.explore()).await;
    assert!(library.liked.is_ok() && explore.is_ok());
    assert_eq!(names(&end.unwrap()), ALL);
    assert!(parts.iter().all(|p| p.extent == Extent::Part));
    // Something is there well before everything is.
    let (first, last) = (&parts[0], &parts[parts.len() - 1]);
    assert_eq!(last.rows, ALL);
    assert!(first.at + LATENCY < last.at, "{:?} {:?}", first.at, last.at);
    // Nobody asks what somebody else has asked.
    let mut asked = std::mem::take(&mut *lock(&fixture.log));
    asked.sort_unstable();
    let twice: Vec<&[String]> = asked.windows(2).filter(|w| w[0] == w[1]).collect();
    assert!(twice.is_empty(), "{twice:?}");

    // The next start shows it at once, and changes nothing when nothing changed.
    saved(&fixture).await;
    let yt = fixture.start().await;
    let (parts, end) = read(&yt).await;
    assert_eq!(names(&end.unwrap()), ALL);
    assert_eq!(parts.len(), 1);
    assert_eq!(
        (parts[0].extent, &parts[0].rows[..]),
        (Extent::Saved, &ALL.map(String::from)[..])
    );
    assert!(parts[0].at < LATENCY, "{:?}", parts[0].at);

    // Titles in another language are of no use.
    yt.set_locale(Locale {
        hl: "tr".into(),
        gl: "TR".into(),
    });
    let (parts, _) = read(&yt).await;
    assert!(parts.iter().all(|p| p.extent == Extent::Part));

    // Nothing is left once the account is gone.
    yt.forget_library().await;
    let home: Option<SavedHome> = fixture.store.personal(SAVED_HOME).unwrap();
    assert!(home.is_none());
    let _ = std::fs::remove_dir_all(&fixture.paths.config_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_that_fails_leaves_its_saved_rows() {
    let fixture = Fixture::new("home-broken").await;
    let yt = fixture.start().await;
    read(&yt).await.1.unwrap();
    saved(&fixture).await;

    // The likes, and half of a TV page.
    lock(&fixture.broken).extend(["VLLM", "TV-H1"].map(String::from));
    let yt = fixture.start().await;
    let (parts, end) = read(&yt).await;
    assert_eq!(names(&end.unwrap()), ALL);
    assert!(parts.iter().all(|p| p.rows == ALL));

    // Everything: the saved copy is shown, but it is no answer.
    lock(&fixture.broken).extend(
        [
            "FEplaylist_aggregation",
            "FElibrary",
            "FEmusic_liked_playlists",
            "FEmusic_listening_review",
            "FEwhat_to_watch",
            "FEtopics_music",
        ]
        .map(String::from),
    );
    let yt = fixture.start().await;
    let (parts, end) = read(&yt).await;
    assert_eq!((parts.len(), parts[0].extent), (1, Extent::Saved));
    assert!(end.is_err());
    assert_eq!(
        names(&Feed {
            shelves: saved(&fixture).await.rows.shelves(),
            continuation: None
        }),
        ALL
    );

    // And with nothing saved.
    yt.forget_library().await;
    let (parts, end) = read(&yt).await;
    assert!(parts.is_empty() && end.is_err());
    let _ = std::fs::remove_dir_all(&fixture.paths.config_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_radio_does_not_take_the_related_row_along() {
    let fixture = Fixture::new("home-radio").await;
    lock(&fixture.broken).insert("l0-0".into());
    let yt = fixture.start().await;
    let (_, end) = read(&yt).await;
    let rows = names(&end.unwrap());
    assert!(rows.iter().any(|r| r == "Like l0-1"), "{rows:?}");
    assert!(rows.iter().any(|r| r == "Mixes"), "{rows:?}");
    let _ = std::fs::remove_dir_all(&fixture.paths.config_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_home_read_for_a_former_account_is_not_saved() {
    let fixture = Fixture::new("home-former").await;
    let yt = fixture.start().await;
    let gone = async {
        tokio::time::sleep(LATENCY / 2).await;
        yt.forget_library().await;
    };
    let ((_, end), ()) = join(read(&yt), gone).await;
    assert!(end.is_ok());
    tokio::time::sleep(LATENCY).await;
    let home: Option<SavedHome> = fixture.store.personal(SAVED_HOME).unwrap();
    assert!(home.is_none());
    let _ = std::fs::remove_dir_all(&fixture.paths.config_dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_out_the_first_rows_do_not_wait_for_the_others() {
    let fixture = Fixture::new("home-public").await;
    TokenStore::new(fixture.paths.oauth_file())
        .delete()
        .unwrap();
    let disk =
        DiskCache::open(&fixture.paths.cache_index_file(), &fixture.paths.cache_dir).unwrap();
    let yt = fixture.start_as(false, Some(disk)).await;
    let (parts, end) = read(&yt).await;
    assert_eq!(names(&end.unwrap()), ["Public", "Public 2"]);
    assert_eq!(parts.len(), 1);
    assert_eq!(
        (parts[0].extent, &parts[0].rows[..]),
        (Extent::Part, &["Public".to_owned()][..])
    );

    // Too old a copy is shown until the new one is there, whole.
    let ttl = Duration::ZERO;
    let shown = Mutex::new(Vec::new());
    for _ in 0..100 {
        lock(&shown).clear();
        let meanwhile = |old: &Feed| lock(&shown).push(names(old));
        let fetch = async { Ok(Feed::default()) };
        let answer = yt
            .cached_until("home", ttl, has_rows, meanwhile, fetch)
            .await;
        assert!(answer.unwrap().shelves.is_empty());
        // It is written in the background.
        if !lock(&shown).is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(*lock(&shown), [["Public", "Public 2"]]);
    let _ = std::fs::remove_dir_all(&fixture.paths.config_dir);
}
