//! Optional browser cookies for `WEB_REMIX` (CLAUDE.md, "Authentication"): the only way
//! YouTube Music's own web client answers as the user, since Google refuses OAuth tokens there.
//!
//! These cookies give full access to the Google account. Only the YouTube sign-in cookies are
//! kept, in a 0600 file, and nothing here logs a value.

use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use sha1::{Digest as _, Sha1};

use super::Error;
use crate::storage::{PrivateFile, hex};

/// What is kept of an export; everything else (other sites, trackers) is dropped.
const NAMES: [&str; 16] = [
    "APISID",
    "HSID",
    "LOGIN_INFO",
    "PREF",
    "SAPISID",
    "SID",
    "SIDCC",
    "SSID",
    "__Secure-1PAPISID",
    "__Secure-1PSID",
    "__Secure-1PSIDCC",
    "__Secure-1PSIDTS",
    "__Secure-3PAPISID",
    "__Secure-3PSID",
    "__Secure-3PSIDCC",
    "__Secure-3PSIDTS",
];

/// The fields of a line in a `cookies.txt` (Netscape format).
const NETSCAPE_FIELDS: usize = 7;

/// A signed-in YouTube cookie set.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cookies(BTreeMap<String, String>);

/// Never print the values, not even in debug logs.
impl std::fmt::Debug for Cookies {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Cookies({} entries)", self.0.len())
    }
}

fn youtube_domain(domain: &str) -> bool {
    matches!(
        domain.trim_start_matches('.'),
        "youtube.com" | "music.youtube.com"
    )
}

/// `name → value` of the YouTube lines of a `cookies.txt`.
fn netscape(text: &str) -> impl Iterator<Item = (&str, &str)> {
    text.lines().filter_map(|line| {
        // Browsers hide some cookies from scripts; exporters mark them with this "comment".
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        let fields: Vec<&str> = line.trim_end_matches('\r').split('\t').collect();
        (fields.len() == NETSCAPE_FIELDS && !line.starts_with('#') && youtube_domain(fields[0]))
            .then(|| (fields[5], fields[6]))
    })
}

/// `name → value` of a `Cookie:` request header, alone or among other copied headers.
fn header_line(text: &str) -> impl Iterator<Item = (&str, &str)> {
    let header = text
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim().eq_ignore_ascii_case("cookie").then_some(value)
        })
        .unwrap_or(text);
    header
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
}

impl Cookies {
    /// Read a `cookies.txt` export or a copied `Cookie` header. Fails unless it holds a
    /// signed-in YouTube session.
    pub fn parse(text: &str) -> Result<Self, Error> {
        let is_export = text
            .lines()
            .any(|line| line.split('\t').count() == NETSCAPE_FIELDS);
        let pairs: Vec<(&str, &str)> = if is_export {
            netscape(text).collect()
        } else {
            header_line(text).collect()
        };
        let kept: BTreeMap<String, String> = pairs
            .into_iter()
            .filter(|(name, value)| {
                NAMES.contains(name)
                    && !value.is_empty()
                    && value.bytes().all(|b| b.is_ascii_graphic() && b != b';')
            })
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let cookies = Self(kept);
        let session = ["SID", "__Secure-1PSID", "__Secure-3PSID"]
            .iter()
            .any(|name| cookies.0.contains_key(*name));
        if cookies.secret().is_none() || !session {
            return Err(Error::CookieFormat);
        }
        Ok(cookies)
    }

    fn secret(&self) -> Option<&str> {
        self.0
            .get("SAPISID")
            .or_else(|| self.0.get("__Secure-3PAPISID"))
            .map(String::as_str)
    }

    /// The `Cookie` request header.
    pub fn header(&self) -> String {
        let pairs: Vec<String> = self.0.iter().map(|(n, v)| format!("{n}={v}")).collect();
        pairs.join("; ")
    }

    /// The `Authorization` header YouTube's web clients send along with the cookies: a hash
    /// proving the sender can read the `SAPISID` cookies, bound to the time and the origin.
    pub fn authorization(&self, origin: &str, now: u64) -> String {
        let part = |scheme: &str, secret: &str| {
            let digest = Sha1::digest(format!("{now} {secret} {origin}"));
            format!("{scheme} {now}_{}", hex(&digest))
        };
        let get = |name: &str| self.0.get(name).map(String::as_str);
        [
            ("SAPISIDHASH", self.secret()),
            ("SAPISID1PHASH", get("__Secure-1PAPISID")),
            ("SAPISID3PHASH", get("__Secure-3PAPISID")),
        ]
        .into_iter()
        .filter_map(|(scheme, secret)| Some(part(scheme, secret?)))
        .collect::<Vec<_>>()
        .join(" ")
    }
}

/// The imported cookies, if any.
pub struct Jar {
    file: PrivateFile,
    current: Mutex<Option<Arc<Cookies>>>,
    /// YouTube no longer treats them as signed in.
    rejected: AtomicBool,
}

impl Jar {
    pub fn new(file: PrivateFile) -> Self {
        Self {
            file,
            current: Mutex::new(None),
            rejected: AtomicBool::new(false),
        }
    }

    fn put(&self, cookies: Option<Cookies>) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = cookies.map(Arc::new);
        self.rejected.store(false, Ordering::Relaxed);
    }

    pub fn current(&self) -> Option<Arc<Cookies>> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn rejected(&self) -> bool {
        self.rejected.load(Ordering::Relaxed)
    }

    pub fn set_rejected(&self, rejected: bool) {
        self.rejected.store(rejected, Ordering::Relaxed);
    }

    // The three below touch the disk: call them off the UI thread.

    pub fn restore(&self) -> Result<(), Error> {
        self.put(self.file.load()?);
        Ok(())
    }

    pub fn save(&self, cookies: Cookies) -> Result<(), Error> {
        self.file.save(&cookies)?;
        self.put(Some(cookies));
        Ok(())
    }

    /// Forget them, even if the file cannot be deleted.
    pub fn clear(&self) -> Result<(), Error> {
        self.put(None);
        Ok(self.file.delete()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: &str = "https://music.youtube.com";

    #[test]
    fn reads_a_copied_header_and_keeps_only_sign_in_cookies() {
        let text = "accept: */*\ncookie: SID=s; SAPISID=sapi; __Secure-3PAPISID=three; _ga=track\n";
        let cookies = Cookies::parse(text).unwrap();
        assert_eq!(
            cookies.header(),
            "SAPISID=sapi; SID=s; __Secure-3PAPISID=three"
        );
        // The value alone works too.
        assert_eq!(
            Cookies::parse("SID=s; SAPISID=sapi").unwrap().header(),
            "SAPISID=sapi; SID=s"
        );
        assert!(!format!("{cookies:?}").contains("sapi"));
    }

    #[test]
    fn reads_a_cookie_file_and_ignores_other_sites() {
        let line = |domain: &str, name: &str, value: &str| {
            format!("{domain}\tTRUE\t/\tTRUE\t0\t{name}\t{value}")
        };
        let text = [
            "# Netscape HTTP Cookie File".to_owned(),
            line(".youtube.com", "SAPISID", "youtube"),
            format!(
                "#HttpOnly_{}",
                line(".youtube.com", "__Secure-3PSID", "hidden")
            ),
            line(".google.com", "SAPISID", "google"),
            line(".example.com", "SID", "other"),
        ]
        .join("\r\n");
        assert_eq!(
            Cookies::parse(&text).unwrap().header(),
            "SAPISID=youtube; __Secure-3PSID=hidden"
        );
    }

    #[test]
    fn refuses_what_is_not_a_signed_in_session() {
        for text in [
            "",
            "hello",
            "SAPISID=a",
            "SID=a",
            "SID=a; SAPISID=bad value",
        ] {
            assert!(
                matches!(Cookies::parse(text), Err(Error::CookieFormat)),
                "{text}"
            );
        }
    }

    #[test]
    fn signs_requests_with_every_sapisid_it_has() {
        let cookies = Cookies::parse("SID=s; SAPISID=sapi; __Secure-3PAPISID=three").unwrap();
        // sha1sum of "1000 <secret> https://music.youtube.com".
        assert_eq!(
            cookies.authorization(ORIGIN, 1000),
            "SAPISIDHASH 1000_d361c0dbce7dfdfb34f96bbad206707d4c1133e6 \
             SAPISID3PHASH 1000_4fafabc1dea4902e81b2c972fa647606b326a4c3"
        );
    }

    #[test]
    fn the_jar_remembers_across_restarts_until_cleared() {
        let dir = crate::storage::test_dir("cookies");
        let file = PrivateFile::new(dir.join("cookies.json"));
        let jar = Jar::new(file.clone());
        jar.restore().unwrap();
        assert!(jar.current().is_none());
        let cookies = Cookies::parse("SID=s; SAPISID=sapi").unwrap();
        jar.save(cookies.clone()).unwrap();
        jar.set_rejected(true);

        let again = Jar::new(file);
        again.restore().unwrap();
        assert_eq!(*again.current().unwrap(), cookies);
        assert!(!again.rejected());
        again.clear().unwrap();
        assert!(again.current().is_none());
        assert!(!dir.join("cookies.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
