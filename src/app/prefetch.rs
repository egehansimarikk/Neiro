//! The background download worker: the songs coming up in the queue, then the ones to be kept
//! offline. It follows a [`Plan`] that the UI replaces whenever the queue changes; a download the
//! new plan no longer wants is dropped on the spot.

use std::{collections::HashSet, future::Future, pin::pin, sync::Arc, time::Duration};

use futures_util::future::{Either, select};
use tokio::sync::watch;

use crate::storage::TrackMeta;

/// How long failed downloads rest before they are tried again.
const RETRY_AFTER: Duration = Duration::from_secs(300);
/// This many failures in a row look like no network: kept tracks wait.
const GIVE_UP_AFTER: u32 = 3;

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Job {
    pub video_id: String,
    pub meta: TrackMeta,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    /// The songs that play next, soonest first.
    pub next: Vec<Job>,
    /// Kept tracks that are not on disk yet.
    pub kept: Arc<Vec<Job>>,
    /// The current song is still opening: start nothing that would compete with it.
    pub hold: bool,
    /// Raised to have failed downloads tried again.
    pub attempt: u64,
}

impl Plan {
    /// Whether replacing this plan by `new` would change anything.
    pub fn differs(&self, new: &Plan) -> bool {
        self.next != new.next
            || !Arc::ptr_eq(&self.kept, &new.kept)
            || (self.hold, self.attempt) != (new.hold, new.attempt)
    }
}

/// What the worker needs from the rest of the app.
pub trait Fetcher: Send + Sync + 'static {
    fn has(&self, video_id: &str) -> impl Future<Output = bool> + Send;
    fn fetch(&self, video_id: &str) -> impl Future<Output = Option<Vec<u8>>> + Send;
    /// Whether it is on disk afterwards: a full cache may refuse it.
    fn store(&self, job: &Job, bytes: Vec<u8>) -> impl Future<Output = bool> + Send;
}

/// The first of `jobs` that is neither on disk nor known to fail.
async fn missing<'a>(
    fetcher: &impl Fetcher,
    jobs: &'a [Job],
    failed: &HashSet<String>,
) -> Option<&'a Job> {
    for job in jobs {
        if !failed.contains(&job.video_id) && !fetcher.has(&job.video_id).await {
            return Some(job);
        }
    }
    None
}

/// Whether the download of `job` should go on under `plan`.
async fn still_wanted(
    fetcher: &impl Fetcher,
    plan: &Plan,
    job: &Job,
    failed: &HashSet<String>,
) -> bool {
    let is_it = |j: &Job| j.video_id == job.video_id;
    if plan.next.iter().any(is_it) {
        return true;
    }
    // A kept track gives way to a song that is about to play.
    plan.kept.iter().any(is_it)
        && (plan.hold || missing(fetcher, &plan.next, failed).await.is_none())
}

/// Runs until the sending side of the plan is gone.
pub async fn run(fetcher: impl Fetcher, mut plans: watch::Receiver<Plan>) {
    // Not to be fetched: what failed, and what was stored (it may be a copy `has` does not count,
    // such as a lower quality one, which must not be downloaded over and over).
    let mut failed = HashSet::new();
    let mut done: HashSet<String> = HashSet::new();
    let mut in_a_row = 0;
    let mut attempt = 0;
    loop {
        let plan = plans.borrow_and_update().clone();
        if plan.attempt != attempt {
            attempt = plan.attempt;
            failed.clear();
            done.clear();
            in_a_row = 0;
        }
        // Once a song has left the plan it may be wanted afresh.
        done.retain(|id| {
            let is_it = |j: &Job| &j.video_id == id;
            plan.next.iter().any(is_it) || plan.kept.iter().any(is_it)
        });
        let skip: HashSet<String> = failed.union(&done).cloned().collect();
        let mut job = None;
        if !plan.hold {
            job = missing(&fetcher, &plan.next, &skip).await;
            if job.is_none() && in_a_row < GIVE_UP_AFTER {
                job = missing(&fetcher, &plan.kept, &skip).await;
            }
        }
        let Some(job) = job else {
            let changed = if failed.is_empty() {
                plans.changed().await
            } else {
                match tokio::time::timeout(RETRY_AFTER, plans.changed()).await {
                    Ok(changed) => changed,
                    Err(_) => {
                        failed.clear();
                        in_a_row = 0;
                        continue;
                    }
                }
            };
            if changed.is_err() {
                return;
            }
            continue;
        };

        let mut download = pin!(fetcher.fetch(&job.video_id));
        let bytes = loop {
            let answer = {
                let changed = pin!(plans.changed());
                match select(&mut download, changed).await {
                    Either::Left((bytes, _)) => Ok(bytes),
                    Either::Right((changed, _)) => Err(changed.is_ok()),
                }
            };
            match answer {
                Ok(bytes) => break Some(bytes),
                Err(false) => return,
                Err(true) => {
                    let new = plans.borrow_and_update().clone();
                    if !still_wanted(&fetcher, &new, job, &skip).await {
                        break None;
                    }
                }
            }
        };
        // Dropped as stale: not a failure.
        let Some(bytes) = bytes else { continue };
        let stored = match bytes {
            Some(bytes) => fetcher.store(job, bytes).await,
            None => false,
        };
        if stored {
            in_a_row = 0;
            done.insert(job.video_id.clone());
        } else {
            in_a_row += 1;
            failed.insert(job.video_id.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct Log {
        stored: Vec<String>,
        asked: Vec<String>,
    }

    /// "slow…" never arrives, "bad…" fails, "low…" is stored but not counted by `has`.
    #[derive(Default, Clone)]
    struct Fake(Arc<Mutex<Log>>);

    impl Fetcher for Fake {
        async fn has(&self, video_id: &str) -> bool {
            let stored = &self.0.lock().unwrap().stored;
            !video_id.starts_with("low") && stored.iter().any(|s| s == video_id)
        }

        async fn fetch(&self, video_id: &str) -> Option<Vec<u8>> {
            self.0.lock().unwrap().asked.push(video_id.to_owned());
            if video_id.starts_with("slow") {
                std::future::pending::<()>().await;
            }
            (!video_id.starts_with("bad")).then(Vec::new)
        }

        async fn store(&self, job: &Job, _bytes: Vec<u8>) -> bool {
            self.0.lock().unwrap().stored.push(job.video_id.clone());
            true
        }
    }

    fn jobs(ids: &[&str]) -> Vec<Job> {
        ids.iter()
            .map(|&id| Job {
                video_id: id.into(),
                ..Job::default()
            })
            .collect()
    }

    fn plan(next: &[&str], kept: &[&str]) -> Plan {
        Plan {
            next: jobs(next),
            kept: Arc::new(jobs(kept)),
            ..Plan::default()
        }
    }

    async fn until(log: &Fake, done: impl Fn(&Log) -> bool) {
        for _ in 0..2000 {
            if done(&log.0.lock().unwrap()) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        panic!("the worker stalled: {:?}", log.0.lock().unwrap().asked);
    }

    #[tokio::test]
    async fn upcoming_songs_come_before_kept_ones_and_failures_are_passed_over() {
        let fake = Fake::default();
        let (tx, rx) = watch::channel(plan(&["a", "bad", "b"], &["k"]));
        let worker = tokio::spawn(run(fake.clone(), rx));
        until(&fake, |log| log.stored.len() == 3).await;
        assert_eq!(fake.0.lock().unwrap().stored, ["a", "b", "k"]);
        assert_eq!(fake.0.lock().unwrap().asked, ["a", "bad", "b", "k"]);
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn a_skip_drops_the_stale_download_at_once() {
        let fake = Fake::default();
        let (tx, rx) = watch::channel(plan(&["slow1"], &[]));
        let worker = tokio::spawn(run(fake.clone(), rx));
        until(&fake, |log| log.asked == ["slow1"]).await;
        tx.send(plan(&["b"], &[])).unwrap();
        until(&fake, |log| log.stored == ["b"]).await;

        // A kept track gives way to what is about to play, and is taken up again after.
        tx.send(plan(&[], &["slow2"])).unwrap();
        until(&fake, |log| log.asked.len() == 3).await;
        tx.send(plan(&["c"], &["slow2"])).unwrap();
        until(&fake, |log| log.asked[3..] == ["c", "slow2"]).await;
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn a_copy_that_does_not_count_is_not_downloaded_again() {
        let fake = Fake::default();
        let (tx, rx) = watch::channel(plan(&["low", "b"], &[]));
        let worker = tokio::spawn(run(fake.clone(), rx));
        until(&fake, |log| log.stored.len() == 2).await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(fake.0.lock().unwrap().asked, ["low", "b"]);
        drop(tx);
        worker.await.unwrap();
    }

    #[tokio::test]
    async fn nothing_starts_while_the_current_song_opens() {
        let fake = Fake::default();
        let held = Plan {
            hold: true,
            ..plan(&["a"], &["k"])
        };
        let (tx, rx) = watch::channel(held);
        let worker = tokio::spawn(run(fake.clone(), rx));
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(fake.0.lock().unwrap().asked.is_empty());
        tx.send(plan(&["a"], &[])).unwrap();
        until(&fake, |log| log.stored == ["a"]).await;
        drop(tx);
        worker.await.unwrap();
    }
}
