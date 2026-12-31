//! Windows release selection, also exercised by the Linux test suite.
use super::{ApiAsset, ApiRelease, DOWNLOADS, Error, MAX_ASSET_BYTES, Release};
use semver::Version;

pub(crate) const MAX_CHECKSUM: u64 = 128 * 1024;

fn digest(value: &str) -> Result<String, Error> {
    if value.len() != 64 || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Error::Release("invalid SHA-256 checksum"));
    }
    Ok(value.to_ascii_lowercase())
}

pub(crate) fn pick(
    api: ApiRelease,
    version: &Version,
) -> Result<Option<(Release, Option<ApiAsset>)>, Error> {
    let name = format!("Neiro-Setup-{version}-x64.exe");
    let Some(asset) = api.assets.iter().find(|a| a.name == name) else {
        // A Linux-only release can precede publication of the Windows build.
        return Ok(None);
    };
    let base = format!("{DOWNLOADS}v{version}/");
    if asset.browser_download_url != format!("{base}{name}")
        || !(1..=MAX_ASSET_BYTES).contains(&asset.size)
    {
        return Err(Error::Release("invalid Windows installer asset"));
    }
    let release = Release {
        version: version.to_string(),
        notes: api.body.unwrap_or_default(),
        url: asset.browser_download_url.clone(),
        size: asset.size,
        asset: name.clone(),
        sha256: match &asset.digest {
            Some(d) => digest(
                d.strip_prefix("sha256:")
                    .ok_or(Error::Release("invalid installer digest"))?,
            )?,
            None => String::new(),
        },
    };
    let sidecar = format!("{name}.sha256");
    let checksum = api
        .assets
        .into_iter()
        .filter(|a| a.name == sidecar || a.name == "SHA256SUMS" || a.name == "SHA256SUMS.txt")
        .min_by_key(|a| a.name != sidecar);
    if let Some(file) = &checksum
        && (file.size > MAX_CHECKSUM || file.browser_download_url != format!("{base}{}", file.name))
    {
        return Err(Error::Release("invalid checksum asset"));
    }
    Ok(Some((release, checksum)))
}

pub(crate) fn verify_manifest(release: &mut Release, file: &str, text: &str) -> Result<(), Error> {
    let dedicated = file == format!("{}.sha256", release.asset);
    let mut found = false;
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(hash) = fields.next() else { continue };
        match fields.next() {
            Some(name)
                if name.trim_start_matches('*') == release.asset && fields.next().is_none() => {}
            None if dedicated => {}
            _ if dedicated => return Err(Error::Release("invalid installer checksum file")),
            _ => continue,
        }
        let hash = digest(hash)?;
        if !release.sha256.is_empty() && release.sha256 != hash {
            return Err(Error::Release("conflicting installer checksums"));
        }
        release.sha256 = hash;
        found = true;
    }
    // The Linux workflow also publishes a manifest containing only Linux packages.
    if !found && (dedicated || release.sha256.is_empty()) {
        return Err(Error::Release("missing installer checksum"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::update::newer;

    const NAME: &str = "Neiro-Setup-0.1.10-x64.exe";
    fn fixture(name: &str) -> (ApiRelease, Version) {
        let json = serde_json::json!({"tag_name":"v0.1.10","assets":[
            {"name":name,"size":100,"browser_download_url":format!("{DOWNLOADS}v0.1.10/{name}")},
            {"name":"SHA256SUMS","size":100,"browser_download_url":format!("{DOWNLOADS}v0.1.10/SHA256SUMS")}
        ]});
        newer(json.to_string().as_bytes(), &Version::new(0, 1, 9))
            .unwrap()
            .unwrap()
    }

    #[test]
    fn only_exact_x64_installer_for_tag() {
        for name in [
            "Neiro-Setup-0.1.9-x64.exe",
            "Neiro-Setup-0.1.10-arm64.exe",
            "Neiro-Setup-0.1.10-x64.exe.zip",
            "../neiro.exe",
        ] {
            let (api, v) = fixture(name);
            assert!(pick(api, &v).unwrap().is_none());
        }
        let (mut api, v) = fixture(NAME);
        api.assets[0].browser_download_url = "https://example.org/setup.exe".into();
        assert!(pick(api, &v).is_err());
    }

    #[test]
    fn compares_numeric_versions_and_skips_unstable_tags() {
        let current = Version::new(0, 1, 9);
        for (tag, expected) in [
            ("v0.1.10", true),
            ("v0.1.9", false),
            ("v0.1.8", false),
            ("v1.0.0-rc.1", false),
        ] {
            let json = serde_json::json!({"tag_name":tag});
            assert_eq!(
                newer(json.to_string().as_bytes(), &current)
                    .unwrap()
                    .is_some(),
                expected
            );
        }
    }

    #[test]
    fn github_digest_covers_linux_only_manifest() {
        let (mut api, v) = fixture(NAME);
        let hash = "ab".repeat(32);
        api.assets[0].digest = Some(format!("sha256:{}", hash.to_uppercase()));
        let (mut release, file) = pick(api, &v).unwrap().unwrap();
        verify_manifest(
            &mut release,
            &file.unwrap().name,
            &format!("{hash}  neiro.deb"),
        )
        .unwrap();
        assert_eq!(release.sha256, hash);
    }

    #[test]
    fn prefers_dedicated_checksum_and_rejects_malformed_hashes() {
        let (mut api, v) = fixture(NAME);
        let name = format!("{NAME}.sha256");
        api.assets.push(ApiAsset {
            browser_download_url: format!("{DOWNLOADS}v{v}/{name}"),
            name: name.clone(),
            size: 64,
            digest: None,
        });
        let (mut release, file) = pick(api, &v).unwrap().unwrap();
        assert_eq!(file.unwrap().name, name);
        assert!(verify_manifest(&mut release, &name, "bad").is_err());
        let hash = "cd".repeat(32);
        verify_manifest(&mut release, &name, &hash).unwrap();
        assert_eq!(release.sha256, hash);
    }

    #[test]
    fn checksums_are_bound_to_the_installer() {
        let (api, v) = fixture(NAME);
        let (mut release, file) = pick(api, &v).unwrap().unwrap();
        let file = file.unwrap();
        let hash = "ab".repeat(32);
        assert!(verify_manifest(&mut release, &file.name, &format!("{hash}  other.exe")).is_err());
        verify_manifest(&mut release, &file.name, &format!("{hash} *{NAME}\r\n")).unwrap();
        assert_eq!(release.sha256, hash);
        assert!(
            verify_manifest(&mut release, &format!("{NAME}.sha256"), &"00".repeat(32)).is_err()
        );
    }
}
