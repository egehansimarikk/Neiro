//! Hand off to Inno Setup. The app exits through the normal shutdown path after spawn.
use std::{
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    platform::update::{
        self, Error, Release, file_error,
        windows::{MAX_CHECKSUM, pick, verify_manifest},
    },
    storage::hex,
};

#[derive(Clone, Copy, Debug)]
pub struct InstallKind;

impl InstallKind {
    pub fn managed(self) -> bool {
        false
    }
}

pub enum Outcome {
    Launched,
}

pub struct Updater {
    http: reqwest::Client,
    temp: PathBuf,
}

impl Updater {
    pub fn new(temp: PathBuf) -> Result<Self, Error> {
        Ok(Self {
            http: update::client()?,
            temp,
        })
    }

    pub async fn detect(&self) -> InstallKind {
        InstallKind
    }

    pub async fn check(&self, _: InstallKind) -> Result<Option<Release>, Error> {
        let Some(body) = update::latest(&self.http).await? else {
            return Ok(None);
        };
        let Some((api, version)) = update::newer(&body, &update::running_version())? else {
            return Ok(None);
        };
        let Some((mut release, checksum)) = pick(api, &version)? else {
            return Ok(None);
        };
        if let Some(file) = checksum {
            let mut response =
                update::check_response(self.http.get(file.browser_download_url).send().await?)?;
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await? {
                if (bytes.len() + chunk.len()) as u64 > MAX_CHECKSUM {
                    return Err(Error::Release("checksum file too large"));
                }
                bytes.extend_from_slice(&chunk);
            }
            verify_manifest(
                &mut release,
                &file.name,
                std::str::from_utf8(&bytes).map_err(|_| Error::Release("invalid checksum file"))?,
            )?;
        }
        if release.sha256.is_empty() {
            return Err(Error::Release("the installer has no SHA-256 checksum"));
        }
        Ok(Some(release))
    }

    pub async fn download(
        &self,
        release: &Release,
        progress: impl FnMut(f32),
    ) -> Result<PathBuf, Error> {
        // Recheck cached metadata before using it as a local path or URL.
        let name = format!("Neiro-Setup-{}-x64.exe", release.version);
        if !release.is_newer()
            || release.asset != name
            || release.url != format!("{}v{}/{name}", update::DOWNLOADS, release.version)
        {
            return Err(Error::Release("invalid cached installer"));
        }
        let mut nonce = [0u8; 16];
        getrandom::fill(&mut nonce)
            .map_err(|_| Error::Release("could not choose temporary directory"))?;
        let dir = self.temp.join(format!("neiro-{}", hex(&nonce)));
        tokio::fs::create_dir(&dir)
            .await
            .map_err(file_error(&dir))?;
        let result = update::fetch(&self.http, &dir, release, progress).await;
        if result.is_err() {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
        result
    }

    pub async fn install(&self, _: InstallKind, file: &Path) -> Result<Outcome, Error> {
        Command::new(file)
            .args([
                "/SP-",
                "/VERYSILENT",
                "/CLOSEAPPLICATIONS",
                "/NORESTART",
                "/NEIROUPDATE=1",
            ])
            .spawn()
            .map_err(|err| Error::Install {
                detail: err.to_string(),
                command: String::new(),
            })?;
        Ok(Outcome::Launched)
    }
}
