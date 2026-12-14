//! cpal output (PipeWire host when available, ALSA otherwise) and the real-time callback.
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
    dsp::{AtomicF32, Dsp, DspParams},
    eq::EqSettings,
    spectrum::Tap,
};

/// Output rate used when the device supports it.
const PREFERRED_RATE: u32 = 48_000;
/// Sample ring between mixer and callback, in seconds of audio.
const RING_SECS: f32 = 0.5;
/// Mono samples the visualizer's ring holds (170 ms at 48 kHz); a full ring drops new ones.
const TAP_SAMPLES: usize = 8192;
/// Parameter sets in flight to the callback; it empties the ring every time it runs.
const PARAM_SETS: usize = 8;

/// State shared by the engine handle (UI thread), the mixer thread and the callback.
pub struct Shared {
    pub paused: AtomicBool,
    pub volume: AtomicF32,
    /// Frames the callback has taken from the ring (played or discarded), since engine start.
    pub read_pos: AtomicU64,
    /// Frames the mixer has written into the ring, since engine start.
    pub write_pos: AtomicU64,
    /// Everything before this frame is stale (seek / skip): drop it instead of playing it.
    pub discard_until: AtomicU64,
    pub underruns: AtomicU64,
    /// A track is supposed to be playing (an empty ring then counts as an underrun).
    pub active: AtomicBool,
    pub stream_failed: AtomicBool,
    /// Someone is reading the tap: copy the output into it.
    pub tapping: AtomicBool,
}

impl Shared {
    pub fn new() -> Self {
        Self {
            paused: AtomicBool::new(false),
            volume: AtomicF32::new(super::dsp::volume_curve(0.7)),
            read_pos: AtomicU64::new(0),
            write_pos: AtomicU64::new(0),
            discard_until: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            active: AtomicBool::new(false),
            stream_failed: AtomicBool::new(false),
            tapping: AtomicBool::new(false),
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
    let config = pick(PREFERRED_RATE)
        .or_else(|| pick(default.sample_rate()))
        .ok_or_else(|| Error::Output("device has no 32-bit float format".into()))?
        .config();
    let rate = config.sample_rate;
    let config = cpal::StreamConfig {
        buffer_size: cpal::BufferSize::Default,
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
        starving: true,
    };
    let cb_shared = Arc::clone(shared);
    let err_shared = Arc::clone(shared);
    let stream = device
        .build_output_stream::<f32, _, _>(
            config,
            move |data: &mut [f32], _: &cpal::OutputCallbackInfo| {
                render(data, channels, &mut state, &cb_shared);
            },
            move |_err| err_shared.stream_failed.store(true, Ordering::Relaxed),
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

/// What the callback keeps between calls. Created before the stream starts; never reallocated.
struct Callback {
    consumer: Consumer<f32>,
    updates: Consumer<DspParams>,
    tap: Producer<f32>,
    dsp: Dsp,
    read_pos: u64,
    /// The ring ran dry and has not delivered since. Waiting after a seek or load counts as
    /// starving too, so only a stall in running playback is reported as an underrun.
    starving: bool,
}

/// The real-time callback body.
fn render(data: &mut [f32], channels: usize, cb: &mut Callback, shared: &Shared) {
    let Callback {
        consumer,
        updates,
        tap,
        dsp,
        read_pos,
        starving,
    } = cb;
    dsp.refresh(updates);

    // Drop stale audio after a seek or skip; fade the new audio in.
    let until = shared.discard_until.load(Ordering::Acquire);
    if *read_pos < until {
        let stale = ((until - *read_pos) as usize * 2).min(consumer.slots()) & !1;
        if let Ok(chunk) = consumer.read_chunk(stale) {
            chunk.commit_all();
            *read_pos += (stale / 2) as u64;
        }
        dsp.set_gain(0.0);
        *starving = true;
    }

    let frames = data.len() / channels;
    let paused = shared.paused.load(Ordering::Relaxed);
    let target = if paused { 0.0 } else { shared.volume.load() };
    let tapping = shared.tapping.load(Ordering::Relaxed);
    let mut written = 0;
    if *read_pos >= until && !(paused && dsp.gain() < 1e-4) {
        let available = (consumer.slots() / 2).min(frames);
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
        if written < frames && !paused && shared.active.load(Ordering::Relaxed) {
            if !*starving {
                shared.underruns.fetch_add(1, Ordering::Relaxed);
            }
            *starving = true;
        } else if written > 0 {
            *starving = false;
        }
    }
    for s in &mut data[written * channels..] {
        *s = 0.0;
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
            starving: false,
        }
    }

    #[test]
    fn callback_discards_stale_audio_and_counts_underruns() {
        let shared = Shared::new();
        shared.volume.store(1.0);
        shared.active.store(true, Ordering::Relaxed);
        let (mut p, c) = RingBuffer::<f32>::new(64);
        let mut cb = callback(c);
        cb.dsp.set_gain(1.0);

        push(&mut p, &[(9.0, 9.0); 4]);
        shared.discard_until.store(4, Ordering::Release);
        push(&mut p, &[(0.25, -0.25); 2]);

        let mut out = [1.0f32; 3 * 4]; // 3 channels, 4 frames
        render(&mut out, 3, &mut cb, &shared);
        assert_eq!(cb.read_pos, 6);
        // Stale 9.0 frames never reach the output; the new audio fades in from 0; ch 3 silent.
        assert!(out.iter().all(|s| s.abs() < 0.3));
        assert_eq!(out[2], 0.0);
        assert_eq!(&out[6..], &[0.0; 6]);
        assert_eq!(shared.read_pos.load(Ordering::Relaxed), 6);
        // Running short right after a flush is buffering, not an underrun.
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);

        // Playback flows, then the ring runs dry: one underrun, not one per callback.
        push(&mut p, &[(0.1, 0.1); 4]);
        render(&mut out, 3, &mut cb, &shared);
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 0);
        for _ in 0..3 {
            render(&mut out, 3, &mut cb, &shared);
        }
        assert_eq!(shared.underruns.load(Ordering::Relaxed), 1);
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
        shared.paused.store(true, Ordering::Relaxed);
        let (mut p, c) = RingBuffer::<f32>::new(64);
        push(&mut p, &[(0.5, 0.5); 8]);
        let mut cb = callback(c);
        let mut out = [0.0f32; 8];
        render(&mut out, 2, &mut cb, &shared);
        assert_eq!(cb.read_pos, 0);
        assert_eq!(cb.consumer.slots(), 16);
    }
}
