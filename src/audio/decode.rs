//! Turning a [`Source`] into interleaved stereo `f32` at the output rate. Runs on a track thread.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    sync::{Arc, mpsc},
    time::Duration,
};

use symphonia::core::{
    codecs::{CodecParameters, audio::AudioDecoderOptions},
    errors::Error as SymError,
    formats::{
        FormatOptions, FormatReader, SeekMode, SeekTo, TrackType, probe::Hint,
        well_known::FORMAT_ID_MKV,
    },
    io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions},
    meta::{MetadataOptions, StandardTag},
    units::{Time, TimeBase, Timestamp},
};

use super::{
    CachedFile, Error, Remote, Source, TrackInfo,
    http::{Abort, HttpSource, OnComplete},
    resample::StereoResampler,
};

/// Something that produces stereo frames at the output rate.
pub trait PcmSource: Send {
    fn info(&self) -> &TrackInfo;
    /// Append the next block of interleaved stereo frames to `out`. `Ok(false)` at the end.
    fn read(&mut self, out: &mut Vec<f32>) -> Result<bool, Error>;
    /// Decode failures since the last readout, including packets of unknown duration.
    fn take_decode_errors(&mut self) -> u64 {
        0
    }
    /// Jump to `secs`; returns the position actually reached.
    fn seek(&mut self, secs: f64) -> Result<f64, Error>;
    /// The end of the stream has been reached.
    fn exhausted(&self) -> bool {
        false
    }
}

/// Everything a track thread needs to open its source.
pub struct OpenContext {
    pub client: reqwest::Client,
    pub runtime: tokio::runtime::Handle,
    pub out_rate: u32,
}

/// Open and probe `source`. Blocking network reads give up once `abort` says so.
pub fn open(
    source: &Source,
    ctx: &OpenContext,
    abort: Arc<dyn Abort>,
) -> Result<Box<dyn PcmSource>, Error> {
    let mut hint = Hint::new();
    let http = |url: String, on_complete: Option<OnComplete>, abort| {
        let stream = HttpSource::open(&ctx.client, &ctx.runtime, url, on_complete, abort)?;
        let len = stream.total_len();
        Ok::<_, Error>((Box::new(stream) as Box<dyn MediaSource>, len))
    };
    let (media, byte_len) = match source {
        #[cfg(test)]
        Source::Synth {
            seed,
            duration_secs,
        } => {
            return Ok(Box::new(super::test_synth::TestSynth::new(
                *seed,
                *duration_secs,
                ctx.out_rate,
            )));
        }
        Source::File(path) => {
            if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                hint.with_extension(ext);
            }
            file(File::open(path).map_err(|source| Error::OpenFile {
                path: path.clone(),
                source,
            })?)
        }
        Source::Url(url) => http(url.clone(), None, abort)?,
        Source::Remote(remote) => {
            if let Some(copy) = remote.cached() {
                match probe_cached(copy, ctx.out_rate) {
                    Ok(decoded) => return Ok(decoded),
                    Err(err) => {
                        tracing::warn!(%err, "unreadable cached stream; downloading it again");
                        remote.discard();
                    }
                }
            }
            let online = resolve(remote, ctx, abort.as_ref())
                .and_then(|url| http(url, Some(remote.keeper()), abort));
            match online {
                Ok(stream) => stream,
                Err(Error::Interrupted) => return Err(Error::Interrupted),
                // Offline, or YouTube said no: any copy is better than silence.
                Err(err) => {
                    let Some(copy) = remote.fallback() else {
                        return Err(err);
                    };
                    tracing::info!(%err, "no stream; playing the cached copy");
                    return probe_cached(copy, ctx.out_rate);
                }
            }
        }
    };
    probe(media, byte_len, &hint, ctx.out_rate)
}

fn file(file: File) -> (Box<dyn MediaSource>, Option<u64>) {
    let len = file.byte_len();
    (Box::new(file), len)
}

/// A cached stream as symphonia reads it.
struct CachedMedia(Box<dyn CachedFile>);

impl Read for CachedMedia {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

impl Seek for CachedMedia {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.0.seek(to)
    }
}

impl MediaSource for CachedMedia {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.0.size())
    }
}

fn probe_cached(copy: Box<dyn CachedFile>, out_rate: u32) -> Result<Box<dyn PcmSource>, Error> {
    let len = copy.size();
    let media = Box::new(CachedMedia(copy));
    probe(media, Some(len), &Hint::new(), out_rate)
}

/// `byte_len` is the file's size, which a stream may keep from `media` (see [`HttpSource`]).
fn probe(
    media: Box<dyn MediaSource>,
    byte_len: Option<u64>,
    hint: &Hint,
    out_rate: u32,
) -> Result<Box<dyn PcmSource>, Error> {
    let mss = MediaSourceStream::new(media, MediaSourceStreamOptions::default());
    let format = symphonia::default::get_probe()
        .probe(
            hint,
            mss,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
        .map_err(io_or_media)?;
    Ok(Box::new(Decoded::new(format, byte_len, out_rate)?))
}

/// Run the resolver on the I/O runtime and wait for it here, giving up if `abort` says so.
fn resolve(remote: &Remote, ctx: &OpenContext, abort: &dyn Abort) -> Result<String, Error> {
    let (tx, rx) = mpsc::channel();
    let future = remote.resolve();
    let task = ctx.runtime.spawn(async move {
        // The receiver is gone only if the track was abandoned.
        let _ = tx.send(future.await);
    });
    loop {
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(result) => return result.map_err(Error::Stream),
            Err(mpsc::RecvTimeoutError::Timeout) if abort.aborted() => {
                task.abort();
                return Err(Error::Interrupted);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(Error::Stream("the stream lookup stopped".into()));
            }
        }
    }
}

/// Seek `pcm` to `secs`. symphonia's demuxers are not reliable once they have hit the end of the
/// stream (mkv refuses to seek, isomp4 seeks but then fails to read), so an exhausted source,
/// or one whose seek fails, is reopened and the fresh reader is seeked instead.
pub fn seek_or_reopen(
    pcm: &mut Box<dyn PcmSource>,
    source: &Source,
    ctx: &OpenContext,
    abort: &Arc<dyn Abort>,
    secs: f64,
) -> Result<f64, Error> {
    if pcm.exhausted() {
        *pcm = open(source, ctx, Arc::clone(abort))?;
    }
    match pcm.seek(secs) {
        Err(Error::Media(err)) => {
            tracing::debug!(%err, secs, "seek failed; reopening the source");
            *pcm = open(source, ctx, Arc::clone(abort))?;
            pcm.seek(secs)
        }
        other => other,
    }
}

#[derive(Default)]
struct PacketLoss {
    errors: u64,
    fade_in: usize,
}

impl PacketLoss {
    fn missing(
        &mut self,
        tb: Option<TimeBase>,
        dur: symphonia::core::units::Duration,
        rate: u32,
    ) -> Option<u64> {
        self.errors += 1;
        // Packet duration already excludes trim. Bound untrusted metadata to one second.
        let seconds = tb?.calc_duration(dur)?.as_secs_f64();
        let frames = (seconds * f64::from(rate)).round() as u64;
        (seconds <= 1.0 && (1..=384_000).contains(&frames)).then_some(frames)
    }

    fn silence(&mut self, stereo: &mut Vec<f32>, frames: usize, rate: u32) {
        let last = stereo.last_chunk::<2>().copied().unwrap_or_default();
        stereo.clear();
        stereo.resize(frames * 2, 0.0);
        self.fade_in = (rate / 500).max(1) as usize;
        let fade = self.fade_in.min(frames);
        for (i, pair) in stereo
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .take(fade)
            .enumerate()
        {
            let gain = 1.0 - (i + 1) as f32 / fade as f32;
            *pair = last.map(|x| x * gain);
        }
    }

    fn resume(&mut self, stereo: &mut [f32], rate: u32) {
        let fade = (rate / 500).max(1) as f32;
        for pair in stereo.as_chunks_mut::<2>().0.iter_mut().take(self.fade_in) {
            self.fade_in -= 1;
            let gain = 1.0 - self.fade_in as f32 / fade;
            pair[0] *= gain;
            pair[1] *= gain;
        }
    }
}

struct Decoded {
    loss: PacketLoss,
    format: Box<dyn FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    track_id: u32,
    time_base: Option<TimeBase>,
    source_rate: u32,
    info: TrackInfo,
    resampler: Option<StereoResampler>,
    /// Decoded frames at the source rate, interleaved, before downmix.
    raw: Vec<f32>,
    stereo: Vec<f32>,
    /// Source-rate frames still to drop after an accurate seek.
    skip_frames: u64,
    /// Source-rate position of the next frame we output.
    src_pos: u64,
    /// Matroska only: the stated length in source-rate frames. Output stops there, which removes
    /// end padding the demuxer does not trim (`DiscardPadding`).
    end_frame: Option<u64>,
    flushed: bool,
}

impl Decoded {
    fn new(
        mut format: Box<dyn FormatReader>,
        byte_len: Option<u64>,
        out_rate: u32,
    ) -> Result<Self, Error> {
        let track = format
            .default_track(TrackType::Audio)
            .or_else(|| format.first_track_known_codec(TrackType::Audio))
            .ok_or(Error::NoAudioTrack)?;
        let Some(CodecParameters::Audio(params)) = &track.codec_params else {
            return Err(Error::NoAudioTrack);
        };
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(params, &AudioDecoderOptions::default())?;
        let track_id = track.id;
        let time_base = track.time_base;
        let source_rate = decoder
            .codec_params()
            .sample_rate
            .or(params.sample_rate)
            .ok_or(Error::NoAudioTrack)?;
        let channels = decoder
            .codec_params()
            .channels
            .as_ref()
            .or(params.channels.as_ref())
            .map_or(2, |c| c.count());

        // Per-track frame count or duration; Matroska only has a segment-level duration.
        let media = format.media_info();
        let duration_secs = track
            .num_frames
            .map(|frames| frames as f64 / f64::from(source_rate))
            .or_else(|| {
                let tb = time_base?;
                tb.calc_duration(track.duration?).map(|t| t.as_secs_f64())
            })
            .or_else(|| {
                let tb = media.time_base?;
                tb.calc_duration(media.duration?).map(|t| t.as_secs_f64())
            })
            // A fragmented MP4 without an index states a length of zero: that is "unknown".
            .filter(|&secs| secs > 0.0);
        let bitrate_kbps = match (byte_len, duration_secs) {
            (Some(bytes), Some(secs)) if secs > 1.0 => {
                Some((bytes as f64 * 8.0 / secs / 1000.0).round() as u32)
            }
            _ => None,
        };

        let (mut title, mut artist) = (None, None);
        if let Some(rev) = format.metadata().skip_to_latest() {
            for tag in &rev.media.tags {
                match &tag.std {
                    Some(StandardTag::TrackTitle(t)) => title = Some(t.to_string()),
                    Some(StandardTag::Artist(a)) => artist = Some(a.to_string()),
                    _ => {}
                }
            }
        }

        let info = TrackInfo {
            codec: codec_display_name(decoder.codec_info().short_name),
            source_rate,
            channels,
            bitrate_kbps,
            duration_secs,
            title,
            artist,
        };
        let resampler = (source_rate != out_rate)
            .then(|| StereoResampler::new(source_rate, out_rate))
            .transpose()?;
        // Not for MP4: a fragmented one may state only its first fragment's length.
        let end_frame = duration_secs
            .filter(|_| format.format_info().format == FORMAT_ID_MKV)
            .map(|d| (d * f64::from(source_rate)).round() as u64);
        Ok(Self {
            format,
            decoder,
            track_id,
            time_base,
            source_rate,
            info,
            resampler,
            loss: PacketLoss::default(),
            raw: Vec::new(),
            stereo: Vec::new(),
            skip_frames: 0,
            src_pos: 0,
            end_frame,
            flushed: false,
        })
    }

    /// Frames to drop at the start of a packet whose timestamp is negative (Matroska shifts
    /// timestamps back by the codec delay instead of trimming).
    fn leading_skip(&self, pts: Timestamp) -> u64 {
        if !pts.is_negative() {
            return 0;
        }
        let ahead = Timestamp::new(pts.get().saturating_neg());
        self.time_base
            .and_then(|tb| tb.calc_time(ahead))
            .map_or(0, |t| {
                (t.as_secs_f64() * f64::from(self.source_rate)).round() as u64
            })
    }
}

impl PcmSource for Decoded {
    fn info(&self) -> &TrackInfo {
        &self.info
    }

    fn read(&mut self, out: &mut Vec<f32>) -> Result<bool, Error> {
        let start_len = out.len();
        loop {
            let at_end = self.end_frame.is_some_and(|end| self.src_pos >= end);
            let packet = match self.format.next_packet() {
                Ok(Some(_)) if at_end => return self.finish(out, start_len),
                Ok(Some(p)) => p,
                Ok(None) => return self.finish(out, start_len),
                Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    return self.finish(out, start_len);
                }
                Err(e) => return Err(io_or_media(e)),
            };
            if packet.track_id != self.track_id {
                continue;
            }
            let lead = self.leading_skip(packet.pts);
            let (frames, channels) = match self.decoder.decode(&packet) {
                Ok(decoded) => {
                    let channels = decoded.spec().channels().count().max(1);
                    self.raw.clear();
                    decoded.copy_to_vec_interleaved(&mut self.raw);
                    ((self.raw.len() / channels) as u64, Some(channels))
                }
                Err(SymError::DecodeError(msg)) => {
                    let missing = self
                        .loss
                        .missing(self.time_base, packet.dur, self.source_rate);
                    tracing::debug!(msg, ?missing, "undecodable audio packet");
                    let Some(frames) = missing else { continue };
                    (frames, None)
                }
                Err(e) => return Err(io_or_media(e)),
            };
            // `lead` belongs to this packet only; `skip_frames` carries over until used up.
            let lead = lead.min(frames);
            let seek_skip = self.skip_frames.min(frames - lead);
            self.skip_frames -= seek_skip;
            let drop = lead + seek_skip;
            let keep = (frames - drop).min(
                self.end_frame
                    .map_or(u64::MAX, |end| end.saturating_sub(self.src_pos)),
            );
            if keep == 0 {
                continue;
            }
            self.src_pos += keep;
            if let Some(channels) = channels {
                let start = drop as usize * channels;
                let end = start + keep as usize * channels;
                self.stereo.clear();
                downmix_to_stereo(&self.raw[start..end], channels, &mut self.stereo);
                self.loss.resume(&mut self.stereo, self.source_rate);
            } else {
                self.loss
                    .silence(&mut self.stereo, keep as usize, self.source_rate);
            }
            match &mut self.resampler {
                Some(r) => r.process(&self.stereo, out)?,
                None => out.extend_from_slice(&self.stereo),
            }
            if out.len() > start_len {
                return Ok(true);
            }
        }
    }

    fn take_decode_errors(&mut self) -> u64 {
        std::mem::take(&mut self.loss.errors)
    }

    fn exhausted(&self) -> bool {
        self.flushed
    }

    fn seek(&mut self, secs: f64) -> Result<f64, Error> {
        let time = Time::try_from_secs_f64(secs.max(0.0)).unwrap_or(Time::ZERO);
        let seeked = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: Some(self.track_id),
                },
            )
            .map_err(io_or_media)?;
        self.decoder.reset();
        self.stereo.clear();
        self.loss.fade_in = 0;
        if let Some(r) = &mut self.resampler {
            r.reset();
        }
        self.flushed = false;
        let to_secs = |ts: Timestamp| {
            self.time_base
                .and_then(|tb| tb.calc_time(ts))
                .map(|t| t.as_secs_f64())
        };
        let required = to_secs(seeked.required_ts).unwrap_or(secs);
        let actual = to_secs(seeked.actual_ts).unwrap_or(required);
        self.src_pos = (required.max(0.0) * f64::from(self.source_rate)).round() as u64;
        // Accurate seek lands on a packet at or before the target: decode and drop the gap.
        self.skip_frames =
            ((required - actual).max(0.0) * f64::from(self.source_rate)).round() as u64;
        Ok(required.max(0.0))
    }
}

impl Decoded {
    /// End of stream: drain the resampler once, then report the end.
    fn finish(&mut self, out: &mut Vec<f32>, start_len: usize) -> Result<bool, Error> {
        if !self.flushed {
            self.flushed = true;
            if let Some(r) = &mut self.resampler {
                r.flush(out)?;
            }
        }
        Ok(out.len() > start_len)
    }
}

fn io_or_media(e: SymError) -> Error {
    match e {
        SymError::IoError(io)
            if io.get_ref().is_some_and(|inner| {
                inner
                    .downcast_ref::<Error>()
                    .is_some_and(|e| matches!(e, Error::Interrupted))
            }) =>
        {
            Error::Interrupted
        }
        other => Error::Media(other),
    }
}

/// Interleaved N-channel → interleaved stereo. Mono is duplicated; for more than two channels
/// the front pair is kept (YouTube audio is stereo; surround files are a local-file edge case).
fn downmix_to_stereo(input: &[f32], channels: usize, out: &mut Vec<f32>) {
    match channels {
        2 => out.extend_from_slice(input),
        1 => out.extend(input.iter().flat_map(|&s| [s, s])),
        n => out.extend(input.chunks_exact(n).flat_map(|f| [f[0], f[1]])),
    }
}

fn codec_display_name(short: &str) -> String {
    match short {
        "aac" => "AAC".into(),
        "flac" => "FLAC".into(),
        "vorbis" => "Vorbis".into(),
        "mp3" | "mp2" | "mp1" => short.to_uppercase(),
        s if s.starts_with("pcm") => "PCM".into(),
        s => s.to_uppercase(),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        net::TcpListener,
        sync::Mutex,
        time::Instant,
    };

    use super::*;

    #[test]
    fn packet_loss_counts_unknown_durations_and_fades_known_gaps() {
        use symphonia::core::units::Duration as Ticks;
        let mut loss = PacketLoss::default();
        let tb = TimeBase::try_from_recip(44100);
        assert_eq!(loss.missing(None, Ticks::new(1024), 44100), None);
        assert_eq!(loss.missing(tb, Ticks::new(0), 44100), None);
        assert_eq!(loss.missing(tb, Ticks::new(90000), 44100), None);
        assert_eq!(loss.missing(tb, Ticks::new(1024), 44100), Some(1024));
        assert_eq!(loss.errors, 4);
        let mut pcm = vec![1.0, -1.0];
        loss.silence(&mut pcm, 1024, 44100);
        assert_eq!(pcm.len(), 2048);
        assert!(pcm[0] > 0.98 && pcm[1] == -pcm[0]);
        assert!(pcm[174..].iter().all(|&x| x == 0.0));
        pcm.fill(1.0);
        loss.resume(&mut pcm[..8], 44100);
        loss.resume(&mut pcm[8..], 44100);
        assert!(pcm[0] < 0.02 && pcm[8] > pcm[6]);
        assert_eq!(pcm[174], 1.0);
    }

    #[test]
    fn downmixes() {
        let mut out = Vec::new();
        downmix_to_stereo(&[0.1, 0.2], 1, &mut out);
        assert_eq!(out, [0.1, 0.1, 0.2, 0.2]);
        out.clear();
        downmix_to_stereo(&[1.0, 2.0, 3.0, 4.0, 5.0, 6.0], 3, &mut out);
        assert_eq!(out, [1.0, 2.0, 4.0, 5.0]);
    }

    /// Decodes the files or URLs in `NEIRO_TEST_MEDIA` (comma-separated): each must be a stereo 1 kHz
    /// sine of known length, e.g. made with
    /// `ffmpeg -f lavfi -i sine=frequency=1000:duration=6 -ac 2 -c:a aac tone.m4a`.
    /// Checks length, pitch (zero crossings) and seek accuracy at a 48 kHz output rate.
    #[test]
    #[ignore = "needs media files: set NEIRO_TEST_MEDIA"]
    fn decodes_media_files() {
        struct Never;
        impl Abort for Never {
            fn aborted(&self) -> bool {
                false
            }
        }
        let files = std::env::var("NEIRO_TEST_MEDIA").expect("set NEIRO_TEST_MEDIA");
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let ctx = OpenContext {
            client: reqwest::Client::new(),
            runtime: rt.handle().clone(),
            out_rate: 48_000,
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let ctx = OpenContext {
            runtime: rt.handle().clone(),
            ..ctx
        };
        for file in files.split(',') {
            let source = Source::from_arg(file);
            let mut pcm = open(&source, &ctx, Arc::new(Never)).unwrap();
            let info = pcm.info().clone();
            let duration = info.duration_secs;
            let mut out = Vec::new();
            while pcm.read(&mut out).unwrap() {}
            let secs = out.len() as f64 / 2.0 / 48_000.0;
            let crossings = out
                .as_chunks::<2>()
                .0
                .iter()
                .map(|f| f[0])
                .collect::<Vec<_>>()
                .windows(2)
                .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
                .count() as f64;
            let hz = crossings / 2.0 / secs;
            println!("{file}: {info:?} decoded {secs:.3}s, {hz:.1} Hz");
            assert!((hz - 1_000.0).abs() < 5.0, "{file}: {hz} Hz");
            // Without range support a stream is not seekable and may have no known length.
            let Some(duration) = duration else {
                assert!(secs > 1.0, "{file}: decoded only {secs}s");
                continue;
            };
            assert!(
                (secs - duration).abs() < 0.05,
                "{file}: {secs} vs {duration}"
            );

            // Seek mid-stream, and again after the end was reached.
            for after_eof in [false, true] {
                let mut pcm = open(&source, &ctx, Arc::new(Never)).unwrap();
                let mut head = Vec::new();
                while head.len() < 48_000 * 2 && pcm.read(&mut head).unwrap() {}
                if after_eof {
                    while pcm.read(&mut head).unwrap() {}
                }
                let never: Arc<dyn Abort> = Arc::new(Never);
                let at = seek_or_reopen(&mut pcm, &source, &ctx, &never, duration / 2.0).unwrap();
                let mut rest = Vec::new();
                while pcm.read(&mut rest).unwrap() {}
                let left = rest.len() as f64 / 2.0 / 48_000.0;
                println!("{file}: seek (after eof: {after_eof}) → {at:.3}s, {left:.3}s left");
                assert!(
                    (at + left - duration).abs() < 0.05,
                    "{file}: seek {at} + {left}"
                );
            }
        }
    }

    /// A server that sends the first `head` bytes of `data` and then nothing more, on a link that
    /// stays open: whatever playback needs before it starts has to be within the head. Returns
    /// the URL and the first byte of every request.
    fn stalling_server(data: &'static [u8], head: usize) -> (String, Arc<Mutex<Vec<usize>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        std::thread::spawn(move || {
            let mut open = Vec::new();
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut line, mut start) = (String::new(), 0);
                while reader.read_line(&mut line).unwrap() > 2 {
                    if let Some(range) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                        start = range.split('-').next().unwrap().parse().unwrap();
                    }
                    line.clear();
                }
                seen.lock().unwrap().push(start);
                let (end, total) = (data.len() - 1, data.len());
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\n\
                     Content-Range: bytes {start}-{end}/{total}\r\n\r\n",
                    total - start
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream
                    .write_all(&data[start.min(head)..head.max(start.min(head))])
                    .unwrap();
                open.push(stream);
            }
        });
        (url, requests)
    }

    struct Deadline(Instant);

    impl Abort for Deadline {
        fn aborted(&self) -> bool {
            Instant::now() > self.0
        }
    }

    /// The fixture is laid out like YouTube's audio (`moov`, `sidx`, then fragments), made with
    /// `ffmpeg -f lavfi -i sine=frequency=1000:duration=4 -ac 2 -ar 44100 -c:a aac -b:a 96k
    /// -movflags +frag_keyframe+empty_moov+default_base_moof+global_sidx -frag_duration 500000`.
    #[test]
    fn an_mp4_stream_plays_before_it_has_arrived() {
        const DATA: &[u8] = include_bytes!("testdata/fragmented.m4a");
        let (url, requests) = stalling_server(DATA, DATA.len() / 3);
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
        let deadline = Arc::new(Deadline(Instant::now() + Duration::from_secs(5)));
        let mut pcm = open(&Source::Url(url), &ctx, deadline).expect("opens from the head");
        let mut out = Vec::new();
        // Half a second of audio.
        while out.len() < 48_000 && pcm.read(&mut out).unwrap() {}
        assert!(out.len() >= 48_000);
        // The length is still known, for the telemetry's bit rate.
        assert!(pcm.info().bitrate_kbps.is_some());
        // One request: nothing made the download jump elsewhere.
        assert_eq!(*requests.lock().unwrap(), [0]);
    }

    #[test]
    fn names_codecs() {
        assert_eq!(codec_display_name("aac"), "AAC");
        assert_eq!(codec_display_name("pcm_s16le"), "PCM");
        assert_eq!(codec_display_name("mp3"), "MP3");
    }
}
