//! YouTube Music backend (M3): InnerTube client and parsers, OAuth device flow, stream resolver.
//!
//! Split clients (CLAUDE.md, "Decisions on record"):
//! * `WEB_REMIX` for search, pages, radio, plain lyrics, the signed-out Home and Explore, and
//!   the radios and related rows of the signed-in ones: always anonymous;
//! * `ANDROID_MUSIC` for time-synced lyrics;
//! * `WEB_REMIX` with a connected browser session's cookies, only for making and changing
//!   playlists (Google refuses the OAuth token for that);
//! * `TVHTML5` for everything else that needs the OAuth account (library, likes, name, the signed-in
//!   Home and Explore) and first for stream URLs when signed in (Premium quality), with the [`solver`]
//!   for its ciphered URLs;
//! * `VISIONOS` for stream URLs otherwise (needs neither a PO token nor the player script).
//!
//! Outside YouTube, LRCLIB ([`lyrics`]) is asked for timed lyrics YouTube does not have.
//!
//! Which client is used for what is decided here and in [`clients`], nowhere else.

pub mod api;
pub mod auth;
mod clients;
mod download;
mod innertube;
mod json;
pub mod lists;
mod lyrics;
pub mod model;
mod parse;
mod personal;
pub mod solver;
pub mod stream;
mod tv;

pub use api::{LibraryPart, YtMusic};
pub use auth::BrowserLink;
pub use innertube::Locale;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("network: {0}")]
    Network(#[from] reqwest::Error),
    #[error("YouTube answered HTTP {status}: {message}")]
    Status { status: u16, message: String },
    #[error("unexpected response: {0}")]
    Parse(&'static str),
    #[error("not signed in")]
    SignedOut,
    #[error("sign-in was denied")]
    AccessDenied,
    #[error("the sign-in code expired")]
    CodeExpired,
    #[error("OAuth: {0}")]
    OAuth(String),
    /// The video exists but YouTube will not give us a stream for it.
    #[error("{0}")]
    Unplayable(String),
    #[error("YouTube did not change the playlist")]
    EditRefused,
    #[error("no browser session is connected")]
    NoBrowserSession,
    #[error("YouTube refused the browser session; connect it again")]
    BrowserExpired,
    #[error("there is no YouTube sign-in in that cookie")]
    BrowserCookie,
    #[error("signature solver: {0}")]
    Solver(String),
    #[error(transparent)]
    Storage(#[from] crate::storage::Error),
}
