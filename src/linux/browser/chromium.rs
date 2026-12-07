//! How Chromium and its relatives encrypt cookies on Linux, and where the password is: the
//! Secret Service (GNOME Keyring, KeePassXC…) or KWallet, both over D-Bus.

use std::collections::HashMap;

use aes::Aes128;
use cbc::cipher::{BlockModeDecrypt as _, KeyIvInit as _, block_padding::Pkcs7};
use futures_util::StreamExt as _;
use mpris_server::zbus::{self, OwnedObjectPath, OwnedVariant, Variant};
use sha1::Sha1;
use sha2::{Digest as _, Sha256};

const SECRETS: &str = "org.freedesktop.secrets";
const SECRETS_PATH: &str = "/org/freedesktop/secrets";
/// The name KWallet shows when it asks whether to let us in.
const CALLER: &str = "Neiro";

/// Where a browser keeps the password of its cookies.
#[derive(Debug, Clone, Copy)]
pub struct Keys {
    /// The Secret Service item's `application` attribute.
    pub application: &'static str,
    pub folder: &'static str,
    pub entry: &'static str,
}

pub fn keys_of(browser: &str) -> Keys {
    match browser {
        "Google Chrome" => Keys {
            application: "chrome",
            folder: "Chrome Keys",
            entry: "Chrome Safe Storage",
        },
        "Brave" => Keys {
            application: "brave",
            folder: "Brave Keys",
            entry: "Brave Safe Storage",
        },
        _ => Keys {
            application: "chromium",
            folder: "Chromium Keys",
            entry: "Chromium Safe Storage",
        },
    }
}

fn key(password: &[u8]) -> [u8; 16] {
    pbkdf2::pbkdf2_hmac_array::<Sha1, 16>(password, b"saltysalt", 1)
}

/// A cookie's value from its `encrypted_value`. `v10` uses a fixed password, `v11` one from the
/// keyring (`passwords`). From database version 24 the value is preceded by the SHA-256 of its
/// host (`hashed`), which also tells a wrong password from the right one.
pub fn decrypt(
    encrypted: &[u8],
    host: &str,
    hashed: bool,
    passwords: &[Vec<u8>],
) -> Option<String> {
    let (version, data) = encrypted.split_at_checked(3)?;
    // An empty password is what some versions used when they could not reach the keyring.
    let candidates: Vec<&[u8]> = match version {
        b"v10" => vec![b"peanuts", b""],
        b"v11" => passwords
            .iter()
            .map(Vec::as_slice)
            .chain([b"".as_slice()])
            .collect(),
        _ => return None,
    };
    candidates.into_iter().find_map(|password| {
        let iv = [b' '; 16];
        let mut plain = cbc::Decryptor::<Aes128>::new(&key(password).into(), &iv.into())
            .decrypt_padded_vec::<Pkcs7>(data)
            .ok()?;
        if hashed {
            if plain.get(..32)? != Sha256::digest(host).as_slice() {
                return None;
            }
            plain.drain(..32);
        }
        String::from_utf8(plain)
            .ok()
            .filter(|value| value.bytes().all(|b| (b' '..=b'~').contains(&b)))
    })
}

/// The passwords the Secret Service holds for the browser. May show the desktop's unlock dialog.
pub async fn secret_service(keys: Keys) -> zbus::Result<Vec<Vec<u8>>> {
    let connection = zbus::Connection::session().await?;
    let service = zbus::Proxy::new(
        &connection,
        SECRETS,
        SECRETS_PATH,
        "org.freedesktop.Secret.Service",
    )
    .await?;
    // "plain": the session bus is the user's own.
    let (_, session): (OwnedVariant, OwnedObjectPath) = service
        .call("OpenSession", &("plain", Variant::from("")))
        .await?;
    let attributes = HashMap::from([("application", keys.application)]);
    let (mut items, locked): (Vec<OwnedObjectPath>, Vec<OwnedObjectPath>) =
        service.call("SearchItems", &(attributes,)).await?;
    if items.is_empty() && !locked.is_empty() {
        let (opened, prompt): (Vec<OwnedObjectPath>, OwnedObjectPath) =
            service.call("Unlock", &(&locked,)).await?;
        items = opened;
        if prompt.as_str() != "/" {
            let prompt = zbus::Proxy::new(
                &connection,
                SECRETS,
                prompt,
                "org.freedesktop.Secret.Prompt",
            )
            .await?;
            let mut completed = prompt.receive_signal("Completed").await?;
            let (): () = prompt.call("Prompt", &("",)).await?;
            if let Some(signal) = completed.next().await {
                let (dismissed, _): (bool, OwnedVariant) = signal.body().deserialize()?;
                if !dismissed {
                    items = locked;
                }
            }
        }
    }
    if items.is_empty() {
        return Ok(Vec::new());
    }
    // (session, parameters, value, content type)
    let secrets: HashMap<OwnedObjectPath, (OwnedObjectPath, Vec<u8>, Vec<u8>, String)> =
        service.call("GetSecrets", &(&items, &session)).await?;
    Ok(secrets
        .into_values()
        .map(|(_, _, value, _)| value)
        .collect())
}

/// The password KWallet holds for the browser. May show KWallet's dialog.
pub async fn kwallet(keys: Keys) -> zbus::Result<Vec<Vec<u8>>> {
    let connection = zbus::Connection::session().await?;
    let mut failure = None;
    for version in ["6", "5"] {
        let wallet = zbus::Proxy::new(
            &connection,
            format!("org.kde.kwalletd{version}"),
            format!("/modules/kwalletd{version}"),
            "org.kde.KWallet",
        )
        .await?;
        let name: String = match wallet.call("networkWallet", &()).await {
            Ok(name) => name,
            Err(err) => {
                failure = Some(err);
                continue;
            }
        };
        let handle: i32 = wallet.call("open", &(name.as_str(), 0_i64, CALLER)).await?;
        if handle < 0 {
            return Ok(Vec::new());
        }
        let password: String = wallet
            .call("readPassword", &(handle, keys.folder, keys.entry, CALLER))
            .await?;
        return Ok(if password.is_empty() {
            Vec::new()
        } else {
            vec![password.into_bytes()]
        });
    }
    failure.map_or_else(|| Ok(Vec::new()), Err)
}

#[cfg(test)]
mod tests {
    use cbc::cipher::BlockModeEncrypt as _;

    use super::*;

    fn encrypt(version: &str, password: &[u8], plain: &[u8]) -> Vec<u8> {
        let iv = [b' '; 16];
        let data = cbc::Encryptor::<Aes128>::new(&key(password).into(), &iv.into())
            .encrypt_padded_vec::<Pkcs7>(plain);
        [version.as_bytes(), &data].concat()
    }

    fn hashed(host: &str, value: &str) -> Vec<u8> {
        [Sha256::digest(host).as_slice(), value.as_bytes()].concat()
    }

    #[test]
    fn the_key_is_chromiums() {
        // python3 -c "import hashlib; print(hashlib.pbkdf2_hmac('sha1', b'peanuts',
        // b'saltysalt', 1, 16).hex())"
        assert_eq!(
            crate::storage::hex(&key(b"peanuts")),
            "fd621fe5a2b402539dfa147ca9272778"
        );
    }

    #[test]
    fn a_keyring_cookie_needs_the_right_password() {
        let secret = encrypt("v11", b"from-the-keyring", &hashed(".youtube.com", "val"));
        let right = [b"wrong".to_vec(), b"from-the-keyring".to_vec()];
        assert_eq!(
            decrypt(&secret, ".youtube.com", true, &right).as_deref(),
            Some("val")
        );
        assert_eq!(decrypt(&secret, ".youtube.com", true, &right[..1]), None);
        assert_eq!(decrypt(&secret, ".google.com", true, &right), None);

        let old = encrypt("v11", b"", b"plain-value");
        assert_eq!(
            decrypt(&old, "h", false, &[]).as_deref(),
            Some("plain-value")
        );
        assert_eq!(decrypt(b"v12whatever", "h", false, &[]), None);
        assert_eq!(decrypt(b"v1", "h", false, &[]), None);
    }
}
