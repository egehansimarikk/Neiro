//! Persistence. M1: XDG directory resolution. M4 adds redb settings and LRU caches.

pub mod paths;

use std::path::PathBuf;

pub use paths::AppPaths;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot determine the home directory: $HOME is not set")]
    NoHome,
    #[error("failed to create directory {path}")]
    CreateDir {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}
