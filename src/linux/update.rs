//! Self-update from GitHub Releases: check, download the asset matching how Neiro is installed,
//! verify its SHA-256, and install it (through Polkit where root is needed).

use std::{
    ffi::OsString,
    fs, io,
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use flate2::read::GzDecoder;
use reqwest::StatusCode;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tokio::{io::AsyncWriteExt as _, process::Command};

use super::{Error, install::InstallKind};
use crate::storage::hex;

const LATEST: &str = "https://api.github.com/repos/egehansimarikk/Neiro/releases/latest";
const DOWNLOADS: &str = "https://github.com/egehansimarikk/Neiro/releases/download/";
/// Look for a new release at most this often.
pub const CHECK_EVERY: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const PKEXEC: &str = "/usr/bin/pkexec";
const APT: &str = "/usr/bin/apt";
const DNF: &str = "/usr/bin/dnf";
const RPM: &str = "/usr/bin/rpm";
const PACMAN: &str = "/usr/bin/pacman";
const INSTALL: &str = "/usr/bin/install";

/// A newer release with the asset for this kind of install.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Release {
    pub version: String,
    pub notes: String,
    asset: String,
    url: String,
    size: u64,
    sha256: String,
}

impl Release {
    /// Still newer than what is running (a remembered release may have been installed since).
    pub fn is_newer(&self) -> bool {
        Version::parse(&self.version).is_ok_and(|v| v > running_version())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Installed,
    /// The password dialog was closed.
    Dismissed,
}

#[allow(clippy::expect_used)] // Invariant: Cargo refuses to build any other kind of version.
pub fn running_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo only accepts semantic versions")
}

/// Fixed by the release workflow.
fn asset_name(kind: InstallKind, version: &Version) -> Option<String> {
    Some(match kind {
        InstallKind::Deb => format!("neiro_{version}_amd64.deb"),
        InstallKind::Rpm => format!("neiro-{version}-1.x86_64.rpm"),
        InstallKind::Arch => format!("neiro-{version}-1-x86_64.pkg.tar.zst"),
        InstallKind::Portable => format!("neiro-{version}-x86_64.tar.gz"),
        InstallKind::Managed => return None,
    })
}

#[derive(Deserialize)]
struct ApiRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    body: Option<String>,
    #[serde(default)]
    assets: Vec<ApiAsset>,
}

#[derive(Deserialize)]
struct ApiAsset {
    name: String,
    browser_download_url: String,
    size: u64,
    /// "sha256:<hex>"
    digest: Option<String>,
}

/// What `json` (the API's latest release) offers over `current`.
fn pick(json: &[u8], kind: InstallKind, current: &Version) -> Result<Option<Release>, Error> {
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
    let Some(name) = asset_name(kind, &version) else {
        return Ok(None);
    };
    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name == name)
        .ok_or(Error::Release("no package for this system"))?;
    if !asset.browser_download_url.starts_with(DOWNLOADS) {
        return Err(Error::Release("the download is not from our releases"));
    }
    if asset.size > MAX_ASSET_BYTES {
        return Err(Error::Release("the package is implausibly large"));
    }
    // Without a published checksum there is nothing to verify against: do not install it.
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|d| d.len() == 64 && d.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(Error::Release("the package has no SHA-256 checksum"))?
        .to_ascii_lowercase();
    Ok(Some(Release {
        version: version.to_string(),
        notes: release.body.unwrap_or_default(),
        asset: name,
        url: asset.browser_download_url,
        size: asset.size,
        sha256,
    }))
}

fn file_error(path: &Path) -> impl Fn(io::Error) -> Error + '_ {
    |source| Error::File {
        path: path.to_owned(),
        source,
    }
}

/// The root command that installs `file`, as separate arguments.
fn root_command(kind: InstallKind, file: &Path, exe: &Path, has_dnf: bool) -> Vec<OsString> {
    let words: &[&str] = match kind {
        InstallKind::Deb => &[APT, "install", "-y"],
        InstallKind::Rpm if has_dnf => &[DNF, "install", "-y"],
        InstallKind::Rpm => &[RPM, "-Uvh"],
        InstallKind::Arch => &[PACMAN, "-U", "--noconfirm"],
        InstallKind::Portable | InstallKind::Managed => &[INSTALL, "-m", "0755"],
    };
    let mut argv: Vec<OsString> = words.iter().map(OsString::from).collect();
    argv.push(file.into());
    if kind == InstallKind::Portable {
        argv.push(exe.into());
    }
    argv
}

/// The same command for a person to type. Only ever shown, never run.
fn manual_command(argv: &[OsString]) -> String {
    let quoted = argv.iter().map(|word| {
        let word = word.to_string_lossy();
        let plain = word
            .chars()
            .all(|c| c.is_alphanumeric() || "/._-+".contains(c));
        if plain {
            word.into_owned()
        } else {
            format!("'{}'", word.replace('\'', r"'\''"))
        }
    });
    std::iter::once("sudo".to_owned())
        .chain(quoted)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Run `argv` as root; blocks until the user has answered the password dialog.
async fn pkexec(argv: &[OsString]) -> Result<Outcome, Error> {
    let command = manual_command(argv);
    let output = Command::new(PKEXEC)
        // Without a desktop agent, fail instead of asking on a terminal nobody watches.
        .arg("--disable-internal-agent")
        .args(argv)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|err| Error::Install {
            detail: format!("{PKEXEC}: {err}"),
            command: command.clone(),
        })?;
    match output.status.code() {
        Some(0) => Ok(Outcome::Installed),
        Some(126) => Ok(Outcome::Dismissed),
        Some(127) => Err(Error::NotAuthorised { command }),
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let lines: Vec<&str> = stderr.lines().filter(|l| !l.trim().is_empty()).collect();
            let tail = lines[lines.len().saturating_sub(3)..].join("\n");
            Err(Error::Install {
                detail: if tail.is_empty() {
                    output.status.to_string()
                } else {
                    tail
                },
                command,
            })
        }
    }
}

/// Take the `neiro` binary (`neiro-<ver>-x86_64/neiro`) out of the portable tarball.
fn extract_binary(archive: &Path, to: &Path) -> Result<(), Error> {
    let fail = file_error(archive);
    let file = fs::File::open(archive).map_err(&fail)?;
    let mut tarball = tar::Archive::new(GzDecoder::new(file));
    for entry in tarball.entries().map_err(&fail)? {
        let mut entry = entry.map_err(&fail)?;
        let path = entry.path().map_err(&fail)?;
        let is_binary = path.file_name().is_some_and(|n| n == "neiro")
            && path.components().count() == 2
            && entry.header().entry_type().is_file();
        if !is_binary {
            continue;
        }
        // Written to a path of our choosing: nothing in the archive picks where it lands.
        let mut out = fs::File::create(to).map_err(file_error(to))?;
        io::copy(&mut entry, &mut out).map_err(file_error(to))?;
        out.sync_all().map_err(file_error(to))?;
        return Ok(());
    }
    Err(Error::Release("the archive has no neiro binary"))
}

/// Replace `exe` atomically. `Ok(false)` when its directory is not writable by this user.
fn replace_binary(staged: &Path, exe: &Path) -> Result<bool, Error> {
    let beside = exe.with_file_name(".neiro.new");
    let written = (|| {
        let _ = fs::remove_file(&beside);
        fs::copy(staged, &beside)?;
        fs::set_permissions(&beside, fs::Permissions::from_mode(0o755))?;
        fs::File::open(&beside)?.sync_all()?;
        fs::rename(&beside, exe)
    })();
    match written {
        Ok(()) => Ok(true),
        Err(err) => {
            let _ = fs::remove_file(&beside);
            match err.kind() {
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem => Ok(false),
                _ => Err(file_error(exe)(err)),
            }
        }
    }
}

pub struct Updater {
    http: reqwest::Client,
    /// Where downloads go.
    dir: PathBuf,
    /// The installed binary.
    exe: PathBuf,
}

impl Updater {
    pub fn new(dir: PathBuf, exe: PathBuf) -> Result<Self, Error> {
        let http = reqwest::Client::builder()
            // GitHub requires one; it carries nothing but the app's name and version.
            .user_agent(concat!("neiro/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { http, dir, exe })
    }

    pub fn exe(&self) -> &Path {
        &self.exe
    }

    /// The latest release, if it is newer than this build. `None` also when there is none yet.
    pub async fn check(&self, kind: InstallKind) -> Result<Option<Release>, Error> {
        let response = self
            .http
            .get(LATEST)
            .header("Accept", "application/vnd.github+json")
            .timeout(Duration::from_secs(30))
            .send()
            .await?;
        if response.status() == StatusCode::NOT_FOUND {
            return Ok(None);
        }
        let body = response.error_for_status()?.bytes().await?;
        pick(&body, kind, &running_version())
    }

    /// Fetch and verify the release's package. `progress` is called with 0..=1.
    pub async fn download(
        &self,
        release: &Release,
        mut progress: impl FnMut(f32),
    ) -> Result<PathBuf, Error> {
        let target = self.dir.join(&release.asset);
        let part = self.dir.join(format!("{}.part", release.asset));
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(file_error(&self.dir))?;
        let mut response = self
            .http
            .get(&release.url)
            .send()
            .await?
            .error_for_status()?;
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

    /// Install a downloaded package. Downloads are deleted once it has succeeded.
    pub async fn install(&self, kind: InstallKind, file: &Path) -> Result<Outcome, Error> {
        let outcome = match kind {
            InstallKind::Portable => self.install_portable(file).await?,
            InstallKind::Managed => return Err(Error::Release("managed by a package manager")),
            _ => {
                let argv = root_command(kind, file, &self.exe, Path::new(DNF).exists());
                pkexec(&argv).await?
            }
        };
        if outcome == Outcome::Installed
            && let Err(err) = tokio::fs::remove_dir_all(&self.dir).await
        {
            tracing::debug!(%err, "could not remove the downloaded update");
        }
        Ok(outcome)
    }

    async fn install_portable(&self, archive: &Path) -> Result<Outcome, Error> {
        let staged = self.dir.join("neiro");
        let (archive, exe, to) = (archive.to_owned(), self.exe.clone(), staged.clone());
        let replaced = tokio::task::spawn_blocking(move || {
            extract_binary(&archive, &to)?;
            replace_binary(&to, &exe)
        })
        .await
        .map_err(|_| Error::Release("unpacking stopped unexpectedly"))??;
        if replaced {
            return Ok(Outcome::Installed);
        }
        let argv = root_command(InstallKind::Portable, &staged, &self.exe, false);
        pkexec(&argv).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_dir;

    fn json(tag: &str, prerelease: bool, name: &str, url: &str, digest: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "tag_name": tag, "draft": false, "prerelease": prerelease, "body": "Notes",
            "assets": [{ "name": name, "browser_download_url": url, "size": 10, "digest": digest }],
        }))
        .unwrap()
    }

    #[test]
    fn offers_only_a_newer_verifiable_package_for_this_install() {
        let current = Version::new(0, 1, 0);
        let name = "neiro_0.2.0_amd64.deb";
        let url = format!("{DOWNLOADS}v0.2.0/{name}");
        let digest = format!("sha256:{}", "AB".repeat(32));
        let good = json("v0.2.0", false, name, &url, &digest);

        let release = pick(&good, InstallKind::Deb, &current).unwrap().unwrap();
        assert_eq!(release.version, "0.2.0");
        assert_eq!(release.sha256, "ab".repeat(32));
        assert_eq!(release.notes, "Notes");
        assert_eq!(pick(&good, InstallKind::Managed, &current).unwrap(), None);
        // No asset for this format.
        assert!(pick(&good, InstallKind::Rpm, &current).is_err());
        // Not newer, or not final.
        let same = Version::new(0, 2, 0);
        assert_eq!(pick(&good, InstallKind::Deb, &same).unwrap(), None);
        let pre = json("v0.2.0", true, name, &url, &digest);
        assert_eq!(pick(&pre, InstallKind::Deb, &current).unwrap(), None);
        let rc = json("v0.2.0-rc.1", false, name, &url, &digest);
        assert_eq!(pick(&rc, InstallKind::Deb, &current).unwrap(), None);
        // Someone else's host, or nothing to verify against.
        let elsewhere = json("v0.2.0", false, name, "https://example.org/x.deb", &digest);
        assert!(pick(&elsewhere, InstallKind::Deb, &current).is_err());
        let unsigned = json("v0.2.0", false, name, &url, "md5:abc");
        assert!(pick(&unsigned, InstallKind::Deb, &current).is_err());
    }

    #[test]
    fn names_assets_as_the_release_workflow_does() {
        let v = Version::new(1, 2, 3);
        let name = |kind| asset_name(kind, &v).unwrap();
        assert_eq!(name(InstallKind::Deb), "neiro_1.2.3_amd64.deb");
        assert_eq!(name(InstallKind::Rpm), "neiro-1.2.3-1.x86_64.rpm");
        assert_eq!(name(InstallKind::Arch), "neiro-1.2.3-1-x86_64.pkg.tar.zst");
        assert_eq!(name(InstallKind::Portable), "neiro-1.2.3-x86_64.tar.gz");
    }

    #[test]
    fn builds_root_commands_and_quotes_them_for_display() {
        let file = Path::new("/home/a b/neiro.rpm");
        let exe = Path::new("/usr/local/bin/neiro");
        let dnf = root_command(InstallKind::Rpm, file, exe, true);
        assert_eq!(dnf, [DNF, "install", "-y", "/home/a b/neiro.rpm"]);
        let rpm = root_command(InstallKind::Rpm, file, exe, false);
        assert_eq!(rpm[0], RPM);
        assert_eq!(
            manual_command(&rpm),
            "sudo /usr/bin/rpm -Uvh '/home/a b/neiro.rpm'"
        );
        let copy = root_command(InstallKind::Portable, Path::new("/c/neiro"), exe, false);
        assert_eq!(
            copy,
            [INSTALL, "-m", "0755", "/c/neiro", "/usr/local/bin/neiro"]
        );
    }

    #[test]
    fn unpacks_the_binary_and_replaces_the_old_one() {
        let dir = test_dir("update");
        let archive = dir.join("neiro.tar.gz");
        {
            let gz = flate2::write::GzEncoder::new(
                fs::File::create(&archive).unwrap(),
                flate2::Compression::fast(),
            );
            let mut builder = tar::Builder::new(gz);
            for (path, data) in [
                ("neiro-9.9.9-x86_64/LICENSE", &b"text"[..]),
                ("neiro-9.9.9-x86_64/neiro", &b"new binary"[..]),
            ] {
                let mut header = tar::Header::new_gnu();
                header.set_size(data.len() as u64);
                header.set_mode(0o755);
                header.set_cksum();
                builder.append_data(&mut header, path, data).unwrap();
            }
            builder.into_inner().unwrap().finish().unwrap();
        }
        let exe = dir.join("bin/neiro");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, b"old binary").unwrap();

        let staged = dir.join("staged");
        extract_binary(&archive, &staged).unwrap();
        assert!(replace_binary(&staged, &exe).unwrap());
        assert_eq!(fs::read(&exe).unwrap(), b"new binary");
        assert_eq!(
            fs::metadata(&exe).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert!(!exe.with_file_name(".neiro.new").exists());

        // A directory the user may not write to asks for root instead.
        let locked = exe.parent().unwrap();
        fs::set_permissions(locked, fs::Permissions::from_mode(0o555)).unwrap();
        let result = replace_binary(&staged, &exe);
        fs::set_permissions(locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!result.unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }
}
