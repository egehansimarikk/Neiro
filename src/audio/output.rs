//! cpal output (PipeWire/ALSA on Linux, shared WASAPI on Windows) and the real-time callback.
//!
//! The callback obeys CLAUDE.md constraint 3: it reads two `rtrb` consumers (samples and DSP
//! parameters) and atomics, runs [`Dsp`] on memory made beforehand, writes the device buffer and, while
//! the visualizer watches, pushes into the tap's `rtrb` ring. No allocation, no locks, no logging,
//! no I/O.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use rtrb::{Consumer, Producer, RingBuffer};

use super::{
    Error,
    diag::{Diag, Probe},
    dsp::{AtomicF32, Dsp, DspParams},
    eq::EqSettings,
    spectrum::Tap,
};

/// Output rate used when the device supports it.
#[cfg(target_os = "linux")]
const PREFERRED_RATE: u32 = 48_000;
/// Frames of latency asked of PipeWire at [`PREFERRED_RATE`] (43 ms), scaled to the stream's rate.
#[cfg(target_os = "linux")]
const TARGET_QUANTUM: u32 = 2048;
/// Sample ring between mixer and callback, in seconds of audio.
const RING_SECS: f32 = 0.5;
/// Mono samples the visualizer's ring holds (170 ms at 48 kHz); a full ring drops new ones.
const TAP_SAMPLES: usize = 8192;
/// Parameter sets in flight to the callback; it empties the ring every time it runs.
const PARAM_SETS: usize = 8;

/// State shared by the engine handle (UI thread), the mixer thread and the callback.
pub struct Shared {
    /// Low bit: paused. Upper bits count user commands, including repeated pauses.
    pub pause_state: AtomicU64,
    pub volume: AtomicF32,
    /// Frames the callback has taken from the ring (played or discarded), since engine start.
    pub read_pos: AtomicU64,
    /// Frames the mixer has written into the ring, since engine start.
    pub write_pos: AtomicU64,
    /// Everything before this frame is stale (seek / skip): drop it instead of playing it.
    pub discard_until: AtomicU64,
    /// A flush can leave discard_until unchanged when the ring is empty.
    pub flush_epoch: AtomicU64,
    pub underruns: AtomicU64,
    /// A track is supposed to be playing (an empty ring then counts as an underrun).
    pub active: AtomicBool,
    pub stream_failed: AtomicBool,
    /// The system refused the callback thread real-time priority; the mixer logs and clears it.
    pub realtime_denied: AtomicBool,
    /// Someone is reading the tap: copy the output into it.
    pub tapping: AtomicBool,
    /// Temporary crackle diagnostics.
    pub diag: Diag,
}

impl Shared {
    pub fn paused(&self) -> bool {
        self.pause_state.load(Ordering::Acquire) & 1 != 0
    }

    pub fn set_paused(&self, paused: bool) {
        self.pause_state
            .update(Ordering::Release, Ordering::Relaxed, |old| {
                (old & !1).wrapping_add(2) | u64::from(paused)
            });
    }

    pub fn resume_after_load(&self, expected: u64) {
        // Publish the flush before unpausing, unless a later UI command won.
        let _ = self.pause_state.compare_exchange(
            expected,
            expected & !1,
            Ordering::Release,
            Ordering::Relaxed,
        );
    }

    pub fn new() -> Self {
        Self {
            pause_state: AtomicU64::new(0),
            volume: AtomicF32::new(super::dsp::volume_curve(0.7)),
            read_pos: AtomicU64::new(0),
            write_pos: AtomicU64::new(0),
            discard_until: AtomicU64::new(0),
            flush_epoch: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            active: AtomicBool::new(false),
            stream_failed: AtomicBool::new(false),
            realtime_denied: AtomicBool::new(false),
            tapping: AtomicBool::new(false),
            diag: Diag::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    /// Stable cpal device id (string form).
    pub id: String,
    pub name: String,
}

pub struct Output {
    /// Dropping the stream stops the callback.
    _stream: cpal::Stream,
    pub rate: u32,
    pub channels: u16,
    pub device: String,
    pub host: &'static str,
}

pub fn list_devices(host: &cpal::Host) -> Vec<DeviceInfo> {
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    devices
        .filter_map(|d| {
            let id = d.id().ok()?.to_string();
            let name = d
                .description()
                .map_or_else(|_| id.clone(), |desc| desc.name().to_owned());
            Some(DeviceInfo { id, name })
        })
        .collect()
}

/// What the mixer holds of an open output's rings.
pub struct Ports {
    pub samples: Producer<f32>,
    pub params: Producer<DspParams>,
    /// The reading side of the visualizer's tap.
    pub tap: Tap,
}

/// Open `device_id` (or the default device) and start the callback with `eq` applied.
pub fn open(
    host: &cpal::Host,
    device_id: Option<&str>,
    shared: &Arc<Shared>,
    eq: &EqSettings,
) -> Result<(Output, Ports), Error> {
    let err = |e: &dyn std::fmt::Display| Error::Output(e.to_string());
    let device = match device_id {
        Some(id) => host
            .output_devices()
            .map_err(|e| err(&e))?
            .find(|d| d.id().is_ok_and(|d| d.to_string() == id))
            .ok_or_else(|| Error::Output(format!("device {id} is gone")))?,
        None => host
            .default_output_device()
            .ok_or_else(|| Error::Output("no output device".into()))?,
    };
    let name = device
        .description()
        .map_or_else(|_| "Output".to_owned(), |d| d.name().to_owned());

    let default = device.default_output_config().map_err(|e| err(&e))?;
    #[cfg(target_os = "windows")]
    let supported = {
        // Stay at the shared endpoint's mix rate and channel count.
        if default.sample_format() == cpal::SampleFormat::F32 {
            default
        } else {
            device
                .supported_output_configs()
                .map_err(|e| err(&e))?
                .filter(|c| {
                    c.sample_format() == cpal::SampleFormat::F32
                        && c.channels() == default.channels()
                })
                .find_map(|c| c.try_with_sample_rate(default.sample_rate()))
                .ok_or_else(|| Error::Output("no shared float output at the mix rate".into()))?
        }
    };
    #[cfg(target_os = "linux")]
    let supported = {
        // f32 at 48 kHz when offered: the usual PipeWire graph rate (PipeWire advertises up to 192 kHz
        // as its "default"). Otherwise the device's default rate.
        let f32_configs: Vec<_> = device
            .supported_output_configs()
            .map_err(|e| err(&e))?
            .filter(|c| c.sample_format() == cpal::SampleFormat::F32)
            .collect();
        let pick = |rate: u32| {
            f32_configs
                .iter()
                .filter(|c| c.channels() == default.channels())
                .chain(f32_configs.iter())
                .find_map(|c| c.try_with_sample_rate(rate))
        };
        pick(PREFERRED_RATE)
            .or_else(|| pick(default.sample_rate()))
            .ok_or_else(|| Error::Output("device has no 32-bit float format".into()))?
    };
    let config = supported.config();
    let rate = config.sample_rate;
    #[cfg(target_os = "linux")]
    let config = cpal::StreamConfig {
        buffer_size: buffer_size(host.id(), rate, *supported.buffer_size()),
        ..config
    };
    let channels = usize::from(config.channels.max(1));

    // Even capacity: the mixer writes and the callback reads whole stereo frames, so the ring's
    // wrap point never splits a frame.
    let capacity = ((rate as f32 * RING_SECS) as usize).max(1024) * 2;
    let (producer, consumer) = RingBuffer::<f32>::new(capacity);
    let (tap, tapped) = RingBuffer::<f32>::new(TAP_SAMPLES);

    let (params, updates) = RingBuffer::<DspParams>::new(PARAM_SETS);
    let mut dsp = Dsp::new(rate);
    dsp.apply(DspParams::new(eq, rate));

    let mut state = Callback {
        consumer,
        updates,
        tap,
        dsp,
        read_pos: shared.read_pos.load(Ordering::Acquire),
        rate: rate as usize,
        buffering: Buffering::Starting,
        last_frame: [0.0; 2],
        last_flush: shared.flush_epoch.load(Ordering::Acquire),
    };
    let mut probe = Probe::new(rate);
    let cb_shared = Arc::clone(shared);
    let err_shared = Arc::clone(shared);
    let stream = device
        .build_output_stream::<f32, _, _>(
            config,
            move |data: &mut [f32], info: &cpal::OutputCallbackInfo| {
                let graph_ns = info.timestamp().callback.as_nanos() as u64;
                let entered = probe.begin(&cb_shared.diag, data.len(), channels, graph_ns);
                render(data, channels, &mut state, &cb_shared);
                probe.end(&cb_shared.diag, entered);
            },
            // May run on the audio thread: atomics only.
            move |err| {
                let diag = &err_shared.diag;
                match err.kind() {
                    cpal::ErrorKind::Xrun => diag.xrun_reports.fetch_add(1, Ordering::Relaxed),
                    cpal::ErrorKind::DeviceChanged => diag.reroutes.fetch_add(1, Ordering::Relaxed),
                    _ => 0,
                };
                if err.kind() == cpal::ErrorKind::RealtimeDenied {
                    err_shared.realtime_denied.store(true, Ordering::Relaxed);
                } else if is_fatal(err.kind()) {
                    err_shared.stream_failed.store(true, Ordering::Relaxed);
                }
            },
            None,
        )
        .map_err(|e| err(&e))?;
    stream.play().map_err(|e| err(&e))?;

    Ok((
        Output {
            _stream: stream,
            rate,
            channels: config.channels,
            device: name,
            host: host.id().name(),
        },
        Ports {
            samples: producer,
            params,
            tap: Tap {
                samples: tapped,
                rate,
            },
        },
    ))
}

/// On PipeWire a fixed size becomes the stream's `node.latency`, so it does not leave the graph's
/// quantum wholly to other clients; kept within the server's limits, which `cpal` enforces. ALSA
/// keeps its own default.
#[cfg(target_os = "linux")]
fn buffer_size(
    host: cpal::HostId,
    rate: u32,
    supported: cpal::SupportedBufferSize,
) -> cpal::BufferSize {
    if host != cpal::HostId::PipeWire {
        return cpal::BufferSize::Default;
    }
    let target = (u64::from(TARGET_QUANTUM) * u64::from(rate) / u64::from(PREFERRED_RATE)) as u32;
    cpal::BufferSize::Fixed(match supported {
        // A maximum of 0: the server's limits are not known.
        cpal::SupportedBufferSize::Range { min, max } if max > 0 && min <= max => {
            target.clamp(min, max)
        }
        _ => target,
    })
}

/// Whether the stream has to be rebuilt. After an xrun or a move to another default device it
/// keeps running, and reopening it would only add a gap.
fn is_fatal(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Buffering {
    Starting,
    Running,
    Recovering,
}

/// What the callback keeps between calls. Created before the stream starts; never reallocated.
struct Callback {
    consumer: Consumer<f32>,
    updates: Consumer<DspParams>,
    tap: Producer<f32>,
    dsp: Dsp,
    read_pos: u64,
    rate: usize,
    buffering: Buffering,
    last_frame: [f32; 2],
    last_flush: u64,
}

/// Taper up to 3 ms of PCM. With no PCM left, decay the last output into silence.
fn fade_out(data: &mut [f32], channels: usize, written: usize, last_frame: [f32; 2], rate: usize) {
    let fade = (rate * 3 / 1000).max(1);
    let count = fade.min(if written == 0 {
        data.len() / channels
    } else {
        written
    });
    let start = written.saturating_sub(count) * channels;
    for (i, frame) in data[start..]
        .chunks_exact_mut(channels)
        .take(count)
        .enumerate()
    {
        let weight = (count - i - 1) as f32 / count as f32;
        for (sample, last) in frame.iter_mut().zip(last_frame) {
            let value = if written == 0 { last } else { *sample };
            *sample = value * weight;
        }
    }
}

/// The real-time callback body.
fn render(data: &mut [f32], channels: usize, cb: &mut Callback, shared: &Shared) {
    let Callback {
        consumer,
        updates,
        tap,
        dsp,
        read_pos,
        buffering,
        rate,
        last_frame,
        last_flush,
    } = cb;
    let paused = shared.paused();
    dsp.refresh(updates);

    // Bound this callback to PCM published before the epoch check. A concurrent
    // flush cannot sneak new samples into the old DSP state.
    let mut fill = consumer.slots() / 2;
    let epoch = shared.flush_epoch.load(Ordering::Acquire);
    let until = shared.discard_until.load(Ordering::Acquire);
    if epoch != *last_flush {
        *last_flush = epoch;
        dsp.reset_state();
        *last_frame = [0.0; 2];
        *buffering = Buffering::Starting;
    }
    if *read_pos < until {
        let stale = ((until - *read_pos) as usize).min(fill);
        if let Ok(chunk) = consumer.read_chunk(stale * 2) {
            chunk.commit_all();
            fill -= stale;
            *read_pos += stale as u64;
            if stale > 0 {
                shared.diag.flush_jumps.fetch_add(1, Ordering::Relaxed);
            }
        }
        dsp.set_gain(0.0);
        *buffering = Buffering::Starting;
    }

    let frames = data.len() / channels;
    let target = if paused { 0.0 } else { shared.volume.load() };
    let tapping = shared.tapping.load(Ordering::Relaxed);
    let mut written = 0;
    let active = shared.active.load(Ordering::Acquire);
    let playing = !paused && active;
    if playing && *buffering == Buffering::Running {
        shared
            .diag
            .fill_min
            .fetch_min(fill as u64, Ordering::Relaxed);
    }
    let threshold = match *buffering {
        Buffering::Starting => *rate / 10,
        Buffering::Recovering => *rate / 5,
        Buffering::Running => 0,
    };
    // At queue end the mixer clears active. Drain even a very short final tail.
    let ready = !active
        || threshold == 0
        || fill >= threshold.max(frames).min(consumer.buffer().capacity() / 2);
    if ready && *read_pos >= until && !(paused && dsp.gain() < 1e-4) {
        let available = fill.min(frames);
        if let Ok(chunk) = consumer.read_chunk(available * 2) {
            let (a, b) = chunk.as_slices();
            for &[l, r] in a.as_chunks::<2>().0.iter().chain(b.as_chunks::<2>().0) {
                let (l, r) = dsp.frame(l, r, target);
                if tapping {
                    // Wait-free; a full ring means the reader is behind and loses this one.
                    let _ = tap.push(dsp.tapped());
                }
                let out = &mut data[written * channels..(written + 1) * channels];
                if channels == 1 {
                    out[0] = 0.5 * (l + r);
                } else {
                    out[0] = l;
                    out[1] = r;
                    for s in &mut out[2..] {
                        *s = 0.0;
                    }
                }
                written += 1;
            }
            chunk.commit_all();
        }
        *read_pos += written as u64;
    }
    data[written * channels..].fill(0.0);
    if playing && ready && written < frames && *read_pos >= until {
        if *buffering == Buffering::Running {
            shared.underruns.fetch_add(1, Ordering::Relaxed);
            fade_out(data, channels, written, *last_frame, *rate);
        }
        dsp.set_gain(0.0);
        *buffering = Buffering::Recovering;
    } else if written > 0 {
        let last = &data[(written - 1) * channels..written * channels];
        *last_frame = [last[0], last[channels.min(2) - 1]];
        *buffering = if active {
            Buffering::Running
        } else {
            Buffering::Starting
        };
    }
    if playing && written < frames {
        let diag = &shared.diag;
        diag.short_callbacks.fetch_add(1, Ordering::Relaxed);
        diag.short_frames
            .fetch_add((frames - written) as u64, Ordering::Relaxed);
    }
    dsp.settle();
    shared.read_pos.store(*read_pos, Ordering::Release);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(p: &mut Producer<f32>, frames: &[(f32, f32)]) {
        for &(l, r) in frames {
            p.push(l).unwrap();
            p.push(r).unwrap();
        }
    }

    fn callback(consumer: Consumer<f32>) -> Callback {
        Callback {
            consumer,
            updates: RingBuffer::new(1).1,
            tap: RingBuffer::new(8).0,
            dsp: Dsp::new(48_000),
            read_pos: 0,
            rate: 48_000,
            buffering: Buffering::Running,
            last_frame: [0.0; 2],
            last_flush: 0,
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn pipewire_gets_a_quantum_within_the_servers_limits() {
        use cpal::{BufferSize, HostId, SupportedBufferSize};
        let range = |min, max| SupportedBufferSize::Range { min, max };
        let ask = |rate, supported| buffer_size(HostId::PipeWire, rate, supported);
        assert_eq!(ask(48_000, range(32, 8192)), BufferSize::Fixed(2048));
        assert_eq!(ask(96_000, range(32, 8192)), BufferSize::Fixed(4096));
        assert_eq!(ask(48_000, range(32, 1024)), BufferSize::Fixed(1024));
        assert_eq!(ask(44_100, range(2048, 2048)), BufferSize::Fixed(2048));
        assert_eq!(ask(48_000, range(0, 0)), BufferSize::Fixed(2048));
        assert_eq!(
            buffer_size(HostId::Alsa, 48_000, range(32, 8192)),
            BufferSize::Default
        );
    }

    #[test]
    fn an_xrun_or_a_reroute_does_not_rebuild_the_stream() {
        assert!(!is_fatal(cpal::ErrorKind::Xrun));
        assert!(!is_fatal(cpal::ErrorKind::DeviceChanged));
        assert!(!is_fatal(cpal::ErrorKind::RealtimeDenied));
        assert!(is_fatal(cpal::ErrorKind::DeviceNotAvailable));
        assert!(is_fatal(cpal::ErrorKind::StreamInvalidated));
    }

    #[test]
    fn repeated_empty_flushes_restart_the_gain_ramp() {
        let shared = Shared::new();
        shared.volume.store(1.0);
        let (mut p, c) = RingBuffer::new(8);
        let mut cb = callback(c);
        let mut out = [0.0; 2];
        for _ in 0..2 {
            cb.dsp.set_gain(1.0);
            shared.flush_epoch.fetch_add(1, Ordering::Release);
            render(&mut out, 2, &mut cb, &shared);
            assert_eq!(cb.dsp.gain(), 0.0);
        }
        push(&mut p, &[(0.5, 0.5)]);
        render(&mut out, 2, &mut cb, &shared);
        assert!(out[0] > 0.0 && out[0] < 0.01);
    }

    #[test]
    fn start_and_seek_wait_for_100_ms_but_eof_drains_the_tail() {
        let shared = Shared::new();
        shared.volume.store(1.0);
        shared.active.store(true, Ordering::Relaxed);
        let (mut p, c) = RingBuffer::new(48_000);
        let mut cb = callback(c);
        cb.buffering = Buffering::Starting;
        let mut out = [1.0; 12];
        push(&mut p, &[(0.5, -0.5); 4799]);
        render(&mut out, 3, &mut cb, &shared);
        assert_eq!(out, [0.0; 12]);
        assert_eq!(cb.read_pos, 0);
        push(&mut p, &[(0.5, -0.5)]);
        render(&mut out, 3, &mut cb, &shared);
        assert_eq!(cb.read_pos, 4);
        assert!(out[0] > 0.0);

        shared.discard_until.store(4800, Ordering::Release);
        shared.flush_epoch.fetch_add(1, Ordering::Release);
        push(&mut p, &[(-0.25, 0.25); 2]);
        render(&mut out, 3, &mut cb, &shared);
        assert_eq!(cb.read_pos, 4800);
        assert_eq!(out, [0.0; 12]);
        shared.active.store(false, Ordering::Release);
        render(&mut out, 3, &mut cb, &shared);
        assert_eq!(cb.read_pos, 4802);
        assert!(out[0] < 0.0 && out[1] > 0.0);
        assert_eq!(out[2], 0.0);
        assert_eq!(&out[6..], &[0.0; 6]);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn partial_and_empty_callbacks_fade_then_wait_for_200_ms() {
        let shared = Shared::new();
        shared.volume.store(1.0);
        shared.active.store(true, Ordering::Relaxed);
        let (mut p, c) = RingBuffer::new(48_000);
        let mut cb = callback(c);
        cb.dsp.set_gain(1.0);
        let mut out = [0.0; 512];
        push(&mut p, &[(0.5, -0.5); 200]);
        render(&mut out, 2, &mut cb, &shared);
        assert_eq!(out[0], 0.5);
        assert!(out[200] > out[300] && out[300] > 0.0);
        assert!(out[398..].iter().all(|&v| v == 0.0));
        assert_eq!(cb.dsp.gain(), 0.0);
        push(&mut p, &[(0.5, -0.5); 9599]);
        render(&mut out, 2, &mut cb, &shared);
        assert_eq!(out, [0.0; 512]);
        assert_eq!(cb.read_pos, 200);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 1);
        push(&mut p, &[(0.5, -0.5)]);
        render(&mut out, 2, &mut cb, &shared);
        assert!(out[0] > 0.0 && out[0] < out[510]);

        let remaining = cb.consumer.slots();
        cb.consumer.read_chunk(remaining).unwrap().commit_all();
        render(&mut out, 2, &mut cb, &shared);
        assert!(out[0] > out[100] && out[100] > 0.0);
        assert_eq!(out[286], 0.0);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 2);
        render(&mut out, 2, &mut cb, &shared);
        assert_eq!(out, [0.0; 512]);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn the_tap_gets_mono_samples_only_while_watched() {
        let shared = Shared::new();
        shared.volume.store(0.0);
        let (mut p, c) = RingBuffer::<f32>::new(64);
        let (tap, mut tapped) = RingBuffer::<f32>::new(3);
        let mut cb = Callback { tap, ..callback(c) };
        let mut out = [0.0f32; 8];
        push(&mut p, &[(0.5, 0.25); 4]);
        render(&mut out, 2, &mut cb, &shared);
        assert_eq!(tapped.slots(), 0);

        shared.tapping.store(true, Ordering::Relaxed);
        push(&mut p, &[(0.5, 0.25); 4]);
        render(&mut out, 2, &mut cb, &shared);
        // Before the volume (which is 0 here); what does not fit is dropped.
        assert_eq!(tapped.slots(), 3);
        assert!((tapped.pop().unwrap() - 0.375).abs() < 1e-6);
        assert_eq!(out, [0.0; 8]);
    }

    #[test]
    fn paused_callback_stops_consuming_after_the_ramp() {
        let shared = Shared::new();
        shared.set_paused(true);
        let (mut p, c) = RingBuffer::<f32>::new(64);
        push(&mut p, &[(0.5, 0.5); 8]);
        let mut cb = callback(c);
        let mut out = [0.0f32; 8];
        render(&mut out, 2, &mut cb, &shared);
        assert_eq!(cb.read_pos, 0);
        assert_eq!(cb.consumer.slots(), 16);
    }
}
