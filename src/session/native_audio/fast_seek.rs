use std::io::{self, Read, Seek, SeekFrom};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use rodio::{ChannelCount, Sample, SampleRate, Source};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{CODEC_TYPE_AAC, Decoder, DecoderOptions},
    errors::Error,
    formats::{FormatOptions, FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions},
    meta::MetadataOptions,
    probe::Hint,
};

pub(super) fn open(
    reader: impl Read + Seek + Send + Sync + 'static,
    length: usize,
    at: Duration,
) -> Option<impl Source + Send> {
    let mut format = probe(reader, length)?;
    let [track] = format.tracks() else {
        return None;
    };
    let params = &track.codec_params;
    if params.codec != CODEC_TYPE_AAC {
        return None;
    }

    let track_id = track.id;
    let time_base = params.time_base?;
    let total_duration = params
        .n_frames
        .filter(|&frames| frames != 0)
        .map(|frames| time_base.calc_time(frames).into());
    let mut decoder = symphonia::default::get_codecs()
        .make(params, &DecoderOptions::default())
        .ok()?;
    let (samples, spec, offset) = if at.is_zero() {
        let packet = format.next_packet().ok()?;
        if packet.track_id() != track_id {
            return None;
        }
        let block = decoder.decode(&packet).ok()?;
        let spec = *block.spec();
        let mut samples = SampleBuffer::new(block.capacity() as u64, spec);
        samples.copy_interleaved_ref(block);
        if samples.len() == 0 {
            return None;
        }
        (samples, spec, 0)
    } else {
        let seek = format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: at.into(),
                    track_id: Some(track_id),
                },
            )
            .ok()?;

        let packet = format.next_packet().ok()?;
        if packet.track_id() != track_id || packet.ts() != seek.actual_ts {
            return None;
        }
        let block = decoder.decode(&packet).ok()?;
        let spec = *block.spec();
        let mut samples = SampleBuffer::new(block.capacity() as u64, spec);
        samples.copy_interleaved_ref(block);

        let timestamp_delta = seek.required_ts.checked_sub(seek.actual_ts)?;
        let frames =
            u128::from(timestamp_delta) * u128::from(time_base.numer) * u128::from(spec.rate)
                / u128::from(time_base.denom);
        let offset: usize = (frames * (spec.channels.count() as u128)).try_into().ok()?;
        if offset >= samples.len() {
            return None;
        }
        (samples, spec, offset)
    };
    let channels = ChannelCount::new(spec.channels.count().try_into().ok()?)?;
    let sample_rate = SampleRate::new(spec.rate)?;

    Some(AacSource {
        format,
        decoder,
        samples,
        offset,
        channels,
        sample_rate,
        total_duration,
    })
}

fn probe(
    reader: impl Read + Seek + Send + Sync + 'static,
    length: usize,
) -> Option<Box<dyn FormatReader>> {
    let seek_enabled = Arc::new(AtomicBool::new(false));
    let media = MediaSourceStream::new(
        Box::new(ProgressiveMp4 {
            reader,
            length: length as u64,
            seek_enabled: seek_enabled.clone(),
        }),
        MediaSourceStreamOptions::default(),
    );

    // The MP4 demuxer scans to EOF during initialization when the source is seekable.
    // Probe the initialization atoms first, then allow random access for packet lookup.
    let probed = symphonia::default::get_probe()
        .format(
            Hint::new().with_extension("m4a"),
            media,
            &FormatOptions::default(),
            &MetadataOptions::default(),
        )
        .ok()?;
    seek_enabled.store(true, Ordering::Relaxed);
    Some(probed.format)
}

struct ProgressiveMp4<R> {
    reader: R,
    length: u64,
    seek_enabled: Arc<AtomicBool>,
}

impl<R: Read> Read for ProgressiveMp4<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl<R: Seek> Seek for ProgressiveMp4<R> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

impl<R: Read + Seek + Send + Sync> MediaSource for ProgressiveMp4<R> {
    fn is_seekable(&self) -> bool {
        self.seek_enabled.load(Ordering::Relaxed)
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

struct AacSource {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    samples: SampleBuffer<Sample>,
    offset: usize,
    channels: ChannelCount,
    sample_rate: SampleRate,
    total_duration: Option<Duration>,
}

impl Iterator for AacSource {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset == self.samples.len() {
            let block = loop {
                let packet = match self.format.next_packet() {
                    Ok(packet) => packet,
                    Err(Error::ResetRequired) => {
                        self.decoder.reset();
                        continue;
                    }
                    Err(_) => return None,
                };
                match self.decoder.decode(&packet) {
                    Ok(block) if block.frames() > 0 => break block,
                    Ok(_) | Err(Error::DecodeError(_)) => continue,
                    Err(Error::ResetRequired) => {
                        self.decoder.reset();
                        continue;
                    }
                    Err(_) => return None,
                }
            };
            self.samples.copy_interleaved_ref(block);
            self.offset = 0;
        }

        let sample = self.samples.samples()[self.offset];
        self.offset += 1;
        Some(sample)
    }
}

impl Source for AacSource {
    fn current_span_len(&self) -> Option<usize> {
        // The AAC decoder keeps the same channel count and rate across packets.
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.sample_rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total_duration
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn fast_seek_decodes_the_remaining_aac_samples() {
        // Four 1024-frame AAC-LC stereo silence packets at 44.1 kHz.
        let bytes = include_bytes!("seek-silence.m4a");
        let source = open(Cursor::new(bytes), bytes.len(), Duration::from_millis(30))
            .expect("AAC seek should work without the full scan");

        assert_eq!(source.channels().get(), 2);
        assert_eq!(source.sample_rate().get(), 44_100);
        let channels = source.channels();
        let sample_rate = source.sample_rate();
        let uniform = rodio::source::UniformSourceIterator::new(source, channels, sample_rate);
        assert_eq!(uniform.count(), (4096 - 1323) * 2);
    }

    #[test]
    fn forward_and_backward_aac_seeks_decode_the_remaining_frames() {
        let bytes = include_bytes!("seek-silence.m4a");
        let duration = Duration::from_secs_f64(4096.0 / 44_100.0);
        for percent in [10, 75, 25, 95, 50] {
            let position = duration.mul_f64(f64::from(percent) / 100.0);
            let source = open(Cursor::new(bytes), bytes.len(), position)
                .unwrap_or_else(|| panic!("seek AAC al {percent}%"));
            let expected = 4096.0 - position.as_secs_f64() * 44_100.0;
            let frames = source.count() / 2;
            assert!(
                (frames as f64 - expected).abs() <= 2.0,
                "{percent}%: {frames} vs {expected}"
            );
        }
    }

    #[test]
    fn opens_fast_start_mp4_without_scanning_the_media_region() {
        fn atom(kind: &[u8; 4], body: &[u8], output: &mut Vec<u8>) {
            output.extend_from_slice(&((body.len() as u32) + 8).to_be_bytes());
            output.extend_from_slice(kind);
            output.extend_from_slice(body);
        }

        let mut header = Vec::new();
        atom(b"ftyp", b"M4A \0\0\0\0", &mut header);
        let mut movie = Vec::new();
        atom(b"mvhd", &[0; 26], &mut movie);
        atom(b"moov", &movie, &mut header);
        let media_size = 8 * 1024 * 1024_u32;
        header.extend_from_slice(&media_size.to_be_bytes());
        header.extend_from_slice(b"mdat");
        header.resize(1024, 0);

        struct InitialRange(Cursor<Vec<u8>>);

        impl Read for InitialRange {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.0.position() >= 1024 {
                    return Err(io::Error::other("probe read past the initial range"));
                }
                self.0.read(buf)
            }
        }

        impl Seek for InitialRange {
            fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
                Err(io::Error::other("probe attempted to seek"))
            }
        }

        let reader = InitialRange(Cursor::new(header));
        let format =
            probe(reader, media_size as usize + 58).expect("initialized using first range");
        assert!(format.into_inner().is_seekable());
    }
}
