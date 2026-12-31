//! Settings database (`$XDG_CONFIG_HOME/neiro/neiro.redb`): small JSON values under string keys,
//! and writer threads so the UI thread never touches the disk.

#[cfg(target_os = "linux")]
use std::{fs, os::unix::fs::PermissionsExt as _};
use std::{path::Path, sync::Arc, thread, time::Duration};

use crossbeam::channel::{self, Sender};
use redb::{Database, ReadableDatabase as _, ReadableTable as _, TableDefinition};
use serde::{Serialize, de::DeserializeOwned};

use super::Error;
use crate::shutdown;

const VALUES: TableDefinition<&str, &[u8]> = TableDefinition::new("values");
/// Copies of the signed-in account's lists, apart from the settings so that signing out can drop
/// them all at once.
const PERSONAL: TableDefinition<&str, &[u8]> = TableDefinition::new("personal");
/// Changes arriving this close together (a dragged slider) are written once.
const COALESCE: Duration = Duration::from_millis(250);
/// How long closing waits for the last write. A commit that is cut off leaves the previous value.
const LAST_WRITE_LIMIT: Duration = Duration::from_millis(500);

pub struct Store {
    db: Database,
}

impl Store {
    /// Fails when another Neiro holds the file open.
    pub fn open(path: &Path) -> Result<Self, Error> {
        let db = Database::create(path)?;
        // It says what was played last, which is nobody else's business.
        #[cfg(target_os = "linux")]
        if let Err(err) = fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
            tracing::warn!(%err, "could not make the settings private");
        }
        Ok(Self { db })
    }

    /// `None` when the key is unset or holds something this version cannot read.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, Error> {
        self.read(VALUES, key)
    }

    fn read<T: DeserializeOwned>(
        &self,
        table: TableDefinition<&str, &[u8]>,
        key: &str,
    ) -> Result<Option<T>, Error> {
        let read = self.db.begin_read()?;
        let table = match read.open_table(table) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(table
            .get(key)?
            .and_then(|bytes| serde_json::from_slice(bytes.value()).ok()))
    }

    pub fn put<T: Serialize>(&self, key: &str, value: &T) -> Result<(), Error> {
        self.put_all(&[(key, serde_json::to_vec(value)?)])
    }

    /// Write several values (as JSON) at once: after a crash either all of them are there or none.
    pub fn put_all(&self, values: &[(&str, Vec<u8>)]) -> Result<(), Error> {
        let write = self.db.begin_write()?;
        {
            let mut table = write.open_table(VALUES)?;
            for (key, bytes) in values {
                table.insert(*key, bytes.as_slice())?;
            }
        }
        write.commit()?;
        Ok(())
    }

    // ── The account's lists ─────────────────────────────────────────────────

    pub fn personal<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, Error> {
        self.read(PERSONAL, key)
    }

    /// Nothing is written when the value is there already.
    pub fn put_personal<T: Serialize>(&self, key: &str, value: &T) -> Result<(), Error> {
        let bytes = serde_json::to_vec(value)?;
        let write = self.db.begin_write()?;
        {
            let mut table = write.open_table(PERSONAL)?;
            let same = table
                .get(key)?
                .is_some_and(|old| old.value() == bytes.as_slice());
            if same {
                // Dropping the transaction undoes it.
                return Ok(());
            }
            table.insert(key, bytes.as_slice())?;
        }
        write.commit()?;
        Ok(())
    }

    /// Drop every personal value whose key `keep` refuses.
    pub fn retain_personal(&self, keep: impl Fn(&str) -> bool) -> Result<(), Error> {
        let write = self.db.begin_write()?;
        write.open_table(PERSONAL)?.retain(|key, _| keep(key))?;
        write.commit()?;
        Ok(())
    }

    /// Drop everything about the account.
    pub fn forget_personal(&self) -> Result<(), Error> {
        let write = self.db.begin_write()?;
        write.delete_table(PERSONAL)?;
        write.commit()?;
        Ok(())
    }
}

/// Writes the newest value it was given. Dropping it writes what is pending, unless the
/// disk takes longer than `LAST_WRITE_LIMIT`.
pub struct Writer<T> {
    tx: Option<Sender<T>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl<T: Serialize + Send + 'static> Writer<T> {
    /// Write to one key.
    pub fn start(store: Arc<Store>, key: &'static str) -> Result<Self, Error> {
        Self::with(store, move |store, value| store.put(key, value))
    }
}

impl<T: Send + 'static> Writer<T> {
    /// Have `write` put the values into the store.
    pub fn with(
        store: Arc<Store>,
        mut write: impl FnMut(&Store, &T) -> Result<(), Error> + Send + 'static,
    ) -> Result<Self, Error> {
        let (tx, rx) = channel::unbounded::<T>();
        let thread = thread::Builder::new()
            .name("neiro-store".into())
            .spawn(move || {
                while let Ok(mut value) = rx.recv() {
                    // Ends early when the sender goes away: then write at once.
                    while let Ok(newer) = rx.recv_timeout(COALESCE) {
                        value = newer;
                    }
                    if let Err(err) = write(&store, &value) {
                        tracing::warn!(%err, "could not save");
                    }
                }
            })
            .map_err(Error::Thread)?;
        Ok(Self {
            tx: Some(tx),
            thread: Some(thread),
        })
    }

    pub fn save(&self, value: T) {
        if let Some(tx) = &self.tx
            && tx.send(value).is_err()
        {
            tracing::warn!("the storage thread is not running");
        }
    }

    /// Take no more values: what is pending is written now, without waiting for it.
    pub fn close(&mut self) {
        self.tx = None;
    }
}

impl<T> Drop for Writer<T> {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(thread) = self.thread.take()
            && !shutdown::join_within(thread, LAST_WRITE_LIMIT)
        {
            tracing::warn!("closing without waiting for the last settings write");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_dir;

    #[test]
    fn keeps_values_across_reopening() {
        let dir = test_dir("db");
        let path = dir.join("neiro.redb");
        {
            let store = Arc::new(Store::open(&path).unwrap());
            assert_eq!(store.get::<u32>("n").unwrap(), None);
            store.put("n", &7u32).unwrap();
            let writer = Writer::start(Arc::clone(&store), "w").unwrap();
            writer.save(1u32);
            writer.save(2u32);
        }
        let store = Store::open(&path).unwrap();
        assert_eq!(store.get::<u32>("n").unwrap(), Some(7));
        assert_eq!(store.get::<u32>("w").unwrap(), Some(2));
        // A value of another shape reads as unset.
        assert_eq!(store.get::<String>("n").unwrap(), None);
        #[cfg(target_os = "linux")]
        {
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn personal_values_go_without_touching_the_settings() {
        let dir = test_dir("db-personal");
        let store = Store::open(&dir.join("neiro.redb")).unwrap();
        // Also when there is nothing yet.
        store.forget_personal().unwrap();
        assert_eq!(store.personal::<u32>("a").unwrap(), None);

        store.put("a", &1u32).unwrap();
        for key in ["a", "b"] {
            store.put_personal(key, &2u32).unwrap();
            store.put_personal(key, &2u32).unwrap();
        }
        store.retain_personal(|key| key == "a").unwrap();
        assert_eq!(store.personal::<u32>("a").unwrap(), Some(2));
        assert_eq!(store.personal::<u32>("b").unwrap(), None);

        store.forget_personal().unwrap();
        assert_eq!(store.personal::<u32>("a").unwrap(), None);
        assert_eq!(store.get::<u32>("a").unwrap(), Some(1));
        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
