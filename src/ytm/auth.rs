//! OAuth 2.0 device flow and the signed-in session (CLAUDE.md, "Authentication"), and the
//! optional browser session that playlists are changed with.
//!
//! Nothing here logs a token, a code, a cookie or the client secret.

use std::{
    path::PathBuf,
    sync::{
        MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha1::{Digest as _, Sha1};
use tokio::sync::Mutex;

use super::{
    Error,
    clients::{WEB_REMIX, oauth},
    json::str_at,
};
use crate::storage::{OAuthToken, PrivateFile, TokenStore, hex};

/// Refresh this long before the access token expires.
const EXPIRY_MARGIN_SECS: u64 = 60;
const SLOW_DOWN_STEP: Duration = Duration::from_secs(5);

/// What the user needs to approve the sign-in.
#[derive(Clone)]
pub struct DeviceCode {
    pub user_code: String,
    pub verification_url: String,
    pub expires_in: Duration,
    device_code: String,
    interval: Duration,
}

/// The token endpoint's answer while the device flow is running.
#[derive(Debug, PartialEq, Eq)]
enum Poll {
    Token(OAuthToken),
    Pending,
    SlowDown,
    Denied,
    Expired,
    Failed(String),
}

pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A token response. A refresh answer has no `refresh_token`: keep the previous one.
fn token_from(body: &Value, previous_refresh: Option<&str>, now: u64) -> Option<OAuthToken> {
    let access_token = str_at(body, "/access_token")?.to_owned();
    let refresh_token = str_at(body, "/refresh_token")
        .or(previous_refresh)?
        .to_owned();
    let lifetime = body
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(3600);
    Some(OAuthToken {
        access_token,
        refresh_token,
        expires_at: now.saturating_add(lifetime),
        scope: str_at(body, "/scope").unwrap_or(oauth::SCOPE).to_owned(),
    })
}

fn classify(body: &Value, now: u64) -> Poll {
    match str_at(body, "/error") {
        Some("authorization_pending") => Poll::Pending,
        Some("slow_down") => Poll::SlowDown,
        Some("access_denied") => Poll::Denied,
        Some("expired_token") => Poll::Expired,
        Some(other) => Poll::Failed(other.to_owned()),
        None => token_from(body, None, now).map_or_else(
            || Poll::Failed("the token response is incomplete".into()),
            Poll::Token,
        ),
    }
}

pub struct Session {
    http: reqwest::Client,
    store: TokenStore,
    token: Mutex<Option<OAuthToken>>,
    signed_in: AtomicBool,
}

impl Session {
    pub fn new(http: reqwest::Client, store: TokenStore) -> Self {
        Self {
            http,
            store,
            token: Mutex::new(None),
            signed_in: AtomicBool::new(false),
        }
    }

    pub fn is_signed_in(&self) -> bool {
        self.signed_in.load(Ordering::Relaxed)
    }

    /// Read the token file. Returns whether we are signed in.
    pub async fn restore(&self) -> Result<bool, Error> {
        let store = self.store.clone();
        let loaded = tokio::task::spawn_blocking(move || store.load())
            .await
            .map_err(|e| Error::OAuth(e.to_string()))??;
        let signed_in = loaded.is_some();
        *self.token.lock().await = loaded;
        self.signed_in.store(signed_in, Ordering::Relaxed);
        Ok(signed_in)
    }

    async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<(u16, Value), Error> {
        let response = self.http.post(url).form(form).send().await?;
        let status = response.status().as_u16();
        let bytes = response.bytes().await?;
        Ok((
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        ))
    }

    /// Step 1: get a code for the user to enter.
    pub async fn request_code(&self) -> Result<DeviceCode, Error> {
        let (status, body) = self
            .post_form(
                oauth::DEVICE_CODE_URL,
                &[("client_id", oauth::CLIENT_ID), ("scope", oauth::SCOPE)],
            )
            .await?;
        let field = |name: &str| str_at(&body, name).map(str::to_owned);
        match (
            field("/device_code"),
            field("/user_code"),
            field("/verification_url"),
        ) {
            (Some(device_code), Some(user_code), Some(verification_url)) => Ok(DeviceCode {
                device_code,
                user_code,
                verification_url,
                expires_in: Duration::from_secs(
                    body.get("expires_in")
                        .and_then(Value::as_u64)
                        .unwrap_or(1800),
                ),
                interval: Duration::from_secs(
                    body.get("interval")
                        .and_then(Value::as_u64)
                        .unwrap_or(5)
                        .max(1),
                ),
            }),
            _ => Err(Error::OAuth(format!(
                "no device code (HTTP {status}, {})",
                str_at(&body, "/error").unwrap_or("unknown error")
            ))),
        }
    }

    /// Step 2: poll until the user has approved. Cancel by dropping the future.
    pub async fn wait_for_approval(&self, code: &DeviceCode) -> Result<(), Error> {
        let deadline = tokio::time::Instant::now() + code.expires_in;
        let mut interval = code.interval;
        loop {
            tokio::time::sleep(interval).await;
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::CodeExpired);
            }
            let form = [
                ("client_id", oauth::CLIENT_ID),
                ("client_secret", oauth::CLIENT_SECRET),
                ("device_code", code.device_code.as_str()),
                ("grant_type", oauth::DEVICE_GRANT),
            ];
            let body = match self.post_form(oauth::TOKEN_URL, &form).await {
                Ok((_, body)) if !body.is_null() => body,
                // A flaky network must not end the sign-in: try again next time.
                _ => continue,
            };
            match classify(&body, now()) {
                Poll::Token(token) => return self.adopt(token).await,
                Poll::Pending => {}
                Poll::SlowDown => interval += SLOW_DOWN_STEP,
                Poll::Denied => return Err(Error::AccessDenied),
                Poll::Expired => return Err(Error::CodeExpired),
                Poll::Failed(reason) => return Err(Error::OAuth(reason)),
            }
        }
    }

    async fn adopt(&self, token: OAuthToken) -> Result<(), Error> {
        let mut current = self.token.lock().await;
        self.save(token.clone()).await?;
        *current = Some(token);
        self.signed_in.store(true, Ordering::Relaxed);
        Ok(())
    }

    async fn save(&self, token: OAuthToken) -> Result<(), Error> {
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.save(&token))
            .await
            .map_err(|e| Error::OAuth(e.to_string()))??;
        Ok(())
    }

    /// A usable access token, refreshing it first if it is about to expire.
    pub async fn bearer(&self) -> Result<String, Error> {
        let mut current = self.token.lock().await;
        let token = current.as_ref().ok_or(Error::SignedOut)?;
        if token.expires_at > now() + EXPIRY_MARGIN_SECS {
            return Ok(token.access_token.clone());
        }
        self.refresh_locked(&mut current).await
    }

    /// The server rejected `stale`: get a new access token (unless someone already did).
    pub async fn refresh(&self, stale: &str) -> Result<String, Error> {
        let mut current = self.token.lock().await;
        let token = current.as_ref().ok_or(Error::SignedOut)?;
        if token.access_token != stale {
            return Ok(token.access_token.clone());
        }
        self.refresh_locked(&mut current).await
    }

    async fn refresh_locked(&self, current: &mut Option<OAuthToken>) -> Result<String, Error> {
        let refresh = current
            .as_ref()
            .ok_or(Error::SignedOut)?
            .refresh_token
            .clone();
        let (status, body) = self
            .post_form(
                oauth::TOKEN_URL,
                &[
                    ("client_id", oauth::CLIENT_ID),
                    ("client_secret", oauth::CLIENT_SECRET),
                    ("refresh_token", &refresh),
                    ("grant_type", "refresh_token"),
                ],
            )
            .await?;
        if str_at(&body, "/error") == Some("invalid_grant") {
            // Revoked by the user or by Google: we are signed out.
            self.forget(current).await?;
            return Err(Error::SignedOut);
        }
        let token = token_from(&body, Some(&refresh), now())
            .ok_or_else(|| Error::OAuth(format!("refresh failed (HTTP {status})")))?;
        let access = token.access_token.clone();
        self.save(token.clone()).await?;
        *current = Some(token);
        Ok(access)
    }

    async fn forget(&self, current: &mut Option<OAuthToken>) -> Result<(), Error> {
        *current = None;
        self.signed_in.store(false, Ordering::Relaxed);
        let store = self.store.clone();
        tokio::task::spawn_blocking(move || store.delete())
            .await
            .map_err(|e| Error::OAuth(e.to_string()))??;
        Ok(())
    }

    /// Delete the token file, then ask Google to revoke the grant.
    pub async fn sign_out(&self) -> Result<(), Error> {
        let mut current = self.token.lock().await;
        let refresh = current.as_ref().map(|t| t.refresh_token.clone());
        self.forget(&mut current).await?;
        drop(current);
        if let Some(token) = refresh
            && let Err(err) = self
                .post_form(oauth::REVOKE_URL, &[("token", &token)])
                .await
        {
            // The local token is gone either way.
            tracing::warn!(%err, "could not revoke the sign-in at Google");
        }
        Ok(())
    }
}

/// The cookies a `SAPISIDHASH` can be made from, the one preferred first.
const SAPISID_COOKIES: [&str; 2] = ["__Secure-3PAPISID", "SAPISID"];

/// A web browser's session with music.youtube.com: the `Cookie` header it would send. Google
/// refuses the OAuth token for changing playlists; this is used for that and nothing else (see
/// `InnerTube::write_playlist`).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserCookie {
    header: String,
    /// The browser it was read from; empty when pasted.
    source: String,
}

/// Never print the cookies.
impl std::fmt::Debug for BrowserCookie {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserCookie")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl BrowserCookie {
    /// From a `Cookie` header's value, with or without the `Cookie:` in front, or from a block of
    /// request headers that has one. `None` if it holds no YouTube sign-in.
    pub fn parse(text: &str, source: &str) -> Option<Self> {
        let labelled = text.lines().find_map(|line| {
            let (label, value) = line.trim().split_at_checked("cookie:".len())?;
            label.eq_ignore_ascii_case("cookie:").then_some(value)
        });
        let header = labelled.unwrap_or(text).trim();
        // Anything else cannot be put into a request header.
        if !header.bytes().all(|b| (b' '..=b'~').contains(&b)) {
            return None;
        }
        let cookie = Self {
            header: header.to_owned(),
            source: source.to_owned(),
        };
        cookie.sapisid()?;
        Some(cookie)
    }

    pub fn header(&self) -> &str {
        &self.header
    }

    pub fn values(&self) -> impl Iterator<Item = &str> {
        self.pairs().map(|(_, value)| value)
    }

    fn pairs(&self) -> impl Iterator<Item = (&str, &str)> {
        self.header
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
    }

    fn sapisid(&self) -> Option<&str> {
        SAPISID_COOKIES.iter().find_map(|wanted| {
            self.pairs()
                .find(|(name, value)| name == wanted && !value.is_empty())
                .map(|(_, value)| value)
        })
    }

    /// The `Authorization` header that goes with the cookies, for a request made at `timestamp`
    /// (Unix seconds).
    pub fn authorization(&self, timestamp: u64) -> String {
        // A `BrowserCookie` without one is never made (`parse`) nor kept (`BrowserSession`).
        let sapisid = self.sapisid().unwrap_or_default();
        let signed = format!("{timestamp} {sapisid} {}", WEB_REMIX.origin);
        format!("SAPISIDHASH {timestamp}_{}", hex(&Sha1::digest(signed)))
    }
}

/// Whether playlists can be changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserLink {
    Missing,
    /// `source` is the browser's name, empty for a pasted cookie.
    Connected {
        source: String,
    },
    /// YouTube refused it: it has to be connected again.
    Expired,
}

#[derive(Default)]
struct Browser {
    cookie: Option<BrowserCookie>,
    refused: bool,
}

/// The connected browser session and its file (mode 0600). The file is only touched while the
/// lock is held, so that connecting cannot outlast a sign-out.
pub struct BrowserSession {
    file: PrivateFile,
    state: std::sync::Mutex<Browser>,
}

impl BrowserSession {
    pub fn new(path: PathBuf) -> Self {
        Self {
            file: PrivateFile::new(path),
            state: Default::default(),
        }
    }

    fn state(&self) -> MutexGuard<'_, Browser> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Read the saved session, if there is one. Blocking.
    pub fn load(&self) -> Result<(), Error> {
        let mut state = self.state();
        let saved: Option<BrowserCookie> = self.file.load()?;
        state.cookie = saved.filter(|cookie| cookie.sapisid().is_some());
        state.refused = false;
        Ok(())
    }

    /// Keep `cookie`, unless `signed_in` says that there is no account any more. Blocking.
    pub fn connect(
        &self,
        cookie: BrowserCookie,
        signed_in: impl FnOnce() -> bool,
    ) -> Result<(), Error> {
        let mut state = self.state();
        if !signed_in() {
            return Err(Error::SignedOut);
        }
        self.file.save(&cookie)?;
        state.cookie = Some(cookie);
        state.refused = false;
        Ok(())
    }

    /// Delete the session and its file. Blocking.
    pub fn forget(&self) -> Result<(), Error> {
        let mut state = self.state();
        *state = Browser::default();
        self.file.delete()?;
        Ok(())
    }

    pub fn cookie(&self) -> Option<BrowserCookie> {
        self.state().cookie.clone()
    }

    /// YouTube refused `used`. (Not marked if another one has been connected since.)
    pub fn refused(&self, used: &BrowserCookie) {
        let mut state = self.state();
        if state.cookie.as_ref() == Some(used) {
            state.refused = true;
        }
    }

    pub fn link(&self) -> BrowserLink {
        let state = self.state();
        match &state.cookie {
            None => BrowserLink::Missing,
            Some(_) if state.refused => BrowserLink::Expired,
            Some(cookie) => BrowserLink::Connected {
                source: cookie.source.clone(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::PermissionsExt as _;

    use serde_json::json;

    use super::*;

    #[test]
    fn classifies_token_endpoint_answers() {
        let error = |e: &str| classify(&json!({ "error": e }), 0);
        assert_eq!(error("authorization_pending"), Poll::Pending);
        assert_eq!(error("slow_down"), Poll::SlowDown);
        assert_eq!(error("access_denied"), Poll::Denied);
        assert_eq!(error("expired_token"), Poll::Expired);
        assert_eq!(
            error("invalid_client"),
            Poll::Failed("invalid_client".into())
        );
        assert!(matches!(classify(&json!({}), 0), Poll::Failed(_)));

        let ok = json!({"access_token": "a", "refresh_token": "r", "expires_in": 100});
        let Poll::Token(token) = classify(&ok, 1000) else {
            panic!("no token");
        };
        assert_eq!(token.expires_at, 1100);
        assert_eq!(token.refresh_token, "r");
    }

    #[test]
    fn a_refresh_keeps_the_old_refresh_token() {
        let body = json!({"access_token": "new", "expires_in": 10});
        let token = token_from(&body, Some("keep"), 5).unwrap();
        assert_eq!(
            (token.refresh_token.as_str(), token.expires_at),
            ("keep", 15)
        );
        assert_eq!(token_from(&body, None, 5), None);
    }

    #[tokio::test]
    async fn bearer_needs_a_session_and_uses_a_fresh_token_as_is() {
        let dir = std::env::temp_dir().join(format!("neiro-auth-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = TokenStore::new(dir.join("oauth.json"));
        let session = Session::new(reqwest::Client::new(), store.clone());
        assert!(!session.restore().await.unwrap());
        assert!(matches!(session.bearer().await, Err(Error::SignedOut)));

        store
            .save(&OAuthToken {
                access_token: "fresh".into(),
                refresh_token: "r".into(),
                expires_at: now() + 3600,
                scope: String::new(),
            })
            .unwrap();
        assert!(session.restore().await.unwrap());
        assert!(session.is_signed_in());
        assert_eq!(session.bearer().await.unwrap(), "fresh");
        // Someone else already replaced the stale token: no network needed.
        assert_eq!(session.refresh("older").await.unwrap(), "fresh");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_cookie_header_needs_a_youtube_sign_in() {
        let header = "SID=s; SAPISID=plain; __Secure-3PAPISID=third";
        for text in [
            header.to_owned(),
            format!("  Cookie: {header}\n"),
            format!("Host: music.youtube.com\r\ncookie: {header}\r\nAccept: */*"),
        ] {
            let cookie = BrowserCookie::parse(&text, "").unwrap();
            assert_eq!(cookie.header(), header);
            assert_eq!(cookie.sapisid(), Some("third"));
        }
        let only_plain = BrowserCookie::parse("SAPISID=plain", "Firefox").unwrap();
        assert_eq!(only_plain.sapisid(), Some("plain"));
        for text in [
            "",
            "SID=s; HSID=h",
            "SAPISID=",
            "SAPISID=a\u{7f}",
            "ü: SAPISID=a",
        ] {
            assert_eq!(BrowserCookie::parse(text, ""), None, "{text:?}");
        }
        let debug = format!("{only_plain:?}");
        assert!(!debug.contains("plain"), "{debug}");
    }

    #[test]
    fn the_sapisidhash_signs_time_cookie_and_origin() {
        let cookie = BrowserCookie::parse("__Secure-3PAPISID=abc/DEF", "").unwrap();
        // printf '%s' '1700000000 abc/DEF https://music.youtube.com' | sha1sum
        assert_eq!(
            cookie.authorization(1_700_000_000),
            "SAPISIDHASH 1700000000_e01d02cf367d3d97a8bb84d4164d4f89ec596c0a"
        );
    }

    #[test]
    fn a_browser_session_is_kept_privately_until_forgotten() {
        let dir = crate::storage::test_dir("browser-session");
        let path = dir.join("browser.json");
        let session = BrowserSession::new(path.clone());
        session.load().unwrap();
        assert_eq!(session.link(), BrowserLink::Missing);

        let cookie = BrowserCookie::parse("SAPISID=one", "Brave").unwrap();
        assert!(matches!(
            session.connect(cookie.clone(), || false),
            Err(Error::SignedOut)
        ));
        assert!(!path.exists());
        session.connect(cookie.clone(), || true).unwrap();
        #[cfg(target_os = "linux")]
        {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let again = BrowserSession::new(path.clone());
        again.load().unwrap();
        assert_eq!(again.cookie(), Some(cookie.clone()));
        let connected = BrowserLink::Connected {
            source: "Brave".into(),
        };
        assert_eq!(again.link(), connected);

        // A refusal of an earlier cookie says nothing about this one.
        again.refused(&BrowserCookie::parse("SAPISID=old", "").unwrap());
        assert_eq!(again.link(), connected);
        again.refused(&cookie);
        assert_eq!(again.link(), BrowserLink::Expired);

        again.forget().unwrap();
        assert_eq!(again.link(), BrowserLink::Missing);
        assert!(!path.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
