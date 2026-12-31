//! UI controller. Lives on the UI thread only: owns the window handle, the tracks and models,
//! the play queue and the audio engine handle, and keeps the Slint globals in sync with them.
//!
//! Network work runs on the I/O runtime and answers with a [`Msg`], handled on the next tick.

mod account;
mod browser;
mod content;
mod covers;
mod desktop;
mod identity;
mod listing;
mod models;
mod nav;
mod offline;
mod playback;
mod playlists;
mod prefetch;
mod session;
mod settings;
mod sound;
mod system;
#[cfg(target_os = "linux")]
mod update;
mod visualizer;

#[cfg(target_os = "linux")]
use {
    self::update::{Checked, UpdateFailure, UpdateFlow},
    crate::linux::update::Outcome,
};

use std::{
    cell::RefCell,
    collections::HashSet,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use crossbeam::channel::{self, Receiver, Sender};
use slint::{
    ComponentHandle, SharedString, Timer, TimerMode,
    winit_030::{EventResult, WinitWindowAccessor},
};
use tokio::runtime::Handle;

use crate::{
    audio::{
        Engine, Source,
        eq::{MAX_GAIN_DB, MIN_GAIN_DB, Profile},
    },
    platform::{
        media::{self, Controls},
        tray::{self, Tray},
    },
    shutdown,
    storage::{AppPaths, Cache, Store, TrackRecord, Writer, presets::PresetDir},
    ui::{
        AppState, AppWindow, AuthState, BrowserState, EffectParam, EqState, LoadState, NoticeKind,
        Page, PlayerState, PlaylistState, SearchFilter, ShelfData, UpdateState, artwork::Artwork,
        theme::ThemeEngine,
    },
    ytm::{
        self, LibraryPart, Locale, YtMusic,
        auth::DeviceCode,
        lists::Extent,
        model::{Account, Feed, Item, Lyrics, Radio, Song},
    },
};

use self::{
    account::{SignIn, SignInFailure},
    browser::BrowserFlow,
    content::{Content, FeedKind},
    covers::Covers,
    desktop::Desktop,
    identity::Identity,
    models::{Bound, External, Tracks},
    nav::SideButton,
    offline::Offline,
    playback::Playback,
    playlists::{Created, Playlists},
    session::{PlaybackSessionState, Session},
    settings::Settings,
    sound::{Listed, Sound},
    visualizer::Visualizer,
};

/// Who asked for a check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    /// Every start: GitHub is only asked if a day has passed since the last time.
    Automatic,
    /// The button in Settings.
    #[cfg(target_os = "linux")]
    Button,
    /// `--check-update`.
    CommandLine,
}

/// UI refresh rate for position, events and answers from the network.
const TICK: Duration = Duration::from_millis(100);
/// How long closing waits for the cache index, and for blocking work on the I/O runtime.
const CACHE_FLUSH_LIMIT: Duration = Duration::from_millis(150);
const RUNTIME_GRACE: Duration = Duration::from_millis(150);
/// How long an error message stays on screen.
const NOTICE_TIME: Duration = Duration::from_secs(6);
/// The languages Neiro speaks, in the order of Settings → Language (whose index 0 = system).
const LANGUAGES: [&str; 3] = ["en", "tr", "de"];

/// Wayland `app_id` / X11 WM_CLASS; matches `io.github.egehansimarikk.Neiro.desktop`.
#[cfg(target_os = "linux")]
const APP_ID: &str = "io.github.egehansimarikk.Neiro";

/// An answer from the I/O runtime.
enum Msg {
    /// The saved copy of a feed, or what has been read of it so far.
    FeedPart {
        generation: u64,
        feed: Feed,
        extent: Extent,
    },
    Feed {
        kind: FeedKind,
        generation: u64,
        result: Result<Feed, String>,
    },
    Search {
        generation: u64,
        result: Result<Vec<Item>, String>,
    },
    /// (A part of) a page.
    Detail {
        generation: u64,
        id: String,
        page: ytm::model::Page,
        extent: Extent,
    },
    DetailDone {
        generation: u64,
        id: String,
        result: Result<(), String>,
    },
    /// Songs of a tile that should start playing.
    Collection {
        generation: u64,
        shuffle: bool,
        radio_after: bool,
        result: Result<Radio, String>,
    },
    /// Songs to add to the queue.
    Radio {
        request: u64,
        result: Result<Radio, String>,
    },
    Lyrics {
        video_id: String,
        lyrics: Option<Lyrics>,
    },
    Cover {
        url: String,
        art: Option<Artwork>,
    },
    /// (A part of) the playlists or the liked songs.
    Library {
        generation: u64,
        part: LibraryPart,
    },
    LibraryDone {
        generation: u64,
        playlists: Result<(), String>,
        liked: Result<(), String>,
    },
    /// What one of the account's playlists holds; `None` if it could not be read.
    PlaylistVideos {
        generation: u64,
        id: String,
        videos: Option<HashSet<String>>,
    },
    /// A song was put into a playlist, or taken out.
    PlaylistSaved {
        id: String,
        video_id: String,
        add: bool,
        result: Result<(), String>,
    },
    /// A new playlist was asked for.
    PlaylistCreated {
        request: u64,
        result: Result<Created, String>,
    },
    Liked {
        video_id: String,
        liked: bool,
        result: Result<(), String>,
    },
    Restored(bool),
    DeviceCode {
        generation: u64,
        code: Box<DeviceCode>,
    },
    SignInDone {
        generation: u64,
        result: Result<(), SignInFailure>,
    },
    SignedOut,
    /// A browser session was asked for.
    BrowserConnected {
        generation: u64,
        result: Result<(), browser::Failure>,
    },
    BrowserDisconnected,
    /// Name and picture of whoever is signed in.
    Account {
        generation: u64,
        account: Account,
    },
    /// `false`: nothing was chosen.
    /// Something the media controls asked for.
    Media(media::Command),
    Tray(tray::Event),
    ImportDone(Option<(Profile, Vec<Listed>)>),
    /// The shared presets as they are now.
    Presets(Vec<Listed>),
    PresetSaved {
        name: String,
        presets: Vec<Listed>,
    },
    /// The old profiles are shared presets now; some under another name.
    PresetsMigrated(Vec<(String, String)>),
    CacheSize(u64),
    /// Tracks were stored, evicted, pinned or unpinned: look again.
    CacheChanged,
    /// What the cache index says, and the bytes the caches take.
    Offline {
        records: Vec<TrackRecord>,
        bytes: u64,
    },
    /// The songs of a list that is to be kept offline.
    ListToKeep {
        epoch: u64,
        id: String,
        result: Result<Vec<Song>, String>,
    },
    /// Show a notice.
    Failed(NoticeKind, String),
    #[cfg(target_os = "linux")]
    UpdateChecked(Checked),
    #[cfg(target_os = "linux")]
    UpdateProgress(f32),
    #[cfg(target_os = "linux")]
    UpdateInstalling,
    #[cfg(target_os = "linux")]
    UpdateDone(Result<Outcome, UpdateFailure>),
}

struct Controller {
    window: slint::Weak<AppWindow>,
    runtime: Handle,
    yt: Arc<YtMusic>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    /// Artwork comes separately: hundreds of pictures must not hold up an answer.
    art_rx: Receiver<Msg>,
    tracks: Tracks,
    bound: Bound,
    covers: Covers,
    player: Playback,
    content: Content,
    sign_in: SignIn,
    /// Connecting a browser session, for changing playlists.
    browser: BrowserFlow,
    identity: Identity,
    /// Video ids of the account's liked songs.
    liked: HashSet<String>,
    /// The account's playlists, what is in them, and the dialog that changes it.
    playlists: Playlists,
    theme: ThemeEngine,
    dynamic_color: bool,
    /// The settings as last handed to the storage thread.
    saved: Settings,
    writer: Option<Writer<Settings>>,
    /// Saving what plays, for the next start.
    session: Session,
    cache: Option<Cache>,
    offline: Offline,
    media: Controls,
    /// The tray icon and the window's modes.
    desktop: Desktop,
    visualizer: Visualizer,
    /// The equalizer panel and the shared presets.
    sound: Sound,
    /// EQ profiles of 0.1.5 and earlier that have not been moved to the shared presets yet.
    legacy_profiles: Vec<Profile>,
    #[cfg(target_os = "linux")]
    update: UpdateFlow,
    notice_until: Option<Instant>,
    started: Instant,
}

/// Storage that is missing (another Neiro holds it, or the disk is unwritable) only costs memory
/// of settings and the cache; the app still runs.
fn open_storage(paths: &AppPaths) -> (Option<Arc<Store>>, Option<Cache>) {
    let store = Store::open(&paths.database_file())
        .inspect_err(|err| tracing::warn!(?err, "settings will not be saved"))
        .ok()
        .map(Arc::new);
    let cache = Cache::open(&paths.cache_index_file(), &paths.cache_dir)
        .inspect_err(|err| tracing::warn!(?err, "running without a disk cache"))
        .ok();
    (store, cache)
}

/// `open` are files / URLs from the command line: they are queued and start playing. `exe` is the
/// binary an update would replace, `check` how to look for one at startup. Returns whether to start
/// it again (after an update).
pub fn run(
    open: Vec<Source>,
    paths: &AppPaths,
    #[cfg(target_os = "linux")] exe: Option<std::path::PathBuf>,
    check: Trigger,
) -> anyhow::Result<bool> {
    // All network traffic runs here; the UI thread never waits on it.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("neiro-io")
        .enable_all()
        .build()
        .context("could not start the I/O runtime")?;
    let (store, cache) = open_storage(paths);
    // Read before the event loop starts, so nothing is waiting on the disk.
    let mut saved: Settings = store
        .as_ref()
        .and_then(|store| store.get(settings::KEY).ok().flatten())
        .unwrap_or_default();
    saved.sanitize();
    let last_session = store.as_deref().and_then(PlaybackSessionState::load);
    let language = saved.language;
    // Asking for an update by hand is asking to see the answer.
    let start_hidden = saved.tray && saved.start_minimized && check != Trigger::CommandLine;

    let engine = Engine::start(runtime.handle().clone()).context("could not start audio")?;
    let yt = YtMusic::new(paths, locale_for(language), cache.clone(), store.clone())
        .context("could not set up YouTube Music")?;

    let window = AppWindow::new().context("failed to create the main window")?;
    // Needs the platform (created with the first window) and must happen before the window is shown.
    #[cfg(target_os = "linux")]
    slint::set_xdg_app_id(APP_ID).context("could not set the Wayland app id")?;
    #[cfg(target_os = "windows")]
    {
        window.global::<AppState>().set_windows(true);
        window
            .global::<UpdateState>()
            .set_current_version(env!("CARGO_PKG_VERSION").into());
    }
    let writer = match &store {
        Some(store) => Some(
            Writer::start(Arc::clone(store), settings::KEY)
                .context("could not start the storage thread")?,
        ),
        None => None,
    };
    let session_writer = match &store {
        Some(store) => {
            Some(session::writer(Arc::clone(store)).context("could not start the storage thread")?)
        }
        None => None,
    };
    let controller = Rc::new(RefCell::new(Controller::new(
        &window,
        runtime.handle().clone(),
        engine,
        Arc::new(yt),
        saved,
        writer,
        cache,
        #[cfg(target_os = "linux")]
        UpdateFlow::new(paths.updates_dir(), exe, store),
        PresetDir::new(paths.shared_presets_dir.clone()),
        Session::new(session_writer),
    )?));

    wire_callbacks(&window, &controller);
    wire_side_buttons(&window);
    {
        let controller = Rc::clone(&controller);
        window.window().on_close_requested(move || {
            use slint::CloseRequestResponse::{HideWindow, KeepWindowShown};
            // Busy: ignore this request rather than quit on a guess.
            let Ok(controller) = controller.try_borrow() else {
                return KeepWindowShown;
            };
            if !controller.closes_to_tray() {
                controller.quit();
            }
            HideWindow
        });
    }
    apply_language(language);
    controller.borrow_mut().start(&window, open, last_session);
    #[cfg(target_os = "linux")]
    controller.borrow_mut().start_update_check(check);

    // Drive position, engine events and network answers. Kept alive until `run` returns.
    let ticker = Timer::default();
    {
        let controller = Rc::clone(&controller);
        ticker.start(TimerMode::Repeated, TICK, move || {
            if let Ok(mut c) = controller.try_borrow_mut() {
                c.tick();
            }
        });
    }

    if !start_hidden {
        window.show().context("could not show the window")?;
    }
    // Not `window.run()`: hiding into the tray must not end the loop.
    slint::run_event_loop_until_quit().context("the UI event loop failed")?;
    let closing = Instant::now();
    // Also reached without `Controller::quit` (the compositor went away).
    shutdown::begin();
    if let Err(err) = window.hide() {
        tracing::debug!(%err, "could not hide the window");
    }

    let restart = {
        let mut c = controller.borrow_mut();
        c.shutdown();
        #[cfg(target_os = "linux")]
        {
            c.update.restart
        }
        #[cfg(target_os = "windows")]
        {
            false
        }
    };
    // Release the callbacks' references so the engine shuts down before the I/O runtime.
    drop(ticker);
    drop(window);
    drop(controller);
    // Requests, downloads and prefetches are dropped where they await. Blocking work (a DNS
    // lookup, a file being written) gets a moment; every file of ours is replaced atomically.
    runtime.shutdown_timeout(RUNTIME_GRACE);
    tracing::debug!(elapsed = ?closing.elapsed(), "closed");
    Ok(restart)
}

impl Controller {
    #[allow(clippy::too_many_arguments)] // Constructed in one place, from parts built there.
    fn new(
        window: &AppWindow,
        runtime: Handle,
        engine: Engine,
        yt: Arc<YtMusic>,
        saved: Settings,
        writer: Option<Writer<Settings>>,
        cache: Option<Cache>,
        #[cfg(target_os = "linux")] update: UpdateFlow,
        presets: PresetDir,
        session: Session,
    ) -> anyhow::Result<Self> {
        let (tx, rx) = channel::unbounded();
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64);
        let (art_tx, art_rx) = channel::unbounded();
        let covers = Covers::new(runtime.clone(), art_tx, cache.clone())
            .context("could not set up artwork downloads")?;
        let commands = tx.clone();
        let media = Controls::start(
            #[cfg(target_os = "linux")]
            &runtime,
            #[cfg(target_os = "windows")]
            window.as_weak(),
            move |command| {
                // The receiver only disappears when the app is closing.
                let _ = commands.send(Msg::Media(command));
            },
        );
        let icon = tx.clone();
        let tray = Tray::start(&runtime, move |event| {
            // The receiver only disappears when the app is closing.
            let _ = icon.send(Msg::Tray(event));
        });
        let offline = Offline::start(&runtime, &yt, &tx, cache.as_ref());
        Ok(Self {
            offline,
            window: window.as_weak(),
            runtime,
            yt,
            tx,
            rx,
            art_rx,
            tracks: Tracks::default(),
            bound: Bound::default(),
            covers,
            player: Playback::new(engine, saved.volume, seed),
            content: Content::default(),
            sign_in: SignIn::default(),
            browser: BrowserFlow::default(),
            identity: Identity::default(),
            liked: HashSet::new(),
            playlists: Playlists::default(),
            theme: ThemeEngine::new(window),
            dynamic_color: true,
            saved,
            writer,
            session,
            cache,
            media,
            desktop: Desktop::new(tray),
            visualizer: Visualizer::new(window),
            sound: Sound::new(presets),
            legacy_profiles: Vec::new(),
            #[cfg(target_os = "linux")]
            update,
            notice_until: None,
            started: Instant::now(),
        })
    }

    fn window(&self) -> Option<AppWindow> {
        self.window.upgrade()
    }

    /// Run `work` on the I/O runtime; its message is handled on the UI thread.
    fn spawn(&self, work: impl Future<Output = Msg> + Send + 'static) {
        let tx = self.tx.clone();
        self.runtime.spawn(async move {
            // The receiver only disappears when the app is closing.
            let _ = tx.send(work.await);
        });
    }

    fn start(
        &mut self,
        window: &AppWindow,
        open: Vec<Source>,
        last_session: Option<PlaybackSessionState>,
    ) {
        self.theme.set_brand_now();
        self.apply_settings(window);
        self.request_offline();
        self.refresh_devices(window);

        let eq = window.global::<EqState>();
        eq.set_min_gain(MIN_GAIN_DB);
        eq.set_max_gain(MAX_GAIN_DB);
        self.refresh_eq(window);
        self.watch_presets();

        // Home is asked for once the saved sign-in is known, so it is asked only once.
        window
            .global::<AppState>()
            .set_home_state(LoadState::Loading);
        self.restore_session();

        let files: Vec<usize> = open
            .into_iter()
            .map(|source| {
                self.tracks.add_external(External {
                    title: source.display_name(),
                    artist: String::new(),
                    duration: None,
                    source,
                })
            })
            .collect();
        if let Some(state) = last_session {
            self.restore_playback(window, state, files.is_empty());
        }
        if files.is_empty() {
            self.refresh_player();
        } else {
            self.play_indices(files, Some(0));
        }
    }

    fn tick(&mut self) {
        // Bounded, so a burst cannot stall the frame.
        for _ in 0..64 {
            let Ok(msg) = self.rx.try_recv() else { break };
            self.handle(msg);
        }
        for _ in 0..64 {
            let Ok(msg) = self.art_rx.try_recv() else {
                break;
            };
            self.handle(msg);
        }
        self.tick_engine();
        self.tick_search();
        self.tick_sign_in();
        self.sync_media();
        self.sync_desktop();
        self.sync_visualizer();
        self.sync_offline();
        self.save_settings();
        self.save_playback(false);
        if self.notice_until.is_some_and(|t| t <= Instant::now()) {
            self.notice_until = None;
            if let Some(w) = self.window() {
                w.global::<AppState>().set_notice(NoticeKind::None);
            }
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::FeedPart {
                generation,
                feed,
                extent,
            } => self.on_home_part(generation, feed, extent),
            Msg::Feed {
                kind,
                generation,
                result,
            } => self.on_feed(kind, generation, result),
            Msg::Search { generation, result } => self.on_search(generation, result),
            Msg::Detail {
                generation,
                id,
                page,
                extent,
            } => self.on_detail(generation, &id, page, extent),
            Msg::DetailDone {
                generation,
                id,
                result,
            } => self.on_detail_done(generation, &id, result),
            Msg::Collection {
                generation,
                shuffle,
                radio_after,
                result,
            } => self.on_collection(generation, shuffle, radio_after, result),
            Msg::Radio { request, result } => self.on_radio(request, result),
            Msg::Lyrics { video_id, lyrics } => self.on_lyrics(&video_id, lyrics),
            Msg::Cover { url, art } => self.on_cover(&url, art),
            Msg::Library { generation, part } => self.on_library(generation, part),
            Msg::LibraryDone {
                generation,
                playlists,
                liked,
            } => self.on_library_done(generation, playlists, liked),
            Msg::PlaylistVideos {
                generation,
                id,
                videos,
            } => self.on_playlist_videos(generation, &id, videos),
            Msg::PlaylistSaved {
                id,
                video_id,
                add,
                result,
            } => self.on_playlist_saved(&id, &video_id, add, result),
            Msg::PlaylistCreated { request, result } => self.on_playlist_created(request, result),
            Msg::Liked {
                video_id,
                liked,
                result,
            } => self.on_liked(&video_id, liked, result),
            Msg::Restored(signed_in) => self.on_restored(signed_in),
            Msg::DeviceCode { generation, code } => self.on_device_code(generation, &code),
            Msg::SignInDone { generation, result } => self.on_sign_in_done(generation, result),
            Msg::SignedOut => self.on_signed_out(),
            Msg::BrowserConnected { generation, result } => {
                self.on_browser_connected(generation, result);
            }
            Msg::BrowserDisconnected => self.show_browser_link(),
            Msg::Account {
                generation,
                account,
            } => self.on_account(generation, &account),
            Msg::Media(command) => self.on_media_command(command),
            Msg::Tray(event) => self.on_tray(event),
            Msg::ImportDone(imported) => {
                self.on_import_done(imported);
                self.show_preset_names();
            }
            Msg::Presets(presets) => {
                self.on_presets(presets);
                self.show_preset_names();
            }
            Msg::PresetSaved { name, presets } => {
                self.on_preset_saved(name, presets);
                self.show_preset_names();
            }
            Msg::PresetsMigrated(renamed) => self.on_presets_migrated(renamed),
            Msg::CacheSize(bytes) => self.on_cache_size(bytes),
            Msg::CacheChanged => self.request_offline(),
            Msg::Offline { records, bytes } => self.on_offline(records, bytes),
            Msg::ListToKeep { epoch, id, result } => self.on_list_to_keep(epoch, id, result),
            Msg::Failed(kind, detail) => {
                // A failed import is over; another may be started.
                if matches!(
                    kind,
                    NoticeKind::ImportFormat | NoticeKind::ImportTooMany | NoticeKind::ImportFailed
                ) {
                    self.sound.importing = false;
                }
                self.notice(kind, "", &detail);
            }
            #[cfg(target_os = "linux")]
            Msg::UpdateChecked(checked) => self.on_update_checked(checked),
            #[cfg(target_os = "linux")]
            Msg::UpdateProgress(done) => self.on_update_progress(done),
            #[cfg(target_os = "linux")]
            Msg::UpdateInstalling => self.on_update_installing(),
            #[cfg(target_os = "linux")]
            Msg::UpdateDone(result) => self.on_update_done(result),
        }
    }

    /// Write what has not been written yet, before the process ends.
    fn shutdown(&mut self) {
        self.save_settings();
        self.save_playback(true);
        // Both write at the same time. Waits for the storage threads, but not for ever.
        self.session.close();
        self.writer = None;
        self.session = Session::new(None);
        #[cfg(target_os = "linux")]
        self.update.close();
        if let Some(cache) = &self.cache {
            cache.flush_within(CACHE_FLUSH_LIMIT);
        }
    }

    fn on_cover(&mut self, url: &str, art: Option<Artwork>) {
        // A failed download keeps the placeholder.
        let Some(art) = art else { return };
        let image = self.covers.arrived(url, art);
        self.apply_cover(url, &image);
        self.apply_header_cover(url);
        self.apply_avatar(url, &image);
        if self.current_art_url().as_deref() == Some(url) {
            if let Some(w) = self.window() {
                let player = w.global::<PlayerState>();
                let mut current = player.get_current();
                current.cover = image;
                player.set_current(current);
                player.set_backdrop(self.current_backdrop());
            }
            self.apply_artwork_theme();
        }
    }

    fn notice(&mut self, kind: NoticeKind, title: &str, detail: &str) {
        if let Some(w) = self.window() {
            let app = w.global::<AppState>();
            app.set_notice_title(title.into());
            app.set_notice_detail(detail.into());
            app.set_notice(kind);
        }
        self.notice_until = Some(Instant::now() + NOTICE_TIME);
    }

    fn language_changed(&mut self, index: i32) {
        apply_language(index);
        self.yt.set_locale(locale_for(index));
        self.reload_content();
    }
}

/// The language code for a Settings → Language index.
fn language_code(index: i32) -> &'static str {
    match index {
        1 => "en",
        2 => "tr",
        3 => "de",
        _ => system_language(),
    }
}

/// Select the UI language. `index`: 0 = follow the system locale, 1 = English, 2 = Türkçe,
/// 3 = Deutsch.
fn apply_language(index: i32) {
    let code = language_code(index);
    if let Err(err) = slint::select_bundled_translation(code) {
        tracing::warn!(code, ?err, "could not select translation");
    }
}

/// The system's locale name, e.g. "tr_TR.UTF-8".
#[cfg(target_os = "linux")]
fn system_locale() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|k| std::env::var(k).ok())
        .find(|v| !v.is_empty())
        .unwrap_or_default()
}

#[cfg(target_os = "windows")]
fn system_locale() -> String {
    sys_locale::get_locale()
        .unwrap_or_default()
        .replace('-', "_")
}

fn system_language() -> &'static str {
    language_of(&system_locale())
}

/// "de_AT.UTF-8" → "de"; English for a language Neiro does not speak.
fn language_of(locale: &str) -> &'static str {
    LANGUAGES
        .iter()
        .copied()
        .find(|code| locale.starts_with(code))
        .unwrap_or("en")
}

/// "tr_TR.UTF-8" → "TR".
fn country(locale: &str) -> Option<&str> {
    let code = locale.split_once('_')?.1.get(..2)?;
    code.chars().all(|c| c.is_ascii_uppercase()).then_some(code)
}

/// What to ask YouTube Music for: titles in the UI language, charts of the system's country.
fn locale_for(language: i32) -> Locale {
    Locale {
        hl: language_code(language).to_owned(),
        gl: country(&system_locale()).unwrap_or("US").to_owned(),
    }
}

/// Run `f` on the controller unless it is already borrowed (a re-entrant callback).
fn with(controller: &Rc<RefCell<Controller>>, f: impl FnOnce(&mut Controller)) {
    match controller.try_borrow_mut() {
        Ok(mut c) => f(&mut c),
        Err(_) => tracing::warn!("re-entrant UI callback ignored"),
    }
}

/// Take the mouse's Back and Forward buttons before the page sees them: a `TouchArea` grabs
/// whatever button is pressed on it, so an element behind the page would miss most presses.
/// Every other event goes on to Slint untouched.
fn wire_side_buttons(window: &AppWindow) {
    let weak = window.as_weak();
    window.window().on_winit_window_event(move |_, event| {
        let Some(button) = nav::side_button(event) else {
            return EventResult::Propagate;
        };
        if let Some(window) = weak.upgrade() {
            match button {
                SideButton::Back => window.invoke_step_back(),
                SideButton::Forward => window.invoke_step_forward(),
                SideButton::Released => {}
            }
        }
        EventResult::PreventDefault
    });
}

fn wire_callbacks(window: &AppWindow, controller: &Rc<RefCell<Controller>>) {
    let app = window.global::<AppState>();
    let player = window.global::<PlayerState>();
    let eq = window.global::<EqState>();
    let auth = window.global::<AuthState>();
    #[cfg(target_os = "linux")]
    let update = window.global::<UpdateState>();
    let playlists = window.global::<PlaylistState>();
    let browser = window.global::<BrowserState>();

    macro_rules! on {
        ($global:expr, $method:ident, |$c:ident $(, $arg:ident : $ty:ty)*| $body:block) => {{
            let controller = Rc::clone(controller);
            $global.$method(move |$($arg: $ty),*| with(&controller, |$c| $body));
        }};
    }

    // Navigation & content
    on!(app, on_play_track, |c, id: SharedString| {
        c.play_track(&id)
    });
    on!(app, on_play_list, |c, list: SharedString, index: i32| {
        c.play_list(&list, index)
    });
    on!(app, on_list_changed, |c, list: SharedString| {
        c.list_changed(&list)
    });
    on!(app, on_rows_shown, |c,
                             list: SharedString,
                             first: i32,
                             last: i32| {
        c.rows_shown(&list, first, last)
    });
    on!(
        app,
        on_shelf_shown,
        |c, page: SharedString, shelf: ShelfData, first: i32, last: i32| {
            c.shelf_shown(&page, &shelf, first, last)
        }
    );
    on!(
        app,
        on_cards_shown,
        |c, list: SharedString, first: i32, last: i32| { c.cards_shown(&list, first, last) }
    );
    on!(app, on_autoplay_changed, |c, on: bool| {
        c.set_autoplay(on)
    });
    on!(player, on_clear_radio, |c| { c.clear_radio() });
    on!(app, on_play_card, |c, id: SharedString, shuffle: bool| {
        c.play_card(&id, shuffle)
    });
    on!(app, on_open_page, |c, id: SharedString| {
        c.open_page(&id)
    });
    on!(app, on_back, |c| { c.back() });
    on!(app, on_forward, |c| { c.forward() });
    on!(app, on_page_shown, |c, page: Page| { c.page_shown(page) });
    on!(app, on_reload, |c, page: Page| { c.reload(page) });
    on!(app, on_toggle_like, |c, id: SharedString| {
        c.toggle_like(&id)
    });
    on!(
        app,
        on_search_changed,
        |c, query: SharedString, filter: SearchFilter| { c.search_changed(&query, filter) }
    );
    on!(app, on_dynamic_color_changed, |c, enabled: bool| {
        c.dynamic_color = enabled;
        if enabled {
            c.apply_artwork_theme();
        } else {
            c.theme.transition_to_brand();
        }
    });
    on!(app, on_language_changed, |c, index: i32| {
        c.language_changed(index)
    });

    on!(app, on_clear_cache, |c| { c.clear_cache() });
    on!(app, on_keep_track, |c, id: SharedString, keep: bool| {
        c.keep_track(&id, keep)
    });
    on!(app, on_keep_list, |c, id: SharedString, keep: bool| {
        c.keep_list(&id, keep)
    });
    on!(app, on_open_support, |c| { c.open_support() });
    on!(app, on_set_mini, |c, mini: bool| { c.set_mini(mini) });

    // Add to playlists
    on!(playlists, on_open, |c, id: SharedString| {
        c.open_playlist_dialog(&id)
    });
    on!(playlists, on_toggle, |c, row: i32, checked: bool| {
        c.toggle_playlist(row, checked)
    });
    on!(playlists, on_save, |c| { c.save_playlists() });
    on!(playlists, on_cancel, |c| { c.close_playlist_dialog() });
    on!(playlists, on_retry, |c| { c.retry_playlists() });
    on!(playlists, on_new_playlist, |c| { c.open_new_playlist() });
    on!(playlists, on_cancel_new, |c| { c.close_new_playlist() });
    on!(
        playlists,
        on_create,
        |c, title: SharedString, description: SharedString, privacy: i32| {
            c.create_playlist(&title, &description, privacy)
        }
    );
    on!(playlists, on_create_for_song, |c, title: SharedString| {
        c.create_playlist_for_song(&title)
    });

    // Browser session
    on!(browser, on_open, |c| { c.open_browser_dialog() });
    on!(browser, on_cancel, |c| { c.close_browser_dialog() });
    #[cfg(target_os = "linux")]
    on!(browser, on_read_browser, |c, family: i32| {
        c.read_browser(family)
    });
    on!(browser, on_use_cookie, |c, cookie: SharedString| {
        c.use_cookie(cookie.into())
    });
    on!(browser, on_disconnect, |c| { c.disconnect_browser() });

    // Updates
    #[cfg(target_os = "linux")]
    {
        on!(update, on_check_now, |c| {
            c.check_for_update(Trigger::Button)
        });
        on!(update, on_show, |c| { c.show_update() });
        on!(update, on_install, |c| { c.install_update() });
        on!(update, on_later, |c| { c.dismiss_update() });
        on!(update, on_restart, |c| { c.restart_to_update() });
    }

    // Account
    on!(auth, on_sign_in, |c| { c.sign_in() });
    on!(auth, on_cancel, |c| { c.cancel_sign_in() });
    on!(auth, on_open_browser, |c| { c.open_browser() });
    on!(auth, on_sign_out, |c| { c.sign_out() });

    // Transport
    on!(player, on_toggle_play, |c| { c.toggle_play() });
    on!(player, on_next, |c| { c.next() });
    on!(player, on_previous, |c| { c.previous() });
    on!(player, on_seek, |c, seconds: f32| {
        c.seek(f64::from(seconds))
    });
    on!(player, on_play_queue_index, |c, index: i32| {
        if let Ok(i) = usize::try_from(index) {
            c.jump_to(i);
        }
    });
    on!(player, on_toggle_shuffle, |c| { c.toggle_shuffle() });
    on!(player, on_cycle_repeat, |c| { c.cycle_repeat() });
    on!(player, on_set_volume, |c, volume: f32| {
        c.player.volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            0.0
        };
        c.player.muted = false;
        c.apply_volume();
    });
    on!(player, on_toggle_mute, |c| {
        c.player.muted = !c.player.muted;
        c.apply_volume();
    });
    on!(player, on_select_device, |c, index: i32| {
        c.select_device(index)
    });
    on!(player, on_refresh_devices, |c| {
        c.player.engine.refresh_devices()
    });
    on!(player, on_set_crossfade, |c, seconds: f32| {
        let seconds = if seconds.is_finite() {
            seconds.clamp(0.0, crate::audio::MAX_CROSSFADE_SECS).round()
        } else {
            0.0
        };
        c.player.engine.set_crossfade(seconds);
        if let Some(w) = c.window() {
            w.global::<PlayerState>().set_crossfade(seconds);
        }
    });

    // Equalizer and effects
    on!(eq, on_set_band, |c, band: i32, gain: f32| {
        c.set_band(band, gain)
    });
    on!(
        eq,
        on_set_band_shape,
        |c, band: i32, kind: i32, frequency: f32, q: f32| {
            c.set_band_shape(band, kind, frequency, q)
        }
    );
    on!(eq, on_set_effect, |c, param: EffectParam, value: f32| {
        c.set_effect(param, value)
    });
    on!(eq, on_select_preset, |c, index: i32| {
        c.select_preset(index)
    });
    on!(eq, on_set_preamp, |c, db: f32| {
        c.player.eq.set_preamp(db);
        c.eq_changed();
    });
    on!(eq, on_set_enabled, |c, enabled: bool| {
        c.player.eq.enabled = enabled;
        c.eq_changed();
    });
    on!(eq, on_import_profile, |c, title: SharedString| {
        c.import_profile(title.into())
    });
    on!(eq, on_select_profile, |c, index: i32| {
        c.select_profile(index)
    });
    on!(eq, on_save_preset, |c| { c.save_preset(None) });
    on!(eq, on_save_preset_as, |c, name: SharedString| {
        c.save_preset(Some(name.into()))
    });
    on!(eq, on_delete_preset, |c| { c.delete_preset() });
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, fs, path::Path};

    use super::{LANGUAGES, country, language_code, language_of};

    #[test]
    fn reads_the_country_from_the_locale() {
        assert_eq!(country("tr_TR.UTF-8"), Some("TR"));
        assert_eq!(country("en_GB"), Some("GB"));
        assert_eq!(country("C"), None);
        assert_eq!(country("en_x"), None);
    }

    #[test]
    fn picks_the_language() {
        assert_eq!(language_of("de_AT.UTF-8"), "de");
        assert_eq!(language_of("tr_TR.UTF-8"), "tr");
        assert_eq!(language_of("fr_FR.UTF-8"), "en");
        for (index, code) in (1..).zip(LANGUAGES) {
            assert_eq!(language_code(index), code);
        }
    }

    /// The string literal at the start of `text`, and what follows it.
    fn literal(text: &str) -> Option<(&str, &str)> {
        let body = text.trim_start().strip_prefix('"')?;
        let mut escaped = false;
        let end = body.find(|c| {
            let ends = c == '"' && !escaped;
            escaped = c == '\\' && !escaped;
            ends
        })?;
        Some((&body[..end], &body[end + 1..]))
    }

    /// Every `@tr` message below `dir`, except in the vendored library.
    fn messages(dir: &Path, found: &mut BTreeSet<String>) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() && !path.ends_with("vendor") {
                messages(&path, found);
            } else if path.extension().is_some_and(|e| e == "slint") {
                let source = fs::read_to_string(&path).unwrap();
                for call in source.split("@tr(").skip(1) {
                    if let Some((message, _)) = literal(call) {
                        found.insert(message.to_owned());
                    }
                }
            }
        }
    }

    #[test]
    fn every_catalogue_translates_every_message() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut used = BTreeSet::new();
        messages(&root.join("ui"), &mut used);
        // English is the source language.
        for code in LANGUAGES.into_iter().filter(|&code| code != "en") {
            let path = root.join(format!("translations/{code}/LC_MESSAGES/neiro.po"));
            let catalogue = fs::read_to_string(path).unwrap();
            let translated: BTreeSet<String> = catalogue
                .lines()
                .filter_map(|line| literal(line.strip_prefix("msgid ")?))
                .filter(|(message, _)| !message.is_empty())
                .map(|(message, _)| message.to_owned())
                .collect();
            assert_eq!(translated, used, "{code}");
            // Only the header may be empty.
            let empty = catalogue
                .lines()
                .filter(|line| line.starts_with("msgstr") && line.ends_with(" \"\""))
                .count();
            assert_eq!(empty, 1, "{code}");
        }
    }
}
