//! Opus for symphonia: wraps the pure-Rust `opus-decoder` crate as a symphonia `AudioDecoder`, so
//! WebM/Matroska (YouTube itag 251) and Ogg Opus go through the normal codec registry.

use std::sync::LazyLock;

use symphonia::core::{
    audio::{
        AsGenericAudioBufferRef, AudioBuffer, AudioMut, AudioSpec, Channels, GenericAudioBufferRef,
        Position,
    },
    codecs::{
        CodecInfo,
        audio::{
            AudioCodecParameters, AudioDecoder, AudioDecoderOptions, FinalizeResult,
            well_known::CODEC_ID_OPUS,
        },
        registry::{CodecRegistry, RegisterableAudioDecoder, SupportedAudioCodec},
    },
    errors::{Result, decode_error, unsupported_error},
    packet::PacketRef,
};

/// Opus always decodes at 48 kHz (RFC 7845 §5.1: the output rate is independent of the input rate).
pub const OPUS_RATE: u32 = 48_000;
/// 120 ms at 48 kHz: the longest Opus packet.
const MAX_FRAMES: usize = opus_decoder::OpusDecoder::MAX_FRAME_SIZE_48K;

/// The default symphonia codecs plus Opus.
pub static CODECS: LazyLock<CodecRegistry> = LazyLock::new(|| {
    let mut registry = CodecRegistry::new();
    symphonia::default::register_enabled_codecs(&mut registry);
    registry.register_audio_decoder::<OpusDecoder>();
    registry
});

pub struct OpusDecoder {
    params: AudioCodecParameters,
    decoder: opus_decoder::OpusDecoder,
    channels: usize,
    pcm: Vec<f32>,
    buf: AudioBuffer<f32>,
}

impl OpusDecoder {
    fn try_new(params: &AudioCodecParameters) -> Result<Self> {
        let channels = params
            .channels
            .as_ref()
            .map(Channels::count)
            .or_else(|| params.extra_data.as_deref().and_then(opus_head_channels))
            .unwrap_or(2);
        if !(1..=2).contains(&channels) {
            return unsupported_error("opus: only mono and stereo streams are supported");
        }
        let decoder = opus_decoder::OpusDecoder::new(OPUS_RATE, channels)
            .or_else(|_| unsupported_error("opus: decoder rejected the stream parameters"))?;
        let layout = if channels == 1 {
            Channels::Positioned(Position::FRONT_CENTER)
        } else {
            Channels::Positioned(Position::FRONT_LEFT | Position::FRONT_RIGHT)
        };
        let mut params = params.clone();
        params.sample_rate = Some(OPUS_RATE);
        params.channels = Some(layout.clone());
        Ok(Self {
            params,
            decoder,
            channels,
            pcm: vec![0.0; MAX_FRAMES * channels],
            buf: AudioBuffer::new(AudioSpec::new(OPUS_RATE, layout), MAX_FRAMES),
        })
    }

    fn decode_inner(&mut self, packet: &PacketRef<'_>) -> Result<()> {
        self.buf.clear();
        let frames = self
            .decoder
            .decode_float(packet.data, &mut self.pcm, false)
            .or_else(|_| decode_error("opus: invalid packet"))?;
        let frames = frames.min(MAX_FRAMES);
        self.buf.render_uninit(Some(frames));
        for ch in 0..self.channels {
            if let Some(plane) = self.buf.plane_mut(ch) {
                for (i, s) in plane.iter_mut().enumerate() {
                    *s = self.pcm[i * self.channels + ch];
                }
            }
        }
        // Encoder delay (pre-skip) and end padding, as signalled by the demuxer.
        let start = usize::try_from(packet.trim_start.get()).unwrap_or(usize::MAX);
        let end = usize::try_from(packet.trim_end.get()).unwrap_or(usize::MAX);
        if start.saturating_add(end) >= frames {
            self.buf.clear();
        } else if start > 0 || end > 0 {
            self.buf.trim(start, end);
        }
        Ok(())
    }
}

/// Channel count from an `OpusHead` (RFC 7845 §5.1): magic, version, channel count at byte 9.
fn opus_head_channels(head: &[u8]) -> Option<usize> {
    (head.len() >= 19 && head.starts_with(b"OpusHead")).then(|| usize::from(head[9]))
}

impl AudioDecoder for OpusDecoder {
    fn reset(&mut self) {
        self.decoder.reset();
    }

    fn codec_info(&self) -> &CodecInfo {
        &Self::supported_codecs()[0].info
    }

    fn codec_params(&self) -> &AudioCodecParameters {
        &self.params
    }

    fn decode_ref(&mut self, packet: &PacketRef<'_>) -> Result<GenericAudioBufferRef<'_>> {
        match self.decode_inner(packet) {
            Ok(()) => Ok(self.buf.as_generic_audio_buffer_ref()),
            Err(err) => {
                self.buf.clear();
                Err(err)
            }
        }
    }

    fn finalize(&mut self) -> FinalizeResult {
        FinalizeResult::default()
    }

    fn last_decoded(&self) -> GenericAudioBufferRef<'_> {
        self.buf.as_generic_audio_buffer_ref()
    }
}

impl RegisterableAudioDecoder for OpusDecoder {
    fn try_registry_new(
        params: &AudioCodecParameters,
        _opts: &AudioDecoderOptions,
    ) -> Result<Box<dyn AudioDecoder>>
    where
        Self: Sized,
    {
        Ok(Box::new(Self::try_new(params)?))
    }

    fn supported_codecs() -> &'static [SupportedAudioCodec] {
        &[SupportedAudioCodec {
            id: CODEC_ID_OPUS,
            info: CodecInfo {
                short_name: "opus",
                long_name: "Opus (opus-decoder, pure Rust)",
                profiles: &[],
            },
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_channel_count_from_opus_head() {
        let mut head = b"OpusHead".to_vec();
        head.extend_from_slice(&[1, 2, 0x38, 0x01, 0x80, 0xBB, 0, 0, 0, 0, 0]);
        assert_eq!(opus_head_channels(&head), Some(2));
        assert_eq!(opus_head_channels(b"NotOpus"), None);
    }

    #[test]
    fn opus_is_registered() {
        assert!(CODECS.get_audio_decoder(CODEC_ID_OPUS).is_some());
    }
}
