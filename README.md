# Neiro

*音色 (neiro): tone colour, timbre.*

**A native YouTube Music desktop client for Linux and Windows, written in Rust.**

[![Rust 1.97+](https://img.shields.io/badge/Rust-1.97%2B-orange)](https://www.rust-lang.org)
[![Linux | PipeWire](https://img.shields.io/badge/Linux-PipeWire-informational)](https://pipewire.org)
[![Slint Material 3](https://img.shields.io/badge/Slint-Material%203-2379f4)](https://slint.dev)
[![License: GPL-3.0-only](https://img.shields.io/badge/License-GPL--3.0--only-blue)](LICENSE)
[![Latest release](https://img.shields.io/github/v/release/egehansimarikk/Neiro)](https://github.com/egehansimarikk/Neiro/releases/latest)

Neiro is an unofficial client. It is not affiliated with or endorsed by Google or YouTube, and it
relies on private APIs that can change or stop working without notice.

## Screenshots

These screenshots show the Turkish interface. The account photo and selected playlist
titles and covers are blurred for privacy.

### Home and player bar

![Neiro's home page with quick picks, mixes and the player bar](assets/screenshots/main-player.png)

### Explore

![Explore with mood and genre filters, song recommendations and playlists](assets/screenshots/explore.png)

### Library

![Library with a playlist grid and tabs for liked songs and offline music](assets/screenshots/library.png)

### Equalizer and DSP

![Neiro's parametric equalizer with preset controls, preamp and ten frequency bands](assets/screenshots/equalizer.png)

### Now Playing

![Neiro's Now Playing view with the cover, spectrum visualizer and lyrics](assets/screenshots/now-playing.png)

## Features

### Material You interface

- [Slint](https://slint.dev) with its Material 3 component library, GPU-rendered through Skia on
  Wayland and X11.
- The whole palette is derived from the current album cover (HCT colour science from
  `material-colors`) and cross-fades when the track changes.
- Dark (default), light and system modes. English, Turkish and German, switchable at runtime.
- A **Now Playing** view over the whole window (click the album cover): blurred artwork behind,
  large cover and controls, and lyrics that follow the song line by line; click a line to jump there.
- A **mini player** (420×120), kept on top where the desktop allows it.
- A spectrum visualizer in the Now Playing view, which can be switched off.

### Audio engine

- No external media binaries: `yt-dlp`, `mpv` and `ffmpeg` are not needed. Extraction, decoding and
  playback all happen inside the `neiro` process.
- YouTube audio is streamed as M4A/AAC (itag 141 at 256 kbps when offered, else 140 at 128 kbps,
  else 139) using `reqwest` range requests.
- Decoded by `symphonia`, resampled by `rubato`, passed between threads over lock-free `rtrb` ring
  buffers, and played through `cpal` on PipeWire (ALSA fallback) or shared-mode WASAPI.
- Gapless playback, crossfade from 0 to 12 s, seeking, output device selection with hot-plug rescan.
- Live telemetry: codec, sample rates, bitrate, buffer and underruns.

### Equalizer and DSP

- 10-band parametric equalizer: each band a peaking, low-shelf or high-shelf filter with its own
  frequency, Q and gain, a preamp, and a graph of the combined response.
- Optional soft-knee compressor, tube warmth and algorithmic reverb, ported from Kōon DSP.
- One switch bypasses all processing. A soft clipper at the end keeps boosts from clipping hard.
- Everything runs in the real-time callback without locks or allocation.
- Built-in presets: *Flat*, *V-Shape IEM*, *Bass Boost*, *Vocal*.
- Import of [AutoEQ](https://github.com/jaakkopasanen/AutoEq) `ParametricEQ.txt` and
  `FixedBandEQ.txt` corrections (up to 32 filters).

### Presets shared with Kōon DSP

Neiro reads and writes the profiles of [Kōon DSP](https://github.com/egehansimarikk/koondsp), TOML
files in `~/.config/koondsp/profiles/`, and creates the folder if it is missing. Save or import a
preset in one app and it appears in the other; a preset you have loaded and not edited follows changes
to its file. Your own edits are written only when you choose **Save**. Effects that only Kōon DSP has
(graphic EQ, convolver, crossfeed and others) are not applied by Neiro, but saving keeps them.

Kōon DSP processes all system sound, so with both running, the same preset is applied twice.

### Picks up where you left off

- Neiro reopens with the last song paused at the same position, its queue, the open panel and your
  place in the lyrics. Nothing is streamed until you press play or seek.
- Signed in, Home, your playlists and your liked songs appear at once from a copy saved in the local
  `redb` database, while newer ones are read in the background. On a first start they fill in part by
  part as they arrive.
- On Home, Explore, search results, album, playlist and artist pages and in long song lists, artwork
  is fetched only for what is on or near the screen.

### Offline playback

- Downloaded songs are cached on disk, encrypted with XChaCha20-Poly1305 in 64 KiB blocks, and replay
  without asking the network. The least recently played are evicted first (2 GiB by default, 512 MiB
  to 10 GiB). Signing out deletes them.
- **Keep offline** for songs, playlists, albums, mixes and liked songs; kept tracks are never evicted.
- The next three songs in the queue are downloaded ahead.
- Library → Offline lists what plays without the network.

### Autoplay radio

- A single song is followed by its radio, and playlists, albums and lists go on with one when two
  songs are left. Radio songs are marked in Up next and can be cleared, and the whole thing can be
  switched off.
- Songs already queued or among the last 50 played are not repeated.

### YouTube Music

- Direct InnerTube API: Home, Explore, Search with filters (songs, albums, artists, playlists),
  album, artist and playlist pages, radio and synced lyrics.
- When YouTube Music has no time-synced lyrics, [LRCLIB](https://lrclib.net) is asked for them with
  the song's title, artists and length.
- Liked songs and playlists can be filtered by title or artist and sorted. Signed in, songs you
  already have are marked in Home, Search and Explore, and a song can be added to or removed from
  several playlists at once. New playlists (private, unlisted or public) can be made from the
  Library, or while adding a song.
- Signed in, stream URLs are asked for with the TV client first (its signature challenge is solved
  in an embedded QuickJS runtime), which is how Premium accounts can get 256 kbps. Otherwise, or if
  that fails, they come from the anonymous `VISIONOS` client (128 kbps).
- Sign-in uses the **OAuth2 Device Flow** (`google.com/device`) for your library, playlists, likes,
  name and picture. There is no embedded WebView, and Neiro never sees your Google password.
- **Creating and changing playlists needs one extra, optional step**, because Google refuses these
  to the device sign-in: connect a browser session under **EQ & Audio → Playlist editing**, by
  importing it from Firefox (also LibreWolf, Waterfox) or Chrome, Chromium or Brave, or by pasting
  the `Cookie` header of a music.youtube.com request. The browser's first account has to be the one
  signed in to Neiro. The cookies are used for playlist changes only, kept in `browser.json` (mode
  `0600`) and deleted when you sign out or disconnect. They give access to your account, so treat
  that file like a password.
- Signed in, Home and Explore are your own: quick picks and mixes built from your liked songs, your
  playlists, related artists and songs, and the music among your TV recommendations. The public
  feeds are only shown signed out.
- Search, lyrics, radios and related music are always requested anonymously (for your mixes, that
  means the ids of some liked songs are sent without your account).

### Linux integration

- **MPRIS2** (`org.mpris.MediaPlayer2.neiro`) for KDE/GNOME media widgets and media keys.
- Optional **system tray** icon (StatusNotifierItem) with show/hide, playback controls and quit,
  and options to close the window into it and to start there. GNOME needs the AppIndicator
  extension. The settings are under **EQ & Audio → Desktop & System Tray**.
- Settings stored with `redb`; size-bounded LRU caches for artwork, audio and metadata.
- In-app updater from GitHub Releases for `.deb`, `.rpm`, `.pkg.tar.zst` and `.tar.gz` installs. It
  verifies the SHA-256 digest and asks for authorisation through Polkit (`pkexec`) when needed. Windows uses
  the verified x64 Inno Setup installer attached to the GitHub release. Both platforms check at
  startup if the last check was over an hour ago and every four hours while running. Manual checks
  are available from **EQ & Audio → About & updates** or with `--check-update`. All checks respect
  GitHub rate-limit cooldowns.

| Path | Contents |
|---|---|
| `$XDG_CONFIG_HOME/neiro` (`~/.config/neiro`) | Settings, database (`neiro.redb`, with the last queue and a copy of your playlists, liked songs and Home, all deleted on sign-out), OAuth token (`oauth.json`) and, if connected, the browser session (`browser.json`), each mode `0600` |
| `$XDG_CACHE_HOME/neiro` (`~/.cache/neiro`) | Audio, artwork and metadata caches, account name, player script, downloaded updates |
| `$XDG_CONFIG_HOME/koondsp/profiles` | Sound presets, shared with Kōon DSP |

### Windows integration

The x64 Windows build uses shared-mode WASAPI, System Media Transport Controls, a
notification-area icon and a native file picker for AutoEQ. Presets are local to Neiro.
Automatic browser import and the Linux package updater are unavailable. Playlist editing
still supports manual browser-session entry.

Configuration, file-backed credentials, the audio cache key and local presets are under
`%APPDATA%\neiro`. The database and cache are under `%LOCALAPPDATA%\neiro`. These files
inherit the user profile's access permissions. The cache key is stored in `cache.key`.

## Architecture

```
 ┌──────────────────────────┐   requests    ┌───────────────────────────────┐
 │        UI thread         │ ────────────▶ │         Tokio runtime         │
 │  Slint event loop, queue │               │  InnerTube, OAuth, covers,    │
 │  and app controller      │ ◀──────────── │  MPRIS, updater, HTTP ranges  │
 └────────────┬─────────────┘   results     └───────────────┬───────────────┘
              │ commands, atomics                           │ compressed bytes
              ▼                                             ▼
 ┌──────────────────────────┐               ┌───────────────────────────────┐
 │       neiro-mixer        │  controls     │  neiro-track (one per track)  │
 │  gapless, crossfade,     │ ────────────▶ │  symphonia decode             │
 │  EQ coefficients, device │ ◀──────────── │  rubato resample              │
 └────────────┬─────────────┘  chunk ring   └───────────────────────────────┘
              │                  (rtrb)
              │ sample ring (rtrb, 0.5 s) + DSP settings (rtrb)
              ▼
 ┌──────────────────────────────────────────────────────────────────────────┐
 │  Real-time cpal callback: preamp → EQ → effects → volume → soft clip     │
 │  no locks, no allocation, no I/O; copies to the visualizer's rtrb ring   │
 └─────────────────────────────────────┬────────────────────────────────────┘
                                       ▼
                               PipeWire (or ALSA)
```

## Installation

Download a package from [GitHub Releases](https://github.com/egehansimarikk/Neiro/releases).
Packages are x86_64 only. Replace `<ver>` below with the release version.

We recommend `rtkit` for real-time audio thread priority. Playback also works without it.

The `.deb`, `.rpm` and `.tar.gz` builds need **glibc 2.39 or newer** (for example Ubuntu 24.04,
Debian 13 or Fedora 40). The Arch package is built against current Arch libraries.

### Debian / Ubuntu / PikaOS

```sh
sudo apt install ./neiro_<ver>_amd64.deb
```

### Fedora

```sh
sudo dnf install ./neiro-<ver>-1.x86_64.rpm
```

### openSUSE

The RPM is not signed, so `zypper` has to be told to accept it:

```sh
sudo zypper install --allow-unsigned-rpm ./neiro-<ver>-1.x86_64.rpm
```

### Arch / CachyOS

```sh
sudo pacman -U ./neiro-<ver>-1-x86_64.pkg.tar.zst
```

### Portable tarball

The tarball does not pull in dependencies. You need the PipeWire client library, ALSA, `libdbus`,
fontconfig, FreeType, the usual OpenGL/EGL and Wayland/X11 libraries, `xdg-utils` (sign-in) and
Polkit (only for updating a root-owned install).

```sh
tar -xzf neiro-<ver>-x86_64.tar.gz
cd neiro-<ver>-x86_64
./install.sh
```

`install.sh` needs no root, so it also works on immutable/atomic systems. It installs the binary to
`~/.local/bin/neiro` and adds the menu entry and icon under `~/.local/share`. Run it for the icon to
show: Wayland desktops take it from the installed menu entry. `./uninstall.sh` removes these files
and keeps your settings and caches.

Releases are not signed. Each one ships a `SHA256SUMS` file for checking manual downloads:

```sh
sha256sum --check --ignore-missing SHA256SUMS
```

## Building from source

### Windows x64

Use Rust 1.97 or newer with the MSVC toolchain, Visual Studio C++ build tools and the
Windows SDK. Run `cargo build --locked --release` and open `target\release\neiro.exe`.
The Windows check workflow also produces a portable `neiro-windows-x86_64` artifact.

### Linux

You need a Rust toolchain **1.97 or newer** ([rustup](https://rustup.rs)), a C/C++ toolchain,
`libclang`, `pkg-config` and the development headers below. The first build downloads prebuilt Skia
binaries.

```sh
# Debian / Ubuntu / PikaOS (PipeWire 0.3.53 or newer, so Ubuntu 22.04 is too old)
sudo apt install build-essential pkg-config libclang-dev libpipewire-0.3-dev libasound2-dev \
  libdbus-1-dev libfontconfig-dev libfreetype-dev

# Fedora
sudo dnf install gcc gcc-c++ pkgconf clang-devel pipewire-devel alsa-lib-devel \
  dbus-devel fontconfig-devel freetype-devel

# Arch / CachyOS
sudo pacman -S --needed base-devel clang pipewire alsa-lib dbus fontconfig freetype2
```

```sh
git clone https://github.com/egehansimarikk/Neiro.git
cd Neiro
cargo build --release --locked
./target/release/neiro
```

### Command line

```sh
neiro [--check-update] [FILE|URL]...
```

With no arguments Neiro reopens the last session, paused. Local files and direct HTTP(S) media URLs
replace its queue and are played in order. `--check-update` looks for a new release at once instead
of waiting for the next scheduled check. A URL must point at the audio itself, not at a YouTube watch page.
Supported formats include AAC/M4A, MP3, FLAC, Vorbis and WAV; **Opus is not supported**.

Set `RUST_LOG=neiro=debug` for verbose logs.

### Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

[CLAUDE.md](CLAUDE.md) documents the module layout, threading rules and design decisions.

## License

Neiro is licensed under **GPL-3.0-only**; see [LICENSE](LICENSE). Slint is used under its
GPL-3.0-only option. The icons in `ui/icons/` are Material Icons under
[Apache-2.0](ui/icons/LICENSE).
