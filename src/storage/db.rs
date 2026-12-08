//! Settings database (`$XDG_CONFIG_HOME/neiro/neiro.redb`): small JSON values under string keys,
//! and a writer thread so the UI thread never touches the disk.

use std::{path::Path, sync::Arc, thread, time::Duration};

use crossbeam::channel::{self, Sender};
use redb::{Database, ReadableDatabase as _, ReadableTable as _, TableDefinition};
use serde::{Serialize, de::DeserializeOwned};

use super::Error;
use crate::shutdown;

const VALUES: TableDefinition<&str, &[u8]> = TableDefinition::new("values");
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
        Ok(Self {
            db: Database::create(path)?,
        })
    }

    /// `None` when the key is unset or holds something this version cannot read.
    pub fn get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>, Error> {
        let read = self.db.begin_read()?;
        let table = match read.open_table(VALUES) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        Ok(table
            .get(key)?
            .and_then(|bytes| serde_json::from_slice(bytes.value()).ok()))
    }

    pub fn put<T: Serialize>(&self, key: &str, value: &T) -> Result<(), Error> {
        let bytes = serde_json::to_vec(value)?;
        let write = self.db.begin_write()?;
        write.open_table(VALUES)?.insert(key, bytes.as_slice())?;
        write.commit()?;
        Ok(())
    }
}

/// Writes the newest value it was given to one key. Dropping it writes what is pending, unless the
/// disk takes longer than `LAST_WRITE_LIMIT`.
pub struct Writer<T> {
    tx: Option<Sender<T>>,
    thread: Option<thread::JoinHandle<()>>,
}

impl<T: Serialize + Send + 'static> Writer<T> {
    pub fn start(store: Arc<Store>, key: &'static str) -> Result<Self, Error> {
        let (tx, rx) = channel::unbounded::<T>();
        let thread = thread::Builder::new()
            .name("neiro-store".into())
            .spawn(move || {
                while let Ok(mut value) = rx.recv() {
                    // Ends early when the sender goes away: then write at once.
                    while let Ok(newer) = rx.recv_timeout(COALESCE) {
                        value = newer;
                    }
                    if let Err(err) = store.put(key, &value) {
                        tracing::warn!(%err, key, "could not save");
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
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
