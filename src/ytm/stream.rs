//! Video id → a playable audio URL.
//!
//! 1. `VISIONOS`, anonymous: direct URLs, no PO token, no player script.
//! 2. Signed in, when that fails (e.g. "made for kids"): `TVHTML5` with the account, whose
//!    URLs are ciphered and go through the [`solver`](super::solver).

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::{SystemTime, UNIX_EPOCH},
};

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

#[derive(Default)]
pub struct Cache(Mutex<HashMap<String, (String, u64)>>);

impl Cache {
    fn get(&self, video_id: &str, now: u64) -> Option<String> {
        let map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.get(video_id)
            .filter(|(_, expires)| *expires > now + EXPIRY_MARGIN_SECS)
            .map(|(url, _)| url.clone())
    }

    fn put(&self, video_id: &str, url: &str, now: u64) {
        let expires = Url::parse(url)
            .ok()
            .and_then(|u| {
                u.query_pairs()
                    .find(|(k, _)| k == "expire")
                    .and_then(|(_, v)| v.parse().ok())
            })
            .unwrap_or(now + DEFAULT_LIFETIME_SECS);
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.insert(video_id.to_owned(), (url.to_owned(), expires));
    }

    pub fn forget(&self, video_id: &str) {
        let mut map = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        map.remove(video_id);
    }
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
            // Skip loudness-compressed variants and dubbed languages.
            let drc = f.get("isDrc").and_then(Value::as_bool) == Some(true);
            let dubbed = f
                .pointer("/audioTrack/audioIsDefault")
                .and_then(Value::as_bool)
                == Some(false);
            let usable = f.get("url").is_some() || f.get("signatureCipher").is_some();
            !drc && !dubbed && usable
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

pub struct Streams<'a> {
    pub innertube: &'a InnerTube,
    pub solver: &'a Solver,
    pub cache: &'a Cache,
    pub signed_in: bool,
}

impl Streams<'_> {
    pub async fn resolve(&self, video_id: &str) -> Result<String, Error> {
        if let Some(url) = self.cache.get(video_id, now()) {
            return Ok(url);
        }
        let url = match self.anonymous(video_id).await {
            Ok(url) => url,
            Err(err @ Error::Unplayable(_)) if self.signed_in => {
                tracing::debug!(%err, video_id, "trying the signed-in TV client");
                self.account(video_id).await.map_err(|fallback| {
                    tracing::warn!(%fallback, video_id, "TV fallback failed");
                    err
                })?
            }
            Err(err) => return Err(err),
        };
        self.cache.put(video_id, &url, now());
        Ok(url)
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
        decipher(self.solver, format).await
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
        cache.put("a", "https://x.example/v?expire=10000", 0);
        assert!(cache.get("a", 9000).is_some());
        assert!(cache.get("a", 9500).is_none());
        cache.put("b", "https://x.example/v", 0);
        assert!(cache.get("b", 0).is_some());
        cache.forget("b");
        assert!(cache.get("b", 0).is_none());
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
