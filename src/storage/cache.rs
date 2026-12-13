//! Size-bounded LRU cache under `$XDG_CACHE_HOME/neiro`: one file per entry, with a redb index of
//! sizes and last use. Blocking: call it from tokio's blocking pool or a track thread.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use redb::{Database, Durability, ReadableDatabase as _, ReadableTable as _, TableDefinition};
use sha2::{Digest as _, Sha256};

use super::{Error, hex};
use crate::shutdown;

mod tracks;
pub use tracks::{TrackMeta, TrackRecord};

/// `<kind>/<sha-256 of the key>` → (bytes, last used in ms, stored in ms).
const ENTRIES: TableDefinition<&str, (u64, u64, u64)> = TableDefinition::new("entries");
/// Every this many writes the index is made durable (the others are cheap, buffered commits).
const DURABLE_EVERY: u32 = 32;
/// The most the audio may take, until the settings say otherwise.
const DEFAULT_AUDIO_LIMIT: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    Covers,
    Audio,
    /// Feeds, pages and lyrics.
    Metadata,
}

impl Kind {
    const ALL: [Kind; 3] = [Kind::Covers, Kind::Audio, Kind::Metadata];

    fn dir(self) -> &'static str {
        match self {
            Kind::Covers => "covers",
            Kind::Audio => "audio",
            Kind::Metadata => "metadata",
        }
    }

    fn budget(self) -> u64 {
        const MIB: u64 = 1024 * 1024;
        match self {
            Kind::Covers => 200 * MIB,
            Kind::Audio => DEFAULT_AUDIO_LIMIT,
            Kind::Metadata => 32 * MIB,
        }
    }
}

#[derive(Default)]
struct State {
    /// Bytes stored per kind.
    totals: HashMap<Kind, u64>,
    /// Reads not yet written to the index: id → last use.
    touched: HashMap<String, u64>,
    /// Entries of tracks kept offline: never evicted, and not removed by clearing.
    protected: HashSet<String>,
    writes: u32,
}

struct Inner {
    root: PathBuf,
    db: Database,
    state: Mutex<State>,
    budget: fn(Kind) -> u64,
    /// The chosen size of the audio cache; 0 leaves it to `budget`.
    audio_limit: AtomicU64,
    /// Temporary files are numbered, as two threads may store the same stream.
    temps: AtomicU64,
}

#[derive(Clone)]
pub struct Cache {
    inner: Arc<Inner>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn id(kind: Kind, key: &str) -> String {
    format!("{}/{}", kind.dir(), hex(&Sha256::digest(key.as_bytes())))
}

fn remove_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::debug!(%err, path = %path.display(), "could not remove a cache file");
    }
}

impl Cache {
    /// `index` is the redb file, `root` the directory holding one sub-directory per [`Kind`].
    /// A damaged index is thrown away with its files; one held by another Neiro is an error.
    pub fn open(index: &Path, root: &Path) -> Result<Self, Error> {
        Self::open_with(index, root, Kind::budget)
    }

    fn open_with(index: &Path, root: &Path, budget: fn(Kind) -> u64) -> Result<Self, Error> {
        let db = match Database::create(index) {
            Ok(db) => db,
            Err(redb::DatabaseError::DatabaseAlreadyOpen) => {
                return Err(redb::DatabaseError::DatabaseAlreadyOpen.into());
            }
            Err(err) => {
                tracing::warn!(%err, "the cache index is unreadable; starting over");
                remove_file(index);
                for kind in Kind::ALL {
                    let _ = fs::remove_dir_all(root.join(kind.dir()));
                }
                Database::create(index)?
            }
        };
        for kind in Kind::ALL {
            let path = root.join(kind.dir());
            fs::create_dir_all(&path).map_err(|source| Error::CreateDir { path, source })?;
        }
        let write = db.begin_write()?;
        let mut state = State::default();
        let mut known = HashSet::new();
        for entry in write.open_table(ENTRIES)?.iter()? {
            let (key, value) = entry?;
            if let Some(kind) = Kind::ALL
                .into_iter()
                .find(|k| key.value().starts_with(k.dir()))
            {
                *state.totals.entry(kind).or_default() += value.value().0;
                known.insert(key.value().to_owned());
            }
        }
        write.commit()?;
        sweep(root, &known);
        let cache = Self {
            inner: Arc::new(Inner {
                root: root.to_owned(),
                db,
                state: Mutex::new(state),
                budget,
                audio_limit: AtomicU64::new(0),
                temps: AtomicU64::new(0),
            }),
        };
        cache.load_tracks(&known)?;
        Ok(cache)
    }

    fn budget(&self, kind: Kind) -> u64 {
        match (kind, self.inner.audio_limit.load(Ordering::Relaxed)) {
            (Kind::Audio, limit) if limit > 0 => limit,
            _ => (self.inner.budget)(kind),
        }
    }

    /// The most the audio may take. Takes effect with the next write, or [`Cache::trim`].
    pub fn set_audio_limit(&self, bytes: u64) {
        self.inner.audio_limit.store(bytes, Ordering::Relaxed);
    }

    /// Whether `key` is stored, without counting as a use.
    #[cfg(test)]
    fn contains(&self, kind: Kind, key: &str) -> bool {
        self.entry(&id(kind, key)).is_some()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn entry(&self, id: &str) -> Option<(u64, u64, u64)> {
        let read = self.inner.db.begin_read().ok()?;
        let table = read.open_table(ENTRIES).ok()?;
        table.get(id).ok()?.map(|v| v.value())
    }

    /// The file of `key`, marked as just used.
    pub fn path(&self, kind: Kind, key: &str) -> Option<PathBuf> {
        let id = id(kind, key);
        let (size, ..) = self.entry(&id)?;
        let path = self.inner.root.join(&id);
        // Deleted or truncated behind our back: forget it.
        if fs::metadata(&path).map_or(true, |m| m.len() != size) {
            self.remove(kind, key);
            return None;
        }
        self.state().touched.insert(id, now_ms());
        Some(path)
    }

    /// The bytes of `key` and how long ago they were stored.
    pub fn read(&self, kind: Kind, key: &str) -> Option<(Vec<u8>, Duration)> {
        let path = self.path(kind, key)?;
        let (.., stored) = self.entry(&id(kind, key))?;
        let bytes = fs::read(path).ok()?;
        Some((
            bytes,
            Duration::from_millis(now_ms().saturating_sub(stored)),
        ))
    }

    /// Store `bytes`, evicting the least recently used entries beyond the kind's budget. An
    /// entry that does not fit beside the protected ones is not kept.
    pub fn write(&self, kind: Kind, key: &str, bytes: &[u8]) -> Result<(), Error> {
        let size = bytes.len() as u64;
        let budget = self.budget(kind);
        let id = id(kind, key);
        let protected = self.state().protected.contains(&id);
        // While closing, an entry (and perhaps an eviction) is not worth waiting for.
        if (size > budget && !protected) || shutdown::closing() {
            return Ok(());
        }
        let path = self.inner.root.join(&id);
        let number = self.inner.temps.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("{number}.part"));
        let fail = |source| Error::Cache {
            path: path.clone(),
            source,
        };
        fs::write(&temp, bytes).map_err(fail)?;
        fs::rename(&temp, &path).map_err(fail)?;

        // One writer at a time, so the totals match the index.
        let mut state = self.state();
        let mut write = self.inner.db.begin_write()?;
        state.writes += 1;
        if !state.writes.is_multiple_of(DURABLE_EVERY) {
            // Only fails when savepoints are in use, which they are not.
            let _ = write.set_durability(Durability::None);
        }
        let mut total = state.totals.get(&kind).copied().unwrap_or(0);
        {
            let mut table = write.open_table(ENTRIES)?;
            flush_touched(&mut table, &mut state.touched)?;
            let now = now_ms();
            let old = table.insert(id.as_str(), (size, now, now))?;
            total = (total + size).saturating_sub(old.map_or(0, |v| v.value().0));
            if total > budget {
                total = self.evict(&mut table, &state.protected, kind, Some(&id), total, budget)?;
                // Only protected entries are left beside it: the limit comes first.
                if total > budget && !protected {
                    table.remove(id.as_str())?;
                    remove_file(&path);
                    total = total.saturating_sub(size);
                }
            }
        }
        write.commit()?;
        state.totals.insert(kind, total);
        Ok(())
    }

    /// Remove the least recently used entries of `kind` until it is a little below `budget`, so
    /// the next write need not evict again. Returns what is left.
    fn evict(
        &self,
        table: &mut redb::Table<'_, &str, (u64, u64, u64)>,
        protected: &HashSet<String>,
        kind: Kind,
        keep: Option<&str>,
        mut total: u64,
        budget: u64,
    ) -> Result<u64, Error> {
        let mut entries = Vec::new();
        for entry in table.iter()? {
            let (k, v) = entry?;
            let k = k.value();
            if k.starts_with(kind.dir()) && Some(k) != keep && !protected.contains(k) {
                entries.push((v.value().1, v.value().0, k.to_owned()));
            }
        }
        entries.sort_unstable();
        for (_, size, id) in entries {
            if total <= budget / 10 * 9 {
                break;
            }
            table.remove(id.as_str())?;
            remove_file(&self.inner.root.join(&id));
            total = total.saturating_sub(size);
        }
        Ok(total)
    }

    /// Evict down to the budgets now, after the audio limit was lowered.
    pub fn trim(&self) -> Result<(), Error> {
        let mut state = self.state();
        let budget = self.budget(Kind::Audio);
        let total = state.totals.get(&Kind::Audio).copied().unwrap_or(0);
        if total <= budget {
            return Ok(());
        }
        let write = self.inner.db.begin_write()?;
        let total = {
            let mut table = write.open_table(ENTRIES)?;
            flush_touched(&mut table, &mut state.touched)?;
            self.evict(
                &mut table,
                &state.protected,
                Kind::Audio,
                None,
                total,
                budget,
            )?
        };
        write.commit()?;
        state.totals.insert(Kind::Audio, total);
        Ok(())
    }

    pub fn remove(&self, kind: Kind, key: &str) {
        self.remove_id(kind, id(kind, key));
    }

    fn remove_ids(&self, kind: Kind, ids: &[String]) -> Result<(), Error> {
        for id in ids {
            self.remove_id(kind, id.clone());
        }
        Ok(())
    }

    fn remove_id(&self, kind: Kind, id: String) {
        let mut state = self.state();
        state.touched.remove(&id);
        let removed = (|| -> Result<u64, Error> {
            let write = self.inner.db.begin_write()?;
            let size = write
                .open_table(ENTRIES)?
                .remove(id.as_str())?
                .map_or(0, |v| v.value().0);
            write.commit()?;
            Ok(size)
        })();
        match removed {
            Ok(size) => {
                let total = state.totals.entry(kind).or_default();
                *total = total.saturating_sub(size);
            }
            Err(err) => tracing::debug!(%err, "could not update the cache index"),
        }
        remove_file(&self.inner.root.join(&id));
    }

    /// [`Cache::flush`] on its own thread, given up on after `limit`: the index may be locked by
    /// a write under way, and only the order of eviction is at stake.
    pub fn flush_within(&self, limit: Duration) {
        let cache = self.clone();
        let flushing = thread::Builder::new()
            .name("neiro-flush".into())
            .spawn(move || cache.flush());
        match flushing {
            Ok(thread) => {
                if !shutdown::join_within(thread, limit) {
                    tracing::debug!("closing without saving the cache index");
                }
            }
            Err(err) => tracing::debug!(%err, "could not save the cache index"),
        }
    }

    /// Remember what was read this session and make the buffered writes durable. Call it before
    /// exiting: threads still holding the cache then are not unwound.
    pub fn flush(&self) {
        let mut state = self.state();
        let result = (|| -> Result<(), Error> {
            let write = self.inner.db.begin_write()?;
            flush_touched(&mut write.open_table(ENTRIES)?, &mut state.touched)?;
            write.commit()?;
            Ok(())
        })();
        if let Err(err) = result {
            tracing::debug!(%err, "could not save the cache index");
        }
    }

    /// Bytes stored, all kinds together.
    pub fn usage(&self) -> u64 {
        self.state().totals.values().sum()
    }

    /// Delete everything but the tracks kept offline, including files a crash left outside the
    /// index.
    pub fn clear(&self) -> Result<(), Error> {
        let mut state = self.state();
        let mut kept = HashMap::new();
        let mut totals = HashMap::new();
        let write = self.inner.db.begin_write()?;
        {
            let table = write.open_table(ENTRIES)?;
            for id in &state.protected {
                if let Some(entry) = table.get(id.as_str())?.map(|v| v.value()) {
                    kept.insert(id.clone(), entry);
                    *totals.entry(Kind::Audio).or_default() += entry.0;
                }
            }
        }
        write.delete_table(ENTRIES)?;
        {
            let mut table = write.open_table(ENTRIES)?;
            for (id, entry) in &kept {
                table.insert(id.as_str(), entry)?;
            }
        }
        write.commit()?;
        state.totals = totals;
        state.touched.clear();
        let known: HashSet<String> = kept.into_keys().collect();
        sweep(&self.inner.root, &known);
        drop(state);
        self.prune_tracks()
    }
}

fn flush_touched(
    table: &mut redb::Table<'_, &str, (u64, u64, u64)>,
    touched: &mut HashMap<String, u64>,
) -> Result<(), Error> {
    for (id, used) in touched.drain() {
        let entry = table.get(id.as_str())?.map(|v| v.value());
        if let Some((size, _, stored)) = entry {
            table.insert(id.as_str(), (size, used, stored))?;
        }
    }
    Ok(())
}

/// Delete files the index does not know: a crash can leave a few behind.
fn sweep(root: &Path, known: &HashSet<String>) {
    for kind in Kind::ALL {
        let Ok(entries) = fs::read_dir(root.join(kind.dir())) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let id = format!("{}/{}", kind.dir(), name.to_string_lossy());
            if !known.contains(&id) {
                remove_file(&entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_dir;

    fn tiny(_: Kind) -> u64 {
        100
    }

    fn pause() {
        std::thread::sleep(Duration::from_millis(3));
    }

    #[test]
    fn evicts_the_least_recently_used_and_survives_reopening() {
        let dir = test_dir("cache");
        let index = dir.join("cache.redb");
        {
            let cache = Cache::open_with(&index, &dir, tiny).unwrap();
            cache.write(Kind::Covers, "a", &[1; 40]).unwrap();
            pause();
            cache.write(Kind::Covers, "b", &[2; 40]).unwrap();
            pause();
            // "a" is now the fresher one.
            assert!(cache.read(Kind::Covers, "a").is_some());
            pause();
            cache.write(Kind::Covers, "c", &[3; 40]).unwrap();
            assert!(cache.path(Kind::Covers, "b").is_none());
            assert_eq!(cache.usage(), 80);
            // Another kind has its own budget.
            cache.write(Kind::Audio, "a", &[4; 90]).unwrap();
            assert_eq!(cache.usage(), 170);
            // Too big to ever fit.
            cache.write(Kind::Covers, "d", &[0; 101]).unwrap();
            assert!(cache.path(Kind::Covers, "d").is_none());
            cache.flush();
            fs::write(dir.join("covers/orphan"), b"left by a crash").unwrap();
        }
        let cache = Cache::open_with(&index, &dir, tiny).unwrap();
        assert!(!dir.join("covers/orphan").exists());
        assert_eq!(cache.usage(), 170);
        assert_eq!(cache.read(Kind::Covers, "c").unwrap().0, vec![3; 40]);

        // A file that vanished is dropped from the index.
        fs::remove_file(cache.path(Kind::Covers, "a").unwrap()).unwrap();
        assert!(cache.read(Kind::Covers, "a").is_none());
        assert_eq!(cache.usage(), 130);

        cache.clear().unwrap();
        assert_eq!(cache.usage(), 0);
        assert!(cache.path(Kind::Audio, "a").is_none());
        assert_eq!(fs::read_dir(dir.join("audio")).unwrap().count(), 0);
        drop(cache);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_damaged_index_is_replaced() {
        let dir = test_dir("cache-damaged");
        let index = dir.join("cache.redb");
        fs::write(&index, b"not a database at all, just text").unwrap();
        let cache = Cache::open_with(&index, &dir, tiny).unwrap();
        cache.write(Kind::Metadata, "k", b"v").unwrap();
        assert_eq!(cache.read(Kind::Metadata, "k").unwrap().0, b"v");
        drop(cache);
        fs::remove_dir_all(&dir).unwrap();
    }
}
