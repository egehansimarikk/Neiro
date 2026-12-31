//! GitHub Releases transport and verified package downloads for both desktop platforms.
use crate::storage::hex;
use reqwest::StatusCode;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
    io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::io::AsyncWriteExt as _;

#[cfg(target_os = "linux")]
pub use crate::linux::{
    install::InstallKind,
    update::{Outcome, Updater},
};
#[cfg(target_os = "windows")]
pub use crate::windows::update::{InstallKind, Outcome, Updater};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("GitHub rate limit reached. Please try again later.")]
    RateLimited { until: u64 },
    #[error("network: {0}")]
    Network(#[from] reqwest::Error),
    #[error("unexpected release information: {0}")]
    Release(&'static str),
    #[error("{path}: {source}")]
    File {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("the download does not match its published checksum")]
    Checksum,
    #[cfg(target_os = "linux")]
    /// Polkit refused, or there is no agent to ask for the password.
    #[error("not authorised")]
    NotAuthorised { command: String },
    #[error("installing failed: {detail}")]
    Install { detail: String, command: String },
}

const LATEST: &str = "https://api.github.com/repos/egehansimarikk/Neiro/releases/latest";
pub(crate) const DOWNLOADS: &str = "https://github.com/egehansimarikk/Neiro/releases/download/";
pub const STARTUP_MAX_AGE: Duration = Duration::from_secs(60 * 60);
pub const CHECK_EVERY: Duration = Duration::from_secs(4 * 60 * 60);
const RATE_LIMIT_BACKOFF: Duration = Duration::from_secs(60 * 60);
pub(crate) const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;

/// A newer release with the asset for this kind of install.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Release {
    pub version: String,
    pub notes: String,
    pub(crate) asset: String,
    pub(crate) url: String,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

impl Release {
    /// Still newer than what is running (a remembered release may have been installed since).
    pub fn is_newer(&self) -> bool {
        Version::parse(&self.version).is_ok_and(|v| v > running_version())
    }
}

#[allow(clippy::expect_used)] // Invariant: Cargo refuses to build any other kind of version.
pub fn running_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo only accepts semantic versions")
}

#[derive(Deserialize)]
pub(crate) struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    pub(crate) body: Option<String>,
    #[serde(default)]
    pub(crate) assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
pub(crate) struct ApiAsset {
    pub(crate) name: String,
    pub(crate) browser_download_url: String,
    pub(crate) size: u64,
    /// "sha256:<hex>"
    pub(crate) digest: Option<String>,
}

pub(crate) fn newer(
    json: &[u8],
    current: &Version,
) -> Result<Option<(ApiRelease, Version)>, Error> {
    let release: ApiRelease =
        serde_json::from_slice(json).map_err(|_| Error::Release("not a release"))?;
    let version = release
        .tag_name
        .strip_prefix('v')
        .and_then(|v| Version::parse(v).ok())
        .ok_or(Error::Release("the tag is not vX.Y.Z"))?;
    if release.draft || release.prerelease || !version.pre.is_empty() || version <= *current {
        return Ok(None);
    }
    Ok(Some((release, version)))
}

pub(crate) fn file_error(path: &Path) -> impl Fn(io::Error) -> Error + '_ {
    |source| Error::File {
        path: path.to_owned(),
        source,
    }
}

pub(crate) fn client() -> Result<reqwest::Client, Error> {
    let http = reqwest::Client::builder()
        // GitHub requires one; it carries nothing but the app's name and version.
        .user_agent(concat!("neiro/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()?;
    Ok(http)
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn retry_deadline(headers: &reqwest::header::HeaderMap, now: u64) -> u64 {
    let seconds = |key: &str| headers.get(key)?.to_str().ok()?.parse::<u64>().ok();
    let retry = seconds("retry-after").map(|delay| now.saturating_add(delay));
    retry
        .into_iter()
        .chain(seconds("x-ratelimit-reset"))
        .filter(|&until| until > now)
        .max()
        .unwrap_or_else(|| now.saturating_add(RATE_LIMIT_BACKOFF.as_secs()))
}

pub(crate) fn check_response(response: reqwest::Response) -> Result<reqwest::Response, Error> {
    if matches!(
        response.status(),
        StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS
    ) {
        return Err(Error::RateLimited {
            until: retry_deadline(response.headers(), unix_now()),
        });
    }
    Ok(response.error_for_status()?)
}

pub(crate) async fn latest(http: &reqwest::Client) -> Result<Option<Vec<u8>>, Error> {
    let response = http
        .get(LATEST)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(30))
        .send()
        .await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let body = check_response(response)?.bytes().await?;
    Ok(Some(body.to_vec()))
}

pub(crate) async fn fetch(
    http: &reqwest::Client,
    dir: &Path,
    release: &Release,
    mut progress: impl FnMut(f32),
) -> Result<PathBuf, Error> {
    let target = dir.join(&release.asset);
    let part = dir.join(format!("{}.part", release.asset));
    tokio::fs::create_dir_all(dir)
        .await
        .map_err(file_error(dir))?;
    let mut response = http.get(&release.url).send().await?.error_for_status()?;
    let mut file = tokio::fs::File::create(&part)
        .await
        .map_err(file_error(&part))?;
    let mut hasher = Sha256::new();
    let (mut received, mut reported) = (0u64, 0);
    while let Some(chunk) = response.chunk().await? {
        received += chunk.len() as u64;
        if received > MAX_ASSET_BYTES {
            return Err(Error::Release("the package is implausibly large"));
        }
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(file_error(&part))?;
        let percent = (received.saturating_mul(100) / release.size.max(1)).min(100);
        if percent != reported {
            reported = percent;
            progress(percent as f32 / 100.0);
        }
    }
    file.sync_all().await.map_err(file_error(&part))?;
    drop(file);
    if hex(&hasher.finalize()) != release.sha256 {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(Error::Checksum);
    }
    tokio::fs::rename(&part, &target)
        .await
        .map_err(file_error(&target))?;
    Ok(target)
}

#[cfg(any(target_os = "windows", test))]
pub(crate) mod windows;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_respects_both_github_deadlines_and_defaults_to_an_hour() {
        let mut headers = reqwest::header::HeaderMap::new();
        assert_eq!(retry_deadline(&headers, 100), 3700);
        headers.insert("retry-after", "90".parse().unwrap());
        headers.insert("x-ratelimit-reset", "180".parse().unwrap());
        assert_eq!(retry_deadline(&headers, 100), 190);
        headers.insert("x-ratelimit-reset", "250".parse().unwrap());
        assert_eq!(retry_deadline(&headers, 100), 250);
        headers.insert("retry-after", "invalid".parse().unwrap());
        assert_eq!(retry_deadline(&headers, 300), 3900);
    }
}
