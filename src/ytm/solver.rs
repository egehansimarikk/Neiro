//! Signature and `n` challenges of ciphered stream URLs (TV fallback only).
//!
//! YouTube's player script scrambles these. Instead of extracting single functions with
//! regular expressions, the whole script is run: yt-dlp's `ejs` solver (vendored in
//! `solver_js/`) parses it, keeps its definitions and exposes the two transforms. It runs in
//! an embedded QuickJS with no host functions, so the script cannot reach files or network.
//!
//! The prepared script is cached per player version under `~/.cache/neiro/player/<id>/<variant>/`,
//! and the `neiro-solver` thread keeps it loaded, so that only the first challenge pays for
//! running it (some hundred milliseconds).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, PoisonError, mpsc},
    time::{Duration, Instant},
};

use rquickjs::{CatchResultExt as _, Context, Function, Object, Runtime};
use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};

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

/// What `core.js` does with a prepared player, kept in a global this time.
const LOAD_JS: &str = "
var solvers = { n: null, sig: null };
Function('_result', preparedPlayer)(solvers);
delete globalThis.preparedPlayer;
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
    /// The solver thread, started by the first challenge.
    worker: std::sync::Mutex<Option<mpsc::Sender<Job>>>,
}

/// Challenges for the solver thread, and where to send the answers.
struct Job {
    dir: PathBuf,
    sig: Vec<String>,
    n: Vec<String>,
    reply: oneshot::Sender<Result<(Answers, Answers), Error>>,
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
            worker: std::sync::Mutex::default(),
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
        let (reply, answer) = oneshot::channel();
        self.send(Job {
            dir: player.dir.clone(),
            sig,
            n,
            reply,
        })?;
        answer
            .await
            .map_err(|_| Error::Solver("the solver thread crashed".into()))?
    }

    /// Hand a job to the solver thread, starting it (again) if it is not running.
    fn send(&self, mut job: Job) -> Result<(), Error> {
        let mut worker = self.worker.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(jobs) = worker.as_ref() {
            match jobs.send(job) {
                Ok(()) => return Ok(()),
                Err(mpsc::SendError(unsent)) => job = unsent,
            }
        }
        let (jobs, queue) = mpsc::channel::<Job>();
        // The parser recurses deeply: run on a thread with a large stack.
        std::thread::Builder::new()
            .name("neiro-solver".into())
            .stack_size(STACK_LIMIT * 2)
            .spawn(move || {
                let mut engine = Engine::default();
                // Ends when the `Solver` is dropped.
                for job in queue {
                    let answers = engine.solve(&job.dir, &job.sig, &job.n);
                    // Nobody waits any more if the track was skipped.
                    let _ = job.reply.send(answers);
                }
            })
            .map_err(|e| io_error("thread", e))?;
        jobs.send(job)
            .map_err(|_| Error::Solver("the solver thread did not start".into()))?;
        *worker = Some(jobs);
        Ok(())
    }

    /// Download, prepare and load the current player ahead of the first stream, which would
    /// otherwise wait several seconds for it.
    pub async fn prepare(&self) -> Result<(), Error> {
        let player = self.player().await?;
        self.solve(&player, Vec::new(), Vec::new()).await?;
        Ok(())
    }

    /// Use the scripts in `dir` without asking YouTube which player is current.
    #[cfg(test)]
    pub(super) async fn pin_player(&self, dir: PathBuf) {
        *self.current.lock().await = Some((Instant::now(), Player { sts: 1, dir }));
    }
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::Solver(e.to_string()))?
}

/// The prepared form of the player script in `dir`, made and cached if it is not there yet.
/// Blocking, and needs the solver thread's stack.
fn prepared_script(dir: &Path) -> Result<String, Error> {
    let prepared = dir.join("solver.js");
    if let Ok(code) = std::fs::read_to_string(&prepared) {
        return Ok(code);
    }
    let script =
        std::fs::read_to_string(dir.join("player.js")).map_err(|e| io_error("player script", e))?;
    let input = json!({
        "type": "player", "player": script, "requests": [], "output_preprocessed": true
    });
    let output = run_solver(input.to_string())?;
    let code = str_at(&output, "/preprocessed_player")
        .ok_or_else(|| Error::Solver("no prepared player".into()))?;
    // A failed write only costs time on the next run.
    if let Err(err) = std::fs::write(&prepared, code) {
        tracing::warn!(%err, "could not cache the prepared solver");
    }
    Ok(code.to_owned())
}

fn run_solver(input: String) -> Result<Value, Error> {
    let output = evaluate(input)?;
    serde_json::from_str(&output).map_err(|e| Error::Solver(e.to_string()))
}

fn engine_error(e: rquickjs::Error) -> Error {
    Error::Solver(e.to_string())
}

fn script_error(e: rquickjs::CaughtError<'_>) -> Error {
    let message: String = e.to_string().chars().take(300).collect();
    Error::Solver(message)
}

/// A QuickJS runtime that stops whatever is still running at the deadline.
struct Sandbox {
    context: Context,
    deadline: Arc<std::sync::Mutex<Instant>>,
}

impl Sandbox {
    fn new() -> Result<Self, Error> {
        let runtime = Runtime::new().map_err(engine_error)?;
        runtime.set_memory_limit(MEMORY_LIMIT);
        runtime.set_max_stack_size(STACK_LIMIT);
        let deadline = Arc::new(std::sync::Mutex::new(Instant::now() + TIME_LIMIT));
        let limit = Arc::clone(&deadline);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            Instant::now() > *limit.lock().unwrap_or_else(PoisonError::into_inner)
        })));
        let context = Context::full(&runtime).map_err(engine_error)?;
        Ok(Self { context, deadline })
    }

    fn restart_clock(&self) {
        *self.deadline.lock().unwrap_or_else(PoisonError::into_inner) = Instant::now() + TIME_LIMIT;
    }
}

/// A player's two transforms, loaded.
struct Loaded {
    dir: PathBuf,
    sandbox: Sandbox,
}

impl Loaded {
    fn new(dir: &Path) -> Result<Self, Error> {
        let code = prepared_script(dir)?;
        let sandbox = Sandbox::new()?;
        sandbox.context.with(|ctx| {
            ctx.eval::<(), _>(SHIM_JS)
                .catch(&ctx)
                .map_err(script_error)?;
            ctx.globals()
                .set("preparedPlayer", code)
                .map_err(engine_error)?;
            ctx.eval::<(), _>(LOAD_JS).catch(&ctx).map_err(script_error)
        })?;
        Ok(Self {
            dir: dir.to_owned(),
            sandbox,
        })
    }

    /// `challenge → answer` from the transform `kind` ("sig" or "n").
    fn answer(&self, kind: &str, challenges: &[String]) -> Result<Answers, Error> {
        self.sandbox.restart_clock();
        self.sandbox.context.with(|ctx| {
            if challenges.is_empty() {
                return Ok(Answers::new());
            }
            let solvers: Object<'_> = ctx.globals().get("solvers").map_err(engine_error)?;
            let solver: Function<'_> = solvers
                .get(kind)
                .map_err(|_| Error::Solver(format!("no {kind} function in the player")))?;
            challenges
                .iter()
                .map(|challenge| {
                    let answer: String = solver
                        .call((challenge.as_str(),))
                        .catch(&ctx)
                        .map_err(script_error)?;
                    Ok((challenge.clone(), answer))
                })
                .collect()
        })
    }
}

/// What the solver thread keeps between jobs.
#[derive(Default)]
struct Engine(Option<Loaded>);

impl Engine {
    fn solve(
        &mut self,
        dir: &Path,
        sig: &[String],
        n: &[String],
    ) -> Result<(Answers, Answers), Error> {
        let loaded = match self.0.take() {
            Some(loaded) if loaded.dir == dir => loaded,
            // Another player version: free the old one before running the new one.
            old => {
                drop(old);
                Loaded::new(dir)?
            }
        };
        // A script that failed is not kept: the next job starts afresh.
        let answers = (loaded.answer("sig", sig)?, loaded.answer("n", n)?);
        self.0 = Some(loaded);
        Ok(answers)
    }
}

/// Run the vendored solver on `input` (JSON in, JSON out) in a runtime of its own.
fn evaluate(input: String) -> Result<String, Error> {
    let sandbox = Sandbox::new()?;
    sandbox.context.with(|ctx| {
        for script in [LIB_JS, SHIM_JS, CORE_JS] {
            ctx.eval::<(), _>(script)
                .catch(&ctx)
                .map_err(script_error)?;
        }
        ctx.globals()
            .set("solverInput", input)
            .map_err(engine_error)?;
        ctx.eval::<String, _>("JSON.stringify(jsc.default(JSON.parse(solverInput)))")
            .catch(&ctx)
            .map_err(script_error)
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
        // Preparing ahead, with nothing to solve yet.
        let mut engine = Engine::default();
        let started = Instant::now();
        engine.solve(&dir, &[], &[]).unwrap();
        println!("prepare and load: {:?}", started.elapsed());
        assert!(dir.join("solver.js").exists());
        let other = "Qm3xTq9LpVb2Kd7".to_owned();
        let mut answers = Vec::new();
        for (run, challenge) in [&n, &other, &n].into_iter().enumerate() {
            let started = Instant::now();
            let (s, m) = engine
                .solve(
                    &dir,
                    std::slice::from_ref(&sig),
                    std::slice::from_ref(challenge),
                )
                .unwrap();
            println!("run {run}: {:?}", started.elapsed());
            println!("  sig: {}", s[&sig]);
            println!("  n:   {}", m[challenge]);
            assert_ne!(s[&sig], sig);
            assert_ne!(&m[challenge], challenge);
            answers.push((s, m));
        }
        // Nothing of one solve is left over in the next, and a fresh engine agrees.
        assert_eq!(answers[0], answers[2]);
        let fresh = Engine::default()
            .solve(&dir, std::slice::from_ref(&sig), std::slice::from_ref(&n))
            .unwrap();
        assert_eq!(fresh, answers[0]);
        #[cfg(target_os = "linux")]
        {
            let status = std::fs::read_to_string("/proc/self/status").unwrap();
            println!(
                "{}",
                status.lines().find(|l| l.starts_with("VmRSS")).unwrap()
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
