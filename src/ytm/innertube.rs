//! The InnerTube transport: request context per client, visitor id, bearer auth.

use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Map, Value, json};

use super::{
    Error,
    auth::Session,
    clients::{Profile, WEB_REMIX},
    json::str_at,
};

/// Interface language and country of the responses.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Locale {
    pub hl: String,
    pub gl: String,
}

impl Default for Locale {
    fn default() -> Self {
        Self {
            hl: "en".into(),
            gl: "US".into(),
        }
    }
}

/// Whom a request is made as. The bearer token is only for the TV clients and, for playlist
/// changes, `ANDROID_MUSIC_EDIT` and `WEB_REMIX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    Anonymous,
    Account,
}

pub struct InnerTube {
    http: reqwest::Client,
    session: Arc<Session>,
    locale: Mutex<Locale>,
    /// YouTube's session id (`visitorData`), obtained anonymously. Stream requests are refused
    /// without one, and so are the account's.
    visitor: Mutex<Option<String>>,
}

impl InnerTube {
    pub fn new(http: reqwest::Client, session: Arc<Session>, locale: Locale) -> Self {
        Self {
            http,
            session,
            locale: Mutex::new(locale),
            visitor: Mutex::new(None),
        }
    }

    pub fn locale(&self) -> Locale {
        self.locale
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn set_locale(&self, locale: Locale) {
        *self.locale.lock().unwrap_or_else(PoisonError::into_inner) = locale;
    }

    fn visitor(&self) -> Option<String> {
        self.visitor
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn set_visitor(&self, visitor: Option<String>) {
        *self.visitor.lock().unwrap_or_else(PoisonError::into_inner) = visitor;
    }

    /// Make sure there is a visitor id, asking for one if needed.
    pub async fn ensure_visitor(&self) -> Result<(), Error> {
        if self.visitor().is_none() {
            let mut body = Map::new();
            body.insert("context".into(), self.context(&WEB_REMIX, None));
            let body = Value::Object(body).to_string();
            // The response's `visitorData` is stored by `send`.
            self.send(&WEB_REMIX, "visitor_id", &body, &[], None, None)
                .await?;
        }
        Ok(())
    }

    /// Forget the visitor id (YouTube asked us to "sign in to confirm you're not a bot").
    pub fn reset_visitor(&self) {
        self.set_visitor(None);
    }

    fn context(&self, profile: &Profile, visitor: Option<String>) -> Value {
        let locale = self
            .locale
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut client = Map::new();
        client.insert("clientName".into(), profile.name.into());
        client.insert("clientVersion".into(), profile.version.into());
        client.insert("userAgent".into(), profile.user_agent.into());
        client.insert("hl".into(), locale.hl.into());
        client.insert("gl".into(), locale.gl.into());
        for (key, value) in profile.fields {
            client.insert((*key).into(), (*value).into());
        }
        if let Some(sdk) = profile.android_sdk {
            client.insert("androidSdkVersion".into(), sdk.into());
        }
        if let Some(visitor) = visitor {
            client.insert("visitorData".into(), visitor.into());
        }
        json!({ "client": client })
    }

    /// POST `youtubei/v1/<endpoint>` as `profile`. `body` is merged with the context.
    pub async fn call(
        &self,
        profile: &Profile,
        endpoint: &str,
        body: Map<String, Value>,
        auth: Auth,
    ) -> Result<Value, Error> {
        self.call_with_query(profile, endpoint, body, &[], auth)
            .await
    }

    pub async fn call_with_query(
        &self,
        profile: &Profile,
        endpoint: &str,
        mut body: Map<String, Value>,
        query: &[(&str, &str)],
        auth: Auth,
    ) -> Result<Value, Error> {
        // The account's requests carry a visitor id too: without one the TV client's stream
        // requests are refused. Failing to get one is no reason not to try.
        if auth == Auth::Account
            && let Err(err) = self.ensure_visitor().await
        {
            tracing::debug!(%err, "no visitor id");
        }
        let visitor = self.visitor();
        body.insert("context".into(), self.context(profile, visitor.clone()));
        let body = Value::Object(body).to_string();
        let visitor = visitor.as_deref();

        let mut token = match auth {
            Auth::Anonymous => None,
            Auth::Account => Some(self.session.bearer().await?),
        };
        let mut result = self
            .send(profile, endpoint, &body, query, token.as_deref(), visitor)
            .await;
        // The token was revoked or expired early: refresh and try once more.
        if let (Err(Error::Status { status: 401, .. }), Some(stale)) = (&result, &token) {
            token = Some(self.session.refresh(stale).await?);
            result = self
                .send(profile, endpoint, &body, query, token.as_deref(), visitor)
                .await;
        }
        result
    }

    fn request(
        &self,
        profile: &Profile,
        endpoint: &str,
        body: &str,
        query: &[(&str, &str)],
        token: Option<&str>,
        visitor: Option<&str>,
    ) -> reqwest::RequestBuilder {
        let url = format!("{}/youtubei/v1/{endpoint}", profile.origin);
        let mut request = self
            .http
            .post(url)
            .query(&[("prettyPrint", "false")])
            .query(query)
            .header("Content-Type", "application/json")
            .header("User-Agent", profile.user_agent)
            .header("Origin", profile.origin)
            .header("X-YouTube-Client-Name", profile.id.to_string())
            .header("X-YouTube-Client-Version", profile.version)
            .body(body.to_owned());
        if let Some(visitor) = visitor {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        request
    }

    async fn send(
        &self,
        profile: &Profile,
        endpoint: &str,
        body: &str,
        query: &[(&str, &str)],
        token: Option<&str>,
        visitor: Option<&str>,
    ) -> Result<Value, Error> {
        let response = self
            .request(profile, endpoint, body, query, token, visitor)
            .send()
            .await?;
        let status = response.status();
        let bytes = response.bytes().await?;
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(Error::Status {
                status: status.as_u16(),
                message: str_at(&value, "/error/message")
                    .unwrap_or("no details")
                    .to_owned(),
            });
        }
        if value.is_null() {
            return Err(Error::Parse("the response is not JSON"));
        }
        // Only an anonymous answer's id is adopted, or later requests would carry the account's.
        if token.is_none()
            && self.visitor().is_none()
            && let Some(visitor) = str_at(&value, "/responseContext/visitorData")
        {
            self.set_visitor(Some(visitor.to_owned()));
        }
        Ok(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        storage::TokenStore,
        ytm::clients::{ANDROID_MUSIC_EDIT, TV_STREAMS},
    };

    fn transport() -> InnerTube {
        let http = reqwest::Client::new();
        let store = TokenStore::new(std::env::temp_dir().join("neiro-no-token"));
        let session = Arc::new(Session::new(http.clone(), store));
        InnerTube::new(http, session, Locale::default())
    }

    #[test]
    fn playlists_are_changed_as_the_music_app_with_the_account() {
        let it = transport();
        let context = it.context(&ANDROID_MUSIC_EDIT, Some("visitor".into()));
        let client = &context["client"];
        assert_eq!(client["clientName"], "ANDROID_MUSIC");
        assert_eq!(client["clientVersion"], "7.29.52");
        assert_eq!(client["androidSdkVersion"], 34);
        let request = it
            .request(
                &ANDROID_MUSIC_EDIT,
                "playlist/create",
                "{}",
                &[],
                Some("token"),
                Some("visitor"),
            )
            .build()
            .unwrap();
        assert_eq!(request.headers()["x-goog-visitor-id"], "visitor");
        assert_eq!(request.headers()["authorization"], "Bearer token");
        assert_eq!(request.url().host_str(), Some("music.youtube.com"));
    }

    #[test]
    fn the_accounts_player_request_carries_the_token_and_the_visitor_id() {
        let it = transport();
        let context = it.context(&TV_STREAMS, Some("visitor".into()));
        assert_eq!(context["client"]["visitorData"], "visitor");
        let request = it
            .request(
                &TV_STREAMS,
                "player",
                "{}",
                &[],
                Some("token"),
                Some("visitor"),
            )
            .build()
            .unwrap();
        assert_eq!(request.headers()["x-goog-visitor-id"], "visitor");
        assert_eq!(request.headers()["authorization"], "Bearer token");
        assert_eq!(request.url().host_str(), Some("www.youtube.com"));
    }
}
