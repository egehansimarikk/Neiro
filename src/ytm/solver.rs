//! Signature and `n` challenges of ciphered stream URLs (TV fallback only).
//!
//! YouTube's player script scrambles these. Instead of extracting single functions with
//! regular expressions, the whole script is run: yt-dlp's `ejs` solver (vendored in
//! `solver_js/`) parses it, keeps its definitions and exposes the two transforms. It runs in
//! an embedded QuickJS with no host functions, so the script cannot reach files or network.
//!
//! The prepared script is cached per player version under `~/.cache/neiro/player/<id>/<variant>/`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use rquickjs::{CatchResultExt as _, Context, Runtime};
use serde_json::{Value, json};
use tokio::sync::Mutex;

use super::{
    Error,
    clients::{TV_PLAYER_PATH, TV_PLAYER_VARIANT},
    json::str_at,
};

const LIB_JS: &str = include_str!("solver_js/lib.min.js");
const CORE_JS: &str = include_str!("solver_js/core.js");
/// What the vendored scripts expect from their host: `require` for the two bundled libraries
/// and `structuredClone` (the parser copies small syntax-tree nodes with it).
const SHIM_JS: &str = "
var require = (name) => lib.lib[name];
var structuredClone = function clone(v) {
  if (v === null || typeof v !== 'object') return v;
  const out = Array.isArray(v) ? [] : {};
  for (const key of Object.keys(v)) out[key] = clone(v[key]);
  return out;
};
";

/// Ask which player version is current at most this often.
const VERSION_TTL: Duration = Duration::from_secs(6 * 3600);
/// Limits for the script engine. Parsing a 3 MB player needs a few hundred MiB and some time.
const MEMORY_LIMIT: usize = 1024 * 1024 * 1024;
const STACK_LIMIT: usize = 32 * 1024 * 1024;
const TIME_LIMIT: Duration = Duration::from_secs(60);

/// Challenge → solution.
pub type Answers = HashMap<String, String>;

/// A player version and what is needed to solve its challenges.
#[derive(Debug, Clone)]
pub struct Player {
    /// `signatureTimestamp` to send with `/player` requests.
    pub sts: u32,
    dir: PathBuf,
}

pub struct Solver {
    http: reqwest::Client,
    cache_dir: PathBuf,
    current: Mutex<Option<(Instant, Player)>>,
    /// One solve at a time, so a script is only prepared once.
    solving: Mutex<()>,
}

/// The first 8-hex-digit id after `player/` (`iframe_api` escapes the slashes).
fn player_id(iframe_api: &str) -> Option<String> {
    iframe_api.split("player").skip(1).find_map(|rest| {
        let id: String = rest
            .trim_start_matches(['\\', '/'])
            .chars()
            .take_while(char::is_ascii_hexdigit)
            .collect();
        (id.len() == 8).then_some(id)
    })
}

/// `signatureTimestamp:20000` (or `sts:20000`) in the player script.
fn signature_timestamp(script: &str) -> Option<u32> {
    ["signatureTimestamp:", "sts:"].iter().find_map(|key| {
        script.split(key).skip(1).find_map(|rest| {
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            (5..=8)
                .contains(&digits.len())
                .then(|| digits.parse().ok())
                .flatten()
        })
    })
}

fn io_error(what: &str, err: std::io::Error) -> Error {
    Error::Solver(format!("{what}: {err}"))
}

impl Solver {
    pub fn new(http: reqwest::Client, cache_dir: PathBuf) -> Self {
        Self {
            http,
            cache_dir,
            current: Mutex::new(None),
            solving: Mutex::new(()),
        }
    }

    async fn download(&self, url: &str) -> Result<String, Error> {
        let response = self.http.get(url).send().await?.error_for_status()?;
        Ok(response.text().await?)
    }

    /// The current player version, downloading its script if it is not cached.
    pub async fn player(&self) -> Result<Player, Error> {
        let mut current = self.current.lock().await;
        if let Some((checked, player)) = &*current
            && checked.elapsed() < VERSION_TTL
        {
            return Ok(player.clone());
        }
        let api = self.download("https://www.youtube.com/iframe_api").await?;
        let id = player_id(&api).ok_or_else(|| Error::Solver("no player id".into()))?;
        let dir = self.cache_dir.join(&id).join(TV_PLAYER_VARIANT);

        let sts_file = dir.join("sts");
        let cached_sts = blocking(move || Ok(std::fs::read_to_string(sts_file).ok()))
            .await?
            .and_then(|s| s.trim().parse().ok());
        let sts = match cached_sts {
            Some(sts) => sts,
            None => {
                let url = format!("https://www.youtube.com/s/player/{id}/{TV_PLAYER_PATH}");
                let script = self.download(&url).await?;
                let sts = signature_timestamp(&script)
                    .ok_or_else(|| Error::Solver("no signature timestamp".into()))?;
                let target = dir.clone();
                blocking(move || {
                    std::fs::create_dir_all(&target).map_err(|e| io_error("cache", e))?;
                    std::fs::write(target.join("player.js"), script)
                        .map_err(|e| io_error("cache", e))?;
                    std::fs::write(target.join("sts"), sts.to_string())
                        .map_err(|e| io_error("cache", e))
                })
                .await?;
                sts
            }
        };
        tracing::debug!(%id, sts, "current player version");
        let player = Player { sts, dir };
        *current = Some((Instant::now(), player.clone()));
        Ok(player)
    }

    /// Solve any number of `sig` and `n` challenges: `challenge → answer` per kind.
    pub async fn solve(
        &self,
        player: &Player,
        sig: Vec<String>,
        n: Vec<String>,
    ) -> Result<(Answers, Answers), Error> {
        let dir = player.dir.clone();
        let _one = self.solving.lock().await;
        blocking(move || solve_in(&dir, &sig, &n)).await
    }

    /// Download and prepare the current player ahead of the first stream, which would otherwise
    /// wait several seconds for it.
    pub async fn prepare(&self) -> Result<(), Error> {
        let player = self.player().await?;
        let prepared = player.dir.join("solver.js");
        if blocking(move || Ok(prepared.exists())).await? {
            return Ok(());
        }
        self.solve(&player, Vec::new(), Vec::new()).await?;
        Ok(())
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::Solver(e.to_string()))?
}

/// Solve with the script cached in `dir`, preparing it first if needed. Blocking.
fn solve_in(dir: &Path, sig: &[String], n: &[String]) -> Result<(Answers, Answers), Error> {
    let prepared_path = dir.join("solver.js");
    let prepared = std::fs::read_to_string(&prepared_path).ok();
    let requests = json!([
        {"type": "sig", "challenges": sig},
        {"type": "n", "challenges": n},
    ]);
    let input = match &prepared {
        Some(code) => json!({
            "type": "preprocessed", "preprocessed_player": code, "requests": requests
        }),
        None => {
            let script = std::fs::read_to_string(dir.join("player.js"))
                .map_err(|e| io_error("player script", e))?;
            json!({
                "type": "player", "player": script, "requests": requests,
                "output_preprocessed": true
            })
        }
    };

    let output = run_solver(input.to_string())?;
    if let Some(code) = str_at(&output, "/preprocessed_player") {
        // A failed write only costs time on the next run.
        if let Err(err) = std::fs::write(&prepared_path, code) {
            tracing::warn!(%err, "could not cache the prepared solver");
        }
    }
    Ok((answers(&output, 0)?, answers(&output, 1)?))
}

fn answers(output: &Value, index: usize) -> Result<HashMap<String, String>, Error> {
    let response = output
        .pointer(&format!("/responses/{index}"))
        .ok_or_else(|| Error::Solver("missing answer".into()))?;
    let Some(data) = response.get("data").and_then(Value::as_object) else {
        // A kind with no challenges may fail to resolve; that does not matter.
        let reason = str_at(response, "/error").unwrap_or("no answer");
        let first = reason.lines().next().unwrap_or(reason);
        return Err(Error::Solver(first.chars().take(200).collect()));
    };
    Ok(data
        .iter()
        .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
        .collect())
}

fn run_solver(input: String) -> Result<Value, Error> {
    // The parser recurses deeply: run on a thread with a large stack.
    let thread = std::thread::Builder::new()
        .name("neiro-solver".into())
        .stack_size(STACK_LIMIT * 2)
        .spawn(move || evaluate(input))
        .map_err(|e| io_error("thread", e))?;
    let output = thread
        .join()
        .map_err(|_| Error::Solver("the solver thread crashed".into()))??;
    serde_json::from_str(&output).map_err(|e| Error::Solver(e.to_string()))
}

fn evaluate(input: String) -> Result<String, Error> {
    let fail = |e: rquickjs::Error| Error::Solver(e.to_string());
    let runtime = Runtime::new().map_err(fail)?;
    runtime.set_memory_limit(MEMORY_LIMIT);
    runtime.set_max_stack_size(STACK_LIMIT);
    let deadline = Instant::now() + TIME_LIMIT;
    runtime.set_interrupt_handler(Some(Box::new(move || Instant::now() > deadline)));
    let context = Context::full(&runtime).map_err(fail)?;
    context.with(|ctx| {
        let caught = |e: rquickjs::CaughtError<'_>| {
            let message: String = e.to_string().chars().take(300).collect();
            Error::Solver(message)
        };
        ctx.eval::<(), _>(LIB_JS).catch(&ctx).map_err(caught)?;
        ctx.eval::<(), _>(SHIM_JS).catch(&ctx).map_err(caught)?;
        ctx.eval::<(), _>(CORE_JS).catch(&ctx).map_err(caught)?;
        ctx.globals().set("solverInput", input).map_err(fail)?;
        ctx.eval::<String, _>("JSON.stringify(jsc.default(JSON.parse(solverInput)))")
            .catch(&ctx)
            .map_err(caught)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_player_id_and_timestamp() {
        let api =
            r"var scriptUrl = 'https:\/\/www.youtube.com\/s\/player\/0a1b2c3d\/www-widgetapi.js';";
        assert_eq!(player_id(api).as_deref(), Some("0a1b2c3d"));
        assert_eq!(player_id("player = null"), None);
        assert_eq!(
            signature_timestamp("a={signatureTimestamp:20788,b:1}"),
            Some(20788)
        );
        assert_eq!(signature_timestamp("a={sts:19999}"), Some(19999));
        assert_eq!(
            signature_timestamp("a={signatureTimestamp:20788001,b:1}"),
            Some(20_788_001)
        );
        assert_eq!(signature_timestamp("sts:this.x"), None);
    }

    /// The vendored solver loads and runs in QuickJS: a script it cannot understand is
    /// reported as such rather than crashing.
    #[test]
    fn the_vendored_solver_runs() {
        let input = json!({"type": "player", "player": "var a = 1;", "requests": []});
        let err = run_solver(input.to_string()).unwrap_err();
        assert!(err.to_string().contains("unexpected structure"), "{err}");
    }

    /// Against a real player script (offline):
    /// `NEIRO_TEST_PLAYER_JS=base.js cargo test solves_a_real_player -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a downloaded player script"]
    fn solves_a_real_player() {
        let source = std::env::var_os("NEIRO_TEST_PLAYER_JS").expect("set NEIRO_TEST_PLAYER_JS");
        let dir = std::env::temp_dir().join(format!("neiro-solver-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::copy(source, dir.join("player.js")).unwrap();
        let sig: String = ('a'..='z').chain('A'..='Z').chain('0'..='9').collect();
        let sig = sig.repeat(2);
        let n = "ZdHVmDmP2iZ4Yxn".to_owned();
        // Preparing ahead, with nothing to solve yet; both runs then use what it cached.
        solve_in(&dir, &[], &[]).unwrap();
        assert!(dir.join("solver.js").exists());
        let mut answers = Vec::new();
        for run in 0..2 {
            let started = Instant::now();
            let (s, m) =
                solve_in(&dir, std::slice::from_ref(&sig), std::slice::from_ref(&n)).unwrap();
            println!("run {run}: {:?}", started.elapsed());
            println!("  sig: {}", s[&sig]);
            println!("  n:   {}", m[&n]);
            assert_ne!(s[&sig], sig);
            assert_ne!(m[&n], n);
            answers.push((s, m));
        }
        assert_eq!(answers[0], answers[1]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
