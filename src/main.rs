//! Neiro (音色) — a native YouTube Music client for the Linux desktop.

mod app;
mod audio;
mod player;
mod storage;
mod ui;
mod ytm;

use anyhow::Context as _;
use tracing_subscriber::EnvFilter;

fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("neiro=info")),
        )
        .init();

    let paths = storage::AppPaths::from_env().context("could not resolve XDG directories")?;
    paths.ensure_dirs()?;
    tracing::info!(config = %paths.config_dir.display(), cache = %paths.cache_dir.display(), "starting Neiro");

    // `neiro [FILE|URL]...` queues local files or HTTP(S) streams and starts playing.
    let open = std::env::args()
        .skip(1)
        .map(|arg| audio::Source::from_arg(&arg))
        .collect();
    app::run(open, &paths)
}
