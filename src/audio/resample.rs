//! Fixed-ratio stereo sample-rate conversion (e.g. AAC 44.1 kHz → a 48 kHz device) with rubato's
//! FFT resampler. Runs on the track thread. Removes the resampler's start-up delay and pads the
//! tail on `flush`, so the output length matches `input × out / in`.

use audioadapter_buffers::direct::InterleavedSlice;
use rubato::{Fft, FixedSync, Resampler as _};

use super::Error;

const CHANNELS: usize = 2;
const CHUNK_FRAMES: usize = 1024;

pub struct StereoResampler {
    inner: Fft<f32>,
    in_rate: u64,
    out_rate: u64,
    /// Interleaved input not yet processed (always less than one chunk after `process`).
    pending: Vec<f32>,
    scratch: Vec<f32>,
    /// Output frames still to drop to cancel the resampler delay.
    delay_left: usize,
    in_frames: u64,
    out_frames: u64,
}

impl StereoResampler {
    pub fn new(in_rate: u32, out_rate: u32) -> Result<Self, Error> {
        let inner = Fft::<f32>::new(
            in_rate as usize,
            out_rate as usize,
            CHUNK_FRAMES,
            CHANNELS,
            FixedSync::Input,
        )
        .map_err(|e| Error::Resample(e.to_string()))?;
        let scratch = vec![0.0; inner.output_frames_max() * CHANNELS];
        let delay_left = inner.output_delay();
        Ok(Self {
            inner,
            in_rate: u64::from(in_rate),
            out_rate: u64::from(out_rate),
            pending: Vec::with_capacity(CHUNK_FRAMES * CHANNELS * 2),
            scratch,
            delay_left,
            in_frames: 0,
            out_frames: 0,
        })
    }

    /// Forget all state (after a seek).
    pub fn reset(&mut self) {
        self.inner.reset();
        self.pending.clear();
        self.delay_left = self.inner.output_delay();
        self.in_frames = 0;
        self.out_frames = 0;
    }

    /// Resample interleaved stereo `input`, appending whatever output is ready to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) -> Result<(), Error> {
        self.pending.extend_from_slice(input);
        self.in_frames += (input.len() / CHANNELS) as u64;
        let chunk = self.inner.input_frames_next() * CHANNELS;
        let mut offset = 0;
        while self.pending.len() - offset >= chunk {
            self.run_chunk(offset, out, u64::MAX)?;
            offset += chunk;
        }
        self.pending.drain(..offset);
        Ok(())
    }

    /// Push out the remaining input (end of stream), zero-padding the last chunk.
    pub fn flush(&mut self, out: &mut Vec<f32>) -> Result<(), Error> {
        let expected = self.in_frames * self.out_rate / self.in_rate.max(1);
        // The delay plus a partial chunk can need a few extra rounds; bound them.
        for _ in 0..8 {
            if self.out_frames >= expected {
                break;
            }
            let chunk = self.inner.input_frames_next() * CHANNELS;
            self.pending.resize(chunk, 0.0);
            self.run_chunk(0, out, expected)?;
            self.pending.clear();
        }
        self.pending.clear();
        Ok(())
    }

    fn run_chunk(&mut self, offset: usize, out: &mut Vec<f32>, limit: u64) -> Result<(), Error> {
        let frames_in = self.inner.input_frames_next();
        let input = &self.pending[offset..offset + frames_in * CHANNELS];
        let adapter_in = InterleavedSlice::new(input, CHANNELS, frames_in)
            .map_err(|e| Error::Resample(e.to_string()))?;
        let capacity = self.scratch.len() / CHANNELS;
        let mut adapter_out = InterleavedSlice::new_mut(&mut self.scratch, CHANNELS, capacity)
            .map_err(|e| Error::Resample(e.to_string()))?;
        let (_, produced) = self
            .inner
            .process_into_buffer(&adapter_in, &mut adapter_out, None)
            .map_err(|e| Error::Resample(e.to_string()))?;
        let skip = self.delay_left.min(produced);
        self.delay_left -= skip;
        let available = (produced - skip) as u64;
        let take = available.min(limit.saturating_sub(self.out_frames)) as usize;
        out.extend_from_slice(&self.scratch[skip * CHANNELS..(skip + take) * CHANNELS]);
        self.out_frames += take as u64;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_length_and_frequency() {
        let (rate_in, rate_out) = (44_100u32, 48_000u32);
        let mut r = StereoResampler::new(rate_in, rate_out).unwrap();
        let seconds = 1.0;
        let n = (f64::from(rate_in) * seconds) as usize;
        let tone = |i: usize| {
            (std::f64::consts::TAU * 1_000.0 * i as f64 / f64::from(rate_in)).sin() as f32
        };
        let input: Vec<f32> = (0..n).flat_map(|i| [tone(i), tone(i)]).collect();
        let mut out = Vec::new();
        for block in input.chunks(2 * 777) {
            r.process(block, &mut out).unwrap();
        }
        r.flush(&mut out).unwrap();
        let frames = out.len() / 2;
        assert_eq!(frames as u64, n as u64 * 48_000 / 44_100);

        // Zero crossings of a 1 kHz tone over one second ≈ 2000.
        let crossings = out
            .as_chunks::<2>()
            .0
            .iter()
            .map(|f| f[0])
            .collect::<Vec<_>>()
            .windows(2)
            .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
            .count();
        assert!((1_990..=2_010).contains(&crossings), "{crossings}");
    }
}
