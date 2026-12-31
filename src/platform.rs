//! Data exchanged between the player and native desktop services.
#[cfg(target_os = "linux")]
pub use crate::linux::portal;
#[cfg(target_os = "windows")]
pub use crate::windows::dialog as portal;

/// How the desktop recognises Neiro: the Wayland `app_id` / X11 WM_CLASS, which matches
/// `io.github.egehansimarikk.Neiro.desktop`, and the Windows AppUserModelID, which matches the
/// Start Menu shortcut made by `packaging/windows/neiro.iss`.
pub const APP_ID: &str = "io.github.egehansimarikk.Neiro";

pub mod media {
    #[cfg(target_os = "linux")]
    pub use crate::linux::mpris::Mpris as Controls;
    #[cfg(target_os = "windows")]
    pub use crate::windows::smtc::Controls;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum Status {
        Playing,
        Paused,
        #[default]
        Stopped,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub enum Loop {
        #[default]
        Off,
        Track,
        Playlist,
    }

    #[derive(Debug, Clone, PartialEq, Default)]
    pub struct Track {
        /// Different for different tracks.
        pub id: u64,
        pub title: String,
        pub artist: String,
        pub album: String,
        pub length_secs: f64,
        /// `https://` artwork, or empty.
        pub art_url: String,
        /// The track's web page, or empty.
        pub url: String,
    }

    /// What the desktop can see, apart from the position.
    #[derive(Debug, Clone, PartialEq, Default)]
    pub struct State {
        pub status: Status,
        pub loop_mode: Loop,
        pub shuffle: bool,
        /// 0..=1, as on the volume slider.
        pub volume: f64,
        pub track: Option<Track>,
        pub can_go_next: bool,
    }

    #[derive(Debug, Clone, PartialEq)]
    pub enum Command {
        Play,
        Pause,
        PlayPause,
        Stop,
        Next,
        Previous,
        SeekBy(f64),
        SeekTo {
            track: u64,
            secs: f64,
        },
        #[cfg(target_os = "linux")]
        SetLoop(Loop),
        #[cfg(target_os = "linux")]
        SetShuffle(bool),
        SetVolume(f64),
        Quit,
    }
}

pub mod tray {
    #[cfg(target_os = "linux")]
    pub use crate::linux::tray::Tray;
    #[cfg(target_os = "windows")]
    pub use crate::windows::tray::Tray;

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

    /// The app's sound wave: five coloured bars on a dark rounded square (the SVG icon, 256 units).
    pub(crate) fn icon_argb(side: i32) -> Vec<u8> {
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
        data
    }
}
pub mod update;

#[cfg(test)]
mod tests {
    use super::*;

    /// Windows takes the name and icon in its media flyout from the shortcut with the same ID.
    #[test]
    fn the_start_menu_shortcut_carries_the_app_id() {
        let shortcut = include_str!("../packaging/windows/neiro.iss")
            .lines()
            .find(|line| line.starts_with(r#"Name: "{group}\{#MyAppName}";"#))
            .expect("the installer makes a Start Menu shortcut");
        assert!(
            shortcut.contains(&format!(r#"AppUserModelID: "{APP_ID}""#)),
            "{shortcut}"
        );
    }
}
