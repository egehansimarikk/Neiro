//! Tray windows and menus share the winit message pump on the UI thread.
use crate::platform::tray::{Event, Menu, icon_argb};
use std::sync::Arc;
use tray_icon::{
    Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{Menu as NativeMenu, MenuEvent, MenuItem},
};

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error(transparent)]
    Menu(#[from] tray_icon::menu::Error),
    #[error(transparent)]
    Icon(#[from] tray_icon::BadIcon),
    #[error(transparent)]
    Tray(#[from] tray_icon::Error),
}

pub struct Tray {
    icon: Option<TrayIcon>,
    menu: Menu,
    send: Arc<dyn Fn(Event) + Send + Sync>,
}

impl Tray {
    pub fn start(_: &tokio::runtime::Handle, send: impl Fn(Event) + Send + Sync + 'static) -> Self {
        let send = Arc::new(send);
        let click = send.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                }
            ) {
                click(Event::ToggleWindow);
            }
        }));
        let action = send.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            action(match event.id.as_ref() {
                "toggle" => Event::ToggleWindow,
                "play" => Event::PlayPause,
                "previous" => Event::Previous,
                "next" => Event::Next,
                "quit" => Event::Quit,
                _ => return,
            });
        }));
        Self {
            icon: None,
            menu: Menu::default(),
            send,
        }
    }

    fn native_menu(&self) -> tray_icon::menu::Result<NativeMenu> {
        let m = &self.menu;
        let menu = NativeMenu::new();
        for (id, label, enabled) in [
            ("toggle", &m.toggle_window, true),
            ("previous", &m.previous, m.has_track),
            ("play", &m.play_pause, m.has_track),
            ("next", &m.next, m.has_track),
            ("quit", &m.quit, true),
        ] {
            menu.append(&MenuItem::with_id(
                id,
                label.replace('&', "&&"),
                enabled,
                None,
            ))?;
        }
        Ok(menu)
    }

    fn tooltip(&self) -> &str {
        if self.menu.now_playing.is_empty() {
            "Neiro"
        } else {
            &self.menu.now_playing
        }
    }

    fn create(&self) -> Result<TrayIcon, Error> {
        let mut rgba = icon_argb(32);
        for pixel in rgba.as_chunks_mut::<4>().0 {
            pixel.rotate_left(1);
        }
        Ok(TrayIconBuilder::new()
            .with_icon(Icon::from_rgba(rgba, 32, 32)?)
            .with_menu(Box::new(self.native_menu()?))
            .with_menu_on_left_click(false)
            .with_tooltip(self.tooltip())
            .build()?)
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        self.icon = if enabled {
            self.create()
                .inspect_err(|err| tracing::warn!(%err, "could not create tray icon"))
                .ok()
        } else {
            None
        };
        (self.send)(Event::Available(self.icon.is_some()));
    }

    pub fn set_menu(&mut self, menu: Menu) {
        self.menu = menu;
        if let Some(icon) = &self.icon {
            if let Ok(menu) = self.native_menu() {
                icon.set_menu(Some(Box::new(menu)));
            }
            if let Err(err) = icon.set_tooltip(Some(self.tooltip())) {
                tracing::debug!(%err, "could not set tray tooltip");
            }
        }
    }
}
