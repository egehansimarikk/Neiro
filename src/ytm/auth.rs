//! OAuth 2.0 device flow and the signed-in session (CLAUDE.md, "Authentication").
//!
//! Nothing here logs a token, a code or the client secret.

use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde_json::Value;
use tokio::sync::Mutex;

use super::{Error, clients::oauth, json::str_at};
use crate::storage::{OAuthToken, TokenStore};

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

fn now() -> u64 {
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

#[cfg(test)]
mod tests {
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
}
