use std::io::{self, Cursor, ErrorKind, Read, Seek, SeekFrom};
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rodio::{ChannelCount, Sample, SampleRate, Source};
use symphonia::core::codecs::CODEC_TYPE_OPUS;
use symphonia::core::errors::Error;
use symphonia::core::formats::{FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};

use crate::playback_service::{DecodedOpus, OpusDecoder};

const SAMPLE_RATE: u32 = 48_000;
const MAX_PACKET_FRAMES: usize = 5_760;
const MAX_DECODED_SAMPLES: usize = 64 * 1024 * 1024;

pub(crate) struct BuiltinOpusDecoder;

/// Progressive WebM/Ogg Opus stream source that decodes one packet at a time
/// without downloading the entire file upfront.
pub(crate) struct ProgressiveOpusSource {
    format: Box<dyn FormatReader>,
    track_id: u32,
    decoder: opus_pure::OpusDecoder,
    channels: ChannelCount,
    sample_rate: SampleRate,
    duration: Option<Duration>,
    gain: f32,
    skip: usize,
    packet_samples: Vec<f32>,
    start: usize,
    end: usize,
    finished: bool,
}

struct ProgressiveContainer<R> {
    reader: R,
    length: u64,
    seek_enabled: Arc<AtomicBool>,
}

impl<R: Read> Read for ProgressiveContainer<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl<R: Seek> Seek for ProgressiveContainer<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.reader.seek(pos)
    }
}

impl<R: Read + Seek + Send + Sync> MediaSource for ProgressiveContainer<R> {
    fn is_seekable(&self) -> bool {
        self.seek_enabled.load(Ordering::Relaxed)
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

pub(crate) fn open_progressive<R: Read + Seek + Send + Sync + 'static>(
    reader: R,
    length: usize,
    at: Duration,
) -> Result<ProgressiveOpusSource, String> {
    let seek_enabled = Arc::new(AtomicBool::new(!at.is_zero()));
    let source = MediaSourceStream::new(
        Box::new(ProgressiveContainer {
            reader,
            length: length as u64,
            seek_enabled: Arc::clone(&seek_enabled),
        }),
        MediaSourceStreamOptions::default(),
    );
    let mut format = symphonia::default::get_probe()
        .format(
            &Default::default(),
            source,
            &FormatOptions {
                enable_gapless: true,
                ..Default::default()
            },
            &Default::default(),
        )
        .map_err(|error| error.to_string())?
        .format;
    seek_enabled.store(true, Ordering::Relaxed);
    let track = format
        .tracks()
        .iter()
        .find(|track| track.codec_params.codec == CODEC_TYPE_OPUS)
        .ok_or("no se encontró una pista Opus")?;
    let track_id = track.id;
    let duration = track
        .codec_params
        .n_frames
        .zip(track.codec_params.time_base)
        .filter(|(frames, _)| *frames > 0)
        .map(|(frames, tb)| tb.calc_time(frames).into());
    let header = track
        .codec_params
        .extra_data
        .as_deref()
        .filter(|header| header.starts_with(b"OpusHead") && header.len() >= 19)
        .ok_or("cabecera OpusHead inválida")?;
    let channels = NonZeroU16::new(u16::from(header[9]))
        .filter(|channels| channels.get() <= 2 && header[18] == 0)
        .ok_or("el decodificador Opus integrado admite mono y estéreo")?;
    let skip = if at.is_zero() {
        usize::from(u16::from_le_bytes([header[10], header[11]]))
    } else {
        0
    };
    let gain =
        10.0_f32.powf(f32::from(i16::from_le_bytes([header[16], header[17]])) / (256.0 * 20.0));
    let channel_count = usize::from(channels.get());
    let decoder = opus_pure::OpusDecoder::new(SAMPLE_RATE as i32, channel_count)
        .map_err(|error| error.to_string())?;
    if !at.is_zero() {
        format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: at.into(),
                    track_id: Some(track_id),
                },
            )
            .map_err(|error| error.to_string())?;
    }
    Ok(ProgressiveOpusSource {
        format,
        track_id,
        decoder,
        channels,
        sample_rate: NonZeroU32::new(SAMPLE_RATE).expect("fixed nonzero Opus output rate"),
        duration,
        gain,
        skip,
        packet_samples: vec![0.0; MAX_PACKET_FRAMES * channel_count],
        start: 0,
        end: 0,
        finished: false,
    })
}

impl Iterator for ProgressiveOpusSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        while self.start >= self.end {
            if self.finished {
                return None;
            }
            let packet = loop {
                match self.format.next_packet() {
                    Ok(packet) if packet.track_id() == self.track_id => break packet,
                    Ok(_) => continue,
                    Err(Error::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => {
                        self.finished = true;
                        return None;
                    }
                    Err(_) => {
                        self.finished = true;
                        return None;
                    }
                }
            };
            let Ok(frames) =
                self.decoder
                    .decode(packet.buf(), MAX_PACKET_FRAMES, &mut self.packet_samples)
            else {
                continue;
            };
            let ch = usize::from(self.channels.get());
            let trim_start = self.skip.max(packet.trim_start() as usize).min(frames);
            self.skip = self.skip.saturating_sub(frames);
            let trim_end = frames
                .saturating_sub(packet.trim_end() as usize)
                .max(trim_start);
            self.start = trim_start * ch;
            self.end = trim_end * ch;
        }
        let sample = self.packet_samples[self.start] * self.gain;
        self.start += 1;
        Some(sample)
    }
}

impl Source for ProgressiveOpusSource {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.duration
    }
}

impl OpusDecoder for BuiltinOpusDecoder {
    fn decode(&self, bytes: &[u8]) -> Result<DecodedOpus, String> {
        let source =
            MediaSourceStream::new(Box::new(Cursor::new(bytes.to_vec())), Default::default());
        let mut format = symphonia::default::get_probe()
            .format(
                &Default::default(),
                source,
                &FormatOptions {
                    enable_gapless: true,
                    ..Default::default()
                },
                &Default::default(),
            )
            .map_err(|error| error.to_string())?
            .format;
        let track = format
            .tracks()
            .iter()
            .find(|track| track.codec_params.codec == CODEC_TYPE_OPUS)
            .ok_or("no se encontró una pista Opus")?;
        let track_id = track.id;
        let header = track
            .codec_params
            .extra_data
            .as_deref()
            .filter(|header| header.starts_with(b"OpusHead") && header.len() >= 19)
            .ok_or("cabecera OpusHead inválida")?;
        let channels = NonZeroU16::new(u16::from(header[9]))
            .filter(|channels| channels.get() <= 2 && header[18] == 0)
            .ok_or("el decodificador Opus integrado admite mono y estéreo")?;
        let mut skip = usize::from(u16::from_le_bytes([header[10], header[11]]));
        let gain =
            10.0_f32.powf(f32::from(i16::from_le_bytes([header[16], header[17]])) / (256.0 * 20.0));
        let channel_count = usize::from(channels.get());
        let mut decoder = opus_pure::OpusDecoder::new(SAMPLE_RATE as i32, channel_count)
            .map_err(|error| error.to_string())?;
        let mut packet_samples = vec![0.0; MAX_PACKET_FRAMES * channel_count];
        let mut samples = Vec::new();
        loop {
            let packet = match format.next_packet() {
                Ok(packet) => packet,
                Err(Error::IoError(error)) if error.kind() == ErrorKind::UnexpectedEof => break,
                Err(error) => return Err(error.to_string()),
            };
            if packet.track_id() != track_id {
                continue;
            }
            let frames = decoder
                .decode(packet.buf(), MAX_PACKET_FRAMES, &mut packet_samples)
                .map_err(|error| error.to_string())?;
            let start = skip.max(packet.trim_start() as usize).min(frames);
            skip = skip.saturating_sub(frames);
            let end = frames.saturating_sub(packet.trim_end() as usize).max(start);
            let decoded = &packet_samples[start * channel_count..end * channel_count];
            if samples.len().saturating_add(decoded.len()) > MAX_DECODED_SAMPLES {
                return Err("el audio Opus decodificado supera el límite de memoria".into());
            }
            samples.extend(decoded.iter().map(|sample| *sample * gain));
        }
        if samples.is_empty() {
            return Err("la pista Opus no contiene muestras".into());
        }
        Ok(DecodedOpus {
            samples,
            channels,
            sample_rate: NonZeroU32::new(SAMPLE_RATE).expect("fixed nonzero Opus output rate"),
            duration: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_a_webm_opus_packet() {
        fn element(bytes: &mut Vec<u8>, id: &[u8], value: &[u8]) {
            bytes.extend_from_slice(id);
            let len = u16::try_from(value.len()).unwrap();
            assert!(len < 0x3fff);
            bytes.extend_from_slice(&(0x4000 | len).to_be_bytes());
            bytes.extend_from_slice(value);
        }

        let mut encoder =
            opus_pure::OpusEncoder::new(48_000, 1, opus_pure::Application::Audio).unwrap();
        let samples: Vec<_> = (0..960)
            .map(|i| 0.25 * (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin())
            .collect();
        let mut packet = [0; opus_pure::MAX_PACKET_BYTES];
        let packet_len = encoder.encode(&samples, 960, &mut packet).unwrap();

        let mut ebml = Vec::new();
        element(&mut ebml, &[0x42, 0x82], b"webm");
        let mut webm = Vec::new();
        element(&mut webm, &[0x1a, 0x45, 0xdf, 0xa3], &ebml);
        let mut segment = Vec::new();
        let mut info = Vec::new();
        element(&mut info, &[0x2a, 0xd7, 0xb1], &1_000_000_u32.to_be_bytes());
        element(&mut segment, &[0x15, 0x49, 0xa9, 0x66], &info);

        let mut track = Vec::new();
        element(&mut track, &[0xd7], &[1]); // TrackNumber
        element(&mut track, &[0x73, 0xc5], &[1]); // TrackUID
        element(&mut track, &[0x83], &[2]); // TrackType: audio
        element(&mut track, &[0x86], b"A_OPUS"); // CodecID
        let head = b"OpusHead\x01\x01\x00\x00\x80\xbb\x00\x00\x00\x00\x00";
        element(&mut track, &[0x63, 0xa2], head); // CodecPrivate
        let mut audio = Vec::new();
        element(&mut audio, &[0xb5], &48_000_f64.to_be_bytes()); // SamplingFrequency
        element(&mut audio, &[0x9f], &[1]); // Channels
        element(&mut track, &[0xe1], &audio);
        let mut tracks = Vec::new();
        element(&mut tracks, &[0xae], &track);
        element(&mut segment, &[0x16, 0x54, 0xae, 0x6b], &tracks);

        let mut cluster = Vec::new();
        element(&mut cluster, &[0xe7], &[0]); // Timestamp
        let mut block = vec![0x81, 0, 0, 0x80]; // Track 1, time 0, keyframe, no lacing
        block.extend_from_slice(&packet[..packet_len]);
        element(&mut cluster, &[0xa3], &block);
        element(&mut segment, &[0x1f, 0x43, 0xb6, 0x75], &cluster);
        element(&mut webm, &[0x18, 0x53, 0x80, 0x67], &segment);

        let decoded = BuiltinOpusDecoder.decode(&webm).unwrap();
        assert_eq!(decoded.channels.get(), 1);
        assert_eq!(decoded.sample_rate.get(), 48_000);
        assert_eq!(decoded.samples.len(), 960);
        assert!(decoded.samples.iter().any(|sample| sample.abs() > 0.01));

        let progressive = open_progressive(Cursor::new(webm.clone()), webm.len(), Duration::ZERO)
            .expect("progressive WebM/Opus should open");
        assert_eq!(progressive.channels().get(), 1);
        assert_eq!(progressive.sample_rate().get(), 48_000);
        let streamed: Vec<f32> = progressive.collect();
        assert_eq!(streamed.len(), decoded.samples.len());
        assert_eq!(streamed, decoded.samples);
    }
}
