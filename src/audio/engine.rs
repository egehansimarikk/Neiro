//! The engine handle (UI thread) and the mixer thread.
//!
//! The mixer owns the cpal stream and the sample ring's producer. It pulls frames from the
//! current track (and the next one while crossfading), writes them to the ring, reports
//! timeline segments, preloads the next track and prepares DSP coefficients.

use std::{
    collections::VecDeque,
    f32::consts::FRAC_PI_2,
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam::channel::{self, Receiver, RecvTimeoutError, Sender};
use rtrb::Producer;

use crate::shutdown;

pub use super::output::DeviceInfo;
use super::{
    Error, Source,
    decode::OpenContext,
    diag::Reporter,
    dsp::{DspParams, volume_curve},
    eq::EqSettings,
    output::{self, Output, Shared},
    spectrum::Tap,
    timeline::{Now, Segment, Timeline},
    track::{Pulled, Track},
};

/// Start opening the next track this long before the current one ends (plus the crossfade).
const PRELOAD_SECS: f64 = 20.0;
/// Mixer wake-up interval when idle.
const TICK: Duration = Duration::from_millis(5);
/// Retry opening the output this often after a failure.
const OUTPUT_RETRY: Duration = Duration::from_secs(2);
/// How long closing waits for the mixer thread to stop.
const STOP_LIMIT: Duration = Duration::from_millis(100);
pub const MAX_CROSSFADE_SECS: f32 = 12.0;

/// What the decoder found out about a track.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct TrackInfo {
    /// "AAC", "FLAC", "MP3", …
    pub codec: String,
    pub source_rate: u32,
    pub channels: usize,
    pub bitrate_kbps: Option<u32>,
    pub duration_secs: Option<f64>,
    pub title: Option<String>,
    pub artist: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputInfo {
    pub device: String,
    pub host: &'static str,
    pub rate: u32,
    pub channels: u16,
}

/// Live numbers for the telemetry readout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Telemetry {
    pub buffered_ms: u32,
    pub underruns: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum EngineEvent {
    TrackInfo { token: u64, info: TrackInfo },
    TrackError { token: u64, message: String },
    Output(OutputInfo),
    OutputError(String),
    Devices(Vec<DeviceInfo>),
    // Consumed by the handle's timeline, not returned by `poll`.
    Segment(Segment),
    End { at: u64 },
}

enum Command {
    Load {
        pause_state: u64,
        token: u64,
        source: Source,
        start_secs: f64,
    },
    SetNext(Option<(u64, Source)>),
    Seek(f64),
    Stop,
    Eq(EqSettings),
    Crossfade(f32),
    Device(Option<String>),
    RefreshDevices,
    Shutdown,
}

/// UI-thread handle. Cheap calls only: they send a command or store an atomic.
pub struct Engine {
    tx: Sender<Command>,
    events: Receiver<EngineEvent>,
    /// A new visualizer tap for every output that is opened.
    taps: Receiver<Tap>,
    shared: Arc<Shared>,
    timeline: Timeline,
    rate: u32,
    thread: Option<JoinHandle<()>>,
}

impl Engine {
    pub fn start(runtime: tokio::runtime::Handle) -> Result<Self, Error> {
        let (tx, rx) = channel::unbounded();
        let (ev_tx, events) = channel::unbounded();
        let (tap_tx, taps) = channel::unbounded();
        let shared = Arc::new(Shared::new());
        let client = reqwest::Client::builder()
            .user_agent(concat!("neiro/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(5))
            .build()
            .map_err(|e| Error::Http(e.to_string()))?;
        if std::env::var("NEIRO_AUDIO_DIAG").as_deref() == Ok("1") {
            Reporter::start(Arc::downgrade(&shared));
        }
        let mixer = Mixer::new(rx, ev_tx, tap_tx, Arc::clone(&shared), runtime, client);
        let thread = thread::Builder::new()
            .name("neiro-mixer".into())
            .spawn(move || mixer.run())
            .map_err(|e| Error::Thread("mixer", e))?;
        Ok(Self {
            tx,
            events,
            taps,
            shared,
            timeline: Timeline::default(),
            rate: 48_000,
            thread: Some(thread),
        })
    }

    fn send(&self, cmd: Command) {
        // The mixer only exits on Shutdown; a send error means it is already gone.
        if self.tx.send(cmd).is_err() {
            tracing::warn!("audio mixer thread is not running");
        }
    }

    /// Play `source` from `start_secs`, replacing whatever plays now. `token` identifies it in
    /// events and in [`Now`].
    pub fn load(&self, token: u64, source: Source, start_secs: f64) {
        self.send(Command::Load {
            pause_state: self.shared.pause_state.load(Ordering::Acquire),
            token,
            source,
            start_secs,
        });
    }

    /// What follows the current track (gapless / crossfade). `None` ends playback after it.
    pub fn set_next(&self, next: Option<(u64, Source)>) {
        self.send(Command::SetNext(next));
    }

    pub fn seek(&self, secs: f64) {
        self.send(Command::Seek(secs));
    }

    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    pub fn set_paused(&self, paused: bool) {
        self.shared.set_paused(paused);
    }

    /// `volume` is the 0..1 slider value; the perceptual curve is applied here.
    pub fn set_volume(&self, volume: f32) {
        self.shared.volume.store(volume_curve(volume));
    }

    pub fn set_eq(&self, eq: &EqSettings) {
        self.send(Command::Eq(eq.clone()));
    }

    pub fn set_crossfade(&self, secs: f32) {
        self.send(Command::Crossfade(secs));
    }

    /// `None` selects the system default output.
    pub fn select_device(&self, id: Option<String>) {
        self.send(Command::Device(id));
    }

    pub fn refresh_devices(&self) {
        self.send(Command::RefreshDevices);
    }

    /// The visualizer tap of an output opened since the last call.
    pub fn take_tap(&self) -> Option<Tap> {
        self.taps.try_iter().last()
    }

    /// Whether the output should copy what it plays into the tap.
    pub fn set_tapping(&self, tapping: bool) {
        self.shared.tapping.store(tapping, Ordering::Relaxed);
    }

    /// Drain pending events. Timeline events are applied internally; the rest are returned.
    pub fn poll(&mut self) -> Vec<EngineEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.events.try_recv() {
            match ev {
                EngineEvent::Segment(seg) => self.timeline.push_segment(seg),
                EngineEvent::End { at } => self.timeline.push_end(at),
                EngineEvent::Output(ref info) => {
                    self.rate = info.rate;
                    out.push(ev);
                }
                other => out.push(other),
            }
        }
        out
    }

    /// What is audible right now (call after `poll`).
    pub fn now(&mut self) -> Now {
        let read = self.shared.read_pos.load(Ordering::Acquire);
        self.timeline.now(read)
    }

    pub fn telemetry(&self) -> Telemetry {
        let read = self.shared.read_pos.load(Ordering::Acquire);
        let write = self.shared.write_pos.load(Ordering::Acquire);
        let frames = write.saturating_sub(read);
        Telemetry {
            buffered_ms: (frames * 1000 / u64::from(self.rate.max(1))) as u32,
            underruns: self.shared.underruns.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        // Nothing is drained: the mixer drops the stream where it is. It may be stuck opening a
        // device, which is not worth waiting for.
        if let Some(thread) = self.thread.take()
            && !shutdown::join_within(thread, STOP_LIMIT)
        {
            tracing::warn!("closing without waiting for the audio mixer");
        }
    }
}

struct Fade {
    done: u64,
    total: u64,
}

struct Mixer {
    rx: Receiver<Command>,
    events: Sender<EngineEvent>,
    taps: Sender<Tap>,
    shared: Arc<Shared>,
    runtime: tokio::runtime::Handle,
    client: reqwest::Client,
    host: cpal::Host,
    output: Option<Output>,
    producer: Option<Producer<f32>>,
    /// DSP settings on their way to the callback.
    params: Option<Producer<DspParams>>,
    /// `eq` has not reached the callback yet.
    eq_pending: bool,
    device: Option<String>,
    rate: u32,
    next_output_attempt: Instant,
    eq: EqSettings,
    crossfade_secs: f32,
    current: Option<Track>,
    /// The previous track while it fades out under `current`.
    outgoing: Option<(Track, Fade)>,
    /// Preloaded follow-up track.
    next: Option<Track>,
    next_request: Option<(u64, Source)>,
    /// (token, next track position) of the last frame written, to detect discontinuities.
    last_written: Option<(u64, u64)>,
    /// Retain the sources for timeline segments still in the output ring, even after EOF.
    segments: VecDeque<(Segment, Source)>,
    ended_sent: bool,
    buf: Vec<f32>,
    fade_buf: Vec<f32>,
}

impl Mixer {
    fn new(
        rx: Receiver<Command>,
        events: Sender<EngineEvent>,
        taps: Sender<Tap>,
        shared: Arc<Shared>,
        runtime: tokio::runtime::Handle,
        client: reqwest::Client,
    ) -> Self {
        Self {
            rx,
            events,
            taps,
            shared,
            runtime,
            client,
            host: cpal::default_host(),
            output: None,
            producer: None,
            params: None,
            eq_pending: false,
            device: None,
            rate: 48_000,
            next_output_attempt: Instant::now(),
            eq: EqSettings::default(),
            crossfade_secs: 0.0,
            current: None,
            outgoing: None,
            next: None,
            next_request: None,
            last_written: None,
            segments: VecDeque::new(),
            ended_sent: true,
            buf: Vec::new(),
            fade_buf: Vec::new(),
        }
    }

    fn run(mut self) {
        self.open_output();
        self.send_devices();
        loop {
            match self.rx.recv_timeout(TICK) {
                Ok(cmd) => {
                    if !self.handle(cmd) {
                        return;
                    }
                    while let Ok(cmd) = self.rx.try_recv() {
                        if !self.handle(cmd) {
                            return;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            self.check_output();
            if self.eq_pending {
                self.publish_eq();
            }
            self.preload();
            self.pump();
        }
    }

    fn emit(&self, ev: EngineEvent) {
        let _ = self.events.send(ev);
    }

    fn ctx(&self) -> OpenContext {
        OpenContext {
            client: self.client.clone(),
            runtime: self.runtime.clone(),
            out_rate: self.rate,
        }
    }

    fn spawn(&self, token: u64, source: Source, start_secs: f64) -> Option<Track> {
        match Track::spawn(token, source, start_secs, self.ctx(), self.events.clone()) {
            Ok(t) => Some(t),
            Err(err) => {
                self.emit(EngineEvent::TrackError {
                    token,
                    message: err.to_string(),
                });
                None
            }
        }
    }

    /// Returns false on shutdown.
    fn handle(&mut self, cmd: Command) -> bool {
        match cmd {
            Command::Load {
                pause_state,
                token,
                source,
                start_secs,
            } => {
                self.clear_tracks();
                self.flush();
                self.shared.resume_after_load(pause_state);
                self.current = self.spawn(token, source, start_secs);
                self.ended_sent = self.current.is_none();
                self.shared
                    .active
                    .store(self.current.is_some(), Ordering::Relaxed);
            }
            Command::SetNext(next) => {
                let same = |t: &Track| next.as_ref().is_some_and(|(tok, _)| *tok == t.token);
                if self.next.as_ref().is_some_and(|t| !same(t)) {
                    self.next = None;
                }
                self.next_request = if self.next.is_some() { None } else { next };
                // Playback already ran out and the UI now has something to follow it.
                if self.current.is_none() && self.ended_sent && self.next_request.is_some() {
                    self.advance();
                }
            }
            Command::Seek(secs) => {
                if let Some(track) = &mut self.current {
                    self.outgoing = None;
                    track.seek(secs);
                    // Anything preloaded assumed the old position; keep it, it is still next.
                    self.flush();
                    self.ended_sent = false;
                    self.shared.active.store(true, Ordering::Relaxed);
                }
            }
            Command::Stop => {
                self.clear_tracks();
                self.next = None;
                self.next_request = None;
                self.flush();
                self.end();
            }
            Command::Eq(eq) => {
                self.eq = eq;
                self.publish_eq();
            }
            Command::Crossfade(secs) => {
                self.crossfade_secs = if secs.is_finite() {
                    secs.clamp(0.0, MAX_CROSSFADE_SECS)
                } else {
                    0.0
                };
            }
            Command::Device(id) => {
                self.device = id;
                self.reopen_output();
            }
            Command::RefreshDevices => self.send_devices(),
            Command::Shutdown => return false,
        }
        true
    }

    fn clear_tracks(&mut self) {
        self.current = None;
        self.outgoing = None;
        self.next = None;
        self.next_request = None;
    }

    /// Make everything already written stale; the callback drops it.
    fn flush(&mut self) {
        let write = self.shared.write_pos.load(Ordering::Relaxed);
        self.shared.discard_until.store(write, Ordering::Release);
        self.shared.flush_epoch.fetch_add(1, Ordering::Release);
        self.segments.clear();
        self.last_written = None;
    }

    fn end(&mut self) {
        if !self.ended_sent {
            self.ended_sent = true;
            self.shared.active.store(false, Ordering::Release);
            let at = self.shared.write_pos.load(Ordering::Relaxed);
            self.emit(EngineEvent::End { at });
        }
    }

    // ── Output ──────────────────────────────────────────────────────────────

    fn send_devices(&self) {
        self.emit(EngineEvent::Devices(output::list_devices(&self.host)));
    }

    fn open_output(&mut self) {
        self.next_output_attempt = Instant::now() + OUTPUT_RETRY;
        self.shared.stream_failed.store(false, Ordering::Relaxed);
        // The new ring starts empty: continue the frame count where the mixer is.
        let write = self.shared.write_pos.load(Ordering::Relaxed);
        self.shared.read_pos.store(write, Ordering::Release);
        self.shared.discard_until.store(write, Ordering::Release);
        let device = self.device.as_deref();
        let opened = output::open(&self.host, device, &self.shared, &self.eq).or_else(
            // A saved or selected device that is unplugged must not mean silence.
            |err| match self.device {
                Some(_) => {
                    tracing::warn!(%err, "using the default output instead");
                    output::open(&self.host, None, &self.shared, &self.eq)
                }
                None => Err(err),
            },
        );
        match opened {
            Ok((out, ports)) => {
                // The handle is gone only while shutting down.
                let _ = self.taps.send(ports.tap);
                let rate_changed = out.rate != self.rate;
                self.rate = out.rate;
                self.shared.diag.rate.store(out.rate, Ordering::Relaxed);
                tracing::info!(device = %out.device, host = out.host, rate = out.rate, channels = out.channels, "audio output open");
                self.emit(EngineEvent::Output(OutputInfo {
                    device: out.device.clone(),
                    host: out.host,
                    rate: out.rate,
                    channels: out.channels,
                }));
                self.output = Some(out);
                self.producer = Some(ports.samples);
                self.params = Some(ports.params);
                self.eq_pending = false;
                if rate_changed || !self.segments.is_empty() {
                    self.restart_tracks();
                }
            }
            Err(err) => {
                tracing::warn!(%err, "could not open audio output");
                self.emit(EngineEvent::OutputError(err.to_string()));
            }
        }
    }

    fn reopen_output(&mut self) {
        self.close_output();
        self.open_output();
    }

    fn prune_segments(&mut self, read: u64) {
        while self.segments.get(1).is_some_and(|(s, _)| s.at <= read) {
            self.segments.pop_front();
        }
    }

    fn close_output(&mut self) {
        self.output = None; // Stop the callback before sampling its final cursor.
        if self.producer.take().is_none() {
            return; // Already closed: keep the saved position across failed opens.
        }
        self.params = None;
        self.last_written = None;
        let read = self.shared.read_pos.load(Ordering::Acquire);
        let write = self.shared.write_pos.load(Ordering::Relaxed);
        self.prune_segments(read);
        let Some((seg, _)) = self.segments.front_mut() else {
            return;
        };
        if read == write && self.current.as_ref().is_none_or(|t| t.token != seg.token) {
            // A drained track may already have given way to an unstarted successor.
            self.segments.clear();
            return;
        }
        // Rebase the audible segment onto the empty ring's monotonic frame counter.
        // A pending manual flush can put its first frame ahead of read.
        seg.offset_secs += read.saturating_sub(seg.at) as f64 / f64::from(seg.rate);
        seg.at = write;
        let resume = *seg;
        self.emit(EngineEvent::Segment(resume));
    }

    fn check_output(&mut self) {
        if shutdown::closing() {
            return;
        }
        if self.shared.realtime_denied.swap(false, Ordering::Relaxed) {
            tracing::warn!("no real-time priority for the audio thread; is rtkit installed?");
        }
        let failed = self.shared.stream_failed.load(Ordering::Relaxed);
        if failed && self.output.is_some() {
            tracing::warn!("audio output stream failed; reopening");
            self.emit(EngineEvent::OutputError("output stream failed".into()));
            self.close_output();
            // A vanished device falls back to the default one.
            self.device = None;
        }
        if self.output.is_none() && Instant::now() >= self.next_output_attempt {
            self.open_output();
        }
    }

    /// Use the old segment's seconds even when the replacement device runs at a different rate.
    fn restart_tracks(&mut self) {
        self.outgoing = None;
        if let Some(t) = self.next.take() {
            self.next_request = Some((t.token, t.source.clone()));
        }
        let (token, source, secs) = if let Some((seg, source)) = self.segments.pop_front() {
            // The mixer may have crossed the boundary or even queued the entire final tail.
            let successor = self
                .current
                .as_ref()
                .map(|t| (t.token, t.source.clone()))
                .or_else(|| self.segments.pop_back().map(|(s, src)| (s.token, src)));
            if let Some(next) = successor.filter(|(token, _)| *token != seg.token) {
                self.next_request = Some(next);
            }
            self.segments.clear();
            (seg.token, source, seg.offset_secs)
        } else if let Some(t) = &self.current {
            // A load or seek with no PCM yet has no timeline segment.
            (t.token, t.source.clone(), t.requested_secs())
        } else {
            return;
        };
        self.current = None;
        self.current = self.spawn(token, source, secs);
        self.ended_sent = false;
        self.shared
            .active
            .store(self.current.is_some(), Ordering::Release);
        if self.current.is_none() {
            self.end();
        }
        self.last_written = None;
    }

    /// Hand the settings to the callback; with the ring full, the next tick tries again.
    fn publish_eq(&mut self) {
        let Some(params) = &mut self.params else {
            // The next output is opened with them.
            self.eq_pending = false;
            return;
        };
        self.eq_pending = params.push(DspParams::new(&self.eq, self.rate)).is_err();
    }

    // ── Track flow ──────────────────────────────────────────────────────────

    fn crossfade_frames(&self) -> u64 {
        (f64::from(self.crossfade_secs) * f64::from(self.rate)) as u64
    }

    fn preload(&mut self) {
        let Some(cur) = &self.current else { return };
        if self.next.is_some() || self.next_request.is_none() || shutdown::closing() {
            return;
        }
        let lead = (PRELOAD_SECS + f64::from(self.crossfade_secs)) * f64::from(self.rate);
        let due = match cur.remaining_frames() {
            Some(left) => (left as f64) <= lead,
            None => cur.reached_eof(),
        };
        if due && let Some((token, source)) = self.next_request.take() {
            self.next = self.spawn(token, source, 0.0);
        }
    }

    /// The current track has finished: move on to the next one or end.
    fn advance(&mut self) {
        self.current = self.next.take().or_else(|| {
            self.next_request
                .take()
                .and_then(|(token, source)| self.spawn(token, source, 0.0))
        });
        if self.current.is_some() {
            self.ended_sent = false;
            self.shared.active.store(true, Ordering::Relaxed);
        } else {
            self.end();
        }
    }

    fn maybe_start_crossfade(&mut self) {
        let cf = self.crossfade_frames();
        if cf == 0 || self.outgoing.is_some() {
            return;
        }
        let Some(left) = self.current.as_ref().and_then(Track::remaining_frames) else {
            return;
        };
        if left > cf || left == 0 {
            return;
        }
        if !self.next.as_mut().is_some_and(Track::ready_for_fade) {
            return;
        }
        if let (Some(cur), Some(next)) = (self.current.take(), self.next.take()) {
            self.outgoing = Some((
                cur,
                Fade {
                    done: 0,
                    total: left,
                },
            ));
            self.current = Some(next);
        }
    }

    /// Fill the sample ring as far as possible.
    fn pump(&mut self) {
        let Some(mut producer) = self.producer.take() else {
            return;
        };
        loop {
            let free = producer.slots() / 2;
            if free == 0 {
                break;
            }
            self.maybe_start_crossfade();
            let Some(cur) = &mut self.current else { break };
            self.buf.clear();
            let pulled = cur.pull(&mut self.buf, free.min(4096));
            let (pos, frames) = match pulled {
                Pulled::Frames { pos, frames } => (pos, frames),
                Pulled::Starved => {
                    // Keep playing the old track at unity. Only overlapping PCM advances the fade.
                    let Some((old, _)) = &mut self.outgoing else {
                        break;
                    };
                    match old.pull(&mut self.buf, free.min(4096)) {
                        Pulled::Frames { pos, frames } => {
                            let token = old.token;
                            self.write(&mut producer, token, pos, frames);
                            continue;
                        }
                        Pulled::Finished => self.outgoing = None,
                        Pulled::Starved => {}
                    }
                    break;
                }
                Pulled::Finished => {
                    self.current = None;
                    self.outgoing = None;
                    self.advance();
                    if self.current.is_none() {
                        break;
                    }
                    continue;
                }
            };
            let token = cur.token;
            self.mix_outgoing(frames);
            self.write(&mut producer, token, pos, frames);
        }
        self.producer = Some(producer);
    }

    /// Blend the fading-out track under the `frames` just pulled into `buf`.
    fn mix_outgoing(&mut self, frames: usize) {
        let Some((track, fade)) = &mut self.outgoing else {
            return;
        };
        self.fade_buf.clear();
        let mut got = 0;
        let mut finished = false;
        while got < frames {
            match track.pull(&mut self.fade_buf, frames - got) {
                Pulled::Frames { frames: n, .. } => got += n,
                Pulled::Starved => break,
                Pulled::Finished => {
                    finished = true;
                    break;
                }
            }
        }
        let total = fade.total.max(1) as f32;
        for i in 0..got {
            let t = ((fade.done + i as u64) as f32 / total).min(1.0);
            let (g_out, g_in) = ((t * FRAC_PI_2).cos(), (t * FRAC_PI_2).sin());
            let (a_l, a_r) = (self.fade_buf[2 * i], self.fade_buf[2 * i + 1]);
            self.buf[2 * i] = self.buf[2 * i] * g_in + a_l * g_out;
            self.buf[2 * i + 1] = self.buf[2 * i + 1] * g_in + a_r * g_out;
        }
        fade.done += got as u64;
        if fade.done >= fade.total || finished {
            self.outgoing = None;
        }
    }

    fn write(&mut self, producer: &mut Producer<f32>, token: u64, pos: u64, frames: usize) {
        if self.last_written != Some((token, pos)) {
            let at = self.shared.write_pos.load(Ordering::Relaxed);
            let seg = Segment {
                at,
                token,
                offset_secs: pos as f64 / f64::from(self.rate),
                rate: self.rate,
            };
            self.prune_segments(self.shared.read_pos.load(Ordering::Acquire));
            if let Some(track) = self
                .current
                .iter()
                .chain(self.outgoing.iter().map(|(t, _)| t))
                .find(|t| t.token == token)
            {
                self.segments.push_back((seg, track.source.clone()));
            }
            self.emit(EngineEvent::Segment(seg));
        }
        if self
            .last_written
            .is_some_and(|(t, next)| t == token && next != pos)
        {
            self.shared.diag.mixer_jumps.fetch_add(1, Ordering::Relaxed);
        }
        let samples = frames * 2;
        match producer.write_chunk_uninit(samples) {
            Ok(chunk) => {
                chunk.fill_from_iter(self.buf[..samples].iter().copied());
            }
            Err(_) => {
                // Cannot happen: `frames` was limited to the free space.
                tracing::error!(samples, "sample ring overflow");
                return;
            }
        }
        self.shared
            .write_pos
            .fetch_add(frames as u64, Ordering::Release);
        self.last_written = Some((token, pos + frames as u64));
    }
}

#[cfg(test)]
mod tests {
    use rtrb::{Consumer, RingBuffer};

    use super::*;

    const RATE: u32 = 8_000;

    /// A mixer without a device: it writes into a ring the test drains.
    struct Harness {
        mixer: Mixer,
        ring: Consumer<f32>,
        events: Receiver<EngineEvent>,
        _runtime: tokio::runtime::Runtime,
        frames: u64,
        segments: Vec<Segment>,
        end: Option<u64>,
    }

    impl Harness {
        fn new() -> Self {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let (_tx, rx) = channel::unbounded();
            let (ev_tx, events) = channel::unbounded();
            let mut mixer = Mixer::new(
                rx,
                ev_tx,
                channel::unbounded().0,
                Arc::new(Shared::new()),
                runtime.handle().clone(),
                reqwest::Client::new(),
            );
            let (producer, ring) = RingBuffer::new(RATE as usize * 2);
            mixer.rate = RATE;
            mixer.producer = Some(producer);
            Self {
                mixer,
                ring,
                events,
                _runtime: runtime,
                frames: 0,
                segments: Vec::new(),
                end: None,
            }
        }

        fn synth(seed: u64, secs: f64) -> Source {
            Source::Synth {
                seed,
                duration_secs: secs,
            }
        }

        /// Run the mixer like its thread does until the queue ends.
        fn run_to_end(&mut self) {
            let deadline = Instant::now() + Duration::from_secs(20);
            while self.end.is_none() {
                assert!(Instant::now() < deadline, "mixer stalled");
                self.step();
            }
        }

        fn step(&mut self) {
            self.mixer.preload();
            self.mixer.pump();
            let n = self.ring.slots();
            if let Ok(chunk) = self.ring.read_chunk(n) {
                chunk.commit_all();
            }
            self.frames += (n / 2) as u64;
            while let Ok(ev) = self.events.try_recv() {
                match ev {
                    EngineEvent::Segment(s) => self.segments.push(s),
                    EngineEvent::End { at } => self.end = Some(at),
                    _ => {}
                }
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn restart_uses_consumed_frames_before_and_after_a_boundary() {
        for (read, rate, token, seconds) in [
            (1000, RATE, 1, 0.125),
            (2000, 16000, 2, 0.0),
            (3000, 16000, 2, 0.125),
        ] {
            let mut h = Harness::new();
            let m = &mut h.mixer;
            m.current = Some(Track::buffered(1, RATE, 2000, true));
            m.next = Some(Track::buffered(2, RATE, 4000, false));
            m.pump();
            assert_eq!(m.shared.write_pos.load(Ordering::Acquire), 6000);
            m.shared.read_pos.store(read, Ordering::Release);
            m.close_output();
            m.rate = rate;
            m.restart_tracks();
            let cur = m.current.as_ref().unwrap();
            assert_eq!((cur.token, cur.requested_secs()), (token, seconds));
            if token == 1 {
                assert_eq!(m.next_request.as_ref().unwrap().0, 2);
            }
        }
    }

    #[test]
    fn restart_recovers_only_the_unplayed_eof_tail() {
        for read in [1000, 2000] {
            let mut h = Harness::new();
            let m = &mut h.mixer;
            m.current = Some(Track::buffered(1, RATE, 2000, true));
            m.pump();
            assert!(m.current.is_none());
            m.shared.read_pos.store(read, Ordering::Release);
            m.close_output();
            m.restart_tracks();
            assert_eq!(
                m.current.as_ref().map(Track::requested_secs),
                (read < 2000).then_some(0.125)
            );
        }
    }

    #[test]
    fn starvation_plays_the_old_track_and_only_overlap_counts() {
        let mut h = Harness::new();
        let m = &mut h.mixer;
        m.current = Some(Track::buffered(2, RATE, 100, false));
        m.outgoing = Some((
            Track::buffered(1, RATE, 400, false),
            Fade {
                done: 0,
                total: 800,
            },
        ));
        m.pump();
        assert_eq!(h.ring.slots(), 800);
        assert_eq!(m.outgoing.as_ref().unwrap().1.done, 100);
        assert_eq!(m.last_written, Some((1, 400)));
        m.current = Some(Track::buffered(2, RATE, 200, false));
        m.pump();
        assert_eq!(m.outgoing.as_ref().unwrap().1.done, 100);
        let samples = h.ring.read_chunk(1200).unwrap();
        assert!(samples.as_slices().0[200..].iter().all(|&x| x == 0.25));
    }

    #[test]
    fn load_resumes_unless_a_new_pause_arrived() {
        let mut h = Harness::new();
        let shared = Arc::clone(&h.mixer.shared);
        shared.set_paused(true);
        let load = || Command::Load {
            pause_state: shared.pause_state.load(Ordering::Acquire),
            token: 1,
            source: Harness::synth(1, 1.0),
            start_secs: 0.0,
        };
        let pending = load();
        shared.set_paused(true);
        h.mixer.handle(pending);
        assert!(shared.paused());
        shared.write_pos.store(123, Ordering::Release);
        h.mixer.handle(load());
        assert!(!shared.paused());
        assert_eq!(shared.discard_until.load(Ordering::Acquire), 123);
    }

    #[test]
    fn plays_gaplessly_into_the_next_track() {
        let mut h = Harness::new();
        h.mixer.handle(Command::Load {
            pause_state: 0,
            token: 1,
            source: Harness::synth(1, 1.0),
            start_secs: 0.0,
        });
        h.mixer
            .handle(Command::SetNext(Some((2, Harness::synth(2, 0.5)))));
        h.run_to_end();

        let rate = u64::from(RATE);
        assert_eq!(h.end, Some(rate + rate / 2));
        assert_eq!(h.frames, rate + rate / 2);
        let tokens: Vec<(u64, u64)> = h.segments.iter().map(|s| (s.token, s.at)).collect();
        assert_eq!(tokens, vec![(1, 0), (2, rate)]);
        assert_eq!(h.segments[1].offset_secs, 0.0);
    }

    #[test]
    fn crossfades_into_the_next_track() {
        let mut h = Harness::new();
        h.mixer.handle(Command::Crossfade(0.5));
        h.mixer.handle(Command::Load {
            pause_state: 0,
            token: 1,
            source: Harness::synth(1, 2.0),
            start_secs: 0.0,
        });
        h.mixer
            .handle(Command::SetNext(Some((2, Harness::synth(2, 1.0)))));
        h.run_to_end();

        let rate = u64::from(RATE);
        let next = h
            .segments
            .iter()
            .find(|s| s.token == 2)
            .expect("next track");
        // The fade starts at most 0.5 s before the end of track 1 (later if track 2 was not
        // decoded yet), and the overlap shortens the total accordingly.
        assert!(
            next.at >= 2 * rate - rate / 2 && next.at <= 2 * rate,
            "{next:?}"
        );
        assert_eq!(h.end, Some(next.at + rate));
    }

    #[test]
    fn seeking_restarts_the_timeline_at_the_target() {
        let mut h = Harness::new();
        h.mixer.handle(Command::Load {
            pause_state: 0,
            token: 1,
            source: Harness::synth(1, 2.0),
            start_secs: 0.0,
        });
        while h.frames == 0 {
            h.step();
        }
        h.mixer.handle(Command::Seek(1.5));
        let flushed_at = h.mixer.shared.discard_until.load(Ordering::Relaxed);
        h.run_to_end();

        let seg = h.segments.last().unwrap();
        assert_eq!((seg.token, seg.at, seg.offset_secs), (1, flushed_at, 1.5));
        assert_eq!(h.end, Some(flushed_at + u64::from(RATE) / 2));
    }

    #[test]
    fn stop_ends_playback_and_a_late_next_restarts_it() {
        let mut h = Harness::new();
        h.mixer.handle(Command::Load {
            pause_state: 0,
            token: 1,
            source: Harness::synth(1, 0.25),
            start_secs: 0.0,
        });
        h.run_to_end();
        // Repeat was switched on after the queue ran out: playback resumes.
        h.end = None;
        h.mixer
            .handle(Command::SetNext(Some((5, Harness::synth(1, 0.25)))));
        h.run_to_end();
        assert_eq!(h.segments.last().map(|s| s.token), Some(5));
        assert_eq!(h.frames, u64::from(RATE) / 2);
    }
}
