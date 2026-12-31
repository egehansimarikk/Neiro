//! The window on the desktop: the tray icon, hiding into it, and the mini player.

use std::time::{Duration, Instant};

use slint::{ComponentHandle, LogicalSize, Timer};

use crate::{
    platform::tray::{Event, Menu, Tray},
    ui::{AppState, AppWindow, PlayerState, TrayText},
};

use super::Controller;

const MINI_SIZE: LogicalSize = LogicalSize {
    width: 420.0,
    height: 120.0,
};
/// New size limits reach the windowing system with the next frame; resize after it.
const RESIZE_DELAY: Duration = Duration::from_millis(60);
/// A hidden window without a tray icon to bring it back is shown after this long.
const STRANDED_AFTER: Duration = Duration::from_secs(3);

pub(super) struct Desktop {
    tray: Tray,
    /// The tray was asked for an icon.
    enabled: bool,
    /// The icon is on screen.
    available: bool,
    /// The icon was asked for and there is no tray to put it in.
    missing: bool,
    /// What the menu last said.
    menu: Option<Menu>,
    /// Size and maximization to return to from the mini player.
    full: Option<(LogicalSize, bool)>,
    /// Since when the window has been hidden with no icon.
    stranded: Option<Instant>,
}

impl Desktop {
    pub fn new(tray: Tray) -> Self {
        Self {
            tray,
            enabled: false,
            available: false,
            missing: false,
            menu: None,
            full: None,
            stranded: None,
        }
    }
}

fn menu(window: &AppWindow) -> Menu {
    let text = window.global::<TrayText>();
    let player = window.global::<PlayerState>();
    let has_track = player.get_has_track();
    let now_playing = if has_track {
        let track = player.get_current();
        if track.artist.is_empty() {
            track.title.into()
        } else {
            format!("{} — {}", track.title, track.artist)
        }
    } else {
        String::new()
    };
    Menu {
        toggle_window: if window.window().is_visible() {
            text.get_hide()
        } else {
            text.get_show()
        }
        .into(),
        play_pause: if player.get_playing() {
            text.get_pause()
        } else {
            text.get_play()
        }
        .into(),
        next: text.get_next().into(),
        previous: text.get_previous().into(),
        quit: text.get_quit().into(),
        has_track,
        now_playing,
    }
}

impl Controller {
    /// Leave: off the screen and silent at once, then clean up behind the closed window.
    pub(super) fn quit(&self) {
        crate::shutdown::begin();
        // The output fades out within a few milliseconds.
        self.player.engine.set_paused(true);
        if let Some(window) = self.window()
            && let Err(err) = window.hide()
        {
            tracing::debug!(%err, "could not hide the window");
        }
        if let Err(err) = slint::quit_event_loop() {
            tracing::warn!(%err, "could not quit");
        }
    }

    /// Keep the tray in step with the settings and the player. Cheap when nothing changed.
    pub(super) fn sync_desktop(&mut self) {
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        let enabled = app.get_tray_enabled();
        let desktop = &mut self.desktop;
        if enabled {
            // Before the icon is asked for, so it appears with its labels.
            let menu = menu(&window);
            if desktop.menu.as_ref() != Some(&menu) {
                desktop.tray.set_menu(menu.clone());
                desktop.menu = Some(menu);
            }
        }
        if enabled != desktop.enabled {
            desktop.enabled = enabled;
            desktop.tray.set_enabled(enabled);
            desktop.available = false;
            desktop.missing = false;
        }
        app.set_tray_missing(desktop.enabled && desktop.missing);

        if window.window().is_visible() || desktop.available {
            desktop.stranded = None;
        } else if desktop.stranded.get_or_insert_with(Instant::now).elapsed() >= STRANDED_AFTER {
            self.show_window();
        }
    }

    pub(super) fn on_tray(&mut self, event: Event) {
        match event {
            Event::ToggleWindow => self.toggle_window(),
            Event::PlayPause => self.toggle_play(),
            Event::Next => self.next(),
            Event::Previous => self.previous(),
            Event::Quit => self.quit(),
            Event::Available(available) => {
                self.desktop.available = available;
                self.desktop.missing = !available;
                // Nothing else could bring the window back.
                if !available && self.window().is_some_and(|w| !w.window().is_visible()) {
                    self.show_window();
                }
            }
        }
    }

    /// Whether closing the window should leave Neiro running.
    pub(super) fn closes_to_tray(&self) -> bool {
        self.desktop.available
            && self.window().is_some_and(|w| {
                let app = w.global::<AppState>();
                app.get_tray_enabled() && app.get_close_to_tray()
            })
    }

    fn show_window(&mut self) {
        let Some(window) = self.window() else { return };
        if let Err(err) = window.show() {
            tracing::warn!(%err, "could not show the window");
            return;
        }
        let app = window.global::<AppState>();
        app.set_window_epoch(app.get_window_epoch().wrapping_add(1));
        self.desktop.stranded = None;
    }

    fn toggle_window(&mut self) {
        let Some(window) = self.window() else { return };
        if !window.window().is_visible() {
            self.show_window();
        } else if window.window().is_minimized() {
            window.window().set_minimized(false);
        } else if let Err(err) = window.hide() {
            tracing::warn!(%err, "could not hide the window");
        }
    }

    /// Switch between the full window and the compact one.
    pub(super) fn set_mini(&mut self, mini: bool) {
        let Some(window) = self.window() else { return };
        let app = window.global::<AppState>();
        if app.get_mini() == mini {
            return;
        }
        let shell = window.window();
        let target = if mini {
            let size = shell.size().to_logical(shell.scale_factor());
            self.desktop.full = Some((size, shell.is_maximized()));
            shell.set_fullscreen(false);
            shell.set_maximized(false);
            Some((MINI_SIZE, false))
        } else {
            self.desktop.full.take()
        };
        app.set_mini(mini);
        if let Some((size, maximized)) = target {
            let window = self.window.clone();
            Timer::single_shot(RESIZE_DELAY, move || {
                if let Some(window) = window.upgrade() {
                    window.window().set_size(size);
                    window.window().set_maximized(maximized);
                }
            });
        }
    }
}
