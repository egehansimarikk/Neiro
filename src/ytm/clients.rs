//! Every InnerTube client identity and the OAuth client, in one place. When YouTube changes
//! its rules (it will), this is the file to edit; yt-dlp's `_base.py` is the reference.
//!
//! Checked 2026-12-07: `ANDROID_VR` streams answer 403 after the first kilobyte, `VISIONOS`
//! streams work without PO token or player script, anonymous TV clients do not play.

/// One client identity as sent in `context.client`.
pub struct Profile {
    pub name: &'static str,
    pub version: &'static str,
    /// `X-YouTube-Client-Name`.
    pub id: u32,
    pub origin: &'static str,
    pub user_agent: &'static str,
    /// Further `context.client` fields.
    pub fields: &'static [(&'static str, &'static str)],
    /// `context.client.androidSdkVersion`, the one field that is a number.
    pub android_sdk: Option<u32>,
}

const MUSIC: &str = "https://music.youtube.com";
const YOUTUBE: &str = "https://www.youtube.com";

/// The YouTube Music web app: all anonymous browsing.
pub const WEB_REMIX: Profile = Profile {
    name: "WEB_REMIX",
    version: "1.20260707.12.00",
    id: 67,
    origin: MUSIC,
    user_agent: "Mozilla/5.0 (X11; Linux x86_64; rv:140.0) Gecko/20100101 Firefox/140.0",
    fields: &[],
    android_sdk: None,
};

/// The YouTube Music Android app: the only client that returns time-synced lyrics.
pub const ANDROID_MUSIC: Profile = Profile {
    name: "ANDROID_MUSIC",
    version: "7.21.50",
    id: 21,
    origin: MUSIC,
    user_agent: "com.google.android.apps.youtube.music/7.21.50 (Linux; U; Android 11) gzip",
    fields: &[],
    android_sdk: None,
};

/// The YouTube Android app, signed in: making and changing playlists. The TV client is refused
/// these ("Precondition check failed") and so was `ANDROID_MUSIC` ("Request contains an invalid
/// argument"), both seen live 2026-12-07. [`IOS_EDIT`] is the second try.
pub const ANDROID_EDIT: Profile = Profile {
    name: "ANDROID",
    version: "19.44.38",
    id: 3,
    origin: YOUTUBE,
    user_agent: "com.google.android.youtube/19.44.38 (Linux; U; Android 14) gzip",
    fields: &[],
    android_sdk: Some(34),
};

/// The YouTube iOS app, signed in: playlist changes that [`ANDROID_EDIT`] is refused.
pub const IOS_EDIT: Profile = Profile {
    name: "IOS",
    version: "19.45.4",
    id: 5,
    origin: YOUTUBE,
    user_agent: "com.google.ios.youtube/19.45.4 (iPhone16,2; U; CPU iOS 18_1_0 like Mac OS X)",
    fields: &[
        ("deviceMake", "Apple"),
        ("deviceModel", "iPhone16,2"),
        ("osVersion", "18.1.0"),
    ],
    android_sdk: None,
};

/// Stream URLs.
pub const VISIONOS: Profile = Profile {
    name: "VISIONOS",
    version: "1.02",
    id: 101,
    origin: YOUTUBE,
    user_agent: "Mozilla/5.0 (Macintosh; Intel Mac OS X 15_7_3) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15",
    fields: &[
        ("deviceMake", "Apple"),
        ("deviceModel", "RealityDevice17,1"),
        ("osName", "visionOS"),
        ("osVersion", "26.5.23O471"),
    ],
    android_sdk: None,
};

/// YouTube on TV, signed in: library, playlists, likes, account name, Home and Explore.
pub const TV: Profile = Profile {
    name: "TVHTML5",
    version: "7.20260707.07.00",
    id: 7,
    origin: YOUTUBE,
    user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/25.lts.30.1034943-gold (unlike Gecko), Unknown_TV_Unknown_0/Unknown (Unknown, Unknown)",
    fields: &[],
    android_sdk: None,
};

/// YouTube on TV, signed in: stream URLs, tried first (ciphered; see `solver`).
pub const TV_STREAMS: Profile = Profile {
    name: "TVHTML5",
    version: "5.20260707",
    id: 7,
    origin: YOUTUBE,
    user_agent: "Mozilla/5.0 (ChromiumStylePlatform) Cobalt/Version",
    fields: &[],
    android_sdk: None,
};

/// The player script the TV stream client is answered for, relative to `/s/player/<id>/`: the
/// `tcl` variant, whose `signatureTimestamp` has eight digits (yt-dlp's `FORCE_STS_V8`). The stock
/// TV script's five-digit one gets "The page needs to be reloaded".
pub const TV_PLAYER_PATH: &str = "player_ias_tcl.vflset/en_US/base.js";
/// Where its files are cached under `player/<id>/`; change it together with the path.
pub const TV_PLAYER_VARIANT: &str = "tcl";

/// OAuth 2.0 device flow (RFC 8628) with the public "YouTube on TV" client. Its tokens go to the
/// TV clients above, and only for playlist changes to `ANDROID_EDIT` and `IOS_EDIT`.
pub mod oauth {
    pub const CLIENT_ID: &str =
        "861556708454-d6dlm3lh05idd8npek18k6be8ba3oc68.apps.googleusercontent.com";
    /// Not confidential: it ships in every YouTube TV app.
    pub const CLIENT_SECRET: &str = "SboVhoG9s0rNafixCSGGKXAT";
    pub const SCOPE: &str = "https://www.googleapis.com/auth/youtube";
    pub const DEVICE_CODE_URL: &str = "https://oauth2.googleapis.com/device/code";
    pub const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
    pub const REVOKE_URL: &str = "https://oauth2.googleapis.com/revoke";
    pub const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
}
