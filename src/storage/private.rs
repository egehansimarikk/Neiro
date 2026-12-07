//! Small JSON files that only the owner may read: mode 0600, replaced atomically. For secrets and
//! personal data (sign-in token, browser cookies, account name).

use std::{
    fs,
    io::{self, Write as _},
    os::unix::fs::OpenOptionsExt as _,
    path::PathBuf,
};

use serde::{Serialize, de::DeserializeOwned};

use super::Error;

#[derive(Debug, Clone)]
pub struct PrivateFile {
    path: PathBuf,
}

impl PrivateFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn error(&self) -> impl Fn(io::Error) -> Error + '_ {
        |source| Error::PrivateFile {
            path: self.path.clone(),
            source,
        }
    }

    /// `None` when there is no file. A damaged one also counts as absent.
    pub fn load<T: DeserializeOwned>(&self) -> Result<Option<T>, Error> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(self.error()(e)),
        };
        Ok(serde_json::from_slice(&bytes).ok())
    }

    pub fn save<T: Serialize>(&self, value: &T) -> Result<(), Error> {
        let fail = self.error();
        let bytes = serde_json::to_vec(value).map_err(|e| fail(e.into()))?;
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
