//! MPRIS2 on the session bus (`org.mpris.MediaPlayer2.neiro`): media keys, desktop widgets and
//! the lock screen. The application publishes snapshots with [`Mpris::update`]; what the desktop
//! asks for comes back as [`Command`]s.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use mpris_server::{
    LoopStatus, Metadata, PlaybackRate, PlaybackStatus, PlayerInterface, Property, RootInterface,
    Server, Signal, Time, TrackId, Volume,
    zbus::{self, fdo},
};
use tokio::{runtime::Handle, sync::mpsc};

const BUS_SUFFIX: &str = "neiro";
const DESKTOP_ENTRY: &str = "io.github.egehansimarikk.Neiro";
const TRACK_PATH: &str = "/io/github/egehansimarikk/neiro/track/";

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
    SeekTo { track: u64, secs: f64 },
    SetLoop(Loop),
    SetShuffle(bool),
    SetVolume(f64),
    Quit,
}

#[derive(Default)]
struct Shared {
    state: State,
    position_secs: f64,
}

enum Update {
    /// Old and new.
    Changed(Box<(State, State)>),
    Seeked(f64),
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    // Plain data: a panic elsewhere cannot leave it unusable.
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

fn time(secs: f64) -> Time {
    Time::from_micros((secs * 1e6) as i64)
}

fn track_id(id: u64) -> TrackId {
    TrackId::try_from(format!("{TRACK_PATH}{id}")).unwrap_or(TrackId::NO_TRACK)
}

fn metadata(state: &State) -> Metadata {
    let Some(track) = &state.track else {
        return Metadata::new();
    };
    let mut builder = Metadata::builder()
        .trackid(track_id(track.id))
        .title(track.title.clone());
    if !track.artist.is_empty() {
        builder = builder.artist([track.artist.clone()]);
    }
    if !track.album.is_empty() {
        builder = builder.album(track.album.clone());
    }
    if track.length_secs > 0.0 {
        builder = builder.length(time(track.length_secs));
    }
    if !track.art_url.is_empty() {
        builder = builder.art_url(track.art_url.clone());
    }
    if !track.url.is_empty() {
        builder = builder.url(track.url.clone());
    }
    builder.build()
}

fn playback_status(status: Status) -> PlaybackStatus {
    match status {
        Status::Playing => PlaybackStatus::Playing,
        Status::Paused => PlaybackStatus::Paused,
        Status::Stopped => PlaybackStatus::Stopped,
    }
}

fn loop_status(mode: Loop) -> LoopStatus {
    match mode {
        Loop::Off => LoopStatus::None,
        Loop::Track => LoopStatus::Track,
        Loop::Playlist => LoopStatus::Playlist,
    }
}

/// The properties that differ between two snapshots.
fn changes(old: &State, new: &State) -> Vec<Property> {
    let mut changed = Vec::new();
    if old.status != new.status {
        changed.push(Property::PlaybackStatus(playback_status(new.status)));
    }
    if old.loop_mode != new.loop_mode {
        changed.push(Property::LoopStatus(loop_status(new.loop_mode)));
    }
    if old.shuffle != new.shuffle {
        changed.push(Property::Shuffle(new.shuffle));
    }
    if old.volume != new.volume {
        changed.push(Property::Volume(new.volume));
    }
    if old.track != new.track {
        changed.push(Property::Metadata(metadata(new)));
    }
    if old.can_go_next != new.can_go_next {
        changed.push(Property::CanGoNext(new.can_go_next));
    }
    if old.track.is_some() != new.track.is_some() {
        let has = new.track.is_some();
        changed.extend([
            Property::CanPlay(has),
            Property::CanPause(has),
            Property::CanSeek(has),
            Property::CanGoPrevious(has),
        ]);
    }
    changed
}

/// The object behind the D-Bus interfaces.
struct Remote {
    shared: Arc<Mutex<Shared>>,
    send: Box<dyn Fn(Command) + Send + Sync>,
}

impl Remote {
    fn state<T>(&self, read: impl FnOnce(&State) -> T) -> T {
        read(&lock(&self.shared).state)
    }

    fn command(&self, command: Command) -> fdo::Result<()> {
        (self.send)(command);
        Ok(())
    }

    fn has_track(&self) -> fdo::Result<bool> {
        Ok(self.state(|s| s.track.is_some()))
    }
}

impl RootInterface for Remote {
    async fn raise(&self) -> fdo::Result<()> {
        Ok(())
    }

    async fn quit(&self) -> fdo::Result<()> {
        self.command(Command::Quit)
    }

    async fn can_quit(&self) -> fdo::Result<bool> {
        Ok(true)
    }

    async fn fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn set_fullscreen(&self, _fullscreen: bool) -> zbus::Result<()> {
        Ok(())
    }

    async fn can_set_fullscreen(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    /// Wayland lets no application raise its own window unasked.
    async fn can_raise(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn has_track_list(&self) -> fdo::Result<bool> {
        Ok(false)
    }

    async fn identity(&self) -> fdo::Result<String> {
        Ok("Neiro".into())
    }

    async fn desktop_entry(&self) -> fdo::Result<String> {
        Ok(DESKTOP_ENTRY.into())
    }

    async fn supported_uri_schemes(&self) -> fdo::Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn supported_mime_types(&self) -> fdo::Result<Vec<String>> {
        Ok(Vec::new())
    }
}

impl PlayerInterface for Remote {
    async fn next(&self) -> fdo::Result<()> {
        self.command(Command::Next)
    }

    async fn previous(&self) -> fdo::Result<()> {
        self.command(Command::Previous)
    }

    async fn pause(&self) -> fdo::Result<()> {
        self.command(Command::Pause)
    }

    async fn play_pause(&self) -> fdo::Result<()> {
        self.command(Command::PlayPause)
    }

    async fn stop(&self) -> fdo::Result<()> {
        self.command(Command::Stop)
    }

    async fn play(&self) -> fdo::Result<()> {
        self.command(Command::Play)
    }

    async fn seek(&self, offset: Time) -> fdo::Result<()> {
        self.command(Command::SeekBy(offset.as_micros() as f64 / 1e6))
    }

    async fn set_position(&self, id: TrackId, position: Time) -> fdo::Result<()> {
        // A request for a track that is no longer current is ignored, as the spec asks.
        let current = self.state(|s| s.track.as_ref().map(|t| (t.id, t.length_secs)));
        let secs = position.as_micros() as f64 / 1e6;
        match current {
            Some((track, length))
                if track_id(track) == id && secs >= 0.0 && (length <= 0.0 || secs <= length) =>
            {
                self.command(Command::SeekTo { track, secs })
            }
            _ => Ok(()),
        }
    }

    async fn open_uri(&self, _uri: String) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("Neiro opens no URIs".into()))
    }

    async fn playback_status(&self) -> fdo::Result<PlaybackStatus> {
        Ok(self.state(|s| playback_status(s.status)))
    }

    async fn loop_status(&self) -> fdo::Result<LoopStatus> {
        Ok(self.state(|s| loop_status(s.loop_mode)))
    }

    async fn set_loop_status(&self, status: LoopStatus) -> zbus::Result<()> {
        (self.send)(Command::SetLoop(match status {
            LoopStatus::None => Loop::Off,
            LoopStatus::Track => Loop::Track,
            LoopStatus::Playlist => Loop::Playlist,
        }));
        Ok(())
    }

    async fn rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn set_rate(&self, _rate: PlaybackRate) -> zbus::Result<()> {
        Ok(())
    }

    async fn shuffle(&self) -> fdo::Result<bool> {
        Ok(self.state(|s| s.shuffle))
    }

    async fn set_shuffle(&self, shuffle: bool) -> zbus::Result<()> {
        (self.send)(Command::SetShuffle(shuffle));
        Ok(())
    }

    async fn metadata(&self) -> fdo::Result<Metadata> {
        Ok(self.state(metadata))
    }

    async fn volume(&self) -> fdo::Result<Volume> {
        Ok(self.state(|s| s.volume))
    }

    async fn set_volume(&self, volume: Volume) -> zbus::Result<()> {
        if volume.is_finite() {
            (self.send)(Command::SetVolume(volume.clamp(0.0, 1.0)));
        }
        Ok(())
    }

    async fn position(&self) -> fdo::Result<Time> {
        Ok(time(lock(&self.shared).position_secs))
    }

    async fn minimum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn maximum_rate(&self) -> fdo::Result<PlaybackRate> {
        Ok(1.0)
    }

    async fn can_go_next(&self) -> fdo::Result<bool> {
        Ok(self.state(|s| s.can_go_next))
    }

    async fn can_go_previous(&self) -> fdo::Result<bool> {
        self.has_track()
    }

    async fn can_play(&self) -> fdo::Result<bool> {
        self.has_track()
    }

    async fn can_pause(&self) -> fdo::Result<bool> {
        self.has_track()
    }

    async fn can_seek(&self) -> fdo::Result<bool> {
        self.has_track()
    }

    async fn can_control(&self) -> fdo::Result<bool> {
        Ok(true)
    }
}

/// `neiro`, or the instance-numbered name the spec describes when another Neiro already has it.
/// Asked first, because the request itself would take the name away from its owner.
async fn bus_suffix() -> zbus::Result<String> {
    let connection = zbus::Connection::session().await?;
    let bus = zbus::fdo::DBusProxy::new(&connection).await?;
    let name = format!("org.mpris.MediaPlayer2.{BUS_SUFFIX}");
    let taken = bus.name_has_owner(name.as_str().try_into()?).await?;
    Ok(if taken {
        format!("{BUS_SUFFIX}.instance{}", std::process::id())
    } else {
        BUS_SUFFIX.to_owned()
    })
}

async fn serve(
    shared: Arc<Mutex<Shared>>,
    send: Box<dyn Fn(Command) + Send + Sync>,
) -> zbus::Result<Server<Remote>> {
    Server::new(&bus_suffix().await?, Remote { shared, send }).await
}

pub struct Mpris {
    shared: Arc<Mutex<Shared>>,
    updates: mpsc::UnboundedSender<Update>,
}

impl Mpris {
    /// Connect in the background. `on_command` is called on the I/O runtime. Without a session
    /// bus this only logs a warning.
    pub fn start(runtime: &Handle, on_command: impl Fn(Command) + Send + Sync + 'static) -> Self {
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (updates, mut rx) = mpsc::unbounded_channel();
        let served = Arc::clone(&shared);
        runtime.spawn(async move {
            let server = match serve(served, Box::new(on_command)).await {
                Ok(server) => server,
                Err(err) => {
                    tracing::warn!(%err, "media controls are unavailable");
                    return;
                }
            };
            while let Some(update) = rx.recv().await {
                let sent = match update {
                    Update::Changed(states) => {
                        let (old, new) = *states;
                        server.properties_changed(changes(&old, &new)).await
                    }
                    Update::Seeked(secs) => {
                        server
                            .emit(Signal::Seeked {
                                position: time(secs),
                            })
                            .await
                    }
                };
                if let Err(err) = sent {
                    tracing::debug!(%err, "could not signal the media controls");
                }
            }
        });
        Self { shared, updates }
    }

    /// Publish the current state; signals go out only for what changed.
    pub fn update(&self, state: State, position_secs: f64) {
        let mut shared = lock(&self.shared);
        shared.position_secs = position_secs;
        if shared.state != state {
            let old = std::mem::replace(&mut shared.state, state.clone());
            // Nobody listens once the server failed to start.
            let _ = self.updates.send(Update::Changed(Box::new((old, state))));
        }
    }

    /// The position jumped.
    pub fn seeked(&self, position_secs: f64) {
        lock(&self.shared).position_secs = position_secs;
        let _ = self.updates.send(Update::Seeked(position_secs));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signals_only_what_changed() {
        let old = State::default();
        assert!(changes(&old, &old).is_empty());
        let mut new = old.clone();
        new.status = Status::Playing;
        new.track = Some(Track {
            id: 3,
            title: "Paper Lanterns".into(),
            artist: "The Invented".into(),
            length_secs: 61.5,
            ..Track::default()
        });
        let changed = changes(&old, &new);
        // Status, metadata and the four "can" flags that depend on having a track.
        assert_eq!(changed.len(), 6);
        let data = metadata(&new);
        assert_eq!(data.title(), Some("Paper Lanterns"));
        assert_eq!(data.length(), Some(Time::from_micros(61_500_000)));
        assert_eq!(data.trackid(), Some(track_id(3)));
        assert_eq!(data.album(), None);
        let paused = State {
            status: Status::Paused,
            ..new.clone()
        };
        assert_eq!(changes(&new, &paused).len(), 1);
    }
}
