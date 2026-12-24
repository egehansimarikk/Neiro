# CLAUDE.md — Neiro

Neiro (`neiro`, 音色 *tone colour / timbre*) is a native YouTube Music client for the Linux desktop,
written in pure Rust. These rules are binding for every session. If a rule blocks you, stop and ask;
do not quietly work around it.

## Identity (do not change without asking)

| Item | Value |
|---|---|
| Crate / binary | `neiro` |
| Display name | Neiro |
| App ID (Wayland `app_id`, desktop entry) | `io.github.egehansimarikk.Neiro` → `io.github.egehansimarikk.Neiro.desktop` |
| MPRIS2 bus name | `org.mpris.MediaPlayer2.neiro` |
| Config + database | `$XDG_CONFIG_HOME/neiro` (fallback `~/.config/neiro`) |
| Audio + artwork cache, cached player JS | `$XDG_CACHE_HOME/neiro` (fallback `~/.cache/neiro`) |
| OAuth tokens (M3) | `$XDG_CONFIG_HOME/neiro/oauth.json`, mode `0600` |
| Browser session (playlist changes, optional) | `$XDG_CONFIG_HOME/neiro/browser.json`, mode `0600`, deleted on sign-out |
| Key for cached audio | `$XDG_CONFIG_HOME/neiro/cache.key`, mode `0600` |
| Sound presets shared with Kōon DSP | `$XDG_CONFIG_HOME/koondsp/profiles/*.toml` (Kōon DSP's own folder and format) |
| Account name + picture address | `$XDG_CACHE_HOME/neiro/account.json`, mode `0600`, deleted on sign-out |
| Downloaded updates (M4) | `$XDG_CACHE_HOME/neiro/updates/` |
| Source + releases | `github.com/egehansimarikk/Neiro` |

Paths are resolved only in `src/storage/paths.rs` (`AppPaths`). Never hard-code `~/.config` elsewhere.

## Hard constraints

1. **Linux only.** x86_64, PipeWire/ALSA, Wayland/X11, D-Bus. No `#[cfg(target_os = …)]` branches,
   no Windows/macOS shims, no portability abstractions "just in case".
2. **No external binaries.** Never spawn `yt-dlp`, `mpv`, `vlc`, `ffmpeg`, `node`, `deno` or any other
   process for playback, extraction or decoding. Everything runs inside the `neiro` process.
   The **only** allowed child processes are this closed list:
   `xdg-open <url>` (M3 login; the "Support Neiro" button's fixed Kreosus address), `dpkg -S` / `rpm -qf` / `pacman -Qo` (M4 install-type detection),
   `pkexec` + `apt` / `dnf` / `rpm` / `pacman` / `install` (M4 updater, see below), and re-executing
   `neiro` itself for restart-after-update. Spawn them with `std::process::Command` /
   `tokio::process::Command` using absolute paths and separate argv entries — never through
   `sh -c` or string interpolation — and never from the UI thread. Adding anything else: ask first.
3. **Real-time audio callback is sacred.** Code that runs inside the `cpal` output callback must not:
   allocate or free (no `Vec::push`, `Box`, `String`, `format!`, `clone()` of heap types),
   lock (`Mutex`, `RwLock`, `RefCell` across threads, channels that may block or allocate),
   do I/O (files, network, logging, `println!`, `tracing`), or call into the UI.
   It only reads from the `rtrb` consumer, reads parameters from atomics / pre-allocated
   `crossbeam` structures, runs the DSP chain on pre-allocated buffers, and writes the output.
   New DSP parameters are published as atomics or swapped coefficient sets prepared off-thread.
4. **Never block the UI thread.** No network, disk I/O, decoding or colour quantization on the Slint
   event loop. Do the work on tokio / a worker thread and come back with
   `slint::invoke_from_event_loop` or a `Weak` handle's `upgrade_in_event_loop`.
5. **Errors.** `thiserror` enums per domain module (`audio::Error`, `ytm::Error`, `storage::Error`, …);
   `anyhow` only at application level (`main`, `app`, task boundaries). No `.unwrap()` outside tests
   (enforced: `clippy::unwrap_used = deny`). `.expect()` only for true invariants, with a message
   that says why it cannot fail. No `todo!()` / `unimplemented!()` / `dbg!()` (denied).
6. **No broken stubs.** Do not create empty modules, placeholder functions or "TODO: implement" files.
   A module exists once it has real code. Mock data is allowed only in clearly named `mock` modules
   and must be marked as mock in the UI when it stands in for live data (e.g. telemetry).
7. **`unsafe_code` is denied.** If a dependency integration truly needs `unsafe`, ask first and keep it
   in one small module with a `// SAFETY:` comment per block.
8. **No third-party artwork, lyrics or brand assets** in the repo. Mock covers are generated in code,
   mock artists/titles/lyrics are invented.

## Architecture

```
src/
  main.rs          logging, CLI (`neiro [--check-update] [FILE|URL]...`), start the UI
  shutdown.rs      the process-wide "closing" flag and bounded thread joins
  app/             UI controller (UI thread only): mod.rs (messages, tick, callbacks), playback.rs
                   (queue, engine, radio, lyrics), content.rs (home, explore, search, pages,
                   library), listing.rs (filter / sort of long track lists, pure), playlists.rs
                   (playlist memberships, "Add to playlists" and "New playlist" dialogs), account.rs (sign-in, likes), identity.rs (account name/avatar),
                   models.rs (tracks, Slint models), nav.rs (back / forward history, the mouse's side buttons),
                   covers.rs (artwork cache + download + decode), settings.rs (what is persisted),
                   session.rs (the playback session: saved while running, restored paused),
                   offline.rs (what is cached or kept offline, the audio limit), prefetch.rs
                   (background download worker), browser.rs (connecting a browser session for playlist changes),
                   system.rs (MPRIS state and commands, cache size), desktop.rs (tray, close to
                   tray, mini player), visualizer.rs (spectrum timer), sound.rs (equalizer and
                   effect edits, shared presets and their watcher, AutoEQ import),
                   update.rs (update check and dialog)
  ui/              Slint glue: generated bindings, theme engine, artwork sampling
  player/          playback queue (order, shuffle, repeat, peek-next, radio items kept apart) and
                   the play history — pure logic, no I/O
  audio/           engine.rs   Engine handle (UI) + mixer thread: gapless, crossfade, seek, devices
                   track.rs    per-track thread: open → decode → resample → chunk ring (epoch-stamped)
                   decode.rs   symphonia probe/decode, trimming, downmix; PcmSource trait
                   http.rs     reqwest range streamer (tokio) behind a blocking Read + Seek
                   resample.rs rubato FFT, fixed ratio, delay-compensated
                   dsp.rs      parameter sets (rtrb), biquad chain, preamp, effects, ramps, soft clip
                   fx/         compressor, tube warmth, reverb (ported from Kōon DSP)
                   shared.rs   the preset file format shared with Kōon DSP (pure)
                   spectrum.rs the visualizer's tap reader and FFT bands
                   output.rs   cpal device list/open + the real-time callback
                   timeline.rs read position → (track, position) mapping for the UI
                   eq.rs       EQ and effect settings, built-in presets
                   autoeq.rs   ParametricEQ.txt / FixedBandEQ.txt parser
                   test_synth.rs generated tones for tests only
  ytm/             api.rs      YtMusic facade used by app/
                   clients.rs  every InnerTube client profile and the OAuth client (one place)
                   innertube.rs transport, visitor id, bearer auth, retry on 401; the cookie-bearing
                               playlist writes
                   auth.rs     OAuth2 device flow, refresh, sign-out; the browser session and its
                               SAPISIDHASH header
                   download.rs (a whole stream, for caching ahead)
                   model.rs, parse.rs (WEB_REMIX, account menu), tv.rs (TV tiles and shelves),
                   personal.rs (signed-in rows from the library, pure logic), json.rs
                   lists.rs    reading the account's lists: part by part, one request for all who
                               ask the same, and the copies kept until sign-out
                   lyrics.rs   LRCLIB fallback and `.lrc` parser
                   stream.rs   stream URL resolver; solver.rs + solver_js/ sig / n solver (QuickJS)
  linux/           mpris.rs (MPRIS2), tray.rs (StatusNotifierItem), portal.rs (file chooser),
                   browser/ (a web browser's YouTube cookies: profiles, sqlite.rs read-only
                   database reader, chromium.rs decryption + keyring),
                   install.rs (install-type detection), update.rs (release check, download,
                   verify, install)
  storage/         paths.rs (XDG), private.rs (0600 JSON files), token.rs (OAuth file), db.rs (redb settings, playback session + writer threads),
                   cache.rs (size-bounded LRU: covers, audio, metadata), cache/tracks.rs (track
                   records, keep offline), blocks.rs (encrypted audio file format), presets.rs
                   (the shared preset folder)
ui/
  main.slint       AppWindow; re-exports globals Rust needs (incl. MaterialPalette)
  state.slint      shared structs + globals (AppState, PlayerState, EqState)
  components/      reusable widgets (nav rail, player bar, waveform seek, side drawer, EQ, shelves,
                   login and browser-session dialogs, mini player, spectrum…)
  views/           pages (home, explore, library, audio settings, album/playlist/artist detail)
                   and the Now Playing view
  icons/           SVG icons (Material Icons, Apache-2.0 — see ui/icons/LICENSE)
  vendor/material-1.1.0/   official Slint Material 3 library (MIT) — never edit; upgrade by replacing
translations/{tr,de}/LC_MESSAGES/neiro.po   Turkish and German catalogues (bundled at compile time)
packaging/         .desktop file, SVG icon, arch/PKGBUILD, build-packages.sh (deb, rpm, tar.gz),
                   install.sh / uninstall.sh (tarball: per-user, under ~/.local, no root)
.github/workflows/ release CI
```

Module dependencies point one way: `app → ui, player, audio, ytm, linux, storage`.
`audio`, `ytm`, `player`, `storage` never import `slint` or `ui`. `ui` may only import plain data
types from the domain modules.

### Threads

| Thread | Owns | May talk to |
|---|---|---|
| UI (Slint event loop, main thread) | `AppWindow`, models, `app::Controller` (`Rc<RefCell<…>>` is fine here), the visualizer's FFT (33 ms timer, microseconds a frame) | others only via channels / `invoke_from_event_loop`; network answers arrive as `app::Msg`, drained by the 100 ms tick |
| tokio runtime (M2+) | HTTP range streaming, InnerTube, LRCLIB, cover downloads (and their blurred backdrops), MPRIS, system tray, OAuth polling/refresh, update check/download, child processes (`pkexec` waits for the user) | UI via `invoke_from_event_loop`; decoder via channels |
| mixer thread `neiro-mixer` | cpal stream, sample- and parameter-ring producers, gapless/crossfade mixing, DSP coefficient preparation, device (re)opening | UI via event channel; tracks via their chunk rings + `TrackCtl` atomics |
| track threads `neiro-track` (one per current / preloaded track) | source open (may block on network), symphonia decode, resampling | fill their own chunk `rtrb`; events to the UI channel |
| cpal callback | — | sample- and parameter-ring consumers + atomics only, and the producer of the visualizer's tap ring (see constraint 3) |
| `neiro-solver` (one, big stack, started by the first challenge) | the QuickJS runtime, which keeps the prepared player loaded | fed jobs over a channel; answers back to tokio |
| short-lived workers | colour quantization for theming | UI via `invoke_from_event_loop` |
| `neiro-store` (two: settings, playback session) | writing to the database | fed snapshots by the UI over a channel; joined on exit |

## UI rules

- **Material 3 only:** use components from `@material` (`import { … } from "@material";`).
  Custom widgets must take colours from `MaterialPalette`, text styles from `MaterialTypography`,
  metrics from `MaterialStyleMetrics`, durations/easings from `MaterialAnimations`. No hard-coded hex
  colours in views (exception: generated cover art and fixed mood-tile accents).
- Known library quirk: `@material` `Slider` maps pixels to values without adding `minimum`, so it is
  only correct for ranges starting at 0. Use `components/eq_slider.slint` / `waveform_seek.slint`
  for other ranges.
- **Dynamic colour:** `MaterialPalette.schemes` (`in` property, whole `MaterialSchemes` struct) is the
  only way to recolour the library. `src/ui/theme.rs` builds schemes with `material-colors`
  (`Variant::Content`, from the artwork's extracted seed colour) and interpolates old → new over
  ~400 ms on a `slint::Timer`. Light/dark is chosen by `Palette.color-scheme` (Settings).
- **i18n:** every user-visible string in `.slint` is wrapped in `@tr("…")`; English is the source
  language. Add the Turkish and German entries to `translations/{tr,de}/LC_MESSAGES/neiro.po` in the
  same change (a test checks that both catalogues match the `@tr` strings; German addresses the user
  as "du"; no `msgctxt`: the build uses `DefaultTranslationContext::None`). Rust does not produce translated
  UI text; it passes data (numbers, names) and Slint formats the sentence. Language is switched at
  runtime with `slint::select_bundled_translation`.
- **Tooltips:** never set the `tooltip` property of an `@material` widget: its label is painted over by
  later siblings (the waveform) and cut off by clipping parents. Use `TipIconButton`,
  `TipFilledIconButton` or `TooltipArea` from `components/tooltip.slint`; `TooltipHost` in
  `main.slint` draws them (above the control, below at the window's top, `beside` in the nav rail).
- Accessibility: interactive custom widgets set `accessible-role`, `accessible-label` and actions.

### Slint pitfalls (learned in M1 — check these before debugging layouts)

- A component placed in a plain `Rectangle` (not a layout) gets its *preferred* size, not 100%.
  Views, drawer tabs and their top-level `ScrollView` set `width: 100%; height: 100%` explicitly.
- Never derive a layout child's `width` from `root.width` of the same layout (binding loop);
  use `min-width` / `max-width` / `horizontal-stretch`.
- `@material` widgets that change their own state (`FilterChip`, `IconButton { checkable: true }`,
  `Slider`, `Switch`, `TabBar`, `SegmentedButton`) overwrite one-way bindings when clicked.
  Either use a two-way binding (`<=>`) to the global, or a caller-owned widget
  (`components/chip.slint`, `LevelSlider`, `IconButton` with `checked` but *without* `checkable`).
- Inside a `for` header, `parent` is the outer element: name the element (`grid := …`) instead.
- Plurals need `@tr("{n} song" | "{n} songs" % count)`; `{n}` is only valid in plural form.
- `Path` scales its viewbox uniformly; to stretch, keep the viewbox aspect and use `transform-scale-x`.
- Interior wrapper layouts default to stretching; give fixed-size controls `horizontal-stretch: 0`.
- Expected build noise: "Set a 'background' or border to cast a drop shadow" warnings, one or so per
  use of the vendored `Elevation` component (`ui/vendor/…/elevation.slint`, also inside
  `PopupMenu`), which we do not edit.
- Long track lists use `components/track_list.slint`, which builds only the rows near the screen and
  reports them (`rows-shown`), so that only their artwork is fetched. Fill it through
  `long_tracks_model`, which changes only the rows that differ; a
  plain `for` over `TrackRow` instantiates every row.
- Generated bindings keep Slint field names (`MaterialScheme.surfaceTint` stays camelCase) and live in
  `src/ui/mod.rs`'s `generated` module, exempted from crate lints (it contains `unsafe` and `todo!`).
- `slint::set_xdg_app_id` needs the platform, i.e. call it after `AppWindow::new()` and before `run()`.
- (M2) A `Text`'s `preferred-width` is measured once and **not re-measured when its text changes
  later** (also through layouts: `width: layout.preferred-width` stays stale). Anything sized to
  text that changes at runtime must be recreated per value: see `TelemetryChip` in
  `telemetry_chip.slint` (a one-element `for` over the text).

## Decisions on record

| Topic | Decision | Why |
|---|---|---|
| Stream format | **M4A/AAC only**: itag 141 (256 kbps) if offered, else 140 (128 kbps), else 139, decoded by symphonia's own `isomp4` + `aac`. `opus-decoder` 0.1.1 **failed live CELT testing** (2026-12: panic "attempt to shift left with overflow" in `celt/vq.rs` on real YouTube frames, playback silent) and was removed. WebM/Opus streams are never picked, and Opus files do not play. No libopus / C. Do not reintroduce an Opus decoder without asking. | keeps the pure-Rust rule |
| Stream URLs | **Split clients**, all defined in `ytm/clients.rs`. `WEB_REMIX` for home/search/pages/radio/lyrics, `ANDROID_MUSIC` for timed lyrics only. `/player` stream URLs (owner decision, 2026-12-07): **signed in, the TV client + signature / `n` solver first** (Premium accounts get itag 141), with a visitor id and the `tcl` player script (`TV_PLAYER_PATH`, eight-digit `signatureTimestamp`, as yt-dlp does), checked with a one-byte range request; **signed out, or if that fails, `VISIONOS`** (needs a `visitorData` id; direct AAC 140, no cipher). A video whose account URL fails while playing is retried with `VISIONOS`. An account lookup still running after 1 s gets `VISIONOS` asked beside it (used only if the account's fails). URLs are kept in memory until shortly before `expire`, one lookup per video at a time, and the next queued song's is fetched as soon as the current one has opened. Do not try to generate BotGuard PO tokens. Expect YouTube to change rules. | checked 2026-12: WEB_REMIX audio needs a PO token, `ANDROID_VR` URLs answer 403 after the first KB, anonymous TV clients are refused. **The TV-first path has not been verified live** |
| Cipher solver | `yt-dlp/ejs` 0.9.0 vendored in `ytm/solver_js/` (Unlicense; bundles astring MIT, meriyah ISC), run with the player's whole script in embedded QuickJS (`rquickjs`); player + preprocessed solver cached under `~/.cache/neiro/player/<id>/`, and kept loaded in memory (loading it costs ~300 ms, a solve then almost nothing). Upgrade by replacing both files. | regex extraction breaks with every player update |
| Account (M3, owner decision) | The OAuth token is sent with the TV client (library, playlists, likes, streams, account name, Home and Explore), always with a visitor id, **and to nothing else**. `WEB_REMIX` and `ANDROID_MUSIC` never get it. It cannot change playlists (see "Browser session"). | live 2026-12-07: with this token `playlist/create` and `browse/edit_playlist` answer HTTP 400 (`FAILED_PRECONDITION`) to `TVHTML5`, `ANDROID_MUSIC`, `ANDROID` and `IOS`. Do not try further clients with it |
| Audio output | `cpal` with the `pipewire` and `realtime-dbus` features (falls back to ALSA). Needs `libpipewire-0.3-dev`, `libdbus-1-dev` + `libclang` at build time. f32 at **48 kHz** when the device offers it (PipeWire advertises 192 kHz as "default"), else the device's default rate. On PipeWire the stream asks for 2048 frames at 48 kHz (`node.latency`, within the server's limits). `Xrun`, `DeviceChanged` and `RealtimeDenied` from `cpal` do not rebuild the output. `cpal` sets no `media.role`. `realtime-dbus` (owner decision, 2026-12-16: the volume applet still caused crackles without it) has `cpal` ask rtkit over `libdbus` for real-time priority for its callback thread; a refusal only logs a warning. Packages recommend `rtkit`. **Not verified with rtkit running** | native PipeWire graph node; YouTube's AAC (44.1 kHz) is resampled by rubato |
| Progressive playback | Streams start while downloading. For MP4, `HttpSource` keeps the length from symphonia's probe, which would otherwise jump to the end of the file before reading its header. | start within the first requests' bytes |
| Audio pipeline (M2) | Track thread → per-track chunk ring → mixer → sample ring (0.5 s) → callback. DSP (preamp, EQ, tube, reverb, compressor, volume, soft clip) runs **in the callback** so EQ/volume react instantly; the mixer sends ready-made, fixed-size `Copy` parameter sets through an `rtrb` ring (the newest wins), and each output allocates the reverb's delay lines before its stream starts. Pause/volume are atomics set by the UI handle. Seek/skip flush via `discard_until` (callback drops stale frames, fades in). | constraint 3; responsive controls; no latency from the ring |
| Resampling (M2) | `rubato` `Fft` (fixed ratio) on the track thread, to the output rate; delay removed, tail flushed to the exact length. | quality + pure Rust |
| Demuxer quirks (M2) | symphonia 0.6: mkv has no per-track duration (use `MediaInfo`), shifts timestamps by `CodecDelay` instead of trimming (drop negative-pts frames), ignores `DiscardPadding` (cap output at the stated duration, **Matroska only**: fragmented MP4 without one global `sidx` states a length of 0 or of the first fragment); mkv and isomp4 cannot seek after EOF (reopen the source, `decode::seek_or_reopen`). | verified with ffmpeg-made WebM, AAC/M4A, Ogg |
| Test audio | `Source::Synth` (generated tones, `audio/test_synth.rs`) exists only under `cfg(test)`. The app plays `Source::Remote` (video id, URL resolved on the track thread), `Url` and `File`. | engine tests without network or media files |
| Storage | `redb` (pure Rust) rather than SQLite. | no C dependency |
| Caches (M4; audio reworked 2026-12-13, owner request) | `cache.redb` indexes one file per entry under `covers/` (200 MiB), `audio/` (2 GiB by default, 512 MiB to 10 GiB in Settings) and `metadata/` (32 MiB), least recently used evicted first. Metadata = Home (1 h), Explore and pages (6 h), lyrics (30 d), keyed by language; an expired answer still serves when the request fails. **Personal feeds are never cached there.** Exceptions (owner decisions): the account's lists and its Home, in `neiro.redb` (see "Library loading" and "Home loading"), its name and picture, and a record per cached or kept track (title, artists, album, artwork address, size, bitrate, plays, pinned, kept lists). Sign-out deletes all of these, and all cached audio, kept tracks too. A stream is cached only once downloaded completely; copies fetched with the account are keyed apart, and a signed-in account only replays those until it is known not to get Premium streams, or when no stream can be had. | replay and offline playback; no personal data left behind after sign-out |
| Audio cache files | 64 KiB blocks sealed with XChaCha20-Poly1305 (`storage/blocks.rs`); key in `$XDG_CONFIG_HOME/neiro/cache.key` (0600, made on first use). It detects damage and keeps copied files from being playable; it is no protection against whoever can read the home directory. Plain files of 0.1.4 are removed when first asked for. | owner request |
| Keep offline and prefetch | Kept tracks are never evicted or cleared, and may exceed the limit. Keeping a playlist, album, mix or the liked songs keeps the songs it lists then; later additions are not picked up. The worker (`app/prefetch.rs`) downloads the next 3 queued songs (Settings: Auto-Prefetch), then kept tracks that are missing, and drops a download the queue no longer wants. Kept and cached tracks are listed in Library → Offline, also signed out. **Downloading ahead and offline playback are not verified live** | owner request |
| Playback session (owner request, 2026-12-23) | `app/session.rs`: `PlaybackSessionState` (versioned, `serde(default)`) under `playback_session` in `neiro.redb`, the queue under `playback_queue`, both in one transaction; the queue is only rewritten when it changed. Compared on every tick: track, pause, seek, queue and panel changes are written at once, mere progress every 5 s, and once more on exit. Volume, mute and repeat stay in `settings`. Restored paused with **nothing loaded** (`Playback::unloaded`): no stream lookup, prefetch or radio until the user plays or seeks (a seek loads paused). The last 3 s of a song restart it. Files on the command line replace the queue, not the panels. Synced lyrics follow the position; unsynced ones keep their scroll as a fraction, since the two lyrics views differ in size. A restored song that does not open is not skipped. Signing out deletes the saved queue, and it is not saved again until something else is played. The database is mode `0600`. **Not verified live** with a YouTube stream | the app reopens as it was left; no expired URLs; no personal data left behind after sign-out |
| One instance holds storage (M4) | A second Neiro cannot lock the databases: it runs without saved settings, cache or automatic update checks. | redb takes an exclusive lock |
| MPRIS name (M4) | Ask whether `org.mpris.MediaPlayer2.neiro` is owned before claiming it; else use `.instance<pid>`. | zbus requests names with "replace existing", so a second instance silently stole the first one's media keys |
| Shared presets (0.1.6, owner request) | Neiro's profiles **are** Kōon DSP's: TOML in `koondsp/profiles/`, not JSON in a `presets/` folder, which Kōon DSP would never read. `audio/shared.rs` rewrites only `preamp_db`, `filters` and its own three effect tables and keeps everything else. The folder is scanned every 2 s on tokio (no watcher crate). A loaded, unedited preset follows its file; edits are written only by Save / Save as. Import never replaces another preset of the same name. 0.1.5's profiles (in `neiro.redb`) are moved there on the first start and dropped from the settings only once on disk. **Not verified against a running Kōon DSP** | one preset, both apps |
| Parametric EQ (0.1.6) | Ten bands (up to 32 from a shared preset), each with type, frequency, Q and gain; the panel offers peaking and the two shelves, and keeps the other types Kōon DSP has. An imported AutoEQ file fills the bands and stays editable. The master switch bypasses everything. The soft clipper after the volume is the clipping protection. | |
| Effects (0.1.6) | Compressor, tube warmth and reverb are ports of `koondsp-core` (same author, GPL-3.0-or-later) with the same parameter names, so a shared preset sounds alike. Order as there: preamp, EQ, tube, reverb, compressor. Keep them in step with Kōon DSP. | |
| Autoplay radio (0.1.6, owner request) | On by default. A lone song is followed by its `RDAMVM` radio; any other queue gets one (the queue's automix playlist if `next` named it, else the last song's radio) when 2 songs are left, unless it repeats. A running radio is extended at 5. Skips what is queued or among the last 50 played; 3 answers with nothing new end it. `PlayQueue` keeps appended items behind the rest, also when shuffled. "Clear radio queue" also stops additions until something else is played. There is no music-video / audio setting: a version pair always yields the album audio (ATV). **Not verified live** | |
| Renderer | Slint `renderer-skia` on `backend-winit` (Wayland + X11). Default features off. First build downloads prebuilt Skia. | GPU-accelerated, best text rendering |
| Theme default | Dark mode by default (music app), System/Light/Dark selectable. | YouTube Music look |
| Server text | Shelf titles, subtitles and errors come from InnerTube localized with `hl=tr` / `hl=de` / `hl=en` (`gl` from the system locale); switching language reloads the feeds. | |
| Login (M3) | **OAuth2 Device Flow** for the account. **Not WebKitGTK** or any embedded browser/WebView. See "Authentication" below. | no C/WebView dependency, no password ever touches Neiro |
| Browser session (owner decision, 2026-12-07; replaces the earlier "no browser cookies") | Optional, and **only for `playlist/create` and `browse/edit_playlist`**: they go to `WEB_REMIX` on `music.youtube.com` with the browser's `Cookie` header, `Authorization: SAPISIDHASH <ts>_<sha1("<ts> <sapisid> https://music.youtube.com")>` (`__Secure-3PAPISID`, else `SAPISID`), `Origin`, `X-Origin` and `X-Goog-AuthUser: 0`. `InnerTube::write_playlist` is the only code that sends cookies and takes a `PlaylistWrite`, not an endpoint name: keep it so. Signing in, reading, playback and likes stay as they were. See "Authentication". | Google refuses the OAuth token for playlist changes. **Not verified live** |
| Browser cookie import | On the user's request only: Firefox / LibreWolf / Waterfox `cookies.sqlite`, or Chrome / Chromium / Brave `Cookies` (native, Flatpak and Snap places), of the most recently used signed-in profile; only unexpired, unpartitioned cookies a browser would send to `music.youtube.com`. Read with Neiro's own read-only SQLite reader (with the `-wal` file). Chromium: `v10` fixed password, `v11` the Secret Service, then KWallet, over D-Bus; `v12` (portal key) is not supported. Test fixtures in `linux/browser/testdata/` hold invented data. | no SQLite C library. **Not verified against a real browser profile or keyring** |
| Personal Home / Explore (owner decision, 2026-12-07) | Signed in, the public `WEB_REMIX` Home / Explore is **never** shown, not even when the account's feed is empty or fails (error + retry, or an empty message). Home: quick picks and mixes from the `next` radios of liked songs, the newest likes and the playlists (`VLLM`, `FEplaylist_aggregation`), the newest like's `related` rows, then the TV rows (music from `FEwhat_to_watch`, and `FEtopics_music`). Explore: `related` rows of further likes, then `FEtopics_music`. The radio and related requests are anonymous (they carry liked video ids, no token) and nothing of these feeds is cached on disk, except the last Home (see "Home loading"). `FEmusic_home` gets HTTP 400 from the TV client: do not ask it. | the TV client's own recommendations are mostly not music. **The related rows and the TV music filter are not verified live** |
| Library loading (owner request, 2026-12-23) | `YtMusic::library` reads playlists and liked songs at the same time and hands on every part (`LibraryPart`, `Extent`): the saved copy, what has been read so far (spliced onto what is shown), the whole list. Pages do the same (`page_in_parts`). The last **complete** copies of the playlist tiles, the liked songs and the library's playlists are in the `personal` table of `neiro.redb`, written only when they changed; a list that broke off is never saved. Deleted on sign-out, on a new sign-in, on a revoked one and on a start without a sign-in; `Kept::epoch` keeps late answers of a former account out. `lists::Recent` shares each answer for 60 s and while it is being asked for (Home, library and badges want the same lists); a manual refresh, a like and a playlist change drop it. A queue started from a list still being read grows with it (`PlayQueue::grow`). Artwork arrives on a channel of its own. Tested against a local stand-in (`ytm/api/library_tests.rs`); **not verified live** | the library took one request after another, and showed nothing before the last |
| Home loading (owner request, 2026-12-23) | `YtMusic::home` hands on the saved copy, then each change while it is read (`Msg::FeedPart`), and answers with all of it. Signed in, each `personal::Source` (radios, likes, playlists, related, TV home, TV music) is asked for on its own and has its place; until it has answered in full its saved rows stand in, also when it fails. The rows are saved by source under `home` in the `personal` table, with their language, and go when the library's copies go; if no source answered, the saved copy stays on screen and is read anew when Home is next opened. Signed out, an expired copy is shown while the new one is read, else the first part at once. Opening Home reads it anew after an hour (`HOME_TTL`), without a spinner; a whole Home on screen is only replaced by a whole one. Radios and TV rows are shared with Explore through `lists::Recent`. `Controller::shelves_model` changes only the rows and tiles that differ; artwork: see "Artwork loading". Tested against the local stand-in (`ytm/api/home_tests.rs`); **not verified live** | Home was empty until its slowest request had been answered |
| Artwork loading (owner request, 2026-12-23; Explore, search and detail pages 2026-12-24) | Models are built with the artwork that is in memory; the rest is fetched when the UI reports it as on or near the screen (400 px): `rows-shown` (`TrackList`: liked, offline, detail, search), `shelf-shown` (`ShelfSection`: home, explore, detail, also sideways) and `cards-shown` (`CardGrid`: search). Only Home (3 rows of 8 tiles) and the liked and offline lists (24 rows) also fetch their start at once; Explore, which is read before it is opened, and detail pages do not. What is on screen is remembered per page, so that an update in place fetches what moved into view, and forgotten when Explore or a detail page is left. The library's playlist tiles and the queue still fetch all of theirs. **Not verified live** | an unopened Explore asked for every cover it has |
| Playlist memberships | Which playlists hold which songs (status badges, dialog ticks) is read with the account after the library loads and **kept in memory only**. Only the account's own `PL…` playlists count (not mixes, albums, automatic lists or playlists saved from others). "Own" is what `playlist/get_add_to_playlist` (TV client, asked about one liked video) offers; if it fails or names none, every `PL…` playlist counts. Edits go to `browse/edit_playlist` (see Browser session), one request per playlist; without a session the dialog shows the ticks read-only and offers to connect one. | what is saved of the lists is only for showing them early; no ownership mark is known in the library's tiles. **`get_add_to_playlist` is not verified live** |
| Playlist creation (owner request, 2026-12-07) | `playlist/create` with `title`, `privacyStatus` and, only if not empty, `description` (see Browser session); private unless chosen otherwise. A write is never repeated, so that no playlist is made twice. From "Add to playlists" only a title is asked, and the song is put in at once with `browse/edit_playlist`. A new playlist is listed from memory until YouTube's library lists it. | YouTube may not list a new playlist right away. **Not verified live** |
| Track list order | YouTube gives no "date added": the sort menu offers the listed order and its reverse, named "Recently added" / "Oldest first" only for the liked songs (listed newest first). Playing queues what the filtered, sorted list shows. | other playlists append at the end by default, so those names would be wrong there |
| Lyrics fallback (owner request, 2026-12-07) | When `ANDROID_MUSIC` has no synced lyrics, `GET lrclib.net/api/get` with `artist_name`, `track_name`, `duration` (then once more with the first artist and the title without "(Official Video)"). Synced beats plain; YouTube's plain beats LRCLIB's. YouTube songs only. `User-Agent: neiro/<version>`, no account data; answers are cached like other lyrics. | timed lyrics for songs YouTube has none for. **Not verified live** (`NEIRO_LIVE_LRCLIB="artist\|title\|secs" cargo test asks_lrclib -- --ignored --nocapture`). LRCLIB's docs ask for a project link in the `User-Agent`; none is sent |
| Visualizer | Shown only in the Now Playing view (owner request: not in the player bar). The callback pushes mono samples (after the EQ, **before** the volume) into an `rtrb` ring only while an atomic says someone watches; a new ring per output. The UI timer runs `realfft` (2048 points, 28 log bands) only while the bars are visible. | bars do not shrink with the volume; no cost when hidden |
| Tray and window (owner request, 2026-12-07) | `ksni` (StatusNotifierItem), off by default. The icon is drawn in code (`pixmap`, after the SVG: change both) and published without an icon name, which Plasma would prefer and show as "?" when not installed. The event loop is `run_event_loop_until_quit`; closing quits unless "close to tray" is on **and** the icon is registered. A hidden window with no tray is shown again. Menu labels come from the `TrayText` Slint global. On Wayland, hiding destroys the window and the backend does not re-apply size limits, hence `AppState.window-epoch`. | never leave Neiro running with no way back |
| Closing (owner request, 2026-12-08) | `Controller::quit` (window close, tray Quit, restart-after-update) sets the `shutdown` flag, pauses the output, hides the window, then ends the event loop; cleanup runs behind the hidden window. Waits are bounded: settings and session writes 500 ms each (they run at the same time), cache index 150 ms, mixer 100 ms, I/O runtime 150 ms (it drops all async work). No new cache writes while closing; no `tokio-util`. | closing must feel instant, also with a slow disk, network or audio server |
| Back and forward (owner request, 2026-12-24) | One `nav::History` for the detail page's Back button and the mouse's side buttons; the navigation rail counts as a visit, and a new place ends the way forward. Kept in memory only; a new sign-in and sign-out drop the detail pages from it. Search is part of Explore, not a place of its own; pages open at the top (scroll is not kept). winit reports Back / Forward on Wayland (`BTN_SIDE`/`BTN_BACK`, `BTN_EXTRA`/`BTN_FORWARD`) and X11 (8, 9), and Slint passes them on, but any `TouchArea` under the pointer grabs them. So `wire_side_buttons` takes just these two in Slint's winit event filter, before hit-testing (feature `unstable-winit-030`, hence the `~1.19.1` pin). They do nothing behind a dialog or in the mini player; Back closes Now Playing first. | works over cards, rows and text fields, and leaves clicks and drags alone |
| Mini player | The same window, resized to 420×120 (a second window would need its own copy of every Slint global). `always-on-top` is set, but Wayland has no protocol for it: there it only works through the compositor's window menu. | |
| Updates (M4) | Self-updater from GitHub Releases, installing the package format that owns the running binary via `pkexec` (never bare `sudo`). See "Packaging & self-updater" below. | one-click updates on every supported distro family |

## Authentication (M3)

- **Never** embed WebKitGTK, CEF, a WebView or any browser to log in to Google. Neiro never sees
  the user's Google password. The device flow below is the **only way to sign in**; the browser
  session further down is an optional extra for changing playlists.
- **OAuth2 Device Flow** (RFC 8628) in `src/ytm/auth.rs`:
  1. `POST https://oauth2.googleapis.com/device/code` with the YouTube TV / "TVs and Limited Input
     devices" OAuth `client_id` and scope `https://www.googleapis.com/auth/youtube`
     → `device_code`, `user_code`, `verification_url`, `expires_in`, `interval`.
  2. Poll `POST https://oauth2.googleapis.com/token` with
     `grant_type=urn:ietf:params:oauth:grant-type:device_code` every `interval` seconds on tokio.
     Handle `authorization_pending` (keep polling), `slow_down` (add 5 s to the interval),
     `access_denied` and `expired_token` (stop, show the error, allow a new attempt).
  3. Store `access_token`, `refresh_token`, expiry and scope in `AppPaths`' OAuth token file
     (`$XDG_CONFIG_HOME/neiro/oauth.json`), created with mode `0600` and written atomically
     (temp file + rename). Never log tokens, codes or the client secret (not even at `debug`).
  4. Attach `Authorization: Bearer <access_token>` to InnerTube requests of the TV client only.
     Refresh with
     `grant_type=refresh_token` shortly before expiry or on a 401, then retry once. If the refresh
     token is revoked (`invalid_grant`), delete the token file and return to the logged-out state.
  5. Logout deletes the token file (optionally revoking via `https://oauth2.googleapis.com/revoke`).
- **UX:** a Material 3 login dialog shows the `user_code` large and selectable (e.g. `ABCD-EFGH`),
  a "Copy & Open google.com/device" button, a progress indicator while polling, the remaining time,
  and Cancel. The button copies the code to the clipboard (in Slint: a read-only `TextInput`'s
  `select-all()` + `copy()`, no extra crate) and runs `xdg-open <verification_url>` off the UI
  thread. All strings `@tr` + Turkish, as usual.
- **Browser session** (`BrowserCookie` / `BrowserSession` in `ytm/auth.rs`, playlist changes only):
  imported from a browser (`linux/browser/`) or pasted as a `Cookie` header; it needs
  `__Secure-3PAPISID` or `SAPISID`. Offered under EQ & Audio → Playlist editing and inside both
  playlist dialogs, only while signed in. Deleted on sign-out, on a new sign-in, on a start that finds
  no sign-in, and by "Disconnect". Never log cookies or the `SAPISIDHASH` (refusals are logged with them blanked);
  never send them anywhere else, and never cache or copy the browser's database. A 401 marks it
  expired until it is connected again. **Known limits:** it is the browser's *first* account
  (`X-Goog-AuthUser: 0`, no brand-channel `X-Goog-PageId`), and nothing checks that it is the same
  account as the OAuth one (checking would send the cookies to another endpoint); Google may rotate
  or revoke the cookies at any time.
- Keep the OAuth client ID/secret and the InnerTube clients that the bearer token is sent with in
  one place (`ytm/clients.rs`). The YouTube-on-TV credentials are used with the TV client (see
  "Account" under Decisions). **Known risk:** Google may reject them or the TV client at any time.
  If so, stop and ask the owner; do not fall back to cookies (beyond the playlist writes above) or a
  WebView without asking.

## Packaging & self-updater (M4)

**Release CI** (`.github/workflows/release.yml`, triggered by a `v*` tag matching the version in
`Cargo.toml`) builds x86_64 and publishes four packages plus a `SHA256SUMS` file (for people
downloading by hand; the updater uses the API's `digest`) on a GitHub Release of
`github.com/egehansimarikk/Neiro`. Package names are fixed, because the updater matches on them:

| Format | Asset name | Built with | Targets |
|---|---|---|---|
| Debian | `neiro_<ver>_amd64.deb` | `cargo-deb` | Debian / Ubuntu / PikaOS |
| RPM | `neiro-<ver>-1.x86_64.rpm` | `cargo-generate-rpm` | Fedora / openSUSE |
| Arch | `neiro-<ver>-1-x86_64.pkg.tar.zst` | `makepkg` in an `archlinux` container, `packaging/arch/PKGBUILD` | Arch / CachyOS |
| Portable | `neiro-<ver>-x86_64.tar.gz` | CI script | anything else: `neiro` binary + `.desktop` + SVG icon + `install.sh` / `uninstall.sh` |

- Packages install `/usr/bin/neiro`, `/usr/share/applications/io.github.egehansimarikk.Neiro.desktop`,
  `/usr/share/icons/hicolor/scalable/apps/io.github.egehansimarikk.Neiro.svg` and
  `/usr/share/metainfo/io.github.egehansimarikk.Neiro.metainfo.xml`. Declare runtime
  deps: PipeWire client library, `libdbus`, `polkit` (for `pkexec`) and `xdg-utils` (for `xdg-open`);
  recommend `rtkit` (real-time audio priority).
- Build `.deb` / `.rpm` / `.tar.gz` (`packaging/build-packages.sh`) on **`ubuntu-24.04`**, so the
  glibc requirement stays low (2.39). Not 22.04: it ships PipeWire 0.3.48 and `cpal`'s bindings do not
  compile below 0.3.53 (verified 2026-12). CI needs `libpipewire-0.3-dev`, `libdbus-1-dev` +
  `libclang` (see Audio output).
- Licence metadata in every package: `GPL-3.0-only`; ship `LICENSE` in the tarball and as
  `/usr/share/licenses/neiro/LICENSE`.

**Install-type detection** (`src/linux/`, on tokio, once per update check):
take `std::env::current_exe()` (strip a trailing ` (deleted)` that the kernel adds after the file
is replaced), then try in this order, using a tool only if its absolute path exists:
`/usr/bin/dpkg -S <exe>` → deb; `/usr/bin/rpm -qf <exe>` → rpm; `/usr/bin/pacman -Qo <exe>` → arch.
Success means exit status 0 *and* the owning package is named `neiro`. If another package owns the
binary (a distro or AUR build with a different name), disable self-update and show "managed by your
package manager". If no package manager owns it → portable `.tar.gz`.

**Update check + download:**
- `GET https://api.github.com/repos/egehansimarikk/Neiro/releases/latest` with
  `User-Agent: neiro/<version>` and no personal data. Unauthenticated limit is 60/h: check
  automatically at most once per start and per day. Only the user can check sooner (see below). Compare `tag_name` (`vX.Y.Z`) with `CARGO_PKG_VERSION` (semver);
  ignore drafts and prereleases.
- Material 3 update dialog: version, release notes (`body`), Update / Later, and a determinate
  progress bar while the matching asset is streamed to `$XDG_CACHE_HOME/neiro/updates/`
  (`.part` file, renamed when complete). Download **only** the asset for the detected format.
- Verify the download's SHA-256 against the asset's `digest` field from the API before
  installing. If it does not match, delete the file and report the error.

**Install (graphical password via Polkit):**
- **Never** call bare `sudo`: with no TTY it fails at once. Use `pkexec`, which shows the desktop's
  Polkit password dialog and **blocks until the user answers**. Await it on tokio, never the UI
  thread, and keep the dialog in an "Installing… waiting for authorisation" state.
  - deb: `pkexec /usr/bin/apt install -y /abs/path/neiro_<ver>_amd64.deb`
  - rpm: `pkexec /usr/bin/dnf install -y /abs/path/neiro-<ver>.rpm`; if `dnf` is absent,
    `pkexec /usr/bin/rpm -Uvh /abs/path/…rpm`
  - arch: `pkexec /usr/bin/pacman -U --noconfirm /abs/path/neiro-<ver>.pkg.tar.zst`
  - tar.gz: extract in-process with the pure-Rust `flate2` + `tar` crates (no `tar` binary) into the
    updates dir. If the binary's directory is writable by the user: write `.neiro.new` beside it,
    `chmod 755`, fsync, then `rename` it over the running binary (atomic). If it is not writable:
    `pkexec /usr/bin/install -m 0755 <staged> <exe>`.
- `pkexec` exit 126 = the user dismissed the dialog (back to the dialog, no error). Exit 127 = not
  authorised or no Polkit agent: show the error and the exact command to run manually.
- `pkexec` is run with `--disable-internal-agent`: with no desktop agent it must fail (127), not
  prompt on a terminal.
- On success, offer a one-click **Restart**: quit the event loop, close everything, then `main` spawns
  the binary's path (captured at startup) with the same args, so the new process finds the database
  lock and bus name free. Delete the downloaded files after a successful install.
- A release found by a check is remembered, so "Later" can be undone from Settings without another
  request.
- Manual checks (owner decision, 2026-12-07): "Check for updates" under EQ & Audio → About & updates,
  and `--check-update` at startup, skip the daily cooldown. One check runs at a time. A failed manual
  check leaves the remembered release and time alone.
- **Known limit:** the checksum comes over the same TLS connection as the release, so it catches
  corrupted downloads, not someone who can intercept that connection (e.g. a TLS-inspecting proxy
  whose root the system trusts). Releases are not signed.

## Dependency pins

Current (M1–M3): `slint` / `slint-build` ~1.19.1 (MSRV 1.95; `unstable-winit-030`), `material-colors` 0.5.0 (`quantize`),
`thiserror` 2, `anyhow` 1, `tracing` 0.1, `tracing-subscriber` 0.3, `symphonia` 0.6.1 (default
features + `isomp4`, `aac`, `mp3`), `cpal` 0.18.2 (`pipewire`), `rtrb` 0.4.1,
`crossbeam` 0.8.5, `biquad` 0.6.0, `rubato` 5.1.0 + `audioadapter-buffers` 5.2, `reqwest` 0.13.5
(`rustls`, `stream`, `form`, `query`, `gzip`), `tokio` 1.54 (`rt-multi-thread`, `net`, `time`, `sync`,
`process`), `serde` / `serde_json` 1, `rquickjs` 0.15.0 (compiles QuickJS, C, with the system compiler),
`image` 0.25 (`jpeg`, `png`, `webp`).
Note: reqwest's `rustls` feature uses the `aws-lc-rs` crypto provider, which compiles C (aws-lc)
with the system C compiler. Accepted as part of the planned `reqwest (rustls)` choice.

M4: `mpris-server` 0.11.0 (`tokio`; brings zbus 6), `futures-util` 0.3 (signal streams), `redb` 5.0.1,
`semver` 1, `sha2` 0.11, `flate2` 1.1 (default pure-Rust `miniz_oxide` backend), `tar` 0.4 (no default
features); `tokio` also has `fs`, `io-util`. CI-only tools (not crate deps): `cargo-deb`,
`cargo-generate-rpm`.
After M4: `ksni` 0.3.8 (Unlicense, `tokio`; brings zbus 5 beside MPRIS's zbus 6), `realfft` 3.5
(already used by `rubato`); for the browser session `sha1` 0.11, `aes` 0.9, `cbc` 0.2, `pbkdf2` 0.13;
for the audio cache `chacha20poly1305` 0.10; for the shared presets `toml` 1.2.
`cpal`'s `realtime-dbus` links the C library `libdbus` (through `audio_thread_priority`, MPL-2.0);
accepted by the owner (2026-12-16).
Add a dependency only in the milestone that uses it. Prefer pure-Rust crates; ask before adding
anything that links a C library not listed here.

Licences: Neiro is **`GPL-3.0-only`** (`LICENSE`, `license` in `Cargo.toml`; use that exact SPDX id
in `.deb` / `.rpm` / PKGBUILD metadata). Slint is used under its GPL-3.0-only option, so no
"About Slint" royalty-free attribution is required. Every new dependency must be GPL-3.0-compatible
(MIT, Apache-2.0, BSD, MPL-2.0, ISC, Zlib, LGPL… are fine); ask before adding anything else.

## Verification (run after every change, all must pass)

```sh
cargo fmt --check
cargo check
cargo clippy --all-targets -- -D warnings
cargo test
```
For UI changes also `cargo run` and look at the window (logs: `RUST_LOG=neiro=debug`).

**Live YouTube checks are run by the owner (owner decision, 2026-12).** Claude sends no stream
requests (no `/player` calls, no googlevideo downloads): do not run the live stream test and do not
play YouTube tracks. Write offline tests with invented fixtures. Opt-in checks:
- `NEIRO_LIVE=<video id> cargo test resolves_and_reads_a_live_stream -- --ignored --nocapture`
- `NEIRO_TEST_PLAYER_JS=<base.js> cargo test solves_a_real_player -- --ignored` (offline)
- `NEIRO_TEST_RESPONSES=<dir> cargo test parses_saved_responses -- --ignored` (offline)
- `NEIRO_DUMP_TV=<dir> cargo run` saves signed-in TV responses (personal data: never commit them)
Milestones are only "done" when all of the above pass and nothing is stubbed.

## Milestones

- [x] **M1 Foundation & UI shell** — Cargo, CLAUDE.md, Slint Material 3 shell, collapsible rail,
      home/explore/library/audio pages, player bar with waveform seek, side drawer
      (now playing / synced lyrics / queue / EQ), dynamic artwork theming with transitions,
      mock playback, Turkish/English.
- [x] **M2 Audio engine** — reqwest range streamer, per-track decode threads, symphonia
      (AAC/MP3/FLAC/Vorbis; Opus dropped after M4, see Decisions), rubato resampling, 10-band biquad EQ + preamp + soft
      clip in the callback, gapless playback + crossfade (0–12 s), seek, cpal/PipeWire output with
      device selection and hot-plug rescan, real telemetry (codec, rates, bitrate, buffer,
      underruns), `neiro [FILE|URL]...`. Media test: `NEIRO_TEST_MEDIA=a.webm,b.m4a,http://…
      cargo test decodes_media_files -- --ignored` (stereo 1 kHz sines made with ffmpeg).
- [x] **M3 InnerTube + cipher + login** — WEB_REMIX browse/search/playlist/lyrics, OAuth2 Device
      Flow login dialog + bearer auth + token refresh (see Authentication), split-client stream
      URLs, rquickjs solver with cache; mock catalogue removed. Owner verified playback, sign-in,
      library and likes live (2026-12-07).
- [x] **M4 Linux polish + distribution** — MPRIS2, redb settings/EQ, LRU covers cache, audio
      cache on disk, desktop entry + SVG icon, AutoEQ import, release CI for deb/rpm/pkg.tar.zst/tar.gz,
      install-type detection, GitHub self-updater with `pkexec` install + restart
      (see Packaging & self-updater). Marked complete by the owner (2026-12-07). **Not yet exercised:**
      the release workflow and its packages (first `v*` tag), an in-app update, the AutoEQ file
      picker, audio replay from cache with live tracks, and the desktop's media widget / media keys.
