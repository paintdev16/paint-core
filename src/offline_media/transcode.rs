use std::io::Cursor;
use std::num::NonZeroU32;

use opus_pure::{Application, OpusEncoder};
use rodio::{Decoder, Source, source::UniformSourceIterator};
use shine_rs::{Mp3EncoderConfig, StereoMode, encode_pcm_to_mp3};

use super::ExportFormat;

const ENCODER_RATE: NonZeroU32 = NonZeroU32::new(48_000).unwrap();

pub(super) fn encode(input: &[u8], format: ExportFormat) -> Result<Vec<u8>, String> {
    let decoder = Decoder::try_from(Cursor::new(input.to_vec())).map_err(|e| e.to_string())?;
    let channels = decoder.channels();
    if channels.get() > 2 {
        return Err("la conversión integrada requiere audio mono o estéreo".into());
    }
    let samples = UniformSourceIterator::new(decoder, channels, ENCODER_RATE);
    match format {
        ExportFormat::Opus => {
            let pcm: Vec<_> = samples.collect();
            let mut encoder =
                OpusEncoder::new(48_000, usize::from(channels.get()), Application::Audio)
                    .map_err(|e| e.to_string())?;
            encoder.bitrate_bps = if channels.get() == 1 { 64_000 } else { 128_000 };
            encoder
                .encode_ogg(&pcm, Vec::new())
                .map_err(|e| e.to_string())
        }
        ExportFormat::Mp3 => {
            let mono = channels.get() == 1;
            let pcm: Vec<_> = samples
                .map(|sample| (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)
                .collect();
            let config = Mp3EncoderConfig::new()
                .sample_rate(ENCODER_RATE.get())
                .bitrate(if mono { 96 } else { 192 })
                .channels(if mono { 1 } else { 2 })
                .stereo_mode(if mono {
                    StereoMode::Mono
                } else {
                    StereoMode::Stereo
                });
            encode_pcm_to_mp3(config, &pcm).map_err(|e| e.to_string())
        }
        _ => Err("formato de salida incompatible con la conversión integrada".into()),
    }
}
