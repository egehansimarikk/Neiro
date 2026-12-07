//! Persistence. XDG directories and the OAuth token file; M4 adds redb settings and LRU caches.

pub mod paths;
mod token;

use std::path::PathBuf;

pub use paths::AppPaths;
pub use token::{OAuthToken, TokenStore};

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
    #[error("OAuth token file {path}")]
    TokenFile {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}
