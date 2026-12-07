//! The OAuth token file: readable by the owner only, replaced atomically.

use std::{
    fs,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::PathBuf,
};

use serde::{Deserialize, Serialize};

use super::Error;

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
    path: PathBuf,
}

impl TokenStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn error(&self) -> impl Fn(io::Error) -> Error + '_ {
        |source| Error::TokenFile {
            path: self.path.clone(),
            source,
        }
    }

    /// `None` when signed out. An unreadable or damaged file also counts as signed out.
    pub fn load(&self) -> Result<Option<OAuthToken>, Error> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(self.error()(e)),
        };
        Ok(serde_json::from_slice(&bytes).ok())
    }

    pub fn save(&self, token: &OAuthToken) -> Result<(), Error> {
        let fail = self.error();
        let bytes = serde_json::to_vec(token).map_err(|e| fail(e.into()))?;
        let temp = self.path.with_extension("json.new");
        // A leftover temp file might have other permissions: start from nothing.
        let _ = fs::remove_file(&temp);
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)
            .map_err(&fail)?;
        file.write_all(&bytes).map_err(&fail)?;
        file.sync_all().map_err(&fail)?;
        fs::rename(&temp, &self.path).map_err(&fail)
    }

    pub fn delete(&self) -> Result<(), Error> {
        match fs::remove_file(&self.path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(self.error()(e)),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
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
        let mode = fs::metadata(dir.join("oauth.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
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
