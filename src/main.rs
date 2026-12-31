//! Neiro (音色) — a native YouTube Music client for Linux and Windows.

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

mod app;
mod audio;
#[cfg(target_os = "linux")]
mod linux;
mod platform;
mod player;
mod shutdown;
mod storage;
mod ui;
#[cfg(target_os = "windows")]
mod windows;
mod ytm;

use anyhow::Context as _;
use tracing_subscriber::EnvFilter;

fn main() -> anyhow::Result<()> {
    // NEIRO_AUDIO_DIAG=1 also starts the audio engine’s periodic diagnostics worker.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("neiro=info")),
        )
        .init();

    #[cfg(target_os = "windows")]
    if let Err(err) = windows::identity::set() {
        tracing::warn!(%err, "Windows will not show Neiro's name in the media controls");
    }

    let paths =
        storage::AppPaths::from_env().context("could not resolve application directories")?;
    paths.ensure_dirs()?;
    tracing::info!(config = %paths.config_dir.display(), cache = %paths.cache_dir.display(), "starting Neiro");
    // Resolved now: after an update has replaced the file, the kernel reports a deleted one.
    #[cfg(target_os = "linux")]
    let exe = linux::install::current_exe()
        .inspect_err(|err| tracing::warn!(%err, "updates are unavailable"))
        .ok();

    let (open, check) = parse_args(std::env::args().skip(1));
    #[cfg(target_os = "windows")]
    app::run(open, &paths, check)?;
    #[cfg(target_os = "linux")]
    if app::run(open, &paths, exe.clone(), check)?
        && let Some(exe) = exe
    {
        // Everything is closed by now, so the new process finds the database and bus name free.
        std::process::Command::new(&exe)
            .args(std::env::args_os().skip(1))
            .spawn()
            .with_context(|| format!("could not restart {}", exe.display()))?;
    }
    Ok(())
}

/// `neiro [--check-update] [FILE|URL]...` queues local files or HTTP(S) streams and starts playing;
/// `--check-update` asks for a new release at once.
fn parse_args(args: impl Iterator<Item = String>) -> (Vec<audio::Source>, app::Trigger) {
    let mut check = app::Trigger::Automatic;
    let mut open = Vec::new();
    for arg in args {
        if arg == "--check-update" {
            check = app::Trigger::CommandLine;
        } else {
            open.push(audio::Source::from_arg(&arg));
        }
    }
    (open, check)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn takes_the_update_flag_out_of_the_files() {
        let parse = |args: &[&str]| parse_args(args.iter().map(|a| (*a).to_owned()));
        let (open, check) = parse(&["a.flac", "--check-update", "https://example.org/b.mp3"]);
        assert_eq!(check, app::Trigger::CommandLine);
        assert_eq!(open.len(), 2);
        let (open, check) = parse(&["a.flac"]);
        assert_eq!(check, app::Trigger::Automatic);
        assert_eq!(open.len(), 1);
    }
}
