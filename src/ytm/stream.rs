//! Video id → a playable audio URL.
//!
//! 1. Signed in: `TVHTML5` with the account, which is how Premium accounts get itag 141. Its
//!    URLs are ciphered and go through the [`solver`](super::solver).
//! 2. Signed out, or when that fails: `VISIONOS`, anonymous: direct URLs, no PO token, no player
//!    script, at most itag 140. It is also asked alongside an account lookup that is slow, so
//!    that a failing one does not cost both waits.
//!
//! URLs are kept in memory until shortly before they expire.

use std::{
    collections::{HashMap, HashSet},
    pin::pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::future::{Either, select};
use reqwest::Url;
use serde_json::{Map, Value, json};

use super::{
    Error,
    clients::{TV_STREAMS, VISIONOS},
    innertube::{Auth, InnerTube},
    json::str_at,
    solver::Solver,
};

/// The only itags played, best first: AAC 256k, AAC 128k, and HE-AAC as a last resort (symphonia
/// decodes it without its high band). All are M4A. The WebM/Opus streams are never picked: there is
/// no Opus decoder (see "Decisions on record" in CLAUDE.md).
const ITAGS: [u64; 3] = [141, 140, 139];
/// Stop using a cached URL this long before it expires.
const EXPIRY_MARGIN_SECS: u64 = 600;
/// Assumed lifetime when a URL does not say.
const DEFAULT_LIFETIME_SECS: u64 = 3600;
/// How long the account's lookup runs alone before the anonymous one is started too.
const ACCOUNT_HEAD_START: Duration = Duration::from_secs(1);

struct Resolved {
    url: String,
    expires: u64,
    /// Fetched with the account.
    account: bool,
}

#[derive(Default)]
struct Urls {
    resolved: HashMap<String, Resolved>,
    /// Videos whose account stream failed while playing.
    anonymous_only: HashSet<String>,
    /// One lookup per video at a time (see [`Cache::get_or_look_up`]).
    turns: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
}

#[derive(Default)]
pub struct Cache(Mutex<Urls>);

impl Cache {
    fn urls(&self) -> MutexGuard<'_, Urls> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, video_id: &str, now: u64) -> Option<String> {
        self.urls()
            .resolved
            .get(video_id)
            .filter(|r| r.expires > now + EXPIRY_MARGIN_SECS)
            .map(|r| r.url.clone())
    }

    fn put(&self, video_id: &str, url: &str, account: bool, now: u64) {
        let expires = query(url, "expire")
            .and_then(|v| v.parse().ok())
            .unwrap_or(now + DEFAULT_LIFETIME_SECS);
        let resolved = Resolved {
            url: url.to_owned(),
            expires,
            account,
        };
        self.urls().resolved.insert(video_id.to_owned(), resolved);
    }

    fn turn(&self, video_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut urls = self.urls();
        urls.turns.retain(|_, turn| Arc::strong_count(turn) > 1);
        Arc::clone(urls.turns.entry(video_id.to_owned()).or_default())
    }

    /// The cached URL, or what `look_up` finds (with whether the account was used). A second
    /// caller for the same video waits for the first one's answer, so that playing a song whose
    /// URL is still being fetched ahead does not ask YouTube twice.
    async fn get_or_look_up(
        &self,
        video_id: &str,
        look_up: impl Future<Output = Result<(String, bool), Error>>,
    ) -> Result<String, Error> {
        if let Some(url) = self.get(video_id, now()) {
            return Ok(url);
        }
        let turn = self.turn(video_id);
        let _turn = turn.lock().await;
        if let Some(url) = self.get(video_id, now()) {
            return Ok(url);
        }
        let started = Instant::now();
        let (url, with_account) = look_up.await?;
        tracing::info!(
            video_id,
            with_account,
            itag = query(&url, "itag").as_deref().unwrap_or("?"),
            ms = started.elapsed().as_millis() as u64,
            "stream resolved"
        );
        self.put(video_id, &url, with_account, now());
        Ok(url)
    }

    /// Whether the URL handed out for this video was the account's.
    pub fn is_account(&self, video_id: &str) -> bool {
        self.urls()
            .resolved
            .get(video_id)
            .is_some_and(|r| r.account)
    }

    /// The URL did not play. An account's one is not tried again for this video.
    pub fn forget(&self, video_id: &str) {
        let mut urls = self.urls();
        if urls.resolved.remove(video_id).is_some_and(|r| r.account) {
            urls.anonymous_only.insert(video_id.to_owned());
        }
    }

    /// Signing in or out changes what every video resolves to.
    pub fn clear(&self) {
        *self.urls() = Urls::default();
    }

    fn account_allowed(&self, video_id: &str) -> bool {
        !self.urls().anonymous_only.contains(video_id)
    }
}

/// A query parameter of `url`.
fn query(url: &str, name: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    url.query_pairs()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.into_owned())
}

/// Whether a stream URL is the 256 kbps AAC that only Premium accounts get.
pub fn is_premium(url: &str) -> bool {
    query(url, "itag").as_deref() == Some("141")
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The best playable audio-only format of a `/player` response.
fn pick(response: &Value) -> Option<&Value> {
    let formats = response
        .pointer("/streamingData/adaptiveFormats")?
        .as_array()?;
    let rank = |f: &Value| {
        let itag = f.get("itag").and_then(Value::as_u64)?;
        ITAGS.iter().position(|&i| i == itag)
    };
    formats
        .iter()
        .filter(|f| {
            // Skip loudness-compressed variants, dubbed languages and protected copies.
            let drc = f.get("isDrc").and_then(Value::as_bool) == Some(true);
            let dubbed = f
                .pointer("/audioTrack/audioIsDefault")
                .and_then(Value::as_bool)
                == Some(false);
            let usable = f.get("url").is_some() || f.get("signatureCipher").is_some();
            let protected = f.get("drmFamilies").is_some();
            !drc && !dubbed && !protected && usable
        })
        .filter_map(|f| Some((rank(f)?, f)))
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, f)| f)
}

/// `playabilityStatus` as an error, unless it is `OK`.
fn playable(response: &Value) -> Result<(), Error> {
    match str_at(response, "/playabilityStatus/status") {
        Some("OK") => Ok(()),
        status => Err(Error::Unplayable(
            str_at(response, "/playabilityStatus/reason")
                .or(status)
                .unwrap_or("no playability status")
                .to_owned(),
        )),
    }
}

fn player_body(video_id: &str) -> Map<String, Value> {
    let mut body = Map::new();
    body.insert("videoId".into(), video_id.into());
    body.insert("contentCheckOk".into(), true.into());
    body.insert("racyCheckOk".into(), true.into());
    body
}

/// Build the URL of a ciphered format, solving its challenges.
async fn decipher(solver: &Solver, format: &Value) -> Result<String, Error> {
    // `signatureCipher` is itself a query string: s=<scrambled>&sp=<param>&url=<base>.
    let mut scrambled = None;
    let mut param = "signature".to_owned();
    let base = match str_at(format, "/signatureCipher") {
        Some(cipher) => {
            let parsed = Url::parse(&format!("http://cipher.invalid/?{cipher}"))
                .map_err(|_| Error::Parse("bad signatureCipher"))?;
            let mut url = None;
            for (key, value) in parsed.query_pairs() {
                match key.as_ref() {
                    "s" => scrambled = Some(value.into_owned()),
                    "sp" => param = value.into_owned(),
                    "url" => url = Some(value.into_owned()),
                    _ => {}
                }
            }
            url.ok_or(Error::Parse("signatureCipher without url"))?
        }
        None => str_at(format, "/url")
            .ok_or(Error::Parse("format without url"))?
            .to_owned(),
    };
    let mut url = Url::parse(&base).map_err(|_| Error::Parse("bad stream url"))?;
    let n = url
        .query_pairs()
        .find(|(k, _)| k == "n")
        .map(|(_, v)| v.into_owned());
    if scrambled.is_none() && n.is_none() {
        return Ok(base);
    }

    let player = solver.player().await?;
    let (sigs, ns) = solver
        .solve(
            &player,
            scrambled.iter().cloned().collect(),
            n.iter().cloned().collect(),
        )
        .await?;
    let missing = || Error::Solver("a challenge was not answered".into());
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    if let Some(n) = &n {
        let answer = ns.get(n).ok_or_else(missing)?;
        for pair in pairs.iter_mut().filter(|(k, _)| k == "n") {
            pair.1.clone_from(answer);
        }
    }
    if let Some(s) = &scrambled {
        pairs.push((param, sigs.get(s).ok_or_else(missing)?.clone()));
    }
    url.query_pairs_mut().clear().extend_pairs(pairs);
    Ok(url.into())
}

/// The account's stream if there is one to ask for and it works, else the anonymous one. The
/// flag says which it is. The anonymous one is only asked for once the account's has failed or
/// taken `head_start`, and is only used if the account's fails.
async fn prefer(
    account: Option<impl Future<Output = Result<String, Error>>>,
    anonymous: impl Future<Output = Result<String, Error>>,
    head_start: Duration,
) -> Result<(String, bool), Error> {
    let refused = |err: Error| {
        tracing::warn!(%err, "no stream with the account; using the anonymous one");
    };
    let Some(account) = account else {
        return Ok((anonymous.await?, false));
    };
    let mut account = pin!(account);
    let anonymous = pin!(anonymous);
    match tokio::time::timeout(head_start, &mut account).await {
        Ok(Ok(url)) => return Ok((url, true)),
        Ok(Err(err)) => refused(err),
        Err(_slow) => {
            return match select(account, anonymous).await {
                Either::Left((Ok(url), _)) => Ok((url, true)),
                Either::Left((Err(err), anonymous)) => {
                    refused(err);
                    Ok((anonymous.await?, false))
                }
                Either::Right((spare, account)) => match account.await {
                    Ok(url) => Ok((url, true)),
                    Err(err) => {
                        refused(err);
                        Ok((spare?, false))
                    }
                },
            };
        }
    }
    Ok((anonymous.await?, false))
}

pub struct Streams<'a> {
    pub http: &'a reqwest::Client,
    pub innertube: &'a InnerTube,
    pub solver: &'a Solver,
    pub cache: &'a Cache,
    pub signed_in: bool,
}

impl Streams<'_> {
    pub async fn resolve(&self, video_id: &str) -> Result<String, Error> {
        let look_up = async {
            let account = (self.signed_in && self.cache.account_allowed(video_id))
                .then(|| self.account(video_id));
            prefer(account, self.anonymous(video_id), ACCOUNT_HEAD_START).await
        };
        self.cache.get_or_look_up(video_id, look_up).await
    }

    async fn anonymous(&self, video_id: &str) -> Result<String, Error> {
        let mut retried = false;
        loop {
            self.innertube.ensure_visitor().await?;
            let response = self
                .innertube
                .call(&VISIONOS, "player", player_body(video_id), Auth::Anonymous)
                .await?;
            // A stale visitor id gets "Sign in to confirm you're not a bot": renew it once.
            if str_at(&response, "/playabilityStatus/status") == Some("LOGIN_REQUIRED") && !retried
            {
                retried = true;
                self.innertube.reset_visitor();
                continue;
            }
            playable(&response)?;
            let format = pick(&response)
                .ok_or_else(|| Error::Unplayable("no audio stream offered".into()))?;
            return decipher(self.solver, format).await;
        }
    }

    async fn account(&self, video_id: &str) -> Result<String, Error> {
        let player = self.solver.player().await?;
        let mut body = player_body(video_id);
        body.insert(
            "playbackContext".into(),
            json!({"contentPlaybackContext": {
                "signatureTimestamp": player.sts,
                "html5Preference": "HTML5_PREF_WANTS",
            }}),
        );
        let response = self
            .innertube
            .call(&TV_STREAMS, "player", body, Auth::Account)
            .await?;
        playable(&response)?;
        let format =
            pick(&response).ok_or_else(|| Error::Unplayable("no audio stream offered".into()))?;
        let url = decipher(self.solver, format).await?;
        self.check(&url).await?;
        Ok(url)
    }

    /// A wrongly solved or gated URL answers 403: find out now, while there is still a fallback.
    /// The middle byte, because some gated URLs serve the start and nothing else.
    async fn check(&self, url: &str) -> Result<(), Error> {
        let middle = query(url, "clen")
            .and_then(|v| v.parse::<u64>().ok())
            .map_or(0, |length| length / 2);
        let status = self
            .http
            .get(url)
            .header("Range", format!("bytes={middle}-{middle}"))
            .send()
            .await?
            .status();
        if status.is_success() {
            Ok(())
        } else {
            Err(Error::Status {
                status: status.as_u16(),
                message: "the stream URL was refused".into(),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn format(itag: u64, mime: &str) -> Value {
        json!({"itag": itag, "mimeType": mime, "bitrate": itag * 10, "url": "https://x.example/"})
    }

    #[test]
    fn prefers_the_best_aac_and_skips_unusable_formats() {
        let mut drc = format(141, "audio/mp4");
        drc["isDrc"] = true.into();
        let mut dubbed = format(141, "audio/mp4");
        dubbed["audioTrack"] = json!({"audioIsDefault": false});
        let response = json!({"streamingData": {"adaptiveFormats": [
            drc, dubbed,
            format(137, "video/mp4"),
            format(251, "audio/webm"),
            format(139, "audio/mp4"),
            format(140, "audio/mp4"),
            {"itag": 141, "mimeType": "audio/mp4"},
        ]}});
        assert_eq!(pick(&response).unwrap()["itag"], 140);
        assert!(pick(&json!({})).is_none());

        let premium = json!({"streamingData": {"adaptiveFormats": [
            format(140, "audio/mp4"),
            format(141, "audio/mp4"),
        ]}});
        assert_eq!(pick(&premium).unwrap()["itag"], 141);
    }

    #[test]
    fn never_picks_opus() {
        let response = json!({"streamingData": {"adaptiveFormats": [
            format(249, "audio/webm"),
            format(250, "audio/webm"),
            format(251, "audio/webm"),
        ]}});
        assert!(pick(&response).is_none());
    }

    #[test]
    fn reports_why_a_video_is_unplayable() {
        let ok = json!({"playabilityStatus": {"status": "OK"}});
        assert!(playable(&ok).is_ok());
        let blocked = json!({"playabilityStatus": {"status": "UNPLAYABLE", "reason": "Nope"}});
        assert_eq!(playable(&blocked).unwrap_err().to_string(), "Nope");
    }

    #[test]
    fn caches_until_shortly_before_expiry() {
        let cache = Cache::default();
        cache.put("a", "https://x.example/v?expire=10000", false, 0);
        assert!(cache.get("a", 9000).is_some());
        assert!(cache.get("a", 9500).is_none());
        cache.put("b", "https://x.example/v", false, 0);
        assert!(cache.get("b", 0).is_some());
        cache.forget("b");
        assert!(cache.get("b", 0).is_none());
        assert!(cache.account_allowed("b"));
    }

    #[test]
    fn an_account_stream_that_failed_is_not_tried_again() {
        let cache = Cache::default();
        cache.put("a", "https://x.example/v?itag=141", true, 0);
        assert!(cache.is_account("a"));
        cache.forget("a");
        assert!(!cache.account_allowed("a"));
        assert!(cache.account_allowed("b"));
        cache.clear();
        assert!(cache.account_allowed("a"));
        assert!(is_premium("https://x.example/v?itag=141&x=1"));
        assert!(!is_premium("https://x.example/v?itag=140"));
    }

    #[tokio::test]
    async fn the_account_is_asked_first_and_the_anonymous_stream_is_the_fallback() {
        const LONG: Duration = Duration::from_secs(60);
        let url = |u: &'static str| async move { Ok(u.to_owned()) };
        let unused = async { panic!("must not be asked") };
        assert_eq!(
            prefer(Some(url("account")), unused, LONG).await.unwrap(),
            ("account".into(), true)
        );
        let broken = async { Err(Error::Unplayable("no".into())) };
        assert_eq!(
            prefer(Some(broken), url("anonymous"), LONG).await.unwrap(),
            ("anonymous".into(), false)
        );
        let signed_out = None::<std::future::Ready<Result<String, Error>>>;
        assert_eq!(
            prefer(signed_out, url("anonymous"), LONG).await.unwrap(),
            ("anonymous".into(), false)
        );
    }

    #[tokio::test]
    async fn a_slow_account_lookup_runs_beside_the_anonymous_one() {
        let slow = |result: Result<&'static str, ()>| async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            result
                .map(str::to_owned)
                .map_err(|()| Error::Unplayable("no".into()))
        };
        let anonymous = || async { Ok("anonymous".to_owned()) };
        // The account's answer still wins, though the other one was there first.
        assert_eq!(
            prefer(Some(slow(Ok("account"))), anonymous(), Duration::ZERO)
                .await
                .unwrap(),
            ("account".into(), true)
        );
        assert_eq!(
            prefer(Some(slow(Err(()))), anonymous(), Duration::ZERO)
                .await
                .unwrap(),
            ("anonymous".into(), false)
        );
    }

    #[tokio::test]
    async fn one_video_is_looked_up_once_however_many_ask() {
        let cache = Cache::default();
        let first = async {
            tokio::task::yield_now().await;
            Ok(("https://x.example/v?itag=140".to_owned(), false))
        };
        let second = async { panic!("the first lookup's answer is used") };
        let (a, b) = futures_util::future::join(
            cache.get_or_look_up("a", first),
            cache.get_or_look_up("a", second),
        )
        .await;
        assert_eq!(a.unwrap(), b.unwrap());

        // A failed lookup is not remembered.
        let failed = async { Err(Error::Unplayable("no".into())) };
        assert!(cache.get_or_look_up("b", failed).await.is_err());
        let again = async { Ok(("https://x.example/b".to_owned(), false)) };
        assert!(cache.get_or_look_up("b", again).await.is_ok());
    }

    #[tokio::test]
    async fn both_challenges_of_a_ciphered_url_are_solved() {
        let dir = std::env::temp_dir().join(format!("neiro-decipher-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Invented transforms, in the form of a prepared player.
        std::fs::write(
            dir.join("solver.js"),
            "_result.sig = (s) => s.slice(1); _result.n = (n) => n + '-solved';",
        )
        .unwrap();
        let solver = Solver::new(reqwest::Client::new(), std::env::temp_dir());
        solver.pin_player(dir.clone()).await;

        let ciphered = json!({
            "signatureCipher": "s=xabc&sp=sig&url=https%3A%2F%2Fx.example%2Fv%3Fn%3Dslow"
        });
        let url = decipher(&solver, &ciphered).await.unwrap();
        assert_eq!(query(&url, "n").as_deref(), Some("slow-solved"));
        assert_eq!(query(&url, "sig").as_deref(), Some("abc"));
        // A direct URL's throttling parameter too, by the player already loaded.
        let direct = json!({"url": "https://x.example/v?n=other"});
        let url = decipher(&solver, &direct).await.unwrap();
        assert_eq!(query(&url, "n").as_deref(), Some("other-solved"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn skips_protected_formats() {
        let mut protected = format(141, "audio/mp4");
        protected["drmFamilies"] = json!(["WIDEVINE"]);
        let response =
            json!({"streamingData": {"adaptiveFormats": [protected, format(140, "audio/mp4")]}});
        assert_eq!(pick(&response).unwrap()["itag"], 140);
    }

    #[tokio::test]
    async fn urls_without_challenges_pass_through() {
        let solver = Solver::new(reqwest::Client::new(), std::env::temp_dir());
        let plain = json!({"url": "https://x.example/v?expire=1&id=a%2Cb"});
        assert_eq!(
            decipher(&solver, &plain).await.unwrap(),
            "https://x.example/v?expire=1&id=a%2Cb"
        );
    }
}
