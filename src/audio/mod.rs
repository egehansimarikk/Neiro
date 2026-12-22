//! Audio engine.
//!
//! Pipeline, one direction only:
//!
//! ```text
//! Source ─► track thread ─► chunk ring ─► mixer thread ─► sample ring ─► cpal callback ─► device
//!          (http / file,      (rtrb,       (gapless +       (rtrb,         (preamp, EQ, effects,
//!           symphonia,         per track)   crossfade,       f32 stereo)    volume, soft clip)
//!           resample)                       DSP settings, rtrb)                  │
//!                                                                    tap ring (rtrb, mono)
//!                                                                                ▼
//!                                                                     spectrum (UI timer)
//! ```
//!
//! * Each playing (or preloaded) track has its own thread, so a slow network read never stalls
//!   the mixer or another track.
//! * The mixer thread owns the output stream and prepares DSP coefficients off the real-time
//!   thread; the callback only reads atomics and the ring buffer (CLAUDE.md, constraint 3).
//! * The UI talks to the engine through [`Engine`]: commands over a channel, events back over a
//!   channel, and a handful of atomics for pause / volume / position.

pub mod autoeq;
mod decode;
mod diag;
mod dsp;
mod engine;
pub mod eq;
pub mod fx;
mod http;
mod output;
mod resample;
pub mod shared;
pub mod spectrum;
#[cfg(test)]
mod test_synth;
mod timeline;
mod track;

pub use engine::{DeviceInfo, Engine, EngineEvent, MAX_CROSSFADE_SECS, OutputInfo, TrackInfo};

use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc};

pub type ResolveFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;

/// A complete stream on disk.
pub trait CachedFile: std::io::Read + std::io::Seek + Send + Sync {
    /// Its length in bytes.
    fn size(&self) -> u64;
}

/// Looks up the HTTP URL of a [`Remote`] stream. Such URLs are signed and short-lived, so they
/// are fetched when the track is opened, not when it is queued. It may also keep complete streams,
/// so a replay needs no network; those methods may block (never called on the UI thread).
pub trait Resolve: Send + Sync {
    fn resolve(&self, id: Arc<str>) -> ResolveFuture;

    /// A complete copy on disk, to be played instead of asking the network.
    fn cached(&self, _id: &str) -> Option<Box<dyn CachedFile>> {
        None
    }

    /// Any copy at all, such as one of lower quality than `cached` would give: played when the
    /// stream cannot be had.
    fn fallback(&self, _id: &str) -> Option<Box<dyn CachedFile>> {
        None
    }

    /// The whole stream has been downloaded.
    fn store(&self, _id: &str, _bytes: &[u8]) {}

    /// The cached copy turned out to be unreadable.
    fn discard(&self, _id: &str) {}
}

/// A stream known by id; equal when the ids are.
#[derive(Clone)]
pub struct Remote {
    id: Arc<str>,
    resolver: Arc<dyn Resolve>,
}

impl Remote {
    pub fn new(id: &str, resolver: Arc<dyn Resolve>) -> Self {
        Self {
            id: id.into(),
            resolver,
        }
    }

    fn resolve(&self) -> ResolveFuture {
        self.resolver.resolve(Arc::clone(&self.id))
    }

    fn cached(&self) -> Option<Box<dyn CachedFile>> {
        self.resolver.cached(&self.id)
    }

    fn fallback(&self) -> Option<Box<dyn CachedFile>> {
        self.resolver.fallback(&self.id)
    }

    fn discard(&self) {
        self.resolver.discard(&self.id);
    }

    /// Hands the complete download to the resolver.
    fn keeper(&self) -> http::OnComplete {
        let (id, resolver) = (Arc::clone(&self.id), Arc::clone(&self.resolver));
        Box::new(move |bytes| resolver.store(&id, &bytes))
    }
}

impl std::fmt::Debug for Remote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Remote").field(&self.id).finish()
    }
}

impl PartialEq for Remote {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

/// Where a track's audio comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// A local file (any container / codec symphonia is built with).
    File(PathBuf),
    /// An HTTP(S) URL, streamed with range requests.
    Url(String),
    /// An HTTP(S) stream whose URL is resolved on demand (YouTube).
    Remote(Remote),
    /// A generated tune.
    #[cfg(test)]
    Synth { seed: u64, duration_secs: f64 },
}

impl Source {
    /// Interpret a command-line argument: `http(s)://…` is a URL, anything else a file path.
    pub fn from_arg(arg: &str) -> Self {
        if arg.starts_with("http://") || arg.starts_with("https://") {
            Source::Url(arg.to_owned())
        } else {
            Source::File(PathBuf::from(arg))
        }
    }

    /// A short name for the UI when the container has no title tag.
    pub fn display_name(&self) -> String {
        match self {
            Source::File(path) => path.file_stem().map_or_else(
                || path.display().to_string(),
                |s| s.to_string_lossy().into(),
            ),
            Source::Url(url) => url
                .split(['?', '#'])
                .next()
                .and_then(|u| u.rsplit('/').find(|s| !s.is_empty()))
                .unwrap_or(url)
                .to_owned(),
            Source::Remote(remote) => remote.id.to_string(),
            #[cfg(test)]
            Source::Synth { seed, .. } => format!("synth-{seed}"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("equalizer band {0} does not exist (bands: 0..{max})", max = eq::BAND_COUNT)]
    NoSuchBand(usize),
    #[error("could not open {path}: {source}")]
    OpenFile {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("HTTP: {0}")]
    Http(String),
    #[error("{0}")]
    Stream(String),
    #[error("unsupported or corrupt media: {0}")]
    Media(#[from] symphonia::core::errors::Error),
    #[error("no playable audio track")]
    NoAudioTrack,
    #[error("resampler: {0}")]
    Resample(String),
    #[error("audio output: {0}")]
    Output(String),
    #[error("could not start the {0} thread: {1}")]
    Thread(&'static str, std::io::Error),
    #[error("interrupted")]
    Interrupted,
}

#[cfg(test)]
mod tests {
    use super::Source;

    #[test]
    fn classifies_arguments_and_names_them() {
        let url = Source::from_arg("https://example.org/music/track.webm?x=1");
        assert!(matches!(url, Source::Url(_)));
        assert_eq!(url.display_name(), "track.webm");
        let file = Source::from_arg("/tmp/Some Song.opus");
        assert!(matches!(file, Source::File(_)));
        assert_eq!(file.display_name(), "Some Song");
    }
}
