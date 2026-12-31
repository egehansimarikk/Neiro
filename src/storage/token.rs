//! The OAuth token file (a [`PrivateFile`]).

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::{Error, PrivateFile};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthToken {
    pub access_token: String,
    pub refresh_token: String,
    /// Unix time in seconds.
    pub expires_at: u64,
    #[serde(default)]
    pub scope: String,
}

/// Never print the secrets, not even in debug logs.
impl std::fmt::Debug for OAuthToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthToken")
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone)]
pub struct TokenStore {
    file: PrivateFile,
}

impl TokenStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            file: PrivateFile::new(path),
        }
    }

    /// `None` when signed out. An unreadable or damaged file also counts as signed out.
    pub fn load(&self) -> Result<Option<OAuthToken>, Error> {
        self.file.load()
    }

    pub fn save(&self, token: &OAuthToken) -> Result<(), Error> {
        self.file.save(token)
    }

    pub fn delete(&self) -> Result<(), Error> {
        self.file.delete()
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    #[test]
    fn saves_privately_loads_and_deletes() {
        let dir = std::env::temp_dir().join(format!("neiro-token-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let store = TokenStore::new(dir.join("oauth.json"));
        assert_eq!(store.load().unwrap(), None);

        let token = OAuthToken {
            access_token: "access-secret".into(),
            refresh_token: "refresh-secret".into(),
            expires_at: 42,
            scope: "s".into(),
        };
        store.save(&token).unwrap();
        store.save(&token).unwrap();
        #[cfg(target_os = "linux")]
        {
            let mode = fs::metadata(dir.join("oauth.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert_eq!(store.load().unwrap(), Some(token.clone()));
        let debug = format!("{token:?}");
        assert!(!debug.contains("secret"), "{debug}");

        fs::write(dir.join("oauth.json"), b"{broken").unwrap();
        assert_eq!(store.load().unwrap(), None);
        store.delete().unwrap();
        store.delete().unwrap();
        fs::remove_dir_all(&dir).unwrap();
    }
}
