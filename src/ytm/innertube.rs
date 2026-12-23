//! The InnerTube transport: request context per client, visitor id, bearer auth, and the
//! browser's cookies for playlist changes.

use std::sync::{
    Arc, Mutex, PoisonError,
    atomic::{AtomicU32, Ordering},
};

use reqwest::{
    StatusCode,
    header::{AUTHORIZATION, COOKIE, HeaderValue},
};
use serde_json::{Map, Value, json};

use super::{
    Error,
    auth::{BrowserCookie, Session, now},
    clients::{Profile, WEB_REMIX},
    json::str_at,
};

/// Shorter cookie values are settings, not secrets, and blanking them would garble a log.
const SECRET_LENGTH: usize = 8;

/// The requests that change the account's playlists: the only ones a browser's cookies are ever
/// sent with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistWrite {
    Create,
    Edit,
}

impl PlaylistWrite {
    fn endpoint(self) -> &'static str {
        match self {
            Self::Create => "playlist/create",
            Self::Edit => "browse/edit_playlist",
        }
    }
}

/// An error answer that is safe to log: without `responseContext` (visitor id, tracking) and with
/// any echo of the request's secrets blanked out.
fn sanitized(mut body: Value, secrets: &[&str]) -> String {
    if let Some(object) = body.as_object_mut() {
        object.remove("responseContext");
    }
    let mut text = body.to_string();
    for secret in secrets.iter().filter(|s| !s.is_empty()) {
        text = text.replace(secret, "[redacted]");
    }
    text
}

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

/// Whom a request is made as. The bearer token is only for the TV clients.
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
    /// Held while asking for one, and how often that has been done: at the start many requests
    /// need it at the same time.
    visitor_turn: tokio::sync::Mutex<()>,
    visitor_asked: AtomicU32,
    /// Asked instead of YouTube.
    #[cfg(test)]
    pub origin: Option<String>,
}

impl InnerTube {
    pub fn new(http: reqwest::Client, session: Arc<Session>, locale: Locale) -> Self {
        Self {
            http,
            session,
            locale: Mutex::new(locale),
            visitor: Mutex::new(None),
            visitor_turn: tokio::sync::Mutex::new(()),
            visitor_asked: AtomicU32::new(0),
            #[cfg(test)]
            origin: None,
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
        if self.visitor().is_some() {
            return Ok(());
        }
        let asked = self.visitor_asked.load(Ordering::Relaxed);
        let _turn = self.visitor_turn.lock().await;
        if self.visitor().is_some() {
            return Ok(());
        }
        // Whoever waited for a failure does not wait for another.
        if self.visitor_asked.load(Ordering::Relaxed) != asked {
            return Err(Error::Parse("no visitor id"));
        }
        let mut body = Map::new();
        body.insert("context".into(), self.context(&WEB_REMIX, None));
        let body = Value::Object(body).to_string();
        // The response's `visitorData` is stored by `send`.
        let result = self
            .send(&WEB_REMIX, "visitor_id", &body, &[], None, None)
            .await;
        self.visitor_asked.fetch_add(1, Ordering::Relaxed);
        result.map(|_| ())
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
        let origin = profile.origin;
        #[cfg(test)]
        let origin = self.origin.as_deref().unwrap_or(origin);
        let url = format!("{origin}/youtubei/v1/{endpoint}");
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
        let request = self.request(profile, endpoint, body, query, token, visitor);
        let (status, value) = exchange(request).await?;
        let value = accepted(status, value)?;
        // Only an anonymous answer's id is adopted, or later requests would carry the account's.
        if token.is_none()
            && self.visitor().is_none()
            && let Some(visitor) = str_at(&value, "/responseContext/visitorData")
        {
            self.set_visitor(Some(visitor.to_owned()));
        }
        Ok(value)
    }

    /// A `WEB_REMIX` request as the web app in a signed-in browser makes it.
    fn browser_request(
        &self,
        write: PlaylistWrite,
        body: &str,
        visitor: Option<&str>,
        cookie: &BrowserCookie,
        authorization: &str,
    ) -> Result<reqwest::RequestBuilder, Error> {
        let sensitive = |text: &str| {
            let mut value = HeaderValue::from_str(text).map_err(|_| Error::BrowserCookie)?;
            value.set_sensitive(true);
            Ok::<_, Error>(value)
        };
        Ok(self
            .request(&WEB_REMIX, write.endpoint(), body, &[], None, visitor)
            .header(COOKIE, sensitive(cookie.header())?)
            .header(AUTHORIZATION, sensitive(authorization)?)
            .header("X-Origin", WEB_REMIX.origin)
            // The first account signed in to that browser.
            .header("X-Goog-AuthUser", "0"))
    }

    /// Change a playlist with a browser's session. `body` is merged with the context.
    pub async fn write_playlist(
        &self,
        write: PlaylistWrite,
        mut body: Map<String, Value>,
        cookie: &BrowserCookie,
    ) -> Result<Value, Error> {
        if let Err(err) = self.ensure_visitor().await {
            tracing::debug!(%err, "no visitor id");
        }
        let visitor = self.visitor();
        body.insert("context".into(), self.context(&WEB_REMIX, visitor.clone()));
        let body = Value::Object(body).to_string();
        let authorization = cookie.authorization(now());
        let request =
            self.browser_request(write, &body, visitor.as_deref(), cookie, &authorization)?;
        let (status, value) = exchange(request).await?;
        // Which field YouTube objects to is only in the details, not in the message.
        if status.is_client_error() {
            let secrets: Vec<&str> = cookie
                .values()
                .filter(|v| v.len() >= SECRET_LENGTH)
                .chain([authorization.as_str()])
                .chain(visitor.as_deref())
                .collect();
            tracing::warn!(
                endpoint = write.endpoint(),
                status = status.as_u16(),
                body = %sanitized(value.clone(), &secrets),
                "playlist change refused"
            );
        }
        accepted(status, value)
    }
}

/// Send a request and read its answer; one that is not JSON is `Null`.
async fn exchange(request: reqwest::RequestBuilder) -> Result<(StatusCode, Value), Error> {
    let response = request.send().await?;
    let status = response.status();
    let bytes = response.bytes().await?;
    Ok((
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    ))
}

fn accepted(status: StatusCode, value: Value) -> Result<Value, Error> {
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
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{storage::TokenStore, ytm::clients::TV_STREAMS};

    fn transport() -> InnerTube {
        let http = reqwest::Client::new();
        let store = TokenStore::new(std::env::temp_dir().join("neiro-no-token"));
        let session = Arc::new(Session::new(http.clone(), store));
        InnerTube::new(http, session, Locale::default())
    }

    #[test]
    fn playlists_are_changed_as_the_web_app_with_the_browsers_session() {
        let it = transport();
        let cookie = BrowserCookie::parse("SID=sid; __Secure-3PAPISID=papisid", "").unwrap();
        for (write, path) in [
            (PlaylistWrite::Create, "/youtubei/v1/playlist/create"),
            (PlaylistWrite::Edit, "/youtubei/v1/browse/edit_playlist"),
        ] {
            let request = it
                .browser_request(write, "{}", Some("visitor"), &cookie, "SAPISIDHASH 1_ab")
                .unwrap()
                .build()
                .unwrap();
            assert_eq!(request.url().host_str(), Some("music.youtube.com"));
            assert_eq!(request.url().path(), path);
            let headers = request.headers();
            assert_eq!(headers["cookie"], cookie.header());
            assert!(headers["cookie"].is_sensitive());
            assert_eq!(headers["authorization"], "SAPISIDHASH 1_ab");
            assert_eq!(headers["origin"], "https://music.youtube.com");
            assert_eq!(headers["x-goog-authuser"], "0");
            assert_eq!(headers["x-youtube-client-name"], "67");
        }
    }

    #[test]
    fn no_other_request_carries_a_cookie() {
        let it = transport();
        for token in [None, Some("token")] {
            let request = it
                .request(&WEB_REMIX, "browse", "{}", &[], token, None)
                .build()
                .unwrap();
            assert!(request.headers().get("cookie").is_none());
            assert!(request.headers().get("x-goog-authuser").is_none());
        }
    }

    #[test]
    fn a_logged_refusal_keeps_the_details_and_no_secrets() {
        let body = json!({
            "error": {
                "message": "Request contains an invalid argument.",
                "details": [{ "field": "title", "echo": "Bearer tok-1 vis-1" }],
            },
            "responseContext": { "visitorData": "another" },
        });
        let logged = sanitized(body, &["tok-1", "vis-1"]);
        assert!(logged.contains("invalid argument") && logged.contains(r#""field":"title""#));
        for secret in ["tok-1", "vis-1", "another"] {
            assert!(!logged.contains(secret), "{logged}");
        }
        assert_eq!(sanitized(Value::Null, &[""]), "null");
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
