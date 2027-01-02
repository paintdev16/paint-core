use std::io::{BufReader, Cursor};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rodio::buffer::SamplesBuffer;
use rodio::queue::{self, SourcesQueueInput, SourcesQueueOutput};
use rodio::source::UniformSourceIterator;
use rodio::{ChannelCount, Decoder, Player, Sample, SampleRate, Source};
use tokio::sync::oneshot;

use crate::native_range::RangeReader;

use super::equalizer::{self, Equalized, Equalizer10Settings, EqualizerPreset, EqualizerSettings};
use super::loudness::{self, Loudness};
use super::{
    LocalPlaybackError, MAX_TRACK_SAMPLES, PlaybackOutput, collect_samples, compatible_sample_rates,
};

mod fast_seek;
mod pcm_window;
mod waveform;

use pcm_window::{BufferedPcm, PcmWindow};

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const DURATION_TOLERANCE: Duration = Duration::from_millis(150);
const PCM_BLOCK_FRAMES: usize = 1024;

#[derive(Debug, thiserror::Error)]
pub enum AacPlaybackError {
    #[error("no se pudo decodificar el audio AAC")]
    Decode(#[from] rodio::decoder::DecoderError),
    #[error("la posición indicada supera la duración del audio")]
    Position,
    #[error("no se pudo aplicar la posición al audio AAC")]
    Seek(#[from] rodio::source::SeekError),
    #[error("el reproductor no recibió muestras de audio")]
    Empty,
    #[error("el audio terminó antes de la duración esperada")]
    Incomplete,
    #[error("se canceló la pista AAC")]
    Cancelled,
    #[error(transparent)]
    Output(#[from] LocalPlaybackError),
}

/// Decoded PCM payload returned by a caller-supplied [`OpusDecoder`].
pub struct DecodedOpus {
    pub samples: Vec<f32>,
    pub channels: ChannelCount,
    pub sample_rate: SampleRate,
    pub duration: Option<Duration>,
}

/// Optional Opus/WebM decoder hook supplied by the consuming application.
///
/// When registered on `PlaybackService`, Opus/WebM sources are decoded into PCM
/// and played through the same output pipeline (EQ, speed, WSOLA, normalization,
/// crossfade, pause, seek).
pub trait OpusDecoder: Send + Sync + 'static {
    fn decode(&self, bytes: &[u8]) -> Result<DecodedOpus, String>;
}

/// Returns `true` when `bytes` begins with an Ogg Opus (`OggS` + `OpusHead`) or
/// WebM/Matroska EBML (`0x1A 0x45 0xDF 0xA3`) container header.
pub fn is_opus_container(bytes: &[u8]) -> bool {
    (bytes.len() >= 36 && &bytes[0..4] == b"OggS" && bytes[28..36] == *b"OpusHead")
        || (bytes.len() >= 4 && bytes[0..4] == [0x1A, 0x45, 0xDF, 0xA3])
}

/// Detects the codec of local/authorized container bytes from header magic.
pub(crate) fn detect_container_codec(bytes: &[u8]) -> Option<crate::native_source::AudioCodec> {
    if is_opus_container(bytes) {
        Some(crate::native_source::AudioCodec::Opus)
    } else if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        Some(crate::native_source::AudioCodec::Aac)
    } else {
        None
    }
}

/// A ready-to-play local recording decoded via Symphonia (AAC/WAV) or an [`OpusDecoder`].
pub(crate) struct PreparedOpus {
    source: SamplesBuffer,
    duration: Option<Duration>,
    expected: Option<Duration>,
    limit: Option<Duration>,
    loudness: Option<Loudness>,
}

impl PreparedOpus {
    pub(crate) fn decode(
        bytes: &[u8],
        decoder: &dyn OpusDecoder,
        position: Duration,
        measure_loudness: bool,
    ) -> Result<Self, AacPlaybackError> {
        let decoded = decoder
            .decode(bytes)
            .map_err(|msg| rodio::decoder::DecoderError::IoError(msg))?;
        let channels = decoded.channels;
        let rate = decoded.sample_rate;
        let ch = usize::from(channels.get());
        let total_frames = decoded.samples.len() / ch;
        let duration = decoded.duration.or_else(|| {
            Some(Duration::from_secs_f64(
                total_frames as f64 / f64::from(rate.get()),
            ))
        });
        if duration.is_some_and(|d| position >= d) {
            return Err(AacPlaybackError::Position);
        }
        let start_frame =
            ((position.as_secs_f64() * f64::from(rate.get())).round() as usize).min(total_frames);
        let start_sample = start_frame * ch;
        let sliced = decoded.samples[start_sample..].to_vec();
        let loudness = if measure_loudness && !sliced.is_empty() {
            loudness::measure(SamplesBuffer::new(channels, rate, sliced.clone())).ok()
        } else {
            None
        };
        let remaining = duration.map(|d| d.saturating_sub(position));
        Ok(Self {
            source: SamplesBuffer::new(channels, rate, sliced),
            duration,
            expected: remaining,
            limit: None,
            loudness,
        })
    }

    pub(crate) fn duration(&self) -> Option<Duration> {
        self.duration
    }

    pub(crate) fn loudness_gain(&self) -> f32 {
        self.loudness.map_or(1.0, |l| l.gain)
    }

    pub(crate) fn loudness_lufs(&self) -> Option<f64> {
        self.loudness.and_then(|l| l.lufs)
    }
}

/// An AAC recording ready to add to an output.
pub struct PreparedAac {
    source: Decoder<Cursor<Arc<[u8]>>>,
    limit: Option<Duration>,
    duration: Option<Duration>,
    expected: Option<Duration>,
    loudness: Option<Loudness>,
}

impl PreparedAac {
    /// Opens the decoder and seeks to the requested position before playback.
    pub fn decode(
        encoded: Vec<u8>,
        position: Duration,
        limit: Option<Duration>,
    ) -> Result<Self, AacPlaybackError> {
        Self::decode_shared(encoded.into(), position, limit)
    }

    /// Opens a decoder backed by shared encoded bytes that can be reused for a seek.
    pub fn decode_shared(
        encoded: Arc<[u8]>,
        position: Duration,
        limit: Option<Duration>,
    ) -> Result<Self, AacPlaybackError> {
        Self::decode_shared_with_loudness(encoded, position, limit, false)
    }

    pub(crate) fn decode_shared_with_loudness(
        encoded: Arc<[u8]>,
        position: Duration,
        limit: Option<Duration>,
        measure_wav_loudness: bool,
    ) -> Result<Self, AacPlaybackError> {
        let size = encoded.len() as u64;
        let loudness = if measure_wav_loudness {
            measure_wav_bytes(&encoded)?
        } else {
            None
        };
        let builder = Decoder::builder()
            .with_data(Cursor::new(encoded))
            .with_hint("m4a");
        // A preview has valid initial fragments but may end inside an MP4 atom.
        let mut source = if limit.is_some() {
            builder.build()?
        } else {
            builder.with_byte_len(size).build()?
        };
        let duration = source.total_duration();
        if duration.is_some_and(|duration| position >= duration) {
            return Err(AacPlaybackError::Position);
        }
        let remaining = duration.map(|duration| duration.saturating_sub(position));
        let expected = match (remaining, limit) {
            (Some(remaining), Some(limit)) => Some(remaining.min(limit)),
            (remaining, limit) => remaining.or(limit),
        };
        if !position.is_zero() {
            source.try_seek(position)?;
        }
        Ok(Self {
            source,
            limit,
            duration,
            expected,
            loudness,
        })
    }

    /// Duration of the original recording when supplied by the decoder.
    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    pub(crate) fn loudness_gain(&self) -> f32 {
        self.loudness.map_or(1.0, |loudness| loudness.gain)
    }

    pub(crate) fn loudness_lufs(&self) -> Option<f64> {
        self.loudness.and_then(|loudness| loudness.lufs)
    }
}

fn is_wav_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE"
}

fn measure_wav_bytes(bytes: &Arc<[u8]>) -> Result<Option<Loudness>, AacPlaybackError> {
    if !is_wav_bytes(bytes) {
        return Ok(None);
    }
    let size = bytes.len() as u64;
    let decoder = Decoder::builder()
        .with_data(Cursor::new(Arc::clone(bytes)))
        .with_hint("wav")
        .with_byte_len(size)
        .build()?;
    let samples: SamplesBuffer = collect_samples(decoder)
        .ok_or_else(|| LocalPlaybackError::TrackTooLarge("<wav>".into()))?;
    if samples.len() > MAX_TRACK_SAMPLES {
        return Err(LocalPlaybackError::TrackTooLarge("<wav>".into()).into());
    }
    Ok(Some(loudness::measure(samples)?))
}

/// A progressively decoded recording with its first PCM frames already buffered.
pub(crate) struct PreparedStream {
    source: BufferedPcm,
    duration: Option<Duration>,
    expected: Option<Duration>,
    at: Duration,
    loudness_db: Option<f32>,
}

impl PreparedStream {
    #[cfg(test)]
    pub(crate) fn decode(
        reader: RangeReader,
        length: usize,
        at: Duration,
        format: (ChannelCount, SampleRate),
    ) -> Result<Self, AacPlaybackError> {
        Self::decode_with_duration(reader, length, at, format, None)
    }

    pub(crate) fn decode_hls(
        hls: crate::hls_audio::HlsSource,
        at: Duration,
        format: (ChannelCount, SampleRate),
    ) -> Result<Self, AacPlaybackError> {
        let source = hls
            .open_decoder(at)
            .map_err(|msg| rodio::decoder::DecoderError::IoError(msg))?;
        let duration = hls.duration();
        let expected = duration.map(|d| d.saturating_sub(at));
        let (channels, rate) = format;
        if !compatible_sample_rates(source.sample_rate().get(), rate.get()) {
            return Err(LocalPlaybackError::RemoteSampleRate.into());
        }
        let channels_per_frame = usize::from(channels.get());
        let mut samples = UniformSourceIterator::new(source, channels, rate);
        let first = pcm_block(&mut samples, channels_per_frame);
        if first.is_empty() {
            return Err(if hls.is_failed() {
                AacPlaybackError::Incomplete
            } else {
                AacPlaybackError::Empty
            });
        }
        let mut decoded_frames = (first.len() / channels_per_frame) as u64;
        let sample_rate_hz = f64::from(rate.get());
        let buffered = BufferedPcm::new(first, format);
        let window = Arc::clone(&buffered.window);
        let status = hls.clone();
        thread::Builder::new()
            .name("paint-core-hls".into())
            .spawn(move || {
                while window.wait_for_capacity() {
                    let block = pcm_block(&mut samples, channels_per_frame);
                    if block.is_empty() {
                        let decoded =
                            Duration::from_secs_f64(decoded_frames as f64 / sample_rate_hz);
                        let premature_eof = expected.is_some_and(|exp| {
                            decoded.saturating_add(Duration::from_secs(2)) < exp
                        });
                        let failed = status.is_failed() || premature_eof;
                        if failed {
                            crate::android_diag(&format!(
                                "hls pcm eof at={at:?} decoded={decoded:?} expected={expected:?} hls_failed={}",
                                status.is_failed()
                            ));
                        }
                        window.finish(failed);
                        break;
                    }
                    decoded_frames =
                        decoded_frames.saturating_add((block.len() / channels_per_frame) as u64);
                    window.push(block);
                }
            })
            .map_err(|error| rodio::decoder::DecoderError::IoError(error.to_string()))?;
        Ok(Self {
            source: buffered,
            duration,
            expected,
            at,
            loudness_db: hls.loudness_db(),
        })
    }

    pub(crate) fn decode_dash(
        dash: crate::dash_audio::DashSource,
        at: Duration,
        format: (ChannelCount, SampleRate),
    ) -> Result<Self, AacPlaybackError> {
        let source = dash
            .open_decoder(at)
            .map_err(rodio::decoder::DecoderError::IoError)?;
        let duration = Some(dash.duration());
        let expected = duration.map(|d| d.saturating_sub(at));
        let (channels, rate) = format;
        if !compatible_sample_rates(source.sample_rate().get(), rate.get()) {
            return Err(LocalPlaybackError::RemoteSampleRate.into());
        }
        let channels_per_frame = usize::from(channels.get());
        let mut samples = UniformSourceIterator::new(source, channels, rate);
        let first = pcm_block(&mut samples, channels_per_frame);
        if first.is_empty() {
            return Err(if dash.is_failed() {
                AacPlaybackError::Incomplete
            } else {
                AacPlaybackError::Empty
            });
        }
        let mut decoded_frames = (first.len() / channels_per_frame) as u64;
        let sample_rate_hz = f64::from(rate.get());
        let buffered = BufferedPcm::new(first, format);
        let window = Arc::clone(&buffered.window);
        let status = dash.clone();
        thread::Builder::new()
            .name("paint-core-dash".into())
            .spawn(move || {
                while window.wait_for_capacity() {
                    let block = pcm_block(&mut samples, channels_per_frame);
                    if block.is_empty() {
                        let decoded =
                            Duration::from_secs_f64(decoded_frames as f64 / sample_rate_hz);
                        let premature_eof = expected.is_some_and(|exp| {
                            decoded.saturating_add(Duration::from_secs(2)) < exp
                        });
                        window.finish(status.is_failed() || premature_eof);
                        break;
                    }
                    decoded_frames =
                        decoded_frames.saturating_add((block.len() / channels_per_frame) as u64);
                    window.push(block);
                }
            })
            .map_err(|error| rodio::decoder::DecoderError::IoError(error.to_string()))?;
        Ok(Self {
            source: buffered,
            duration,
            expected,
            at,
            loudness_db: None,
        })
    }

    pub(crate) fn decode_opus_progressive(
        reader: RangeReader,
        length: usize,
        at: Duration,
        format: (ChannelCount, SampleRate),
        fallback_duration: Option<Duration>,
    ) -> Result<Self, AacPlaybackError> {
        let range_status = reader.clone();
        let source = crate::opus_audio::open_progressive(reader, length, at).map_err(|msg| {
            crate::android_diag(&format!(
                "opus open_progressive failed at={at:?} len={length} range_failed={} msg={msg}",
                range_status.is_failed()
            ));
            rodio::decoder::DecoderError::IoError(msg)
        })?;
        Self::from_source(source, range_status, at, format, fallback_duration)
    }

    pub(crate) fn decode_with_duration(
        reader: RangeReader,
        length: usize,
        at: Duration,
        format: (ChannelCount, SampleRate),
        fallback_duration: Option<Duration>,
    ) -> Result<Self, AacPlaybackError> {
        let range_status = reader.clone();
        if !at.is_zero() {
            reader.prioritize_time(at);
        }
        // Unified progressive probe: fast-start MP4 opens once without scanning to EOF,
        // and seeking stays enabled afterwards for subsequent random-access reads.
        if let Some(source) = fast_seek::open(reader.clone(), length, at) {
            return Self::from_source(source, range_status, at, format, fallback_duration);
        }
        if !at.is_zero() && range_status.is_failed() {
            return Err(AacPlaybackError::Incomplete);
        }
        let open = |reader, seekable| {
            Decoder::builder()
                .with_data(BufReader::new(reader))
                .with_hint("m4a")
                .with_byte_len(length as u64)
                .with_seekable(seekable)
                .build()
        };
        let mut decoder = match open(reader, !at.is_zero()) {
            Err(rodio::decoder::DecoderError::UnrecognizedFormat)
                if at.is_zero() && !range_status.is_failed() =>
            {
                // Some MP4 sources keep their movie metadata after the audio.
                open(range_status.clone(), true)?
            }
            result => result?,
        };
        if !at.is_zero() {
            if decoder
                .total_duration()
                .or(fallback_duration)
                .is_some_and(|duration| at >= duration)
            {
                return Err(AacPlaybackError::Position);
            }
            decoder.try_seek(at)?;
        }
        Self::from_source(decoder, range_status, at, format, fallback_duration)
    }

    fn from_source(
        source: impl Source + Send + 'static,
        range_status: RangeReader,
        at: Duration,
        format: (ChannelCount, SampleRate),
        fallback_duration: Option<Duration>,
    ) -> Result<Self, AacPlaybackError> {
        let duration = source.total_duration().or(fallback_duration);
        if duration.is_some_and(|duration| at >= duration) {
            return Err(AacPlaybackError::Position);
        }
        let (channels, rate) = format;
        if !compatible_sample_rates(source.sample_rate().get(), rate.get()) {
            return Err(LocalPlaybackError::RemoteSampleRate.into());
        }
        let channels_per_frame = usize::from(channels.get());
        let mut samples = UniformSourceIterator::new(source, channels, rate);
        let first = pcm_block(&mut samples, channels_per_frame);
        if first.is_empty() {
            return Err(if range_status.is_failed() {
                AacPlaybackError::Incomplete
            } else {
                AacPlaybackError::Empty
            });
        }

        let expected = duration.map(|duration| duration.saturating_sub(at));
        let mut decoded_frames = (first.len() / channels_per_frame) as u64;
        let sample_rate_hz = f64::from(rate.get());
        let source = BufferedPcm::new(first, format);
        let window = Arc::clone(&source.window);
        thread::Builder::new()
            .name("paint-core-pcm".into())
            .spawn(move || {
                while window.wait_for_capacity() {
                    let block = pcm_block(&mut samples, channels_per_frame);
                    if block.is_empty() {
                        let decoded =
                            Duration::from_secs_f64(decoded_frames as f64 / sample_rate_hz);
                        let premature_eof = expected.is_some_and(|exp| {
                            decoded.saturating_add(Duration::from_secs(2)) < exp
                        });
                        let failed = range_status.is_failed() || premature_eof;
                        if failed {
                            crate::android_diag(&format!(
                                "pcm eof at={at:?} decoded={decoded:?} expected={expected:?} range_failed={} premature_eof={premature_eof}",
                                range_status.is_failed()
                            ));
                        }
                        window.finish(failed);
                        break;
                    }
                    decoded_frames =
                        decoded_frames.saturating_add((block.len() / channels_per_frame) as u64);
                    window.push(block);
                }
            })
            .map_err(|error| rodio::decoder::DecoderError::IoError(error.to_string()))?;

        Ok(Self {
            source,
            duration,
            expected,
            at,
            loudness_db: None,
        })
    }

    pub(crate) fn with_loudness_db(mut self, loudness_db: Option<f32>) -> Self {
        self.loudness_db = loudness_db;
        self
    }

    /// Linear normalization gain derived from InnerTube `loudnessDb` relative to -14 LUFS.
    pub(crate) fn loudness_gain(&self) -> f32 {
        match self.loudness_db {
            Some(db) if db.is_finite() => 10_f32.powf(-db / 20.0).clamp(0.05, 4.0),
            _ => 1.0,
        }
    }

    /// Track loudness in LUFS derived from InnerTube `loudnessDb` (-14 LUFS target).
    pub(crate) fn loudness_lufs(&self) -> Option<f64> {
        self.loudness_db
            .filter(|db| db.is_finite())
            .map(|db| -14.0 + f64::from(db))
    }

    pub(crate) fn duration(&self) -> Option<Duration> {
        self.duration
    }
}

fn pcm_block(samples: &mut impl Iterator<Item = Sample>, channels: usize) -> Vec<Sample> {
    let mut block: Vec<_> = samples.take(PCM_BLOCK_FRAMES * channels).collect();
    block.truncate(block.len() / channels * channels);
    block
}

/// A queue whose sources play consecutively on the same device stream,
/// with optional real two-track overlapping crossfade.
pub struct AacQueue {
    output: PlaybackOutput,
    input: Arc<SourcesQueueInput>,
    crossfade: Arc<Mutex<Option<ActiveCrossfade>>>,
    paused: Arc<AtomicBool>,
    callback_ticks: Arc<AtomicU64>,
    volume: Arc<AtomicU32>,
    speed: Arc<AtomicU32>,
    preserve_pitch: Arc<AtomicBool>,
    normalization: Arc<AtomicBool>,
    equalizer: equalizer::Control,
    dsp: Arc<super::dsp::DspControls>,
    speed_control: Arc<super::dsp::SpeedControl>,
    handoff_remaining: Arc<AtomicU64>,
    handoff_total: Arc<AtomicU64>,
    channels: ChannelCount,
    rate: SampleRate,
}

struct ActiveCrossfade {
    incoming: Box<dyn Source + Send>,
    elapsed_frames: u64,
    total_frames: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Volume(u32);

impl Volume {
    pub(crate) fn linear(self) -> f32 {
        f32::from_bits(self.0)
    }
}

impl Default for Volume {
    fn default() -> Self {
        Self(1.0_f32.to_bits())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlaybackSpeed(u32);

impl PlaybackSpeed {
    pub(crate) fn rate(self) -> f32 {
        f32::from_bits(self.0)
    }
}

impl Default for PlaybackSpeed {
    fn default() -> Self {
        Self(1.0_f32.to_bits())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct EqualizerBits([u32; 3]);

impl EqualizerBits {
    pub(crate) fn from_settings(settings: EqualizerSettings) -> Self {
        Self([
            settings.bass_db.to_bits(),
            settings.mid_db.to_bits(),
            settings.treble_db.to_bits(),
        ])
    }

    pub(crate) fn settings(self) -> EqualizerSettings {
        EqualizerSettings {
            bass_db: f32::from_bits(self.0[0]),
            mid_db: f32::from_bits(self.0[1]),
            treble_db: f32::from_bits(self.0[2]),
        }
    }
}

impl Default for EqualizerBits {
    fn default() -> Self {
        Self::from_settings(EqualizerSettings::default())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Equalizer10Bits([u32; 10]);

impl Equalizer10Bits {
    pub(crate) fn from_settings(settings: Equalizer10Settings) -> Self {
        Self(settings.to_bits())
    }

    pub(crate) fn settings(self) -> Equalizer10Settings {
        Equalizer10Settings::from_bits(self.0)
    }
}

impl Default for Equalizer10Bits {
    fn default() -> Self {
        Self::from_settings(Equalizer10Settings::default())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LoudnessBits(Option<u64>);

impl LoudnessBits {
    pub(crate) fn from_option(lufs: Option<f64>) -> Self {
        Self(lufs.map(f64::to_bits))
    }

    pub(crate) fn lufs(self) -> Option<f64> {
        self.0.map(f64::from_bits)
    }
}

impl Default for LoudnessBits {
    fn default() -> Self {
        Self(None)
    }
}

/// A handle for the completion of one queued recording.
pub struct QueuedAac {
    consumed: Option<oneshot::Receiver<TrackEnd>>,
    control: Arc<TrackControl>,
    expected: Option<Duration>,
    samples_per_second: u64,
    buffered: Option<(Arc<PcmWindow>, Duration)>,
}

#[derive(Default)]
struct TrackControl {
    state: AtomicU8,
    natural_end: AtomicBool,
    allow_without_predecessor: AtomicBool,
    predecessor: Option<Arc<TrackControl>>,
    samples: AtomicU64,
    waveform: AtomicU64,
    live_lufs: AtomicU64,
    has_live_lufs: AtomicBool,
    trailing_silence_frames: AtomicU64,
    fade_gain: AtomicU32,
    fade_in_remaining: AtomicU32,
    fade_in_total: AtomicU32,
}

const TRACK_WAITING: u8 = 0;
const TRACK_CLAIMED: u8 = 1;
const TRACK_CANCELLED: u8 = 2;

impl TrackControl {
    // The mixer and a queue edit compete for the first frame. Once the mixer
    // claims it, reordering must let this source continue.
    fn cancelled_at_frame_boundary(&self) -> bool {
        match self.state.load(Ordering::Acquire) {
            TRACK_WAITING => {
                // A queued successor can be pulled by the mixer before the
                // service has received the predecessor's completion event.
                let next = if !self.allow_without_predecessor.load(Ordering::Acquire)
                    && self
                        .predecessor
                        .as_ref()
                        .is_some_and(|previous| !previous.natural_end.load(Ordering::Acquire))
                {
                    TRACK_CANCELLED
                } else {
                    TRACK_CLAIMED
                };
                self.state
                    .compare_exchange(TRACK_WAITING, next, Ordering::AcqRel, Ordering::Acquire)
                    .map_or_else(
                        |state| state == TRACK_CANCELLED,
                        |_| next == TRACK_CANCELLED,
                    )
            }
            state => state == TRACK_CANCELLED,
        }
    }
}

enum TrackEnd {
    Finished(u64),
    Cancelled,
    Incomplete,
}

impl QueuedAac {
    #[cfg(test)]
    pub(crate) fn dummy_for_test() -> Self {
        let (_, consumed) = oneshot::channel();
        Self {
            consumed: Some(consumed),
            control: Arc::default(),
            expected: Some(Duration::from_secs(180)),
            samples_per_second: 8_000,
            buffered: None,
        }
    }

    /// Requests that the output discard this recording at the next frame boundary.
    pub fn cancel(&self) {
        self.control.state.store(TRACK_CANCELLED, Ordering::Release);
    }

    /// Lets a pre-queued successor start immediately after a manual skip
    /// without waiting for its predecessor to finish naturally.
    pub(crate) fn promote_as_current(&self) -> bool {
        self.control
            .allow_without_predecessor
            .store(true, Ordering::Release);
        self.control.state.load(Ordering::Acquire) != TRACK_CANCELLED
    }

    /// Cancels this source only if the mixer has not claimed its first frame.
    pub(crate) fn cancel_before_output(&self) -> bool {
        self.control
            .state
            .compare_exchange(
                TRACK_WAITING,
                TRACK_CANCELLED,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Returns whether the output has consumed a full frame of this recording.
    pub fn started(&self) -> bool {
        self.control.samples.load(Ordering::Acquire) != 0
    }

    /// Returns the playback position relative to the prepared start position.
    pub fn elapsed(&self) -> Duration {
        if let Some((window, _)) = &self.buffered {
            return self.sample_duration(window.position_samples());
        }
        self.sample_duration(self.control.samples.load(Ordering::Acquire))
    }

    pub(crate) fn waveform(&self) -> u64 {
        self.control.waveform.load(Ordering::Relaxed)
    }

    /// Live integrated LUFS reported by the streaming normalizer, when available.
    pub(crate) fn live_loudness_lufs(&self) -> Option<f64> {
        self.control
            .has_live_lufs
            .load(Ordering::Acquire)
            .then(|| f64::from_bits(self.control.live_lufs.load(Ordering::Acquire)))
    }

    /// Consecutive trailing silent frames observed below −50 dBFS.
    pub(crate) fn trailing_silence_duration(&self, channels: u64) -> Duration {
        let frames = self.control.trailing_silence_frames.load(Ordering::Acquire);
        self.sample_duration(frames.saturating_mul(channels))
    }

    /// Applies an instantaneous crossfade envelope gain (0.0..=1.0) to this track.
    pub(crate) fn set_fade_gain(&self, gain: f32) {
        self.control
            .fade_gain
            .store(gain.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    /// Triggers a short linear fade-in (e.g., 30 ms) for seamless mid-song stream switches.
    pub(crate) fn start_micro_fade_in(&self, ms: u32, sample_rate_hz: u32) {
        let frames = ((u64::from(sample_rate_hz) * u64::from(ms)) / 1000).max(1) as u32;
        self.control.fade_in_total.store(frames, Ordering::Release);
        self.control
            .fade_in_remaining
            .store(frames, Ordering::Release);
    }

    pub(crate) fn try_seek_buffered(&self, position: Duration) -> bool {
        let Some((window, origin)) = &self.buffered else {
            return false;
        };
        self.control.state.load(Ordering::Acquire) != TRACK_CANCELLED
            && position
                .checked_sub(*origin)
                .is_some_and(|offset| window.try_seek(offset))
    }

    pub(crate) fn cancel_buffered_seek(&self) {
        if let Some((window, _)) = &self.buffered {
            window.cancel_seek();
        }
    }

    /// Takes the completion result if available. A result is returned at most once.
    pub fn try_finish(&mut self) -> Option<Result<Duration, AacPlaybackError>> {
        let completion = match self.consumed.as_mut()?.try_recv() {
            Ok(completion) => completion,
            Err(oneshot::error::TryRecvError::Empty) => return None,
            Err(oneshot::error::TryRecvError::Closed) => TrackEnd::Cancelled,
        };
        self.consumed = None;
        Some(self.resolve_end(completion))
    }

    fn sample_duration(&self, samples: u64) -> Duration {
        Duration::from_secs_f64(samples as f64 / self.samples_per_second as f64)
    }

    fn resolve_end(&self, completion: TrackEnd) -> Result<Duration, AacPlaybackError> {
        match completion {
            TrackEnd::Finished(samples) => {
                verify_elapsed(self.sample_duration(samples), self.expected)
            }
            TrackEnd::Cancelled => Err(AacPlaybackError::Cancelled),
            TrackEnd::Incomplete => Err(AacPlaybackError::Incomplete),
        }
    }
}

impl AacQueue {
    /// Opens the default output and keeps it open for every entry in the queue.
    pub fn open_default() -> Result<Self, AacPlaybackError> {
        let output = PlaybackOutput::open_default()?;
        output.check()?;
        let config = output
            .device
            .as_ref()
            .ok_or(LocalPlaybackError::OutputDeviceUnavailable)?
            .config();
        let (channels, rate) = (config.channel_count(), config.sample_rate());
        Ok(Self::new(output, channels, rate))
    }

    fn new(output: PlaybackOutput, channels: ChannelCount, rate: SampleRate) -> Self {
        let (input, samples) = queue::queue(true);
        let crossfade = Arc::new(Mutex::new(None));
        let paused = Arc::new(AtomicBool::new(false));
        let callback_ticks = Arc::new(AtomicU64::new(0));
        let volume = Arc::new(AtomicU32::new(Volume::default().0));
        let speed = Arc::new(AtomicU32::new(PlaybackSpeed::default().0));
        let preserve_pitch = Arc::new(AtomicBool::new(false));
        let normalization = Arc::new(AtomicBool::new(false));
        let equalizer = equalizer::Control::default();
        let dsp = Arc::new(super::dsp::DspControls::default());
        let speed_control = Arc::new(super::dsp::SpeedControl::default());
        let handoff_remaining = Arc::new(AtomicU64::new(0));
        let handoff_total = Arc::new(AtomicU64::new(0));
        let ch_count = channels.get().max(1) as usize;
        output.mixer.add(QueueSamples {
            samples,
            crossfade: Arc::clone(&crossfade),
            paused: Arc::clone(&paused),
            callback_ticks: Arc::clone(&callback_ticks),
            volume: Arc::clone(&volume),
            pause_frame: false,
            frame_gain: 1.0,
            frame_position: 0,
            xfade_t: 0.0,
            xfade_active: false,
            dsp: super::dsp::GlobalDsp::new(&dsp, rate.get(), channels.get()),
            dsp_frame: vec![0.0; ch_count],
            dsp_index: ch_count,
            handoff_remaining: Arc::clone(&handoff_remaining),
            handoff_total: Arc::clone(&handoff_total),
            channels,
            rate,
        });
        Self {
            output,
            input,
            crossfade,
            paused,
            callback_ticks,
            volume,
            speed,
            preserve_pitch,
            normalization,
            equalizer,
            dsp,
            speed_control,
            handoff_remaining,
            handoff_total,
            channels,
            rate,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_mixer_for_test(
        mixer: rodio::mixer::Mixer,
        channels: ChannelCount,
        rate: SampleRate,
    ) -> Self {
        Self::new(
            PlaybackOutput::with_mixer(mixer, Arc::default()),
            channels,
            rate,
        )
    }

    /// Pauses or resumes the entire output at a sample-frame boundary.
    pub fn set_paused(&self, paused: bool) {
        self.paused.store(paused, Ordering::Release);
    }

    /// Monotonic counter incremented on every audio frame pulled by the output device.
    pub(crate) fn callback_ticks(&self) -> u64 {
        self.callback_ticks.load(Ordering::Relaxed)
    }

    /// Whether an OS audio output device stream is currently attached.
    pub(crate) fn has_device(&self) -> bool {
        self.output.has_device()
    }

    /// Releases the underlying OS audio output stream without destroying the queue state.
    pub(crate) fn release_device(&mut self) {
        self.output.release_device();
    }

    pub(crate) fn volume(&self) -> Volume {
        Volume(self.volume.load(Ordering::Relaxed))
    }

    pub(crate) fn set_volume(&self, volume: f32) -> Result<(), AacPlaybackError> {
        if !(0.0..=1.0).contains(&volume) {
            return Err(LocalPlaybackError::InvalidVolume.into());
        }
        self.volume.store(volume.abs().to_bits(), Ordering::Relaxed);
        Ok(())
    }

    pub(crate) fn playback_speed(&self) -> PlaybackSpeed {
        PlaybackSpeed(self.speed.load(Ordering::Relaxed))
    }

    pub(crate) fn set_playback_speed(&self, speed: f32) -> Result<(), AacPlaybackError> {
        if !(0.5..=2.0).contains(&speed) {
            return Err(LocalPlaybackError::InvalidPlaybackSpeed.into());
        }
        self.speed.store(speed.to_bits(), Ordering::Relaxed);
        self.speed_control.set_speed(speed);
        Ok(())
    }

    pub(crate) fn preserves_pitch(&self) -> bool {
        self.preserve_pitch.load(Ordering::Relaxed)
    }

    pub(crate) fn set_preserve_pitch(&self, enabled: bool) {
        self.preserve_pitch.store(enabled, Ordering::Relaxed);
        self.speed_control.set_keep_pitch(enabled);
    }

    pub(crate) fn normalization_enabled(&self) -> bool {
        self.normalization.load(Ordering::Relaxed)
    }

    pub(crate) fn set_normalization(&self, enabled: bool) {
        self.normalization.store(enabled, Ordering::Relaxed);
    }

    /// Pre-checks/warms the audio output device while the next stream is resolving
    /// (mirrors `aeri`'s `AudioCmd::Warm`).
    #[allow(dead_code)]
    pub fn warm(&self) -> Result<(), AacPlaybackError> {
        self.output.check()?;
        Ok(())
    }

    /// Fades out the currently playing output over `fade` before handing off to a new track
    /// (mirrors `aeri`'s `AudioCmd::Handoff`).
    #[allow(dead_code)]
    pub fn handoff(&self, fade: Duration) {
        let frames = (fade.as_secs_f64() * f64::from(self.rate.get())).round() as u64;
        if frames > 0 {
            self.handoff_total.store(frames, Ordering::Release);
            self.handoff_remaining.store(frames, Ordering::Release);
        }
    }

    #[allow(dead_code)]
    pub fn set_bass_boost(&self, amount: u8) {
        self.dsp.bass.set(amount);
    }

    #[allow(dead_code)]
    pub fn set_reverb(&self, amount: u8, room: super::dsp::RoomSize) {
        self.dsp.reverb.set(amount, room);
    }

    #[allow(dead_code)]
    pub fn set_stereo(&self, settings: super::dsp::StereoSettings) {
        self.dsp.stereo.set(settings);
    }

    #[allow(dead_code)]
    pub fn set_limiter_enabled(&self, enabled: bool) {
        self.dsp.limiter_enabled.store(enabled, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn set_spectrum_enabled(&self, enabled: bool) {
        self.dsp.spectrum_enabled.store(enabled, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    pub fn spectrum_snapshot(&self) -> [f32; super::dsp::SPECTRUM_BARS] {
        self.dsp.snapshot_spectrum()
    }

    pub fn set_pitch_semitones(&self, semitones: i32) {
        self.speed_control.set_pitch_semitones(semitones);
    }

    pub fn pitch_semitones(&self) -> i32 {
        self.speed_control.pitch_semitones()
    }

    #[allow(dead_code)]
    pub fn speed_control(&self) -> Arc<super::dsp::SpeedControl> {
        Arc::clone(&self.speed_control)
    }

    pub(crate) fn equalizer(&self) -> EqualizerBits {
        EqualizerBits::from_settings(self.equalizer.settings())
    }

    pub(crate) fn equalizer_10(&self) -> Equalizer10Bits {
        Equalizer10Bits::from_settings(self.equalizer.settings_10())
    }

    pub(crate) fn equalizer_preset(&self) -> EqualizerPreset {
        self.equalizer.preset()
    }

    pub(crate) fn set_equalizer(
        &self,
        settings: EqualizerSettings,
    ) -> Result<(), AacPlaybackError> {
        Ok(self.equalizer.set(settings)?)
    }

    pub(crate) fn set_equalizer_10(
        &self,
        settings: Equalizer10Settings,
    ) -> Result<(), AacPlaybackError> {
        Ok(self.equalizer.set_10(settings, EqualizerPreset::Custom)?)
    }

    pub(crate) fn set_equalizer_preset(
        &self,
        preset: EqualizerPreset,
    ) -> Result<(), AacPlaybackError> {
        Ok(self.equalizer.set_10(preset.settings(), preset)?)
    }

    /// Discards unstarted sources and any active crossfade overlay.
    /// Cancelling the current recording uses its handle.
    pub fn clear(&self) {
        self.cancel_crossfade();
        self.input.clear();
    }

    /// Cancels an active overlapping crossfade immediately.
    pub(crate) fn cancel_crossfade(&self) {
        if let Ok(mut slot) = self.crossfade.lock() {
            *slot = None;
        }
    }

    /// Returns whether an overlapping crossfade is currently mixing two tracks.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn is_crossfading(&self) -> bool {
        self.crossfade
            .lock()
            .ok()
            .is_some_and(|slot| slot.is_some())
    }

    /// Starts an overlapping crossfade between the currently playing track and
    /// `incoming`, fading the outgoing track from 1.0 → 0.0 while fading the
    /// incoming track from 0.0 → 1.0 over `overlap`.
    #[cfg(test)]
    pub(crate) fn start_crossfade_source(
        &self,
        incoming: impl Source + Send + 'static,
        overlap: Duration,
    ) {
        let total_frames =
            ((overlap.as_secs_f64() * f64::from(self.rate.get())).round() as u64).max(1);
        let normalized = UniformSourceIterator::new(incoming, self.channels, self.rate);
        if let Ok(mut slot) = self.crossfade.lock() {
            *slot = Some(ActiveCrossfade {
                incoming: Box::new(normalized),
                elapsed_frames: 0,
                total_frames,
            });
        }
    }

    /// Starts an overlapping crossfade using a prepared local/decoded recording
    /// and returns its completion ticket.
    pub(crate) fn start_crossfade_prepared(
        &self,
        prepared: PreparedAac,
        overlap: Duration,
    ) -> Result<QueuedAac, AacPlaybackError> {
        let track_gain = prepared.loudness_gain();
        self.start_crossfade_with_source(
            UniformSourceIterator::new(prepared.source, self.channels, self.rate),
            prepared.expected,
            prepared.limit,
            track_gain,
            overlap,
        )
    }

    pub(crate) fn start_crossfade_stream(
        &self,
        prepared: PreparedStream,
        overlap: Duration,
    ) -> Result<QueuedAac, AacPlaybackError> {
        let track_gain = prepared.loudness_gain();
        let window = Arc::clone(&prepared.source.window);
        let mut ticket = self.start_crossfade_with_source(
            prepared.source,
            prepared.expected,
            None,
            track_gain,
            overlap,
        )?;
        ticket.buffered = Some((window, prepared.at));
        Ok(ticket)
    }

    fn start_crossfade_with_source(
        &self,
        source: impl QueuedSamples + Send + 'static,
        expected: Option<Duration>,
        limit: Option<Duration>,
        track_gain: f32,
        overlap: Duration,
    ) -> Result<QueuedAac, AacPlaybackError> {
        self.output.check()?;
        let (finished, consumed) = oneshot::channel();
        let control = Arc::new(TrackControl::default());
        control
            .fade_gain
            .store(1.0_f32.to_bits(), Ordering::Relaxed);
        let channels = u64::from(self.channels.get());
        let rate = u64::from(self.rate.get());
        let max_samples = limit.map(|duration| {
            let frames = duration.as_secs_f64() * rate as f64;
            (frames as u64).saturating_mul(channels)
        });
        let speed_source = VariableSpeed::new(
            source,
            Arc::clone(&self.speed),
            Arc::clone(&self.preserve_pitch),
        );
        let pitch_ctrl = Arc::new(super::dsp::SpeedControl::default());
        pitch_ctrl.set_speed(1.0);
        pitch_ctrl.set_keep_pitch(true);
        let source = QueuedTempo::new(
            speed_source,
            pitch_ctrl,
            Arc::clone(&self.speed_control),
        );
        let stream_norm = if track_gain == 1.0 && channels <= 2 && (8_000..=192_000).contains(&rate)
        {
            ebur128::EbuR128::new(
                channels as u32,
                rate as u32,
                ebur128::Mode::I | ebur128::Mode::SAMPLE_PEAK | ebur128::Mode::HISTOGRAM,
            )
            .ok()
            .map(|meter| StreamingNormalizer::new(meter, channels as usize, rate as usize))
        } else {
            None
        };
        let counted = CountedSource {
            source,
            finished: Some(finished),
            control: Arc::clone(&control),
            normalization: Arc::clone(&self.normalization),
            track_gain,
            stream_norm,
            frame_position: 0,
            waveform: waveform::Waveform::new(rate, channels),
            frame_peak: 0.0,
            samples: 0,
            max_samples,
        };
        let total_frames = ((overlap.as_secs_f64() * rate as f64).round() as u64).max(1);
        let equalized = Equalized::new(counted, &self.equalizer);
        if let Ok(mut slot) = self.crossfade.lock() {
            *slot = Some(ActiveCrossfade {
                incoming: Box::new(equalized),
                elapsed_frames: 0,
                total_frames,
            });
        }
        Ok(QueuedAac {
            consumed: Some(consumed),
            control,
            expected,
            samples_per_second: channels * rate,
            buffered: None,
        })
    }

    /// Reports a failure of the shared output device, if any.
    pub fn check_output(&self) -> Result<(), AacPlaybackError> {
        Ok(self.output.check()?)
    }

    /// Adds a ready recording to the end of the shared sample stream.
    pub fn enqueue(&self, prepared: PreparedAac) -> Result<QueuedAac, AacPlaybackError> {
        self.enqueue_after(prepared, None)
    }

    pub(crate) fn enqueue_after(
        &self,
        prepared: PreparedAac,
        previous: Option<&QueuedAac>,
    ) -> Result<QueuedAac, AacPlaybackError> {
        let track_gain = prepared.loudness_gain();
        self.enqueue_source_with_gain(
            prepared.source,
            prepared.expected,
            prepared.limit,
            track_gain,
            previous,
        )
    }

    pub(crate) fn enqueue_opus(
        &self,
        prepared: PreparedOpus,
    ) -> Result<QueuedAac, AacPlaybackError> {
        self.enqueue_opus_after(prepared, None)
    }

    pub(crate) fn enqueue_opus_after(
        &self,
        prepared: PreparedOpus,
        previous: Option<&QueuedAac>,
    ) -> Result<QueuedAac, AacPlaybackError> {
        let track_gain = prepared.loudness_gain();
        self.enqueue_source_with_gain(
            prepared.source,
            prepared.expected,
            prepared.limit,
            track_gain,
            previous,
        )
    }

    pub(crate) fn start_crossfade_opus(
        &self,
        prepared: PreparedOpus,
        overlap: Duration,
    ) -> Result<QueuedAac, AacPlaybackError> {
        let track_gain = prepared.loudness_gain();
        self.start_crossfade_with_source(
            UniformSourceIterator::new(prepared.source, self.channels, self.rate),
            prepared.expected,
            prepared.limit,
            track_gain,
            overlap,
        )
    }

    pub(crate) fn stream_format(&self) -> (ChannelCount, SampleRate) {
        (self.channels, self.rate)
    }

    pub(crate) fn enqueue_stream(
        &self,
        prepared: PreparedStream,
    ) -> Result<QueuedAac, AacPlaybackError> {
        self.enqueue_stream_after(prepared, None)
    }

    pub(crate) fn enqueue_stream_after(
        &self,
        prepared: PreparedStream,
        previous: Option<&QueuedAac>,
    ) -> Result<QueuedAac, AacPlaybackError> {
        let track_gain = prepared.loudness_gain();
        let window = Arc::clone(&prepared.source.window);
        let mut ticket =
            self.enqueue_normalized(prepared.source, prepared.expected, None, track_gain, previous)?;
        ticket.buffered = Some((window, prepared.at));
        Ok(ticket)
    }

    #[cfg(test)]
    fn enqueue_source(
        &self,
        source: impl Source + Send + 'static,
        expected: Option<Duration>,
        limit: Option<Duration>,
    ) -> Result<QueuedAac, AacPlaybackError> {
        self.enqueue_source_with_gain(source, expected, limit, 1.0, None)
    }

    fn enqueue_source_with_gain(
        &self,
        source: impl Source + Send + 'static,
        expected: Option<Duration>,
        limit: Option<Duration>,
        track_gain: f32,
        previous: Option<&QueuedAac>,
    ) -> Result<QueuedAac, AacPlaybackError> {
        if !compatible_sample_rates(source.sample_rate().get(), self.rate.get()) {
            return Err(LocalPlaybackError::RemoteSampleRate.into());
        }
        self.enqueue_normalized(
            UniformSourceIterator::new(source, self.channels, self.rate),
            expected,
            limit,
            track_gain,
            previous,
        )
    }

    fn enqueue_normalized(
        &self,
        source: impl QueuedSamples + Send + 'static,
        expected: Option<Duration>,
        limit: Option<Duration>,
        track_gain: f32,
        previous: Option<&QueuedAac>,
    ) -> Result<QueuedAac, AacPlaybackError> {
        self.output.check()?;
        let (finished, consumed) = oneshot::channel();
        let control = Arc::new(TrackControl {
            predecessor: previous.map(|ticket| Arc::clone(&ticket.control)),
            ..TrackControl::default()
        });
        control
            .fade_gain
            .store(1.0_f32.to_bits(), Ordering::Relaxed);
        let channels = u64::from(self.channels.get());
        let rate = u64::from(self.rate.get());
        // Trim previews at a whole output frame so their channel alignment is preserved.
        let max_samples = limit.map(|duration| {
            let frames = duration.as_secs_f64() * rate as f64;
            (frames as u64).saturating_mul(channels)
        });
        let speed_source = VariableSpeed::new(
            source,
            Arc::clone(&self.speed),
            Arc::clone(&self.preserve_pitch),
        );
        let pitch_ctrl = Arc::new(super::dsp::SpeedControl::default());
        pitch_ctrl.set_speed(1.0);
        pitch_ctrl.set_keep_pitch(true);
        let source = QueuedTempo::new(
            speed_source,
            pitch_ctrl,
            Arc::clone(&self.speed_control),
        );
        let stream_norm = if track_gain == 1.0 && channels <= 2 && (8_000..=192_000).contains(&rate)
        {
            ebur128::EbuR128::new(
                channels as u32,
                rate as u32,
                ebur128::Mode::I | ebur128::Mode::SAMPLE_PEAK | ebur128::Mode::HISTOGRAM,
            )
            .ok()
            .map(|meter| StreamingNormalizer::new(meter, channels as usize, rate as usize))
        } else {
            None
        };
        let counted = CountedSource {
            source,
            finished: Some(finished),
            control: Arc::clone(&control),
            normalization: Arc::clone(&self.normalization),
            track_gain,
            stream_norm,
            frame_position: 0,
            waveform: waveform::Waveform::new(rate, channels),
            frame_peak: 0.0,
            samples: 0,
            max_samples,
        };
        self.input.append(Equalized::new(counted, &self.equalizer));
        Ok(QueuedAac {
            consumed: Some(consumed),
            control,
            expected,
            samples_per_second: channels * rate,
            buffered: None,
        })
    }

    /// Waits for one recording to finish while checking the shared device for errors.
    pub async fn wait(&self, mut track: QueuedAac) -> Result<Duration, AacPlaybackError> {
        let mut consumed = track.consumed.take().ok_or(AacPlaybackError::Empty)?;
        loop {
            self.output.check()?;
            tokio::select! {
                completion = &mut consumed => {
                    self.output.check()?;
                    return track.resolve_end(completion.unwrap_or(TrackEnd::Cancelled));
                }
                _ = tokio::time::sleep(POLL_INTERVAL) => {}
            }
        }
    }

    /// Allows the hardware buffer to finish after the final track.
    pub async fn drain(&self) -> Result<(), AacPlaybackError> {
        self.output.check()?;
        if let Some(duration) = buffer_duration(&self.output) {
            tokio::time::sleep(duration).await;
        }
        self.output.check()?;
        Ok(())
    }
}

struct QueueSamples {
    samples: SourcesQueueOutput,
    crossfade: Arc<Mutex<Option<ActiveCrossfade>>>,
    paused: Arc<AtomicBool>,
    callback_ticks: Arc<AtomicU64>,
    volume: Arc<AtomicU32>,
    pause_frame: bool,
    frame_gain: f32,
    frame_position: u16,
    xfade_t: f32,
    xfade_active: bool,
    dsp: super::dsp::GlobalDsp,
    dsp_frame: Vec<f32>,
    dsp_index: usize,
    handoff_remaining: Arc<AtomicU64>,
    handoff_total: Arc<AtomicU64>,
    channels: ChannelCount,
    rate: SampleRate,
}

impl QueueSamples {
    fn next_mixed_sample(&mut self) -> f32 {
        if self.frame_position == 0 {
            self.callback_ticks.fetch_add(1, Ordering::Relaxed);
            self.pause_frame = self.paused.load(Ordering::Acquire);
            self.frame_gain = f32::from_bits(self.volume.load(Ordering::Relaxed));
        }
        let is_frame_start = self.frame_position == 0;
        self.frame_position += 1;
        if self.frame_position == self.channels.get() {
            self.frame_position = 0;
        }
        if self.pause_frame {
            return 0.0;
        }

        let mut incoming_sample = None;
        if let Ok(mut guard) = self.crossfade.try_lock() {
            if let Some(xfade) = guard.as_mut() {
                if is_frame_start {
                    self.xfade_t =
                        (xfade.elapsed_frames as f32 / xfade.total_frames as f32).clamp(0.0, 1.0);
                    xfade.elapsed_frames = xfade.elapsed_frames.saturating_add(1);
                    self.xfade_active = true;
                }
                incoming_sample = xfade.incoming.next();
                if incoming_sample.is_none() {
                    *guard = None;
                    self.xfade_active = false;
                }
            } else {
                self.xfade_active = false;
            }
        }

        let outgoing = self.samples.next().unwrap_or(0.0);
        let handoff_gain = {
            let rem = self.handoff_remaining.load(Ordering::Relaxed);
            if rem == 0 {
                1.0
            } else {
                if is_frame_start {
                    let _ = self.handoff_remaining.try_update(
                        Ordering::AcqRel,
                        Ordering::Relaxed,
                        |v| (v > 0).then_some(v - 1),
                    );
                }
                let total = self.handoff_total.load(Ordering::Relaxed).max(1);
                (rem as f32 / total as f32).clamp(0.0, 1.0)
            }
        };
        let mixed = match incoming_sample {
            Some(incoming) if self.xfade_active => {
                let fade_out = 1.0 - self.xfade_t;
                let fade_in = self.xfade_t;
                outgoing * fade_out * handoff_gain + incoming * fade_in
            }
            Some(incoming) => incoming,
            None => outgoing * handoff_gain,
        };
        mixed * self.frame_gain
    }
}

impl Iterator for QueueSamples {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.dsp_index >= self.dsp_frame.len() {
            if self.dsp.is_bypassed() {
                return Some(self.next_mixed_sample());
            }
            for i in 0..self.dsp_frame.len() {
                self.dsp_frame[i] = self.next_mixed_sample();
            }
            if !self.pause_frame {
                self.dsp.process_frame(&mut self.dsp_frame);
            }
            self.dsp_index = 0;
        }
        let sample = self.dsp_frame[self.dsp_index];
        self.dsp_index += 1;
        Some(sample)
    }
}

impl Source for QueueSamples {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

trait QueuedSamples: Source {
    fn frame_contains_data(&self) -> bool {
        true
    }

    fn source_failed(&self) -> bool {
        false
    }

    fn playhead_samples(&self) -> Option<u64> {
        None
    }

    fn source_samples_consumed(&self) -> Option<u64> {
        None
    }
}

impl<S: Source> QueuedSamples for UniformSourceIterator<S> {}

impl QueuedSamples for BufferedPcm {
    fn frame_contains_data(&self) -> bool {
        self.data
    }

    fn source_failed(&self) -> bool {
        self.failed
    }

    fn playhead_samples(&self) -> Option<u64> {
        Some(self.window.playhead_samples())
    }
}

/// Real-time tempo wrapper supporting both variable-pitch resampling and
/// streaming pitch-preserving WSOLA (mono/stereo, 8–48 kHz) without re-seeking
/// or buffering the full track.
struct VariableSpeed<S> {
    source: S,
    speed: Arc<AtomicU32>,
    preserve_pitch: Arc<AtomicBool>,
    channels: usize,
    rate: SampleRate,
    curr: Vec<Sample>,
    next: Vec<Sample>,
    has_curr: bool,
    has_next: bool,
    curr_data: bool,
    next_data: bool,
    phase: f64,
    active_speed: f64,
    sample_in_frame: usize,
    source_frames: u64,
    frame_is_data: bool,
    out_frame: Vec<Sample>,
    wsola: Option<wsola::TimeStretch>,
    wsola_in: Vec<Sample>,
    wsola_out: Vec<Sample>,
    wsola_pos: usize,
    wsola_len: usize,
    wsola_tempo: f32,
}

impl<S: QueuedSamples> VariableSpeed<S> {
    fn new(source: S, speed: Arc<AtomicU32>, preserve_pitch: Arc<AtomicBool>) -> Self {
        let channels = usize::from(source.channels().get());
        let rate = source.sample_rate();
        Self {
            source,
            speed,
            preserve_pitch,
            channels,
            rate,
            curr: vec![0.0; channels],
            next: vec![0.0; channels],
            has_curr: false,
            has_next: false,
            curr_data: true,
            next_data: true,
            phase: 0.0,
            active_speed: 1.0,
            sample_in_frame: 0,
            source_frames: 0,
            frame_is_data: true,
            out_frame: vec![0.0; channels],
            wsola: None,
            wsola_in: Vec::new(),
            wsola_out: Vec::new(),
            wsola_pos: 0,
            wsola_len: 0,
            wsola_tempo: 1.0,
        }
    }

    fn pull_frame(&mut self, dest: &mut [Sample]) -> Option<bool> {
        let mut has_data = true;
        for sample in dest.iter_mut() {
            let value = self.source.next()?;
            has_data &= self.source.frame_contains_data();
            *sample = value;
        }
        Some(has_data)
    }

    fn ensure_curr(&mut self) -> bool {
        if self.has_curr {
            return true;
        }
        if self.has_next {
            std::mem::swap(&mut self.curr, &mut self.next);
            self.curr_data = self.next_data;
            self.has_curr = true;
            self.has_next = false;
            return true;
        }
        let mut buf = std::mem::take(&mut self.curr);
        let result = self.pull_frame(&mut buf);
        self.curr = buf;
        match result {
            Some(data) => {
                self.curr_data = data;
                self.has_curr = true;
                true
            }
            None => false,
        }
    }

    fn ensure_next(&mut self) -> bool {
        if self.has_next {
            return true;
        }
        let mut buf = std::mem::take(&mut self.next);
        let result = self.pull_frame(&mut buf);
        self.next = buf;
        match result {
            Some(data) => {
                self.next_data = data;
                self.has_next = true;
                true
            }
            None => false,
        }
    }

    fn advance_one_frame(&mut self) -> bool {
        if self.curr_data && self.has_curr {
            self.source_frames += 1;
        }
        self.has_curr = false;
        self.ensure_curr()
    }

    fn next_wsola_frame(&mut self, speed: f32) -> bool {
        if self.wsola.is_none() {
            let ch = self.source.channels();
            if self.channels > 2 || !(8_000..=48_000).contains(&self.rate.get()) {
                return false;
            }
            let Ok(mut processor) = wsola::TimeStretch::new(self.rate, ch) else {
                return false;
            };
            processor.set_tempo(speed);
            let hop = processor.min_output_buff_size();
            self.wsola_in = Vec::with_capacity(hop * 4);
            self.wsola_out = vec![0.0; hop * 4];
            self.wsola_pos = 0;
            self.wsola_len = 0;
            self.wsola_tempo = speed;
            self.wsola = Some(processor);
        }
        let mut processor = self.wsola.take().expect("wsola initialized");
        if (self.wsola_tempo - speed).abs() > 1e-4 {
            processor.set_tempo(speed);
            self.wsola_tempo = speed;
        }

        let mut eof = false;
        while self.wsola_pos + self.channels > self.wsola_len {
            self.wsola_pos = 0;
            self.wsola_len = 0;
            if let Ok(written) = processor.pull(&mut self.wsola_out)
                && written > 0
            {
                self.wsola_len = written;
                break;
            }
            if eof {
                return false;
            }
            let hop = processor.min_output_buff_size();
            self.wsola_in.clear();
            let mut frames_pulled = 0_u64;
            for _ in 0..(hop / self.channels).max(1) {
                if !self.ensure_curr() {
                    eof = true;
                    break;
                }
                if self.curr_data {
                    self.source_frames += 1;
                    frames_pulled += 1;
                }
                self.wsola_in.extend_from_slice(&self.curr);
                self.has_curr = false;
            }
            if !self.wsola_in.is_empty() {
                processor.push(&self.wsola_in);
                self.frame_is_data = frames_pulled > 0;
            }
            if eof {
                processor.set_draining();
            }
        }
        self.wsola = Some(processor);
        if self.wsola_pos + self.channels <= self.wsola_len {
            self.out_frame
                .copy_from_slice(&self.wsola_out[self.wsola_pos..self.wsola_pos + self.channels]);
            self.wsola_pos += self.channels;
            true
        } else {
            false
        }
    }
}

impl<S: QueuedSamples> Iterator for VariableSpeed<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.sample_in_frame == 0 {
            let speed_f32 = f32::from_bits(self.speed.load(Ordering::Relaxed));
            let speed = f64::from(speed_f32);
            let preserve = self.preserve_pitch.load(Ordering::Relaxed);
            self.active_speed = speed;
            if speed == 1.0 && self.phase == 0.0 && self.wsola.is_none() {
                if !self.ensure_curr() {
                    return None;
                }
                self.frame_is_data = self.curr_data;
                self.out_frame.copy_from_slice(&self.curr);
                if self.curr_data {
                    self.source_frames += 1;
                }
                self.has_curr = false;
            } else if preserve
                && self.channels <= 2
                && (8_000..=48_000).contains(&self.rate.get())
                && (speed_f32 != 1.0 || self.wsola.is_some())
            {
                if !self.next_wsola_frame(speed_f32) {
                    return None;
                }
            } else {
                self.wsola = None;
                while self.phase >= 1.0 {
                    self.phase -= 1.0;
                    if !self.advance_one_frame() {
                        return None;
                    }
                }
                if !self.ensure_curr() {
                    return None;
                }
                self.frame_is_data = self.curr_data;
                if self.phase > 0.0 && self.curr_data && self.ensure_next() && self.next_data {
                    let frac = self.phase as f32;
                    for c in 0..self.channels {
                        self.out_frame[c] = self.curr[c] + (self.next[c] - self.curr[c]) * frac;
                    }
                } else {
                    self.out_frame.copy_from_slice(&self.curr);
                }
                self.phase += speed;
            }
        }
        let sample = self.out_frame[self.sample_in_frame];
        self.sample_in_frame += 1;
        if self.sample_in_frame == self.channels {
            self.sample_in_frame = 0;
        }
        Some(sample)
    }
}

impl<S: QueuedSamples> Source for VariableSpeed<S> {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.source.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }
}

impl<S: QueuedSamples> QueuedSamples for VariableSpeed<S> {
    fn frame_contains_data(&self) -> bool {
        self.frame_is_data
    }

    fn source_failed(&self) -> bool {
        self.source.source_failed()
    }

    fn playhead_samples(&self) -> Option<u64> {
        self.source.playhead_samples()
    }

    fn source_samples_consumed(&self) -> Option<u64> {
        Some(self.source_frames * self.channels as u64)
    }
}

/// Delegates streaming pitch transposition (±12 semitones) to `dsp::TempoSource`,
/// remaining a zero-cost pass-through at 0 semitones while preserving `QueuedSamples`
/// telemetry and starvation tracking.
struct QueuedTempo<S> {
    tempo: super::dsp::TempoSource<S>,
    pitch_ctrl: Arc<super::dsp::SpeedControl>,
    global_ctrl: Arc<super::dsp::SpeedControl>,
}

impl<S: QueuedSamples + Iterator<Item = Sample>> QueuedTempo<S> {
    fn new(
        source: S,
        pitch_ctrl: Arc<super::dsp::SpeedControl>,
        global_ctrl: Arc<super::dsp::SpeedControl>,
    ) -> Self {
        let initial = global_ctrl.pitch_semitones();
        pitch_ctrl.set_pitch_semitones(initial);
        let song_ms = Arc::new(AtomicU64::new(0));
        Self {
            tempo: super::dsp::TempoSource::new(source, Arc::clone(&pitch_ctrl), song_ms),
            pitch_ctrl,
            global_ctrl,
        }
    }
}

impl<S: QueuedSamples + Iterator<Item = Sample>> Iterator for QueuedTempo<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        let target = self.global_ctrl.pitch_semitones();
        if self.pitch_ctrl.pitch_semitones() != target {
            self.pitch_ctrl.set_pitch_semitones(target);
        }
        self.tempo.next()
    }
}

impl<S: QueuedSamples + Iterator<Item = Sample>> Source for QueuedTempo<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.tempo.current_span_len()
    }

    fn channels(&self) -> ChannelCount {
        self.tempo.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.tempo.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.tempo.total_duration()
    }
}

impl<S: QueuedSamples + Iterator<Item = Sample>> QueuedSamples for QueuedTempo<S> {
    fn frame_contains_data(&self) -> bool {
        self.tempo.inner().frame_contains_data()
    }

    fn source_failed(&self) -> bool {
        self.tempo.inner().source_failed()
    }

    fn playhead_samples(&self) -> Option<u64> {
        self.tempo.inner().playhead_samples()
    }

    fn source_samples_consumed(&self) -> Option<u64> {
        self.tempo.inner().source_samples_consumed()
    }
}

const SILENCE_THRESHOLD: f32 = 0.0031622777; // -50 dBFS
const NORM_TARGET_LUFS: f64 = -14.0;
const NORM_MAX_BOOST_DB: f64 = 12.0;
const NORM_CEILING_LINEAR: f64 = 0.891_250_938; // -1 dBFS

struct StreamingNormalizer {
    meter: ebur128::EbuR128,
    channels: usize,
    block_samples: usize,
    buffer: Vec<f32>,
    current_gain: f32,
    target_gain: f32,
    lufs: Option<f64>,
}

impl StreamingNormalizer {
    fn new(meter: ebur128::EbuR128, channels: usize, rate: usize) -> Self {
        let block_samples = (rate / 10).max(64) * channels;
        Self {
            meter,
            channels,
            block_samples,
            buffer: Vec::with_capacity(block_samples),
            current_gain: 1.0,
            target_gain: 1.0,
            lufs: None,
        }
    }

    fn push_sample(&mut self, sample: f32, control: &TrackControl) -> f32 {
        if sample.is_finite() {
            self.buffer.push(sample);
            if self.buffer.len() >= self.block_samples {
                if self.meter.add_frames_f32(&self.buffer).is_ok()
                    && let Ok(lufs) = self.meter.loudness_global()
                    && lufs.is_finite()
                {
                    self.lufs = Some(lufs);
                    control.live_lufs.store(lufs.to_bits(), Ordering::Release);
                    control.has_live_lufs.store(true, Ordering::Release);
                    let desired_db = (NORM_TARGET_LUFS - lufs).min(NORM_MAX_BOOST_DB);
                    let desired_gain = 10_f64.powf(desired_db / 20.0);
                    let mut peak = 0.0_f64;
                    for ch in 0..self.channels {
                        if let Ok(p) = self.meter.sample_peak(ch as u32) {
                            peak = peak.max(p);
                        }
                    }
                    let gain = if peak > 0.0 {
                        desired_gain.min(NORM_CEILING_LINEAR / peak)
                    } else {
                        desired_gain
                    };
                    self.target_gain = gain.clamp(0.05, 4.0) as f32;
                }
                self.buffer.clear();
            }
        }
        // Smooth gain transitions so streaming loudness changes never click.
        self.current_gain += (self.target_gain - self.current_gain) * 0.002;
        self.current_gain
    }
}

struct CountedSource<S> {
    source: S,
    finished: Option<oneshot::Sender<TrackEnd>>,
    control: Arc<TrackControl>,
    normalization: Arc<AtomicBool>,
    track_gain: f32,
    stream_norm: Option<StreamingNormalizer>,
    frame_position: u16,
    waveform: waveform::Waveform,
    frame_peak: f32,
    samples: u64,
    max_samples: Option<u64>,
}

impl<S: QueuedSamples> Iterator for CountedSource<S> {
    type Item = Sample;

    fn next(&mut self) -> Option<Self::Item> {
        let cancelled = self.frame_position == 0 && self.control.cancelled_at_frame_boundary();
        if !cancelled
            && self.max_samples.is_none_or(|limit| self.samples < limit)
            && let Some(sample) = self.source.next()
        {
            self.frame_peak = self.frame_peak.max(sample.abs());
            self.frame_position += 1;
            if self.frame_position == self.source.channels().get() {
                self.frame_position = 0;
                if self.source.frame_contains_data() {
                    self.samples += u64::from(self.source.channels().get());
                    let reported = self
                        .source
                        .source_samples_consumed()
                        .unwrap_or(self.samples);
                    self.control.samples.store(reported, Ordering::Release);
                    if self.frame_peak <= SILENCE_THRESHOLD {
                        self.control
                            .trailing_silence_frames
                            .fetch_add(1, Ordering::Release);
                    } else {
                        self.control
                            .trailing_silence_frames
                            .store(0, Ordering::Release);
                    }
                }
                self.frame_peak = 0.0;
            }
            let norm_gain = if let Some(norm) = &mut self.stream_norm {
                let measured = norm.push_sample(sample, &self.control);
                if self.normalization.load(Ordering::Relaxed) {
                    measured
                } else {
                    1.0
                }
            } else if self.normalization.load(Ordering::Relaxed) {
                self.track_gain
            } else {
                1.0
            };
            let fade = f32::from_bits(self.control.fade_gain.load(Ordering::Relaxed));
            let micro_fade = {
                let rem = self.control.fade_in_remaining.load(Ordering::Acquire);
                if rem > 0 {
                    let total = self.control.fade_in_total.load(Ordering::Relaxed).max(1);
                    if self.frame_position == 0 {
                        let _ = self.control.fade_in_remaining.compare_exchange(
                            rem,
                            rem.saturating_sub(1),
                            Ordering::AcqRel,
                            Ordering::Relaxed,
                        );
                    }
                    ((total - rem) as f32 / total as f32).clamp(0.0, 1.0)
                } else {
                    1.0
                }
            };
            let output = sample * norm_gain * fade * micro_fade;
            if cfg!(target_os = "android") {
                self.waveform.push(output, &self.control.waveform);
            }
            return Some(output);
        }
        if let Some(finished) = self.finished.take() {
            let reported = self
                .source
                .source_samples_consumed()
                .unwrap_or(self.samples);
            self.control.samples.store(reported, Ordering::Release);
            let completion = if cancelled {
                TrackEnd::Cancelled
            } else if self.source.source_failed() {
                TrackEnd::Incomplete
            } else {
                let samples = self.source.playhead_samples().unwrap_or(reported);
                let samples_per_second = u64::from(self.source.channels().get())
                    * u64::from(self.source.sample_rate().get());
                let elapsed = Duration::from_secs_f64(samples as f64 / samples_per_second as f64);
                // Reaching EOF without source_failed() is a genuine end of track even if
                // YouTube's approxDurationMs differed slightly from decoded samples.
                let _ = elapsed;
                self.control.natural_end.store(true, Ordering::Release);
                TrackEnd::Finished(samples)
            };
            let _ = finished.send(completion);
        }
        None
    }
}

impl<S: QueuedSamples> Source for CountedSource<S> {
    fn current_span_len(&self) -> Option<usize> {
        None
    }

    fn channels(&self) -> ChannelCount {
        self.source.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }
}

/// Plays an AAC recording in an MP4 container through the default output.
/// Keeps encoded bytes in memory and decodes samples as the output reads them.
pub fn play_aac(
    encoded: Vec<u8>,
    position: Duration,
    limit: Option<Duration>,
) -> Result<Duration, AacPlaybackError> {
    let PreparedAac {
        source,
        limit,
        expected,
        ..
    } = PreparedAac::decode(encoded, position, limit)?;
    let output = PlaybackOutput::open_default()?;
    output.check()?;
    let player = Player::connect_new(&output.mixer);
    if let Some(limit) = limit {
        player.append(source.take_duration(limit));
    } else {
        player.append(source);
    }
    let mut elapsed = Duration::ZERO;
    while !player.empty() {
        output.check()?;
        elapsed = elapsed.max(player.get_pos());
        thread::sleep(POLL_INTERVAL);
    }
    if let Some(duration) = buffer_duration(&output) {
        thread::sleep(duration);
    }
    output.check()?;
    verify_elapsed(elapsed, expected)
}

fn buffer_duration(output: &PlaybackOutput) -> Option<Duration> {
    let config = output.device.as_ref()?.config();
    Some(match *config.buffer_size() {
        rodio::cpal::BufferSize::Fixed(frames) => {
            Duration::from_secs_f64(f64::from(frames) / f64::from(config.sample_rate().get()))
        }
        // The fallback device configuration does not report its buffer size.
        rodio::cpal::BufferSize::Default => Duration::from_millis(100),
    })
}

fn verify_elapsed(
    elapsed: Duration,
    expected: Option<Duration>,
) -> Result<Duration, AacPlaybackError> {
    if elapsed.is_zero() {
        return Err(AacPlaybackError::Empty);
    }
    // The last poll can precede the final decoded AAC frame.
    if expected.is_some_and(|expected| elapsed.saturating_add(DURATION_TOLERANCE) < expected) {
        return Err(AacPlaybackError::Incomplete);
    }
    Ok(elapsed)
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU32};
    use std::sync::Arc;

    use rodio::buffer::SamplesBuffer;
    use rodio::mixer::mixer;

    use super::*;

    #[test]
    fn output_gain_changes_at_frame_boundaries_and_applies_to_the_next_track() {
        let channels = NonZeroU16::new(2).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
        queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.5, 0.25, 0.75, 0.5]),
                None,
                None,
            )
            .unwrap();
        queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![1.0, 0.5]),
                None,
                None,
            )
            .unwrap();

        assert_eq!(samples.next(), Some(0.5));
        queue.set_volume(0.5).unwrap();
        assert_eq!(samples.next(), Some(0.25));
        assert_eq!(
            samples.by_ref().take(4).collect::<Vec<_>>(),
            [0.375, 0.25, 0.5, 0.25]
        );
    }

    #[test]
    fn only_a_track_not_yet_claimed_by_the_output_can_be_cancelled_for_reordering() {
        let channels = NonZeroU16::new(2).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
        let current = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.1, 0.2, 0.3, 0.4]),
                None,
                None,
            )
            .unwrap();
        let mut waiting = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.5, 0.6]),
                None,
                None,
            )
            .unwrap();
        let next = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.7, 0.8]),
                None,
                None,
            )
            .unwrap();

        assert_eq!(samples.next(), Some(0.1));
        assert!(!current.started());
        assert!(!current.cancel_before_output());
        assert!(waiting.cancel_before_output());
        assert_eq!(
            samples.by_ref().take(5).collect::<Vec<_>>(),
            [0.2, 0.3, 0.4, 0.7, 0.8]
        );
        assert!(matches!(
            waiting.try_finish(),
            Some(Err(AacPlaybackError::Cancelled))
        ));
        assert!(!waiting.started());
        assert!(next.started());
    }

    #[test]
    fn starving_stream_keeps_frames_and_pauses_the_playback_clock() {
        let channels = NonZeroU16::new(2).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
        let source = BufferedPcm::new(vec![0.1, 0.2], (channels, rate));
        let producer = Arc::clone(&source.window);
        let mut track = queue
            .enqueue_stream(PreparedStream {
                source,
                duration: None,
                expected: None,
                at: Duration::ZERO,
                loudness_db: None,
            })
            .unwrap();

        assert_eq!(samples.by_ref().take(2).collect::<Vec<_>>(), [0.1, 0.2]);
        let first_frame = track.elapsed();
        assert_eq!(samples.next(), Some(0.0));
        producer.push(vec![0.3, 0.4]);
        assert_eq!(samples.next(), Some(0.0));
        assert_eq!(track.elapsed(), first_frame);
        assert!(track.try_finish().is_none());
        assert_eq!(samples.by_ref().take(2).collect::<Vec<_>>(), [0.3, 0.4]);
        assert_eq!(track.elapsed(), first_frame * 2);

        producer.finish(true);
        assert_eq!(samples.next(), Some(0.0));
        assert!(matches!(
            track.try_finish(),
            Some(Err(AacPlaybackError::Incomplete))
        ));
    }

    #[test]
    fn buffered_seek_moves_the_playhead_in_both_directions_and_keeps_frames_aligned() {
        let channels = NonZeroU16::new(2).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
        let at = Duration::from_secs(12);
        let frame = Duration::from_micros(125);
        let source = BufferedPcm::new(
            vec![0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8],
            (channels, rate),
        );
        source.window.finish(false);
        let mut track = queue
            .enqueue_stream(PreparedStream {
                source,
                duration: Some(at + frame * 4),
                expected: Some(frame * 4),
                at,
                loudness_db: None,
            })
            .unwrap();

        assert_eq!(samples.next(), Some(0.1));
        assert!(track.try_seek_buffered(at + frame * 2));
        assert_eq!(track.elapsed(), frame * 2);
        assert!(track.try_finish().is_none());
        assert_eq!(
            samples.by_ref().take(3).collect::<Vec<_>>(),
            [0.2, 0.5, 0.6]
        );
        assert_eq!(track.elapsed(), frame * 3);
        assert!(!track.try_seek_buffered(at - frame));
        assert!(!track.try_seek_buffered(at + frame * 4));

        queue.set_paused(true);
        assert!(track.try_seek_buffered(at));
        assert_eq!(track.elapsed(), Duration::ZERO);
        assert!(track.started());
        assert_eq!(samples.by_ref().take(2).collect::<Vec<_>>(), [0.0; 2]);
        track.cancel_buffered_seek();
        assert_eq!(track.elapsed(), frame * 3);
        assert!(track.try_seek_buffered(at));
        queue.set_paused(false);
        assert_eq!(
            samples.by_ref().take(8).collect::<Vec<_>>(),
            [0.1, 0.2, 0.3, 0.4, 0.5, 0.6, 0.7, 0.8]
        );
        assert_eq!(samples.next(), Some(0.0));
        assert!(!track.try_seek_buffered(at));
        assert_eq!(track.try_finish().unwrap().unwrap(), frame * 4);
    }

    #[test]
    fn pause_and_cancel_leave_complete_frames_and_preserve_the_next_track() {
        let channels = NonZeroU16::new(2).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
        let mut first = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.1, 0.2, 0.3, 0.4]),
                None,
                None,
            )
            .unwrap();
        let mut next = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.5, 0.6]),
                None,
                None,
            )
            .unwrap();

        assert!(!first.started());
        assert_eq!(samples.next(), Some(0.1));
        queue.set_paused(true);
        assert_eq!(samples.next(), Some(0.2));
        assert_eq!(first.elapsed(), Duration::from_micros(125));
        assert!(first.started());
        assert!(!next.started());
        assert_eq!(samples.by_ref().take(4).collect::<Vec<_>>(), [0.0; 4]);
        assert_eq!(first.elapsed(), Duration::from_micros(125));
        assert!(first.try_finish().is_none());

        first.cancel();
        queue.set_paused(false);
        assert_eq!(samples.by_ref().take(2).collect::<Vec<_>>(), [0.5, 0.6]);
        assert!(matches!(
            first.try_finish(),
            Some(Err(AacPlaybackError::Cancelled))
        ));
        assert!(first.try_finish().is_none());
        assert_eq!(samples.next(), Some(0.0));
        assert_eq!(
            next.try_finish().unwrap().unwrap(),
            Duration::from_micros(125)
        );
    }

    #[test]
    fn clearing_pending_sources_preserves_the_current_source() {
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
        let mut current = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.1, 0.2]),
                None,
                None,
            )
            .unwrap();
        let mut removed = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.3, 0.4]),
                None,
                None,
            )
            .unwrap();
        assert_eq!(samples.next(), Some(0.1));
        queue.clear();
        assert_eq!(samples.next(), Some(0.2));
        assert_eq!(samples.next(), Some(0.0));
        assert_eq!(
            current.try_finish().unwrap().unwrap(),
            Duration::from_micros(250)
        );
        assert!(matches!(
            removed.try_finish(),
            Some(Err(AacPlaybackError::Cancelled))
        ));
        assert!(!removed.started());
    }

    #[tokio::test]
    async fn ready_tracks_are_consecutive_samples_in_one_mixer() {
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let output = PlaybackOutput::with_mixer(mixer, Arc::default());
        let queue = AacQueue::new(output, channels, rate);
        let first = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.125, 0.25, 0.375]),
                None,
                None,
            )
            .unwrap();
        assert_eq!(samples.next(), Some(0.125));
        let second = queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![0.5, 0.625]),
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            samples.by_ref().take(4).collect::<Vec<_>>(),
            [0.25, 0.375, 0.5, 0.625]
        );
        assert_eq!(samples.next(), Some(0.0));
        assert_eq!(queue.wait(first).await.unwrap(), Duration::from_micros(375));
        assert_eq!(
            queue.wait(second).await.unwrap(),
            Duration::from_micros(250)
        );
    }

    #[tokio::test]
    async fn different_source_formats_keep_complete_output_frames() {
        let mono = NonZeroU16::new(1).unwrap();
        let stereo = NonZeroU16::new(2).unwrap();
        let rate = NonZeroU32::new(16_000).unwrap();
        let half_rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(stereo, rate);
        let queue = AacQueue::new(
            PlaybackOutput::with_mixer(mixer, Arc::default()),
            stereo,
            rate,
        );
        let first = queue
            .enqueue_source(
                SamplesBuffer::new(mono, half_rate, vec![0.25; 4]),
                None,
                None,
            )
            .unwrap();
        let second = queue
            .enqueue_source(
                SamplesBuffer::new(stereo, rate, vec![0.5, -0.5, 0.75, -0.75]),
                None,
                Some(Duration::from_micros(100)),
            )
            .unwrap();

        let played: Vec<_> = samples
            .by_ref()
            .take_while(|sample| *sample != 0.0)
            .collect();
        assert!(played.len() > 2);
        let (first_samples, second_samples) = played.split_at(played.len() - 2);
        assert_eq!(first_samples.len() % 2, 0);
        assert!(first_samples.iter().all(|sample| *sample == 0.25));
        assert_eq!(second_samples, [0.5, -0.5]);
        assert_eq!(
            queue.wait(second).await.unwrap(),
            Duration::from_nanos(62_500)
        );
        assert_eq!(
            queue.wait(first).await.unwrap(),
            Duration::from_nanos(first_samples.len() as u64 * 31_250),
        );
    }

    #[test]
    fn variable_speed_resamples_and_reports_source_timeline() {
        let channels = NonZeroU16::new(2).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
        queue.set_playback_speed(2.0).unwrap();
        assert_eq!(queue.playback_speed().rate(), 2.0);
        assert!(queue.set_playback_speed(0.4).is_err());
        assert!(queue.set_playback_speed(2.5).is_err());
        assert!(queue.set_playback_speed(f32::NAN).is_err());

        let input: Vec<f32> = (0..100)
            .flat_map(|i| {
                let v = (i as f32) / 100.0;
                [v, -v]
            })
            .collect();
        let mut ticket = queue
            .enqueue_source(SamplesBuffer::new(channels, rate, input), None, None)
            .unwrap();
        let mut output_samples = Vec::new();
        while let Some(sample) = samples.next() {
            if ticket.try_finish().is_some() {
                break;
            }
            output_samples.push(sample);
            if output_samples.len() > 400 {
                break;
            }
        }
        let output_frames = output_samples.len() / 2;
        assert!(
            (48..=52).contains(&output_frames),
            "expected ~50 output frames at 2x speed, got {output_frames}"
        );
        assert!(
            ticket.elapsed() >= Duration::from_micros(12_000),
            "elapsed should track source timeline, got {:?}",
            ticket.elapsed()
        );
    }

    #[test]
    fn real_crossfade_mixes_outgoing_and_incoming_tracks_and_respects_pause() {
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(1_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);

        // Outgoing = +1.0, Incoming = -0.5 over 4 frames.
        queue
            .enqueue_source(
                SamplesBuffer::new(channels, rate, vec![1.0; 10]),
                None,
                None,
            )
            .unwrap();
        assert_eq!(samples.next(), Some(1.0));
        queue.start_crossfade_source(
            SamplesBuffer::new(channels, rate, vec![-0.5; 10]),
            Duration::from_millis(4),
        );
        assert!(queue.is_crossfading());

        // t=0.0 -> 1.0*1.0 + 0.0*(-0.5) = 1.0
        assert!((samples.next().unwrap() - 1.0).abs() < 1e-5);
        // t=0.25 -> 0.75*1.0 + 0.25*(-0.5) = 0.625
        assert!((samples.next().unwrap() - 0.625).abs() < 1e-5);
        // Pause freezes both tracks and the crossfade progress.
        queue.set_paused(true);
        assert_eq!(samples.next(), Some(0.0));
        assert_eq!(samples.next(), Some(0.0));
        queue.set_paused(false);
        // t=0.50 -> 0.50*1.0 + 0.50*(-0.5) = 0.25 (both tracks contribute!)
        assert!((samples.next().unwrap() - 0.25).abs() < 1e-5);
        // t=0.75 -> 0.25*1.0 + 0.75*(-0.5) = -0.125
        assert!((samples.next().unwrap() - (-0.125)).abs() < 1e-5);
        // End of overlap: incoming at full level (-0.5).
        assert!((samples.next().unwrap() - (-0.5)).abs() < 1e-5);

        queue.cancel_crossfade();
        assert!(!queue.is_crossfading());
    }

    #[test]
    fn equalizer_and_normalization_apply_in_aac_queue() {
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
        queue.set_normalization(true);
        assert!(queue.normalization_enabled());
        queue
            .enqueue_source_with_gain(
                SamplesBuffer::new(channels, rate, vec![0.8, 0.4, 0.2]),
                None,
                None,
                0.5,
                None,
            )
            .unwrap();
        assert_eq!(
            samples.by_ref().take(3).collect::<Vec<_>>(),
            [0.4, 0.2, 0.1]
        );

        queue
            .set_equalizer(EqualizerSettings {
                bass_db: 3.0,
                mid_db: -2.0,
                treble_db: 1.0,
            })
            .unwrap();
        assert_eq!(
            queue.equalizer().settings(),
            EqualizerSettings {
                bass_db: 3.0,
                mid_db: -2.0,
                treble_db: 1.0,
            }
        );
        assert!(
            queue
                .set_equalizer(EqualizerSettings {
                    bass_db: 13.0,
                    ..EqualizerSettings::default()
                })
                .is_err()
        );
    }

    struct UnknownDurationSource {
        samples: std::vec::IntoIter<f32>,
        channels: ChannelCount,
        rate: SampleRate,
    }

    impl Iterator for UnknownDurationSource {
        type Item = f32;
        fn next(&mut self) -> Option<Self::Item> {
            self.samples.next()
        }
    }

    impl Source for UnknownDurationSource {
        fn current_span_len(&self) -> Option<usize> {
            None
        }
        fn channels(&self) -> ChannelCount {
            self.channels
        }
        fn sample_rate(&self) -> SampleRate {
            self.rate
        }
        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    #[tokio::test]
    async fn premature_eof_with_fallback_duration_reports_incomplete() {
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut output_samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);

        // Source yields only 100 ms (800 frames) and reports total_duration() == None,
        // while metadata says the track is 5 seconds long.
        let src = UnknownDurationSource {
            samples: vec![0.25; 800].into_iter(),
            channels,
            rate,
        };
        let range = crate::native_range::RangeSource::new(
            reqwest::Client::new(),
            reqwest::Url::parse("http://127.0.0.1:1/unused").unwrap(),
            1024,
        );
        let prepared = PreparedStream::from_source(
            src,
            range.reader(),
            Duration::ZERO,
            (channels, rate),
            Some(Duration::from_secs(5)),
        )
        .unwrap();
        assert_eq!(prepared.duration(), Some(Duration::from_secs(5)));
        let mut ticket = queue.enqueue_stream(prepared).unwrap();

        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                output_samples.by_ref().take(64).for_each(drop);
                if let Some(res) = ticket.try_finish() {
                    return res;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("stream did not finish");
        assert!(matches!(result, Err(AacPlaybackError::Incomplete)));
    }

    #[tokio::test]
    async fn complete_stream_with_fallback_duration_reports_finished() {
        let channels = NonZeroU16::new(1).unwrap();
        let rate = NonZeroU32::new(8_000).unwrap();
        let (mixer, mut output_samples) = mixer(channels, rate);
        let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);

        // Source yields full 500 ms (4000 frames) matching fallback duration.
        let src = UnknownDurationSource {
            samples: vec![0.25; 4_000].into_iter(),
            channels,
            rate,
        };
        let range = crate::native_range::RangeSource::new(
            reqwest::Client::new(),
            reqwest::Url::parse("http://127.0.0.1:1/unused").unwrap(),
            1024,
        );
        let prepared = PreparedStream::from_source(
            src,
            range.reader(),
            Duration::ZERO,
            (channels, rate),
            Some(Duration::from_millis(500)),
        )
        .unwrap();
        let mut ticket = queue.enqueue_stream(prepared).unwrap();

        let result = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                output_samples.by_ref().take(64).for_each(drop);
                if let Some(res) = ticket.try_finish() {
                    return res;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("stream did not finish");
        assert!(result.is_ok());
    }
}
