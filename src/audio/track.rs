//! One thread per playing or preloaded track: opens the source, decodes and resamples into a
//! chunk ring. The mixer owns the consumer side ([`Track`]).
//!
//! Seeks are epoch-stamped: the mixer bumps `seek_epoch`, the track thread seeks and stamps the
//! following chunks with the new epoch, and the mixer drops any chunk from an older epoch.

use std::{
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
    thread,
    time::Duration,
};

use crossbeam::channel::Sender;
use rtrb::{Consumer, Producer, RingBuffer};

use super::{
    Error, Source, TrackInfo,
    decode::{self, OpenContext},
    engine::EngineEvent,
    http::Abort,
};

/// Frames per chunk.
pub const CHUNK_FRAMES: usize = 512;
/// Decoded audio buffered per track, in chunks (~4 s at 48 kHz).
const RING_CHUNKS: usize = 384;
const IDLE: Duration = Duration::from_millis(5);

#[derive(Clone, Copy)]
pub struct Chunk {
    epoch: u32,
    frames: u16,
    /// Track position (output-rate frames) of the first frame.
    pos: u64,
    data: [f32; CHUNK_FRAMES * 2],
}

impl Chunk {
    const EMPTY: Chunk = Chunk {
        epoch: 0,
        frames: 0,
        pos: 0,
        data: [0.0; CHUNK_FRAMES * 2],
    };
}

/// Control block shared between the mixer and a track thread.
#[derive(Default)]
pub struct TrackCtl {
    cancel: AtomicBool,
    seek_epoch: AtomicU32,
    // HTTP must only interrupt work superseded by another request.
    processing_epoch: AtomicU32,
    applied_epoch: AtomicU32,
    seek_target: AtomicU64,
    eof: AtomicBool,
    failed: AtomicBool,
    pub info: OnceLock<TrackInfo>,
}

impl TrackCtl {
    fn seek_pending(&self) -> bool {
        self.seek_epoch.load(Ordering::Acquire) != self.applied_epoch.load(Ordering::Acquire)
    }
}

impl Abort for TrackCtl {
    fn aborted(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
            || self.seek_epoch.load(Ordering::Acquire)
                != self.processing_epoch.load(Ordering::Acquire)
    }
}

/// The mixer's handle on a track.
pub struct Track {
    pub token: u64,
    pub source: Source,
    ctl: Arc<TrackCtl>,
    rx: Consumer<Chunk>,
    partial: Box<Chunk>,
    used: Option<usize>,
    /// Track position of the next frame `pull` will return.
    next_pos: u64,
    rate: u32,
}

/// What `pull` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pulled {
    /// `frames` frames starting at track position `pos` were appended.
    Frames { pos: u64, frames: usize },
    /// Nothing available yet (decoding or buffering).
    Starved,
    /// End of track (or the track failed): nothing more will come.
    Finished,
}

impl Track {
    pub fn spawn(
        token: u64,
        source: Source,
        start_secs: f64,
        ctx: OpenContext,
        events: Sender<EngineEvent>,
    ) -> Result<Self, Error> {
        let (tx, rx) = RingBuffer::<Chunk>::new(RING_CHUNKS);
        let ctl = Arc::new(TrackCtl {
            seek_target: AtomicU64::new(start_secs.to_bits()),
            ..TrackCtl::default()
        });
        let rate = ctx.out_rate;
        let worker = TrackWorker {
            token,
            source: source.clone(),
            start_secs,
            ctl: Arc::clone(&ctl),
            tx,
            events,
            ctx,
        };
        thread::Builder::new()
            .name("neiro-track".into())
            .spawn(move || worker.run())
            .map_err(|e| Error::Thread("track", e))?;
        Ok(Self {
            token,
            source,
            ctl,
            rx,
            partial: Box::new(Chunk::EMPTY),
            used: None,
            next_pos: (start_secs.max(0.0) * f64::from(rate)) as u64,
            rate,
        })
    }

    pub fn cancel(&self) {
        self.ctl.cancel.store(true, Ordering::Relaxed);
    }

    pub fn seek(&mut self, secs: f64) {
        self.ctl
            .seek_target
            .store(secs.max(0.0).to_bits(), Ordering::Relaxed);
        self.ctl.seek_epoch.fetch_add(1, Ordering::AcqRel);
        self.used = None;
        self.next_pos = (secs.max(0.0) * f64::from(self.rate)) as u64;
    }

    /// Start or seek target when the track has not yet supplied any output.
    pub fn requested_secs(&self) -> f64 {
        f64::from_bits(self.ctl.seek_target.load(Ordering::Relaxed))
    }

    #[cfg(test)]
    pub fn buffered(token: u64, rate: u32, frames: usize, eof: bool) -> Self {
        let (mut tx, rx) = RingBuffer::new(RING_CHUNKS);
        for pos in (0..frames).step_by(CHUNK_FRAMES) {
            assert!(
                tx.push(Chunk {
                    frames: (frames - pos).min(CHUNK_FRAMES) as u16,
                    pos: pos as u64,
                    data: [0.25; CHUNK_FRAMES * 2],
                    ..Chunk::EMPTY
                })
                .is_ok()
            );
        }
        let ctl = Arc::new(TrackCtl::default());
        ctl.eof.store(eof, Ordering::Release);
        Self {
            token,
            source: Source::Synth {
                seed: token,
                duration_secs: 2.0,
            },
            ctl,
            rx,
            partial: Box::new(Chunk::EMPTY),
            used: None,
            next_pos: 0,
            rate,
        }
    }

    pub fn duration_frames(&self) -> Option<u64> {
        self.ctl
            .info
            .get()
            .and_then(|i| i.duration_secs)
            .map(|d| (d * f64::from(self.rate)) as u64)
    }

    /// Frames left before the end, when the duration is known.
    pub fn remaining_frames(&self) -> Option<u64> {
        self.duration_frames()
            .map(|d| d.saturating_sub(self.next_pos))
    }

    /// Require 250 ms of valid PCM. A chunk may be short, especially near EOF.
    pub fn ready_for_fade(&mut self) -> bool {
        self.drop_stale();
        let epoch = self.ctl.seek_epoch.load(Ordering::Acquire);
        let mut frames = self
            .used
            .map_or(0, |used| usize::from(self.partial.frames) - used);
        let Ok(chunks) = self.rx.read_chunk(self.rx.slots()) else {
            return false;
        };
        let (a, b) = chunks.as_slices();
        for chunk in a.iter().chain(b).take_while(|c| c.epoch == epoch) {
            frames += usize::from(chunk.frames);
            if frames >= self.rate as usize / 4 {
                return true;
            }
        }
        frames >= self.rate as usize / 4
    }

    pub fn reached_eof(&self) -> bool {
        self.ctl.eof.load(Ordering::Acquire) || self.ctl.failed.load(Ordering::Acquire)
    }

    fn drop_stale(&mut self) {
        let epoch = self.ctl.seek_epoch.load(Ordering::Acquire);
        while let Ok(chunk) = self.rx.peek() {
            if chunk.epoch == epoch {
                break;
            }
            let _ = self.rx.pop();
        }
    }

    /// Append up to `max` contiguous frames to `out`.
    pub fn pull(&mut self, out: &mut Vec<f32>, max: usize) -> Pulled {
        let epoch = self.ctl.seek_epoch.load(Ordering::Acquire);
        let mut start = None;
        let mut taken = 0;
        while taken < max {
            if self.used.is_none() {
                let Ok(chunk) = self.rx.pop() else { break };
                if chunk.epoch != epoch {
                    continue;
                }
                let jump = start.is_some() && chunk.pos != self.next_pos;
                self.next_pos = chunk.pos;
                *self.partial = chunk;
                self.used = Some(0);
                if jump {
                    break;
                }
            }
            let chunk = &self.partial;
            let Some(used) = &mut self.used else { break };
            let frames = usize::from(chunk.frames);
            let n = (frames - *used).min(max - taken);
            start.get_or_insert(self.next_pos);
            out.extend_from_slice(&chunk.data[*used * 2..(*used + n) * 2]);
            *used += n;
            taken += n;
            self.next_pos += n as u64;
            if *used >= frames {
                self.used = None;
            }
        }
        match start {
            Some(pos) => Pulled::Frames { pos, frames: taken },
            None if (self.ctl.failed.load(Ordering::Acquire)
                || (!self.ctl.seek_pending() && self.ctl.eof.load(Ordering::Acquire)))
                && self.rx.is_empty() =>
            {
                Pulled::Finished
            }
            None => Pulled::Starved,
        }
    }
}

impl Drop for Track {
    fn drop(&mut self) {
        self.cancel();
    }
}

struct TrackWorker {
    token: u64,
    source: Source,
    start_secs: f64,
    ctl: Arc<TrackCtl>,
    tx: Producer<Chunk>,
    events: Sender<EngineEvent>,
    ctx: OpenContext,
}

impl TrackWorker {
    fn run(mut self) {
        match self.play() {
            Ok(()) | Err(Error::Interrupted) => {}
            Err(err) => {
                tracing::warn!(token = self.token, %err, "track failed");
                self.ctl.failed.store(true, Ordering::Release);
                let _ = self.events.send(EngineEvent::TrackError {
                    token: self.token,
                    message: err.to_string(),
                });
            }
        }
    }

    fn cancelled(&self) -> bool {
        self.ctl.cancel.load(Ordering::Relaxed)
    }

    fn play(&mut self) -> Result<(), Error> {
        let rate = f64::from(self.ctx.out_rate);
        let abort: Arc<dyn Abort> = self.ctl.clone();
        // A seek that arrives while opening (a slow network) becomes the new start position.
        let mut epoch = 0;
        let mut start_secs = self.start_secs;
        let mut source = loop {
            let requested = self.ctl.seek_epoch.load(Ordering::Acquire);
            if requested != epoch {
                epoch = requested;
                start_secs = f64::from_bits(self.ctl.seek_target.load(Ordering::Relaxed));
                self.ctl.processing_epoch.store(epoch, Ordering::Release);
            }
            match decode::open(&self.source, &self.ctx, Arc::clone(&abort)) {
                Err(_) if !self.cancelled() && self.ctl.aborted() => {}
                other => break other?,
            }
        };
        let info = source.info().clone();
        let _ = self.ctl.info.set(info.clone());
        let _ = self.events.send(EngineEvent::TrackInfo {
            token: self.token,
            info,
        });

        let mut pos = if start_secs > 0.0 {
            match source.seek(start_secs) {
                Ok(actual) => (actual * rate) as u64,
                // Another seek arrived: the loop below carries it out.
                Err(_) if self.ctl.aborted() => 0,
                Err(err) => return Err(err),
            }
        } else {
            0
        };
        if !self.ctl.aborted() {
            self.ctl.applied_epoch.store(epoch, Ordering::Release);
        }
        let mut pcm = Vec::with_capacity(CHUNK_FRAMES * 8);
        let mut chunk = Box::new(Chunk::EMPTY);
        let mut decode_errors = 0;

        loop {
            if self.cancelled() {
                return Ok(());
            }
            let requested = self.ctl.seek_epoch.load(Ordering::Acquire);
            if requested != epoch {
                self.ctl
                    .processing_epoch
                    .store(requested, Ordering::Release);
                self.ctl.eof.store(false, Ordering::Release);
                let target = f64::from_bits(self.ctl.seek_target.load(Ordering::Relaxed));
                pos = match decode::seek_or_reopen(
                    &mut source,
                    &self.source,
                    &self.ctx,
                    &abort,
                    target,
                ) {
                    Ok(actual) => (actual * rate) as u64,
                    Err(_) if self.ctl.aborted() => continue,
                    Err(err) => return Err(err),
                };
                epoch = requested;
                pcm.clear();
                self.ctl.applied_epoch.store(epoch, Ordering::Release);
                continue;
            }
            if self.ctl.eof.load(Ordering::Acquire) {
                thread::sleep(IDLE);
                continue;
            }

            pcm.clear();
            let result = source.read(&mut pcm);
            let errors = source.take_decode_errors();
            if errors != 0 {
                decode_errors += errors;
                tracing::debug!(token = self.token, decode_errors, "track decode errors");
            }
            let more = match result {
                Ok(more) => more,
                Err(Error::Interrupted) => continue,
                Err(_) if self.cancelled() || self.ctl.seek_pending() => continue,
                Err(err) => return Err(err),
            };
            for frames in pcm.chunks(CHUNK_FRAMES * 2) {
                let n = frames.len() / 2;
                chunk.epoch = epoch;
                chunk.pos = pos;
                chunk.frames = n as u16;
                chunk.data[..frames.len()].copy_from_slice(frames);
                if !self.push(&chunk, epoch) {
                    break;
                }
                pos += n as u64;
            }
            if !more {
                self.ctl.eof.store(true, Ordering::Release);
            }
        }
    }

    /// Wait for room and push; false if a seek or cancel arrived meanwhile.
    fn push(&mut self, chunk: &Chunk, epoch: u32) -> bool {
        loop {
            if self.cancelled() || self.ctl.seek_epoch.load(Ordering::Acquire) != epoch {
                return false;
            }
            if !self.tx.is_full() {
                return self.tx.push(*chunk).is_ok();
            }
            thread::sleep(IDLE);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{Remote, Resolve, ResolveFuture};

    #[test]
    fn partial_storage_survives_chunk_boundaries_and_seek() {
        let mut track = Track::buffered(1, 48000, CHUNK_FRAMES + 2, false);
        let ptr = std::ptr::from_ref(&*track.partial);
        let mut out = Vec::new();
        track.pull(&mut out, 1);
        track.pull(&mut out, CHUNK_FRAMES);
        assert_eq!(track.used, Some(1));
        track.seek(0.0);
        assert_eq!(track.used, None);
        assert_eq!(ptr, std::ptr::from_ref(&*track.partial));
    }

    fn ctx(rate: u32) -> OpenContext {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        OpenContext {
            client: reqwest::Client::new(),
            runtime: rt.handle().clone(),
            out_rate: rate,
        }
    }

    fn drain(track: &mut Track) -> (Vec<f32>, Vec<u64>) {
        let mut out = Vec::new();
        let mut starts = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match track.pull(&mut out, 4096) {
                Pulled::Frames { pos, .. } => starts.push(pos),
                Pulled::Finished => return (out, starts),
                Pulled::Starved => {
                    assert!(std::time::Instant::now() < deadline, "track stalled");
                    thread::sleep(Duration::from_millis(1));
                }
            }
        }
    }

    #[test]
    fn fade_requires_a_quarter_second_of_current_pcm() {
        let mut track = Track::buffered(1, 8000, 2000, false);
        assert!(track.ready_for_fade());
        track.pull(&mut Vec::new(), 1);
        assert!(!track.ready_for_fade());
        let mut stale = Track::buffered(2, 8000, 4000, false);
        stale.seek(1.0);
        assert!(!stale.ready_for_fade());
    }

    #[test]
    fn http_can_read_during_seek_until_superseded_or_cancelled() {
        let ctl = TrackCtl::default();
        ctl.seek_epoch.store(1, Ordering::Release);
        assert!(ctl.aborted());
        ctl.processing_epoch.store(1, Ordering::Release);
        assert!(ctl.seek_pending());
        assert!(!ctl.aborted());
        ctl.seek_epoch.store(2, Ordering::Release);
        assert!(ctl.aborted());
        ctl.processing_epoch.store(2, Ordering::Release);
        ctl.applied_epoch.store(2, Ordering::Release);
        assert!(!ctl.seek_pending());
        assert!(!ctl.aborted());
        ctl.cancel.store(true, Ordering::Relaxed);
        assert!(ctl.aborted());
    }

    #[test]
    fn plays_a_synth_track_to_the_end_and_seeks() {
        let (tx, rx) = crossbeam::channel::unbounded();
        let source = Source::Synth {
            seed: 1,
            duration_secs: 1.0,
        };
        let mut track = Track::spawn(7, source, 0.0, ctx(8_000), tx).unwrap();
        let (out, starts) = drain(&mut track);
        assert_eq!(out.len(), 2 * 8_000);
        assert_eq!(starts[0], 0);
        assert!(matches!(
            rx.try_recv(),
            Ok(EngineEvent::TrackInfo { token: 7, .. })
        ));

        track.seek(0.5);
        let (out, starts) = drain(&mut track);
        assert_eq!(starts[0], 4_000);
        assert_eq!(out.len(), 2 * 4_000);
    }

    /// First call never answers; the second one fails.
    #[derive(Default)]
    struct Stuck(AtomicU32);

    impl Resolve for Stuck {
        fn resolve(&self, _id: Arc<str>) -> ResolveFuture {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                Box::pin(std::future::pending())
            } else {
                Box::pin(async { Err("gone".to_owned()) })
            }
        }
    }

    #[test]
    fn a_seek_while_opening_does_not_stall_the_track() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let ctx = OpenContext {
            client: reqwest::Client::new(),
            runtime: runtime.handle().clone(),
            out_rate: 8_000,
        };
        let (tx, rx) = crossbeam::channel::unbounded();
        let resolver = Arc::new(Stuck::default());
        let source = Source::Remote(Remote::new("a", resolver.clone()));
        let mut track = Track::spawn(9, source, 0.0, ctx, tx).unwrap();
        while resolver.0.load(Ordering::SeqCst) == 0 {
            thread::sleep(Duration::from_millis(1));
        }
        track.seek(1.0);
        let event = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            event,
            EngineEvent::TrackError {
                token: 9,
                message: "gone".into()
            }
        );
    }

    /// Lookup always fails, as without a network; a sealed copy is all there is.
    struct Offline(std::path::PathBuf, crate::storage::CacheKey);

    impl Resolve for Offline {
        fn resolve(&self, _id: Arc<str>) -> ResolveFuture {
            Box::pin(async { Err("unreachable".to_owned()) })
        }

        fn fallback(&self, _id: &str) -> Option<Box<dyn crate::audio::CachedFile>> {
            let reader = crate::storage::BlockReader::open(&self.0, self.1.clone()).ok()?;
            Some(Box::new(reader))
        }
    }

    #[test]
    fn plays_the_sealed_copy_when_there_is_no_stream() {
        let dir = crate::storage::test_dir("offline-track");
        let key = crate::storage::CacheKey::load_or_create(&dir.join("cache.key")).unwrap();
        let sealed = key.seal(include_bytes!("testdata/fragmented.m4a")).unwrap();
        std::fs::write(dir.join("copy"), sealed).unwrap();

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let ctx = OpenContext {
            client: reqwest::Client::new(),
            runtime: runtime.handle().clone(),
            out_rate: 48_000,
        };
        let (tx, _rx) = crossbeam::channel::unbounded();
        let resolver = Arc::new(Offline(dir.join("copy"), key));
        let source = Source::Remote(Remote::new("a", resolver));
        let mut track = Track::spawn(1, source, 0.0, ctx, tx).unwrap();
        let (out, _) = drain(&mut track);
        assert!(!out.is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
