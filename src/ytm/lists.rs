//! Reading the account's lists (library, liked songs, playlists) without making anyone wait for
//! all of it: parts are handed on as they arrive, an answer several parts of the app want is
//! asked for once, and the last complete copy is kept until sign-out to be shown first.

use std::{
    collections::{HashMap, HashSet},
    hash::Hash,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use serde::{Serialize, de::DeserializeOwned};

use super::{Error, model::Continuation, tv::Tiles};
use crate::storage::{self, Store};

/// Requests for one list (about 100 songs each).
pub(super) const MAX_PAGES: usize = 20;
/// How long an answer serves everyone who asks the same. Long enough for the start, where Home,
/// the library and the playlists' badges want the same lists; a refresh by hand drops it.
const RECENT: Duration = Duration::from_secs(60);

/// How much of a list an answer holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Extent {
    /// All of it as it was the last time. Newer answers follow.
    Saved,
    /// Its first parts as they are now. More follows, unless reading on fails.
    Part,
    /// All of it as it is now.
    Whole,
}

/// A list of which only the start, `fresh`, has been read anew: what followed it in the `old` copy
/// is still taken to follow. Nothing is listed twice.
pub fn splice<'a, T: Clone, K: Eq + Hash>(
    fresh: &'a [T],
    old: &'a [T],
    key: impl Fn(&'a T) -> K,
) -> Vec<T> {
    let places: HashMap<K, usize> = old.iter().map(&key).zip(0..).collect();
    // How far reading has come in the old copy. Told by the end of `fresh`, because an old song
    // liked again is at the start now. What is missing before that is gone.
    let read_over = fresh
        .iter()
        .rev()
        .find_map(|item| places.get(&key(item)))
        .map_or(0, |last| last + 1);
    let new: HashSet<K> = fresh.iter().map(&key).collect();
    let rest = old[read_over..]
        .iter()
        .filter(|item| !new.contains(&key(item)));
    fresh.iter().chain(rest).cloned().collect()
}

/// The items of a list whose first part is `tiles`: `take` picks them out of a part, `more` asks
/// for the part behind a continuation token (with its number, from 1), and `show` gets everything
/// read so far whenever there is more to wait for. Also returns whether that is the whole list;
/// not if a later part failed, for the first ones are worth having all the same.
pub(super) async fn read_on<T, F>(
    mut tiles: Arc<Tiles>,
    take: impl Fn(&Tiles) -> &[T],
    more: impl Fn(String, usize) -> F,
    mut show: impl FnMut(&[T]),
) -> (Vec<T>, bool)
where
    T: Clone,
    F: Future<Output = Result<Arc<Tiles>, Error>>,
{
    let mut items = take(&tiles).to_vec();
    for page in 1..MAX_PAGES {
        let Some(Continuation::Token(token) | Continuation::Legacy(token)) = &tiles.continuation
        else {
            break;
        };
        show(&items);
        match more(token.clone(), page).await {
            Ok(next) if !take(&next).is_empty() => {
                items.extend_from_slice(take(&next));
                tiles = next;
            }
            Ok(_) => break,
            Err(err) => {
                tracing::debug!(%err, "could not load the whole list");
                return (items, false);
            }
        }
    }
    (items, true)
}

type Slot<T> = Arc<tokio::sync::Mutex<Option<(Instant, Arc<T>)>>>;

/// The answers of the last moments (the account's lists, Home's radios and rows), by what was
/// asked.
pub(super) struct Recent<T>(Mutex<HashMap<String, Slot<T>>>);

impl<T> Default for Recent<T> {
    fn default() -> Self {
        Self(Mutex::default())
    }
}

fn is_recent(at: Instant) -> bool {
    at.elapsed() < RECENT
}

impl<T> Recent<T> {
    fn slot(&self, key: &str) -> Slot<T> {
        let mut slots = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        // One that is locked is being asked for.
        slots.retain(|_, slot| {
            slot.try_lock().map_or(true, |answer| {
                answer.as_ref().is_some_and(|a| is_recent(a.0))
            })
        });
        Arc::clone(slots.entry(key.to_owned()).or_default())
    }

    /// The recent answer for `key`, or `ask`'s. Whoever comes while it is being asked for waits
    /// for that answer; a failure is not shared, the next one asks again.
    pub async fn get_or_ask(
        &self,
        key: &str,
        ask: impl Future<Output = Result<T, Error>>,
    ) -> Result<Arc<T>, Error> {
        let slot = self.slot(key);
        let mut answer = slot.lock().await;
        if let Some((at, value)) = &*answer
            && is_recent(*at)
        {
            return Ok(Arc::clone(value));
        }
        let value = Arc::new(ask.await?);
        *answer = Some((Instant::now(), Arc::clone(&value)));
        Ok(value)
    }

    /// Ask anew from now on; also instead of waiting for what is on its way.
    pub fn forget(&self) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

/// The last complete copies of the account's lists, in the settings database until sign-out.
#[derive(Default)]
pub(super) struct Kept {
    store: Option<Arc<Store>>,
    /// Bumped when the account goes: what was asked for before is not written after.
    epoch: AtomicU64,
    /// Held while writing, so that nothing is written behind a deletion's back.
    writing: Mutex<()>,
}

impl Kept {
    pub fn new(store: Option<Arc<Store>>) -> Self {
        Self {
            store,
            ..Self::default()
        }
    }

    /// To be taken before asking for what will be saved.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::SeqCst)
    }

    pub async fn load<T>(self: &Arc<Self>, key: String) -> Option<T>
    where
        T: DeserializeOwned + Send + 'static,
    {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            this.store
                .as_ref()?
                .personal(&key)
                .inspect_err(|err| tracing::debug!(%err, "could not read a saved list"))
                .ok()
                .flatten()
        })
        .await
        .ok()?
    }

    /// Change what is stored, unless the account has gone since `epoch`. Nothing waits for it.
    fn write(
        self: &Arc<Self>,
        epoch: u64,
        change: impl FnOnce(&Store) -> Result<(), storage::Error> + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let Some(store) = &this.store else { return };
            let _writing = this.writing.lock().unwrap_or_else(PoisonError::into_inner);
            if this.epoch() == epoch
                && let Err(err) = change(store)
            {
                tracing::debug!(%err, "could not save a list");
            }
        })
    }

    pub fn save<T: Serialize + Send + 'static>(
        self: &Arc<Self>,
        epoch: u64,
        key: String,
        value: T,
    ) -> tokio::task::JoinHandle<()> {
        self.write(epoch, move |store| store.put_personal(&key, &value))
    }

    /// Drop the copies whose key `keep` refuses.
    pub fn retain(
        self: &Arc<Self>,
        epoch: u64,
        keep: impl Fn(&str) -> bool + Send + 'static,
    ) -> tokio::task::JoinHandle<()> {
        self.write(epoch, move |store| store.retain_personal(keep))
    }

    /// The account is gone, and everything saved about it. Blocking.
    pub fn forget(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        let _writing = self.writing.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(store) = &self.store
            && let Err(err) = store.forget_personal()
        {
            tracing::warn!(%err, "could not delete the saved lists");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use super::*;
    use crate::{storage::test_dir, ytm::model::Song};

    fn part(ids: &[&str], next: Option<&str>) -> Arc<Tiles> {
        Arc::new(Tiles {
            songs: ids
                .iter()
                .map(|id| Song {
                    video_id: (*id).into(),
                    ..Song::default()
                })
                .collect(),
            continuation: next.map(|t| Continuation::Token(t.into())),
            ..Tiles::default()
        })
    }

    fn ids(songs: &[Song]) -> Vec<String> {
        songs.iter().map(|s| s.video_id.clone()).collect()
    }

    #[test]
    fn a_fresh_start_goes_before_the_rest_of_the_old_copy() {
        let spliced = |fresh: &[u32], old: &[u32]| splice(fresh, old, |i| *i);
        assert_eq!(spliced(&[9, 1, 2], &[1, 2, 3, 4]), [9, 1, 2, 3, 4]);
        // 1 was taken out.
        assert_eq!(spliced(&[2, 3], &[1, 2, 3, 4]), [2, 3, 4]);
        // 5 was liked again: the ones between are still there.
        assert_eq!(spliced(&[5, 1, 2], &[1, 2, 3, 4, 5]), [5, 1, 2, 3, 4]);
        // Everything read so far is new, or there is no old copy.
        assert_eq!(spliced(&[8, 9], &[1, 2]), [8, 9, 1, 2]);
        assert_eq!(spliced(&[1, 2], &[]), [1, 2]);
        assert_eq!(spliced(&[1, 2, 3], &[1, 2]), [1, 2, 3]);
    }

    #[tokio::test]
    async fn the_first_part_is_shown_before_the_next_is_asked_for() {
        let log = RefCell::new(Vec::new());
        let (songs, whole) = read_on(
            part(&["a", "b"], Some("2")),
            |t| &t.songs,
            |token, page| {
                log.borrow_mut().push(format!("ask {token} as {page}"));
                async move {
                    Ok(match token.as_str() {
                        "2" => part(&["c"], Some("3")),
                        _ => part(&["d"], None),
                    })
                }
            },
            |songs| log.borrow_mut().push(format!("show {}", songs.len())),
        )
        .await;
        assert_eq!(ids(&songs), ["a", "b", "c", "d"]);
        assert!(whole);
        assert_eq!(
            log.into_inner(),
            ["show 2", "ask 2 as 1", "show 3", "ask 3 as 2"]
        );
    }

    #[tokio::test]
    async fn a_list_that_breaks_off_is_not_the_whole_list() {
        let fails = |_: String, _: usize| async { Err(Error::Parse("offline")) };
        let first = part(&["a"], Some("2"));
        let (songs, whole) = read_on(first, |t| &t.songs, fails, |_| {}).await;
        assert_eq!((ids(&songs).len(), whole), (1, false));

        // One part needs no preview: the whole list is there.
        let shown = Cell::new(false);
        let first = part(&["a"], None);
        let (_, whole) = read_on(first, |t| &t.songs, fails, |_| shown.set(true)).await;
        assert!(whole && !shown.get());
    }

    #[tokio::test]
    async fn the_same_question_at_the_same_time_is_asked_once() {
        let recent = Recent::default();
        let asked = Cell::new(0);
        let ask = || async {
            asked.set(asked.get() + 1);
            tokio::task::yield_now().await;
            Ok(Tiles::default())
        };
        let (a, b) = futures_util::future::join(
            recent.get_or_ask("VLLM", ask()),
            recent.get_or_ask("VLLM", ask()),
        )
        .await;
        assert!(Arc::ptr_eq(&a.unwrap(), &b.unwrap()));
        assert_eq!(asked.get(), 1);
        recent.get_or_ask("VLPLx", ask()).await.unwrap();
        assert_eq!(asked.get(), 2);
        // A refresh asks again.
        recent.forget();
        recent.get_or_ask("VLLM", ask()).await.unwrap();
        assert_eq!(asked.get(), 3);
    }

    #[tokio::test]
    async fn a_failure_is_not_remembered() {
        let recent = Recent::default();
        let failure = async { Err(Error::Parse("offline")) };
        assert!(recent.get_or_ask("x", failure).await.is_err());
        let answer = recent.get_or_ask("x", async { Ok(Tiles::default()) });
        assert!(answer.await.is_ok());
    }

    #[tokio::test]
    async fn nothing_of_the_account_is_left_or_written_after_it_has_gone() {
        let dir = test_dir("kept");
        let store = Arc::new(Store::open(&dir.join("neiro.redb")).unwrap());
        let kept = Arc::new(Kept::new(Some(Arc::clone(&store))));
        let before = kept.epoch();
        kept.save(before, "a".into(), 1u32).await.unwrap();
        assert_eq!(kept.load::<u32>("a".into()).await, Some(1));

        kept.forget();
        assert_eq!(kept.load::<u32>("a".into()).await, None);
        // An answer to a question from before the sign-out.
        kept.save(before, "a".into(), 2u32).await.unwrap();
        assert_eq!(kept.load::<u32>("a".into()).await, None);
        kept.save(kept.epoch(), "a".into(), 3u32).await.unwrap();
        assert_eq!(kept.load::<u32>("a".into()).await, Some(3));
        drop(kept);
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
