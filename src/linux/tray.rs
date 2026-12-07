//! The system tray icon (StatusNotifierItem, with its menu). It lives on the I/O runtime; the
//! labels come from the UI, which is what translates them.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use ksni::{MenuItem, OfflineReason, TrayMethods as _, menu::StandardItem};
use tokio::{
    runtime::Handle,
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
};

/// The sizes the icon is drawn at; the host picks one.
const ICON_SIDES: [i32; 2] = [32, 64];

/// What happened in the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The icon was clicked, or the menu's first entry.
    ToggleWindow,
    PlayPause,
    Next,
    Previous,
    Quit,
    /// Whether the icon is on screen: `false` without a tray on this desktop, or once the icon
    /// has been taken away.
    Available(bool),
}

/// What the menu and the tooltip say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Menu {
    pub toggle_window: String,
    pub play_pause: String,
    pub previous: String,
    pub next: String,
    pub quit: String,
    pub has_track: bool,
    /// "Title — Artist", empty with nothing loaded.
    pub now_playing: String,
}

type Sink = Arc<dyn Fn(Event) + Send + Sync>;

struct Item {
    menu: Menu,
    send: Sink,
    offline: Arc<AtomicBool>,
}

fn entry(label: &str, enabled: bool, event: Event) -> MenuItem<Item> {
    StandardItem {
        // A single underscore would mark an access key.
        label: label.replace('_', "__"),
        enabled,
        activate: Box::new(move |item: &mut Item| (item.send)(event)),
        ..StandardItem::default()
    }
    .into()
}

impl ksni::Tray for Item {
    fn id(&self) -> String {
        "neiro".into()
    }

    fn title(&self) -> String {
        "Neiro".into()
    }

    /// Empty on purpose: hosts prefer a name over the pixmap, and Plasma shows a "?" for a
    /// name the icon theme lacks (`cargo run`, an unpacked tarball).
    fn icon_name(&self) -> String {
        String::new()
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        ICON_SIDES.map(pixmap).into()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: "Neiro".into(),
            // Hosts may read markup here.
            description: self
                .menu
                .now_playing
                .replace('&', "&amp;")
                .replace('<', "&lt;"),
            icon_name: String::new(),
            icon_pixmap: self.icon_pixmap(),
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        (self.send)(Event::ToggleWindow);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let m = &self.menu;
        vec![
            entry(&m.toggle_window, true, Event::ToggleWindow),
            MenuItem::Separator,
            entry(&m.play_pause, m.has_track, Event::PlayPause),
            entry(&m.next, m.has_track, Event::Next),
            entry(&m.previous, m.has_track, Event::Previous),
            MenuItem::Separator,
            entry(&m.quit, true, Event::Quit),
        ]
    }

    fn watcher_online(&self) {
        self.offline.store(false, Ordering::Release);
        (self.send)(Event::Available(true));
    }

    fn watcher_offline(&self, reason: OfflineReason) -> bool {
        tracing::debug!(?reason, "the system tray is gone");
        self.offline.store(true, Ordering::Release);
        (self.send)(Event::Available(false));
        // Stay: it may come back.
        true
    }
}

/// The app's sound wave: five coloured bars on a dark rounded square (the SVG icon, 256 units).
fn pixmap(side: i32) -> ksni::Icon {
    // The ground's gradient, from the top left corner to the bottom right one.
    const GROUND: ([u8; 3], [u8; 3]) = ([0x2b, 0x1b, 0x4d], [0x12, 0x0c, 0x24]);
    const BARS: [(f32, f32, f32, [u8; 3]); 5] = [
        (52.0, 108.0, 148.0, [0xff, 0x7a, 0x90]),
        (90.0, 78.0, 178.0, [0xff, 0xb2, 0x6b]),
        (128.0, 52.0, 204.0, [0xf6, 0xe2, 0x7a]),
        (166.0, 88.0, 168.0, [0x7e, 0xe0, 0xc0]),
        (204.0, 112.0, 144.0, [0x8a, 0xb4, 0xff]),
    ];
    let scale = 256.0 / side as f32;
    // How much of a pixel a shape covers, from the distance to its edge.
    let cover = |distance: f32| (0.5 - distance / scale).clamp(0.0, 1.0);
    let mut data = Vec::with_capacity((side * side * 4) as usize);
    for row in 0..side {
        for column in 0..side {
            let (x, y) = ((column as f32 + 0.5) * scale, (row as f32 + 0.5) * scale);
            // The rounded square: 240 wide, corners of radius 56.
            let (dx, dy) = ((x - 128.0).abs() - 64.0, (y - 128.0).abs() - 64.0);
            let outside = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - 56.0;
            let alpha = cover(outside);
            let t = ((x + y - 16.0) / 480.0).clamp(0.0, 1.0);
            let mut colour: [f32; 3] = std::array::from_fn(|i| {
                let (from, to) = (f32::from(GROUND.0[i]), f32::from(GROUND.1[i]));
                from + (to - from) * t
            });
            for (bar_x, top, bottom, bar) in BARS {
                let near = (x - bar_x).hypot(y - y.clamp(top, bottom)) - 11.0;
                let part = cover(near);
                for (c, b) in colour.iter_mut().zip(bar) {
                    *c += (f32::from(b) - *c) * part;
                }
            }
            // ARGB, network byte order.
            data.push((alpha * 255.0).round() as u8);
            data.extend(colour.map(|c| c.round() as u8));
        }
    }
    ksni::Icon {
        width: side,
        height: side,
        data,
    }
}

enum Request {
    Enable(bool),
    Menu(Box<Menu>),
}

/// Handle for the UI thread; dropping it removes the icon.
pub struct Tray {
    requests: UnboundedSender<Request>,
}

impl Tray {
    /// Nothing is shown until [`Tray::set_enabled`].
    pub fn start(runtime: &Handle, send: impl Fn(Event) + Send + Sync + 'static) -> Self {
        let (requests, received) = mpsc::unbounded_channel();
        runtime.spawn(serve(received, Arc::new(send)));
        Self { requests }
    }

    /// Put the icon into the tray, or take it out.
    pub fn set_enabled(&self, enabled: bool) {
        // The task only ends when the app is closing.
        let _ = self.requests.send(Request::Enable(enabled));
    }

    pub fn set_menu(&self, menu: Menu) {
        let _ = self.requests.send(Request::Menu(Box::new(menu)));
    }
}

async fn serve(mut requests: UnboundedReceiver<Request>, send: Sink) {
    let mut menu = Menu::default();
    let mut shown: Option<ksni::Handle<Item>> = None;
    while let Some(request) = requests.recv().await {
        match request {
            Request::Enable(true) if shown.is_none() => {
                let offline = Arc::new(AtomicBool::new(false));
                let item = Item {
                    menu: menu.clone(),
                    send: Arc::clone(&send),
                    offline: Arc::clone(&offline),
                };
                // A desktop still starting up may get its tray later.
                match item.assume_sni_available(true).spawn().await {
                    Ok(handle) => {
                        shown = Some(handle);
                        if !offline.load(Ordering::Acquire) {
                            send(Event::Available(true));
                        }
                    }
                    Err(err) => {
                        tracing::warn!(%err, "no system tray");
                        send(Event::Available(false));
                    }
                }
            }
            Request::Enable(true) => {}
            Request::Enable(false) => {
                if let Some(handle) = shown.take() {
                    handle.shutdown().await;
                }
                send(Event::Available(false));
            }
            Request::Menu(new) => {
                menu = *new;
                if let Some(handle) = &shown {
                    let menu = menu.clone();
                    handle.update(|item| item.menu = menu).await;
                }
            }
        }
    }
    if let Some(handle) = shown {
        handle.shutdown().await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_an_icon_with_transparent_corners() {
        let icon = pixmap(32);
        assert_eq!(icon.data.len(), 32 * 32 * 4);
        let pixel = |x: usize, y: usize| &icon.data[(y * 32 + x) * 4..][..4];
        assert_eq!(pixel(0, 0)[0], 0);
        // The tall middle bar's colour in the centre, the ground above its end.
        assert_eq!(pixel(16, 16), [255, 0xf6, 0xe2, 0x7a]);
        assert_eq!(pixel(16, 2), [255, 36, 23, 65]);
    }

    #[test]
    fn shows_its_own_pixmaps_not_a_themed_icon() {
        let item = Item {
            menu: Menu::default(),
            send: Arc::new(|_| {}),
            offline: Arc::default(),
        };
        assert!(ksni::Tray::icon_name(&item).is_empty());
        assert!(ksni::Tray::tool_tip(&item).icon_name.is_empty());
        let sides: Vec<i32> = ksni::Tray::icon_pixmap(&item)
            .iter()
            .map(|icon| icon.width)
            .collect();
        assert_eq!(sides, ICON_SIDES);
    }

    #[test]
    fn menu_clicks_send_their_events() {
        let (tx, rx) = crossbeam::channel::unbounded();
        let mut item = Item {
            menu: Menu {
                toggle_window: "Show".into(),
                play_pause: "Play".into(),
                next: "Next".into(),
                previous: "Previous".into(),
                quit: "Quit".into(),
                has_track: false,
                now_playing: "A & <B>".into(),
            },
            send: Arc::new(move |event| tx.send(event).unwrap()),
            offline: Arc::default(),
        };
        let menu = ksni::Tray::menu(&item);
        let mut enabled = Vec::new();
        for entry in menu {
            if let MenuItem::Standard(entry) = entry {
                enabled.push((entry.label, entry.enabled));
                (entry.activate)(&mut item);
            }
        }
        let labels: Vec<&str> = enabled.iter().map(|(l, _)| l.as_str()).collect();
        assert_eq!(labels, ["Show", "Play", "Next", "Previous", "Quit"]);
        // Nothing to control without a track.
        assert!(!enabled[1].1 && !enabled[2].1 && !enabled[3].1);
        assert_eq!(
            rx.try_iter().collect::<Vec<_>>(),
            [
                Event::ToggleWindow,
                Event::PlayPause,
                Event::Next,
                Event::Previous,
                Event::Quit
            ]
        );
        assert_eq!(ksni::Tray::tool_tip(&item).description, "A &amp; &lt;B>");
    }
}
