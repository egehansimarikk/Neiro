//! Bind SMTC to the active winit HWND, which may change after hiding to the tray.
use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::{ComponentHandle, winit_030::WinitWindowAccessor};
use souvlaki::{
    MediaControlEvent as Event, MediaControls, MediaMetadata, MediaPlayback, MediaPosition,
    PlatformConfig, SeekDirection,
};

use crate::{
    platform::media::{Command, State, Status},
    ui::AppWindow,
};

pub struct Controls {
    window: slint::Weak<AppWindow>,
    hwnd: Option<isize>,
    controls: Option<MediaControls>,
    send: Arc<dyn Fn(Command) + Send + Sync>,
    track: Arc<AtomicU64>,
    last: Option<State>,
    position: Option<u64>,
}

fn command(event: Event, track: u64) -> Option<Command> {
    Some(match event {
        Event::Play => Command::Play,
        Event::Pause => Command::Pause,
        Event::Toggle => Command::PlayPause,
        Event::Stop => Command::Stop,
        Event::Next => Command::Next,
        Event::Previous => Command::Previous,
        Event::Seek(direction) => Command::SeekBy(if direction == SeekDirection::Forward {
            10.0
        } else {
            -10.0
        }),
        Event::SeekBy(direction, delta) => Command::SeekBy(
            delta.as_secs_f64()
                * if direction == SeekDirection::Forward {
                    1.0
                } else {
                    -1.0
                },
        ),
        Event::SetPosition(MediaPosition(time)) => Command::SeekTo {
            track,
            secs: time.as_secs_f64(),
        },
        Event::SetVolume(v) => Command::SetVolume(v.clamp(0.0, 1.0)),
        Event::Quit => Command::Quit,
        _ => return None,
    })
}

impl Controls {
    pub fn start(
        window: slint::Weak<AppWindow>,
        send: impl Fn(Command) + Send + Sync + 'static,
    ) -> Self {
        Self {
            window,
            hwnd: None,
            controls: None,
            send: Arc::new(send),
            track: Arc::new(AtomicU64::new(u64::MAX)),
            last: None,
            position: None,
        }
    }

    fn attach(&self, hwnd: isize) -> Result<MediaControls, souvlaki::Error> {
        let mut controls = MediaControls::new(PlatformConfig {
            display_name: "Neiro",
            dbus_name: "neiro",
            hwnd: Some(hwnd as *mut _),
        })?;
        let send = self.send.clone();
        let track = self.track.clone();
        controls.attach(move |event| {
            if let Some(cmd) = command(event, track.load(Ordering::Relaxed)) {
                send(cmd);
            }
        })?;
        Ok(controls)
    }

    pub fn update(&mut self, state: State, seconds: f64) {
        let Some(window) = self.window.upgrade() else {
            return;
        };
        let hwnd = window
            .window()
            .with_winit_window(|w| match w.window_handle().ok()?.as_raw() {
                RawWindowHandle::Win32(handle) => Some(handle.hwnd.get()),
                _ => None,
            })
            .flatten();
        if self.hwnd != hwnd {
            self.hwnd = hwnd;
            self.controls = None;
            self.last = None;
            if let Some(hwnd) = hwnd {
                self.controls = self
                    .attach(hwnd)
                    .inspect_err(|err| tracing::warn!(%err, "SMTC unavailable"))
                    .ok();
            }
        }
        let Some(controls) = &mut self.controls else {
            return;
        };
        let progress = Duration::try_from_secs_f64(seconds).unwrap_or_default();
        if self.last.as_ref() == Some(&state) && self.position == Some(progress.as_secs()) {
            return;
        }
        if self.last.as_ref().and_then(|s| s.track.as_ref()) != state.track.as_ref() {
            self.track.store(
                state.track.as_ref().map_or(u64::MAX, |t| t.id),
                Ordering::Relaxed,
            );
            let empty = Default::default();
            let t = state.track.as_ref().unwrap_or(&empty);
            let metadata = MediaMetadata {
                title: Some(&t.title),
                artist: Some(&t.artist),
                album: Some(&t.album),
                cover_url: t.art_url.starts_with("https://").then_some(&t.art_url),
                duration: Duration::try_from_secs_f64(t.length_secs).ok(),
            };
            if let Err(err) = controls.set_metadata(metadata) {
                tracing::warn!(%err, "could not publish media metadata");
            }
        }
        self.position = Some(progress.as_secs());
        let progress = Some(MediaPosition(progress));
        let playback = match state.status {
            Status::Playing => MediaPlayback::Playing { progress },
            Status::Paused => MediaPlayback::Paused { progress },
            Status::Stopped => MediaPlayback::Stopped,
        };
        if let Err(err) = controls.set_playback(playback) {
            tracing::debug!(%err, "could not update SMTC playback");
        }
        self.last = Some(state);
    }

    pub fn seeked(&mut self, seconds: f64) {
        self.position = None;
        if let Some(state) = self.last.clone() {
            self.update(state, seconds);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn seeks_are_scoped_to_the_published_track() {
        assert_eq!(
            command(
                Event::SetPosition(MediaPosition(Duration::from_millis(1234))),
                7
            ),
            Some(Command::SeekTo {
                track: 7,
                secs: 1.234
            })
        );
        assert_eq!(
            command(Event::Seek(SeekDirection::Backward), 7),
            Some(Command::SeekBy(-10.0))
        );
    }
}
