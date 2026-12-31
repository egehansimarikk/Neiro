//! Persistence: XDG directories, private files (sign-in), the settings database and the LRU cache.

mod blocks;
pub mod cache;
mod db;
pub mod paths;
pub mod presets;
mod private;
mod token;

use std::path::PathBuf;

pub use blocks::{BlockReader, CacheKey};
pub use cache::{Cache, Kind as CacheKind, TrackMeta, TrackRecord};
pub use db::{Store, Writer};
pub use paths::AppPaths;
#[cfg(target_os = "linux")]
pub use paths::UserDirs;
pub use private::PrivateFile;
pub use token::{OAuthToken, TokenStore};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[cfg_attr(
        target_os = "linux",
        error("cannot determine the home directory: $HOME is not set")
    )]
    #[cfg_attr(
        target_os = "windows",
        error("cannot resolve application data directories")
    )]
    NoHome,
    #[error("failed to create directory {path}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("private file {path}")]
    PrivateFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("database: {0}")]
    Database(Box<redb::Error>),
    #[error("cache file {path}")]
    Cache {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("could not serialize a value: {0}")]
    Serialize(#[from] serde_json::Error),
    #[error("could not start the storage thread")]
    Thread(#[source] std::io::Error),
}

/// redb has one error type per operation; they all end up in [`Error::Database`].
macro_rules! database_errors {
    ($($kind:ty),*) => {$(
        impl From<$kind> for Error {
            fn from(err: $kind) -> Self {
                Self::Database(Box::new(err.into()))
            }
        }
    )*};
}

database_errors!(
    redb::DatabaseError,
    redb::TransactionError,
    redb::TableError,
    redb::StorageError,
    redb::CommitError
);

/// Lower-case hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        // Writing into a String cannot fail.
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// A fresh directory for one test.
#[cfg(test)]
pub fn test_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("neiro-{name}-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("the temp directory is writable");
    dir
}
