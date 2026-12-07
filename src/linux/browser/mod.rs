//! Reading a web browser's YouTube session on this computer, when the user asks for it: the
//! cookies it would send to music.youtube.com, and nothing else of it. Nothing is logged and
//! nothing of the browser's is changed.

mod chromium;
mod sqlite;

use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::storage::UserDirs;

use self::sqlite::{Database, Row};

/// A cookie jar without one of these has no YouTube sign-in.
const SIGN_IN: [&str; 2] = ["__Secure-3PAPISID", "SAPISID"];
/// The hosts of the cookies a browser sends to music.youtube.com.
const HOSTS: [&str; 3] = [".youtube.com", ".music.youtube.com", "music.youtube.com"];
/// Chromium's times count microseconds from 1601; this many seconds before 1970.
const CHROMIUM_EPOCH: i64 = 11_644_473_600;
/// From this version Chromium's encrypted values start with a hash of the host.
const HASHED_FROM: i64 = 24;
/// How long the user has to answer the keyring's unlock dialog.
const KEYRING_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// Firefox, LibreWolf, Waterfox: cookies in plain text.
    Firefox,
    /// Chrome, Chromium, Brave: cookies encrypted.
    Chromium,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no profile of that browser was found")]
    NoProfile,
    #[error("no profile of that browser is signed in to YouTube")]
    NotSignedIn,
    #[error("the cookies could not be decrypted with the password in the system keyring")]
    Keyring,
    #[error("could not read the cookies: {0}")]
    Read(#[from] io::Error),
}

/// A browser's session, as the value of a `Cookie` header.
pub struct Imported {
    pub browser: &'static str,
    pub header: String,
}

#[derive(Clone, Copy)]
enum Base {
    Home,
    Config,
}

/// Where profiles are kept: (browser, base directory, path under it).
type Place = (&'static str, Base, &'static str);

const FIREFOX: &[Place] = &[
    ("Firefox", Base::Config, "mozilla/firefox"),
    ("Firefox", Base::Home, ".mozilla/firefox"),
    (
        "Firefox",
        Base::Home,
        ".var/app/org.mozilla.firefox/config/mozilla/firefox",
    ),
    (
        "Firefox",
        Base::Home,
        ".var/app/org.mozilla.firefox/.mozilla/firefox",
    ),
    (
        "Firefox",
        Base::Home,
        "snap/firefox/common/.mozilla/firefox",
    ),
    ("LibreWolf", Base::Home, ".librewolf"),
    ("LibreWolf", Base::Config, "librewolf/librewolf"),
    (
        "LibreWolf",
        Base::Home,
        ".var/app/io.gitlab.librewolf-community/.librewolf",
    ),
    ("Waterfox", Base::Home, ".waterfox"),
    (
        "Waterfox",
        Base::Home,
        ".var/app/net.waterfox.waterfox/.waterfox",
    ),
];

const CHROMIUM: &[Place] = &[
    ("Google Chrome", Base::Config, "google-chrome"),
    ("Google Chrome", Base::Config, "google-chrome-beta"),
    ("Google Chrome", Base::Config, "google-chrome-unstable"),
    (
        "Google Chrome",
        Base::Home,
        ".var/app/com.google.Chrome/config/google-chrome",
    ),
    (
        "Google Chrome",
        Base::Home,
        ".var/app/com.google.ChromeDev/config/google-chrome-unstable",
    ),
    ("Chromium", Base::Config, "chromium"),
    (
        "Chromium",
        Base::Home,
        ".var/app/org.chromium.Chromium/config/chromium",
    ),
    (
        "Chromium",
        Base::Home,
        ".var/app/io.github.ungoogled_software.ungoogled_chromium/config/chromium",
    ),
    ("Chromium", Base::Home, "snap/chromium/common/chromium"),
    ("Brave", Base::Config, "BraveSoftware/Brave-Browser"),
    (
        "Brave",
        Base::Home,
        ".var/app/com.brave.Browser/config/BraveSoftware/Brave-Browser",
    ),
    (
        "Brave",
        Base::Home,
        "snap/brave/current/.config/BraveSoftware/Brave-Browser",
    ),
];

/// One profile's cookie database.
struct Store {
    browser: &'static str,
    database: PathBuf,
    /// When the browser last wrote to it.
    used: SystemTime,
}

struct Cookie {
    name: String,
    host: String,
    /// Empty when only `encrypted` is there.
    value: String,
    encrypted: Vec<u8>,
}

struct Jar {
    browser: &'static str,
    cookies: Vec<Cookie>,
    /// Encrypted values start with a hash of the host.
    hashed: bool,
}

impl Jar {
    /// The `Cookie` header, if the sign-in cookie is among those that can be read.
    fn header(&self, passwords: &[Vec<u8>]) -> Option<String> {
        let mut signed_in = false;
        let mut pairs = Vec::new();
        for cookie in &self.cookies {
            let value = if cookie.value.is_empty() && !cookie.encrypted.is_empty() {
                chromium::decrypt(&cookie.encrypted, &cookie.host, self.hashed, passwords)
            } else {
                Some(cookie.value.clone())
            };
            // What cannot be put into a header is left out.
            let sendable = |v: &String| v.bytes().all(|b| (b' '..=b'~').contains(&b) && b != b';');
            let Some(value) = value.filter(sendable) else {
                continue;
            };
            signed_in |= SIGN_IN.contains(&cookie.name.as_str()) && !value.is_empty();
            pairs.push(format!("{}={value}", cookie.name));
        }
        signed_in.then(|| pairs.join("; "))
    }
}

fn modified(path: &Path) -> SystemTime {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH)
}

/// Every profile's cookie database, the most recently used first.
fn stores(dirs: &UserDirs, family: Family) -> Vec<Store> {
    let (places, files): (_, &[&str]) = match family {
        Family::Firefox => (FIREFOX, &["cookies.sqlite"]),
        Family::Chromium => (CHROMIUM, &["Network/Cookies", "Cookies"]),
    };
    let mut stores = Vec::new();
    for &(browser, base, path) in places {
        let root = match base {
            Base::Home => &dirs.home,
            Base::Config => &dirs.config,
        };
        let Ok(profiles) = fs::read_dir(root.join(path)) else {
            continue;
        };
        for profile in profiles.flatten() {
            let found = files
                .iter()
                .map(|file| profile.path().join(file))
                .find(|database| database.is_file());
            if let Some(database) = found {
                let used = modified(&database).max(modified(&sqlite::log_path(&database)));
                stores.push(Store {
                    browser,
                    database,
                    used,
                });
            }
        }
    }
    stores.sort_by_key(|store| std::cmp::Reverse(store.used));
    stores
}

/// A row of Firefox's `moz_cookies`, if it is sent to YouTube Music at `now`.
fn firefox_cookie(row: Row<'_>, now: i64) -> Option<Cookie> {
    // Cookies of containers and partitioned ones are not the profile's own.
    if !row.text("originAttributes").is_empty() || row.text("path") != "/" {
        return None;
    }
    let expiry = row.integer("expiry");
    // Newer versions count milliseconds.
    let expiry = if expiry > 100_000_000_000 {
        expiry / 1000
    } else {
        expiry
    };
    (expiry > now).then(|| Cookie {
        name: row.text("name").to_owned(),
        host: row.text("host").to_owned(),
        value: row.text("value").to_owned(),
        encrypted: Vec::new(),
    })
}

/// The same for a row of Chromium's `cookies`.
fn chromium_cookie(row: Row<'_>, now: i64) -> Option<Cookie> {
    if !row.text("top_frame_site_key").is_empty() || row.text("path") != "/" {
        return None;
    }
    let expiry = row.integer("expires_utc") / 1_000_000 - CHROMIUM_EPOCH;
    (row.integer("has_expires") == 0 || expiry > now).then(|| Cookie {
        name: row.text("name").to_owned(),
        host: row.text("host_key").to_owned(),
        value: row.text("value").to_owned(),
        encrypted: row.blob("encrypted_value").to_vec(),
    })
}

/// `None` if the file is not a cookie database that can be read.
fn read_jar(store: &Store, family: Family, now: i64) -> io::Result<Option<Jar>> {
    let Some(database) = Database::open(&store.database)? else {
        return Ok(None);
    };
    let (table, host, cookie): (_, _, fn(Row<'_>, i64) -> Option<Cookie>) = match family {
        Family::Firefox => ("moz_cookies", "host", firefox_cookie),
        Family::Chromium => ("cookies", "host_key", chromium_cookie),
    };
    let Some(table) = database.table(table) else {
        return Ok(None);
    };
    let version = database
        .table("meta")
        .and_then(|meta| {
            let row = meta.rows().find(|row| row.text("key") == "version")?;
            row.text("value").parse::<i64>().ok()
        })
        .unwrap_or(0);
    Ok(Some(Jar {
        browser: store.browser,
        cookies: table
            .rows()
            .filter(|row| HOSTS.contains(&row.text(host)))
            .filter_map(|row| cookie(row, now))
            .collect(),
        hashed: family == Family::Chromium && version >= HASHED_FROM,
    }))
}

/// The cookies of the most recently used profile that is signed in. Blocking.
fn find(dirs: &UserDirs, family: Family, now: i64) -> Result<Jar, Error> {
    let stores = stores(dirs, family);
    if stores.is_empty() {
        return Err(Error::NoProfile);
    }
    let mut failure = None;
    for store in &stores {
        match read_jar(store, family, now) {
            Ok(Some(jar))
                if jar
                    .cookies
                    .iter()
                    .any(|c| SIGN_IN.contains(&c.name.as_str())) =>
            {
                return Ok(jar);
            }
            Ok(_) => {}
            Err(err) => failure = Some(err),
        }
    }
    Err(failure.map_or(Error::NotSignedIn, Error::Read))
}

/// The jar's header, asking the keyring for the password if it takes one.
async fn unlock(jar: &Jar) -> Option<String> {
    if let Some(header) = jar.header(&[]) {
        return Some(header);
    }
    let keys = chromium::keys_of(jar.browser);
    let mut passwords = Vec::new();
    // The Secret Service first; KWallet only if that did not do, so as not to ask for both.
    for wallet in [false, true] {
        let ask = async {
            if wallet {
                chromium::kwallet(keys).await
            } else {
                chromium::secret_service(keys).await
            }
        };
        match tokio::time::timeout(KEYRING_TIMEOUT, ask).await {
            Ok(Ok(found)) => passwords.extend(found),
            Ok(Err(err)) => tracing::debug!(%err, wallet, "no password from the keyring"),
            Err(_) => tracing::debug!(wallet, "the keyring did not answer"),
        }
        if let Some(header) = jar.header(&passwords) {
            return Some(header);
        }
    }
    None
}

/// Read the YouTube session of the most recently used signed-in profile of `family`.
pub async fn import(dirs: UserDirs, family: Family) -> Result<Imported, Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let now = i64::try_from(now).unwrap_or(i64::MAX);
    let jar = tokio::task::spawn_blocking(move || find(&dirs, family, now))
        .await
        .map_err(io::Error::other)??;
    let header = unlock(&jar).await.ok_or(match family {
        Family::Firefox => Error::NotSignedIn,
        Family::Chromium => Error::Keyring,
    })?;
    Ok(Imported {
        browser: jar.browser,
        header,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::test_dir;

    /// Between the fixtures' expired cookies (2020) and the others (2100).
    const NOW: i64 = 1_800_000_000;

    fn dirs(name: &str) -> UserDirs {
        let root = test_dir(name);
        UserDirs {
            config: root.join(".config"),
            home: root,
        }
    }

    fn put(directory: &Path, file: &str, bytes: &[u8]) {
        fs::create_dir_all(directory).unwrap();
        fs::write(directory.join(file), bytes).unwrap();
    }

    fn sorted(header: &str) -> Vec<&str> {
        let mut pairs: Vec<&str> = header.split("; ").collect();
        pairs.sort_unstable();
        pairs
    }

    #[test]
    fn takes_from_firefox_what_it_would_send_to_youtube_music() {
        let dirs = dirs("firefox-import");
        assert!(matches!(
            find(&dirs, Family::Firefox, NOW),
            Err(Error::NoProfile)
        ));
        let profile = dirs.config.join("mozilla/firefox/abc.default");
        put(
            &profile,
            "cookies.sqlite",
            include_bytes!("testdata/firefox.sqlite"),
        );
        put(
            &profile,
            "cookies.sqlite-wal",
            include_bytes!("testdata/firefox.sqlite-wal"),
        );
        // A profile that was never signed in does not stand in the way.
        put(
            &dirs.home.join(".mozilla/firefox/empty"),
            "cookies.sqlite",
            b"not a database",
        );

        let jar = find(&dirs, Family::Firefox, NOW).unwrap();
        assert_eq!(jar.browser, "Firefox");
        let header = jar.header(&[]).unwrap();
        let long = format!("LONG={}", "x".repeat(2000));
        assert_eq!(
            sorted(&header),
            [
                "ADDED=later",
                long.as_str(),
                "SAPISID=sapisid-value",
                "SID=new-sid",
                "__Secure-3PAPISID=papisid-value",
                "music=host-only",
            ]
        );
        fs::remove_dir_all(&dirs.home).unwrap();
    }

    #[test]
    fn decrypts_chromiums_cookies() {
        let dirs = dirs("chromium-import");
        put(
            &dirs.config.join("BraveSoftware/Brave-Browser/Default"),
            "Cookies",
            include_bytes!("testdata/chromium.sqlite"),
        );
        let jar = find(&dirs, Family::Chromium, NOW).unwrap();
        assert_eq!(jar.browser, "Brave");
        // Encrypted with openssl, not with the code under test.
        assert_eq!(
            sorted(&jar.header(&[]).unwrap()),
            ["PREF=plain", "__Secure-3PAPISID=papisid-value"]
        );
        fs::remove_dir_all(&dirs.home).unwrap();
    }
}
