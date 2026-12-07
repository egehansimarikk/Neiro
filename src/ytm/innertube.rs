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

/// Whether a request carries the account's bearer token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Auth {
    Anonymous,
    Account,
}

pub struct InnerTube {
    http: reqwest::Client,
    session: Arc<Session>,
    locale: Mutex<Locale>,
    /// YouTube's anonymous session id; stream requests are refused without one.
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
            // The response's `visitorData` is stored by `send`.
            self.call(&WEB_REMIX, "visitor_id", Map::new(), Auth::Anonymous)
                .await?;
        }
        Ok(())
    }

    /// Forget the visitor id (YouTube asked us to "sign in to confirm you're not a bot").
    pub fn reset_visitor(&self) {
        self.set_visitor(None);
    }

    fn context(&self, profile: &Profile) -> Value {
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
        if let Some(visitor) = self.visitor() {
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
        body.insert("context".into(), self.context(profile));
        let body = Value::Object(body).to_string();

        let mut token = match auth {
            Auth::Anonymous => None,
            Auth::Account => Some(self.session.bearer().await?),
        };
        let mut result = self
            .send(profile, endpoint, &body, query, token.as_deref())
            .await;
        // The token was revoked or expired early: refresh and try once more.
        if let (Err(Error::Status { status: 401, .. }), Some(stale)) = (&result, &token) {
            token = Some(self.session.refresh(stale).await?);
            result = self
                .send(profile, endpoint, &body, query, token.as_deref())
                .await;
        }
        result
    }

    async fn send(
        &self,
        profile: &Profile,
        endpoint: &str,
        body: &str,
        query: &[(&str, &str)],
        token: Option<&str>,
    ) -> Result<Value, Error> {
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
        if let Some(visitor) = self.visitor() {
            request = request.header("X-Goog-Visitor-Id", visitor);
        }
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await?;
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
        if self.visitor().is_none()
            && let Some(visitor) = str_at(&value, "/responseContext/visitorData")
        {
            self.set_visitor(Some(visitor.to_owned()));
        }
        Ok(value)
    }
}
