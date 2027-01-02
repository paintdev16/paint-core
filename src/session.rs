//! Queue and playback controls for WAV audio.

use std::collections::VecDeque;
use std::fs::File;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{Builder, JoinHandle};
use std::time::{Duration, Instant};

use rodio::buffer::SamplesBuffer;
use rodio::cpal::{
    self, DeviceId, StreamError,
    traits::{DeviceTrait, HostTrait},
};
use rodio::mixer::Mixer;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};
use tokio::sync::broadcast;

use crate::auth::{SessionError, SessionLease, SessionManager};
use crate::library::{HistoryEntry, RecentHistory};
use crate::{PlaybackTarget, Track, TrackVersions};

#[cfg(feature = "local-playback")]
pub mod dsp;
mod equalizer;
mod loudness;
#[cfg(feature = "native-youtube")]
pub mod native_audio;
mod pitch;
mod preferences;
mod remote_wav;

pub use equalizer::{
    EQUALIZER_10_FREQUENCIES, Equalizer10Settings, EqualizerPreset, EqualizerSettings,
};
pub use preferences::{PlaybackPreferences, PreferencesFileError};
pub use remote_wav::{RemoteWav, RemoteWavError};

// Each decoded sample uses four bytes. Bound memory per active or incoming track.
const MAX_TRACK_SAMPLES: usize = 16 * 1024 * 1024;
const MAX_QUEUED_REMOTE_TRACKS: usize = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PlaybackState {
    #[default]
    Idle,
    Playing,
    Paused,
    Stopped,
    Ended,
    Faulted,
}

/// State and source position observed by the playback session.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlaybackSnapshot {
    pub state: PlaybackState,
    pub local_path: Option<PathBuf>,
    pub video_id: Option<String>,
    pub queue_entry_id: Option<QueueEntryId>,
    pub position: Option<Duration>,
    pub duration: Option<Duration>,
}

/// Controls what happens when the active track reaches its end.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum RepeatMode {
    #[default]
    Off,
    Track,
    Queue,
}

/// Identifies the type of the active source without exposing remote URLs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackSource<'a> {
    Local(&'a Path),
    Remote,
}

/// Identifies one occurrence in a playback queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct QueueEntryId(u128);

/// A pending occurrence in the order it currently occupies in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingTrack<'a> {
    pub id: QueueEntryId,
    pub source: PlaybackSource<'a>,
}

/// A change to the pending playback queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum QueueChange {
    /// Appended at the end, including a returning entry in queue repeat mode.
    Added(QueueEntryId),
    /// Removed explicitly by the application.
    Removed(QueueEntryId),
    /// Moved before another pending entry, or to the end when `before` is absent.
    Moved {
        id: QueueEntryId,
        before: Option<QueueEntryId>,
    },
    /// Taken for playback. A later load failure still removes the pending entry.
    Taken(QueueEntryId),
}

/// An audio output reported by the platform's default audio host.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct AudioOutputDevice {
    /// Opaque ID to pass to `PlaybackSession::open_on_device` or `select_output_device`.
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// A WAV source that the caller has permission to play for a catalog version.
pub enum AuthorizedWav<'a> {
    Local(&'a Path),
    Remote(&'a RemoteWav),
}

/// An authorized WAV prepared for one catalog version and position.
pub struct PreparedPlayback {
    track: Track,
    position: Duration,
    wav: RemoteWav,
}

impl PreparedPlayback {
    /// Resolves the exact version ID through the caller's provider.
    /// The provider owns authorization and this operation does not borrow a session.
    pub async fn resolve<'a, E, F>(
        target: PlaybackTarget<'a>,
        provider: impl FnOnce(&'a str) -> F,
    ) -> Result<Self, E>
    where
        F: Future<Output = Result<RemoteWav, E>>,
    {
        let id = target.version.track.video_id.as_str();
        let wav = provider(id).await?;
        Ok(Self {
            track: target.version.track.clone(),
            position: Duration::from_secs(u64::from(target.position_seconds.unwrap_or(0))),
            wav,
        })
    }
}

/// A prepared source tied to the account activation used to obtain it.
pub struct AuthorizedPreparedPlayback {
    prepared: PreparedPlayback,
    session: SessionLease,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthorizedPlaybackError<E> {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("el proveedor no pudo preparar la fuente autorizada")]
    Provider(#[source] E),
}

impl AuthorizedPreparedPlayback {
    /// Checks the account activation before calling the provider and after it finishes.
    pub async fn resolve<'a, E, F>(
        target: PlaybackTarget<'a>,
        session: SessionLease,
        provider: impl FnOnce(&'a str, SessionLease) -> F,
    ) -> Result<Self, AuthorizedPlaybackError<E>>
    where
        F: Future<Output = Result<RemoteWav, E>>,
    {
        session.validate()?;
        let result = PreparedPlayback::resolve(target, |id| provider(id, session.clone())).await;
        session.validate()?;
        Ok(Self {
            prepared: result.map_err(AuthorizedPlaybackError::Provider)?,
            session,
        })
    }
}

/// A request to load a linked WAV independently from the playback session.
pub struct VersionSwitchRequest {
    selection: Arc<()>,
    counterpart: Track,
    offset_ms: i64,
    lease: Option<SessionLease>,
}

/// A linked WAV ready to be applied to the selection that requested it.
pub struct PreparedVersionSwitch {
    request: VersionSwitchRequest,
    wav: RemoteWav,
}

impl VersionSwitchRequest {
    /// Loads the exact counterpart ID without borrowing or interrupting the session.
    /// The provider is responsible for obtaining an authorized WAV.
    pub async fn resolve<E>(
        self,
        provider: impl AsyncFnOnce(&str) -> Result<RemoteWav, E>,
    ) -> Result<PreparedVersionSwitch, AuthorizedPlaybackError<E>> {
        if let Some(lease) = &self.lease {
            lease.validate()?;
        }
        let result = provider(&self.counterpart.video_id).await;
        if let Some(lease) = &self.lease {
            lease.validate()?;
        }
        Ok(PreparedVersionSwitch {
            request: self,
            wav: result.map_err(AuthorizedPlaybackError::Provider)?,
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LocalPlaybackError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("no se pudo abrir la salida de audio")]
    Output(#[from] rodio::DeviceSinkError),
    #[error("no se pudieron enumerar las salidas de audio")]
    ListOutputDevices(#[source] cpal::DevicesError),
    #[error("la salida de audio seleccionada no está disponible")]
    OutputDeviceUnavailable,
    #[error("falló la salida de audio durante la reproducción: {0}")]
    OutputStream(#[source] StreamError),
    #[error("no se pudo abrir el archivo de audio {path:?}")]
    File {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("no se pudo decodificar el archivo de audio {path:?}")]
    Decode {
        path: PathBuf,
        #[source]
        source: rodio::decoder::DecoderError,
    },
    #[error("el audio decodificado supera 64 MiB: {0:?}")]
    TrackTooLarge(PathBuf),
    #[error("la cola alcanzó su límite para agregar pistas remotas")]
    RemoteQueueFull,
    #[error("la frecuencia de muestreo del WAV remoto es incompatible con la salida")]
    RemoteSampleRate,
    #[error("la frecuencia de muestreo del WAV local es incompatible con la salida: {0:?}")]
    LocalSampleRate(PathBuf),
    #[error("no hay una fuente WAV autorizada para la versión solicitada")]
    SourceUnavailable,
    #[error("no hay una pista activa para cambiar de posición")]
    NoActiveTrack,
    #[error("la relación de versiones no corresponde a la pista activa")]
    VersionSourceMismatch,
    #[error("no hay una versión vinculada para cambiar la fuente")]
    VersionCounterpartUnavailable,
    #[error("no hay un ajuste de tiempo para cambiar de versión")]
    VersionAlignmentUnavailable,
    #[error("la precarga pertenece a una reproducción que ya cambió")]
    VersionSwitchStale,
    #[error("la posición solicitada está fuera del audio disponible")]
    PositionOutsideSource,
    #[error("no se pudo aplicar la posición al WAV")]
    InitialSeek(#[source] rodio::source::SeekError),
    #[error("el volumen debe ser un número entre 0 y 1")]
    InvalidVolume,
    #[error("la velocidad debe estar entre 0.5× y 2×")]
    InvalidPlaybackSpeed,
    #[error("conservar el tono requiere audio mono o estéreo entre 8 y 48 kHz")]
    PitchFormat,
    #[error("el audio ajustado supera el límite de 128 MiB")]
    PitchTooLarge,
    #[error("no se pudo ajustar el tempo conservando el tono")]
    PitchStretch(#[from] wsola::Error),
    #[error("la normalización requiere audio mono o estéreo entre 8 y 192 kHz")]
    LoudnessFormat,
    #[error("el audio contiene muestras inválidas para medir la sonoridad")]
    InvalidLoudnessSamples,
    #[error("no se pudo medir la sonoridad del audio")]
    LoudnessAnalysis(#[from] ebur128::Error),
    #[error("cada banda del ecualizador debe estar entre −12 y 12 dB")]
    InvalidEqualizerGain,
    #[error("no se pudo iniciar la precarga del WAV")]
    Prefetch(#[source] std::io::Error),
    #[error("la duración del temporizador supera el rango admitido")]
    InvalidSleepDuration,
}

enum QueuedTrack {
    Local {
        path: PathBuf,
        prefetched: Option<JoinHandle<Option<SamplesBuffer>>>,
    },
    Remote(SamplesBuffer),
}

impl QueuedTrack {
    fn local(path: PathBuf) -> Self {
        Self::Local {
            path,
            prefetched: None,
        }
    }

    fn source(&self) -> PlaybackSource<'_> {
        match self {
            Self::Local { path, .. } => PlaybackSource::Local(path),
            Self::Remote(_) => PlaybackSource::Remote,
        }
    }

    fn take_prefetch(&mut self) -> Option<JoinHandle<Option<SamplesBuffer>>> {
        match self {
            Self::Local { prefetched, .. } => prefetched.take(),
            Self::Remote(_) => None,
        }
    }
}

struct QueuedEntry {
    id: QueueEntryId,
    track: QueuedTrack,
}

impl QueuedEntry {
    fn new(track: QueuedTrack) -> Self {
        Self {
            id: QueueEntryId(rand::random()),
            track,
        }
    }
}

#[derive(Clone)]
enum TrackOrigin {
    Direct,
    Authorized(SessionLease),
    Queue(QueueEntryId),
}

#[derive(Clone)]
struct TrackContent {
    path: Option<PathBuf>,
    catalog_track: Option<Track>,
    origin: TrackOrigin,
    samples: SamplesBuffer,
    loudness: Option<loudness::Loudness>,
}

impl TrackContent {
    fn validate_authorization(&self) -> Result<(), SessionError> {
        if let TrackOrigin::Authorized(lease) = &self.origin {
            lease.validate()?;
        }
        Ok(())
    }

    fn measure_loudness(&mut self) -> Result<(), LocalPlaybackError> {
        if self.loudness.is_none() {
            self.loudness = Some(loudness::measure(self.samples.clone())?);
        }
        Ok(())
    }

    fn output_gain(&self, audio: AudioSettings) -> f32 {
        match (audio.normalize_loudness, self.loudness) {
            (true, Some(loudness)) => audio.volume * loudness.gain,
            _ => audio.volume,
        }
    }
}

enum TrackNavigation {
    Previous(TrackContent),
    Resume {
        content: TrackContent,
        position: Duration,
    },
}

struct ActiveTrack {
    content: TrackContent,
    player: Player,
    duration: Option<Duration>,
    start_position: Duration,
    source_time_ratio: f64,
    retired: Arc<AtomicBool>,
}

impl Drop for ActiveTrack {
    fn drop(&mut self) {
        self.retired.store(true, Ordering::Release);
    }
}

impl ActiveTrack {
    fn position(&self) -> Duration {
        if self.player.empty() {
            return self.duration.unwrap_or_else(|| self.player.get_pos());
        }
        let elapsed = self.player.get_pos().mul_f64(self.source_time_ratio);
        let position = self.start_position.saturating_add(elapsed);
        self.duration
            .map_or(position, |duration| position.min(duration))
    }

    fn resume_position(&self) -> Duration {
        if self.player.empty() {
            return Duration::ZERO;
        }
        let position = self.position();
        self.duration.map_or(position, |duration| {
            // The reported position can reach the final frame just before playback ends.
            let frame =
                Duration::from_secs_f64(1.0 / f64::from(self.content.samples.sample_rate().get()));
            position.min(duration.saturating_sub(frame + Duration::from_nanos(1)))
        })
    }

    fn queued_source(&self) -> QueuedTrack {
        match &self.content.path {
            Some(path) => QueuedTrack::local(path.clone()),
            None => QueuedTrack::Remote(self.content.samples.clone()),
        }
    }
}

pub(crate) struct PlaybackOutput {
    mixer: Mixer,
    fault: Arc<OnceLock<StreamError>>,
    device: Option<MixerDeviceSink>,
}

impl PlaybackOutput {
    fn open_default() -> Result<Self, LocalPlaybackError> {
        Self::open(DeviceSinkBuilder::from_default_device()?)
    }

    fn open_device(id: &str) -> Result<Self, LocalPlaybackError> {
        let id: DeviceId = id
            .parse()
            .map_err(|_| LocalPlaybackError::OutputDeviceUnavailable)?;
        let device = cpal::default_host()
            .device_by_id(&id)
            .ok_or(LocalPlaybackError::OutputDeviceUnavailable)?;
        Self::open(DeviceSinkBuilder::from_device(device)?)
    }

    fn open(builder: DeviceSinkBuilder) -> Result<Self, LocalPlaybackError> {
        let fault = Arc::new(OnceLock::new());
        let reported_fault = Arc::clone(&fault);
        let mut device = builder
            .with_error_callback(move |error| record_output_error(&reported_fault, error))
            .open_sink_or_fallback()?;
        device.log_on_drop(false);
        Ok(Self {
            mixer: device.mixer().clone(),
            fault,
            device: Some(device),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_mixer(mixer: Mixer, fault: Arc<OnceLock<StreamError>>) -> Self {
        Self {
            mixer,
            fault,
            device: None,
        }
    }

    pub(crate) fn has_device(&self) -> bool {
        self.device.is_some()
    }

    pub(crate) fn release_device(&mut self) {
        self.device = None;
    }

    fn check(&self) -> Result<(), LocalPlaybackError> {
        match self.fault.get() {
            Some(error) => Err(LocalPlaybackError::OutputStream(error.clone())),
            None => Ok(()),
        }
    }

    fn check_sample_rate(
        &self,
        samples: &SamplesBuffer,
        path: Option<&Path>,
        speed: f32,
    ) -> Result<(), LocalPlaybackError> {
        if self.device.as_ref().is_none_or(|device| {
            compatible_sample_rates(
                samples.clone().speed(speed).sample_rate().get(),
                device.config().sample_rate().get(),
            )
        }) {
            return Ok(());
        }
        Err(match path {
            Some(path) => LocalPlaybackError::LocalSampleRate(path.to_owned()),
            None => LocalPlaybackError::RemoteSampleRate,
        })
    }
}

#[derive(Clone, Copy)]
struct AudioSettings {
    volume: f32,
    speed: f32,
    preserve_pitch: bool,
    normalize_loudness: bool,
}

impl AudioSettings {
    fn validate(self) -> Result<(), LocalPlaybackError> {
        if !(0.0..=1.0).contains(&self.volume) {
            return Err(LocalPlaybackError::InvalidVolume);
        }
        if !(0.5..=2.0).contains(&self.speed) {
            return Err(LocalPlaybackError::InvalidPlaybackSpeed);
        }
        Ok(())
    }

    fn resampling_speed(self) -> f32 {
        if self.preserve_pitch { 1.0 } else { self.speed }
    }
}

/// Owns the queue and output stream. Call `update` to advance after a track ends.
pub struct PlaybackSession {
    queue: VecDeque<QueuedEntry>,
    queued_remote_tracks: usize,
    discarded_prefetch: Option<JoinHandle<Option<SamplesBuffer>>>,
    active: Option<ActiveTrack>,
    // Retained through seeks and output changes. A new source invalidates pending switches.
    version_selection: Arc<()>,
    navigation: Option<TrackNavigation>,
    stopped: bool,
    audio: AudioSettings,
    equalizer: equalizer::Control,
    repeat_mode: RepeatMode,
    shuffle_remaining: Option<usize>,
    auto_prefetch: bool,
    sleep_deadline: Option<Instant>,
    recent_history: RecentHistory,
    playback_events: broadcast::Sender<PlaybackSnapshot>,
    queue_events: broadcast::Sender<QueueChange>,
    last_snapshot: PlaybackSnapshot,
    output: PlaybackOutput,
}

impl PlaybackSession {
    /// Lists selectable outputs on the platform's default host without opening a stream.
    pub fn output_devices() -> Result<Vec<AudioOutputDevice>, LocalPlaybackError> {
        let host = cpal::default_host();
        let default = host
            .default_output_device()
            .and_then(|device| device.id().ok());
        let devices = host
            .output_devices()
            .map_err(LocalPlaybackError::ListOutputDevices)?;
        Ok(devices
            .filter_map(|device| {
                let id = device.id().ok()?;
                let is_default = default.as_ref() == Some(&id);
                let id = id.to_string();
                let name = device
                    .description()
                    .map_or_else(|_| id.clone(), |description| description.name().to_owned());
                Some(AudioOutputDevice {
                    id,
                    name,
                    is_default,
                })
            })
            .collect())
    }

    /// Connects to the default audio device. The session keeps the device open.
    pub fn open_default() -> Result<Self, LocalPlaybackError> {
        let output = PlaybackOutput::open_default()?;
        output.check()?;
        Ok(Self::new(output))
    }

    /// Opens an output by the opaque ID returned by `output_devices`.
    pub fn open_on_device(id: &str) -> Result<Self, LocalPlaybackError> {
        let output = PlaybackOutput::open_device(id)?;
        output.check()?;
        Ok(Self::new(output))
    }

    /// Changes the output without discarding the queue. `None` selects the current default.
    /// Unfinished playback resumes at its last reported position and preserves pause.
    pub fn select_output_device(&mut self, id: Option<&str>) -> Result<(), LocalPlaybackError> {
        self.replace_output(|| match id {
            Some(id) => PlaybackOutput::open_device(id),
            None => PlaybackOutput::open_default(),
        })
    }

    fn new(output: PlaybackOutput) -> Self {
        let (playback_events, _) = broadcast::channel(32);
        let (queue_events, _) = broadcast::channel(32);
        let preferences = PlaybackPreferences::default();
        Self {
            queue: VecDeque::new(),
            queued_remote_tracks: 0,
            discarded_prefetch: None,
            active: None,
            version_selection: Arc::new(()),
            navigation: None,
            stopped: false,
            audio: preferences.audio(),
            equalizer: equalizer::Control::default(),
            repeat_mode: preferences.repeat_mode,
            shuffle_remaining: preferences.shuffle.then_some(0),
            auto_prefetch: preferences.auto_prefetch,
            sleep_deadline: None,
            recent_history: RecentHistory::default(),
            playback_events,
            queue_events,
            last_snapshot: PlaybackSnapshot::default(),
            output,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_mixer(mixer: Mixer, output_fault: Arc<OnceLock<StreamError>>) -> Self {
        Self::new(PlaybackOutput::with_mixer(mixer, output_fault))
    }

    /// Reopens the default audio device after an output fault.
    /// Restores unfinished audio from its last known position, preserving pause and queue.
    /// Returns `false` when the current output is healthy.
    pub fn recover_default_output(&mut self) -> Result<bool, LocalPlaybackError> {
        self.recover_output(PlaybackOutput::open_default)
    }

    pub(crate) fn recover_output(
        &mut self,
        open: impl FnOnce() -> Result<PlaybackOutput, LocalPlaybackError>,
    ) -> Result<bool, LocalPlaybackError> {
        if self.output.fault.get().is_none() {
            return Ok(false);
        }
        self.replace_output(open)?;
        Ok(true)
    }

    pub(crate) fn replace_output(
        &mut self,
        open: impl FnOnce() -> Result<PlaybackOutput, LocalPlaybackError>,
    ) -> Result<(), LocalPlaybackError> {
        let output = open()?;
        let mut restored = None;
        if let Some(track) = &self.active
            && !track.player.empty()
        {
            restored = Some(Self::prepare_resume(
                track,
                &output,
                self.audio,
                &self.equalizer,
            )?);
        }
        output.check()?;
        self.output = output;
        if let Some((track, source)) = restored {
            self.install_track(track, source);
        } else {
            self.publish_playback();
        }
        Ok(())
    }

    pub fn enqueue(&mut self, path: impl Into<PathBuf>) {
        self.push_queued_track(QueuedEntry::new(QueuedTrack::local(path.into())));
    }

    /// Lists queued occurrences in their stored order. Shuffle chooses from this order dynamically.
    pub fn pending_tracks(&self) -> impl ExactSizeIterator<Item = PendingTrack<'_>> {
        self.queue.iter().map(|entry| PendingTrack {
            id: entry.id,
            source: entry.track.source(),
        })
    }

    /// Subscribes to future queue changes. Read `pending_tracks` for the initial or refreshed view.
    pub fn subscribe_queue(&self) -> broadcast::Receiver<QueueChange> {
        self.queue_events.subscribe()
    }

    /// Removes this occurrence if it is still pending, preserving the active track and other entries.
    pub fn remove_queued(&mut self, id: QueueEntryId) -> bool {
        let Some(index) = self.queue_index(id) else {
            return false;
        };
        let Some(mut entry) = self.take_queued(index) else {
            return false;
        };
        self.discard_prefetch(entry.track.take_prefetch());
        let _ = self.queue_events.send(QueueChange::Removed(id));
        true
    }

    /// Moves an entry immediately before another pending entry. `None` moves it to the end.
    /// Returns `false` if either requested ID is no longer pending.
    pub fn move_queued_before(&mut self, id: QueueEntryId, before: Option<QueueEntryId>) -> bool {
        let Some(from) = self.queue_index(id) else {
            return false;
        };
        let target = match before {
            Some(before) => {
                let Some(index) = self.queue_index(before) else {
                    return false;
                };
                index
            }
            None => self.queue.len(),
        };
        let to = target - usize::from(from < target);
        if from == to {
            return true;
        }
        if from == 0 || to == 0 {
            // The worker was only useful when its entry was at the head of the queue.
            let worker = self
                .queue
                .front_mut()
                .and_then(|entry| entry.track.take_prefetch());
            self.discard_prefetch(worker);
        }
        let Some(entry) = self.queue.remove(from) else {
            return false;
        };
        self.queue.insert(to, entry);
        if let Some(remaining) = &mut self.shuffle_remaining {
            *remaining = 0;
        }
        let _ = self.queue_events.send(QueueChange::Moved { id, before });
        true
    }

    /// Starts the selected pending occurrence, leaving other pending entries in order.
    /// Returns `false` if the ID is no longer in the queue. A failed entry is consumed.
    pub fn play_queued(&mut self, id: QueueEntryId) -> Result<bool, LocalPlaybackError> {
        let Some(index) = self.queue_index(id) else {
            return Ok(false);
        };
        self.output.check()?;
        let Some(entry) = self.take_queued(index) else {
            return Ok(false);
        };
        self.start_queued_entry(entry, false)?;
        Ok(true)
    }

    fn queue_index(&self, id: QueueEntryId) -> Option<usize> {
        self.queue.iter().position(|entry| entry.id == id)
    }

    fn discard_prefetch(&mut self, worker: Option<JoinHandle<Option<SamplesBuffer>>>) {
        if let Some(worker) = worker
            && !worker.is_finished()
        {
            self.discarded_prefetch = Some(worker);
        }
    }

    /// Starts decoding the first pending local file in the background.
    /// Returns `false` if shuffle is enabled, a track will resume from memory, or nothing needs decoding.
    /// Advancing to that entry waits for the result if necessary, then falls back to normal loading on failure.
    pub fn prefetch_next(&mut self) -> Result<bool, LocalPlaybackError> {
        self.prefetch_next_with(Self::load_local)
    }

    /// Enables automatic prefetch during regular playback updates.
    /// Disabling it leaves any existing prefetch available for its queued entry.
    pub fn set_auto_prefetch(&mut self, enabled: bool) {
        self.auto_prefetch = enabled;
    }

    pub fn auto_prefetch_enabled(&self) -> bool {
        self.auto_prefetch
    }

    pub(crate) fn prefetch_next_with(
        &mut self,
        decode: impl FnOnce(&Path) -> Result<SamplesBuffer, LocalPlaybackError> + Send + 'static,
    ) -> Result<bool, LocalPlaybackError> {
        if self.shuffle_enabled()
            || matches!(self.navigation, Some(TrackNavigation::Resume { .. }))
            || self
                .discarded_prefetch
                .as_ref()
                .is_some_and(|worker| !worker.is_finished())
        {
            return Ok(false);
        }
        self.discarded_prefetch = None;
        let Some(QueuedEntry {
            track: QueuedTrack::Local { path, prefetched },
            ..
        }) = self.queue.front_mut()
        else {
            return Ok(false);
        };
        if prefetched.is_some() {
            return Ok(false);
        }
        let path = path.clone();
        let worker = Builder::new()
            .name("paint-core-wav-prefetch".into())
            .spawn(move || decode(&path).ok())
            .map_err(LocalPlaybackError::Prefetch)?;
        *prefetched = Some(worker);
        Ok(true)
    }

    /// Adds a downloaded and decoded WAV to the same queue as local files.
    /// Accepts a new remote track while fewer than two remote tracks are waiting.
    pub fn enqueue_remote(&mut self, wav: &RemoteWav) -> Result<(), LocalPlaybackError> {
        if self.queued_remote_tracks >= MAX_QUEUED_REMOTE_TRACKS {
            return Err(LocalPlaybackError::RemoteQueueFull);
        }
        self.output
            .check_sample_rate(&wav.samples, None, self.audio.resampling_speed())?;
        self.push_queued_track(QueuedEntry::new(QueuedTrack::Remote(wav.samples.clone())));
        Ok(())
    }

    fn push_queued_track(&mut self, entry: QueuedEntry) {
        if matches!(entry.track, QueuedTrack::Remote(_)) {
            self.queued_remote_tracks += 1;
        }
        let id = entry.id;
        self.queue.push_back(entry);
        let _ = self.queue_events.send(QueueChange::Added(id));
    }

    /// Resolves the exact version ID into a caller-supplied WAV and starts it.
    /// A failed lookup, load or seek leaves the current track and queue intact.
    pub fn play_target<'source>(
        &mut self,
        target: PlaybackTarget<'_>,
        resolve: impl FnOnce(&str) -> Option<AuthorizedWav<'source>>,
    ) -> Result<(), LocalPlaybackError> {
        self.output.check()?;
        let id = &target.version.track.video_id;
        let (path, source) = Self::load_authorized_wav(resolve(id))?;
        let position = Duration::from_secs(u64::from(target.position_seconds.unwrap_or(0)));
        self.start_track(
            path,
            Some(target.version.track.clone()),
            TrackOrigin::Direct,
            source,
            position,
            false,
        )
    }

    /// Replaces the active catalog version with its linked WAV at the corresponding time.
    /// Keeps the pause state, pending queue, and playback history. Failure leaves the selection intact.
    pub fn switch_version<'source>(
        &mut self,
        versions: &TrackVersions,
        resolve: impl FnOnce(&str) -> Option<AuthorizedWav<'source>>,
    ) -> Result<(), LocalPlaybackError> {
        let (_, counterpart, offset) = self.version_switch_target(versions)?;
        let (path, samples) = Self::load_authorized_wav(resolve(&counterpart.video_id))?;
        self.install_version_switch(counterpart, offset, path, samples)
    }

    /// Binds a background source lookup to the current playback selection.
    pub fn request_version_switch(
        &self,
        versions: &TrackVersions,
    ) -> Result<VersionSwitchRequest, LocalPlaybackError> {
        let (active, counterpart, offset_ms) = self.version_switch_target(versions)?;
        let lease = match &active.content.origin {
            TrackOrigin::Authorized(lease) => Some(lease.clone()),
            TrackOrigin::Direct | TrackOrigin::Queue(_) => None,
        };
        Ok(VersionSwitchRequest {
            selection: Arc::clone(&self.version_selection),
            counterpart: counterpart.clone(),
            offset_ms,
            lease,
        })
    }

    /// Installs the preloaded source at the current position of the same playback selection.
    pub fn switch_prepared_version(
        &mut self,
        prepared: &PreparedVersionSwitch,
    ) -> Result<(), LocalPlaybackError> {
        let request = &prepared.request;
        if !Arc::ptr_eq(&request.selection, &self.version_selection) {
            return Err(LocalPlaybackError::VersionSwitchStale);
        }
        self.install_version_switch(
            &request.counterpart,
            request.offset_ms,
            None,
            prepared.wav.samples.clone(),
        )
    }

    fn version_switch_target<'v>(
        &self,
        versions: &'v TrackVersions,
    ) -> Result<(&ActiveTrack, &'v Track, i64), LocalPlaybackError> {
        let active = self.active_for_version_switch()?;
        if self.current_video_id() != Some(versions.selected.track.video_id.as_str()) {
            return Err(LocalPlaybackError::VersionSourceMismatch);
        }
        let counterpart = versions
            .linked_counterpart()
            .ok_or(LocalPlaybackError::VersionCounterpartUnavailable)?;
        let offset = versions
            .counterpart_offset_ms
            .ok_or(LocalPlaybackError::VersionAlignmentUnavailable)?;

        Ok((active, &counterpart.track, offset))
    }

    fn active_for_version_switch(&self) -> Result<&ActiveTrack, LocalPlaybackError> {
        self.output.check()?;
        let active = self
            .active
            .as_ref()
            .filter(|track| !track.player.empty())
            .ok_or(LocalPlaybackError::NoActiveTrack)?;
        active.content.validate_authorization()?;
        Ok(active)
    }

    fn install_version_switch(
        &mut self,
        counterpart: &Track,
        offset: i64,
        path: Option<PathBuf>,
        samples: SamplesBuffer,
    ) -> Result<(), LocalPlaybackError> {
        let active = self.active_for_version_switch()?;
        let offset_magnitude = Duration::from_millis(offset.unsigned_abs());
        let mut content = TrackContent {
            path,
            catalog_track: Some(counterpart.clone()),
            origin: active.content.origin.clone(),
            samples,
            loudness: None,
        };
        if self.audio.normalize_loudness {
            content.measure_loudness()?;
        }
        // Keep the playhead from advancing while preparing position-dependent audio.
        let paused = active.player.is_paused();
        active.player.pause();
        let prepared = (|| {
            let position = active.position();
            let position = if offset < 0 {
                position.saturating_sub(offset_magnitude)
            } else {
                position
                    .checked_add(offset_magnitude)
                    .ok_or(LocalPlaybackError::PositionOutsideSource)?
            };
            let (track, output) = self.prepare_content(content, position, paused)?;
            track.content.validate_authorization()?;
            Ok((track, output))
        })();
        let (track, output) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                if !paused {
                    active.player.play();
                }
                return Err(error);
            }
        };
        self.version_selection = Arc::new(());
        self.install_track(track, output);
        Ok(())
    }

    /// Starts prepared audio and keeps the pending queue. Call only if its target is still wanted.
    pub fn play_prepared(&mut self, prepared: &PreparedPlayback) -> Result<(), LocalPlaybackError> {
        self.start_prepared(prepared, TrackOrigin::Direct)
    }

    fn start_prepared(
        &mut self,
        prepared: &PreparedPlayback,
        origin: TrackOrigin,
    ) -> Result<(), LocalPlaybackError> {
        self.start_track(
            None,
            Some(prepared.track.clone()),
            origin,
            prepared.wav.samples.clone(),
            prepared.position,
            false,
        )
    }

    /// Starts the source only for the same account activation that obtained it.
    pub fn play_authorized(
        &mut self,
        prepared: &AuthorizedPreparedPlayback,
        sessions: &SessionManager,
    ) -> Result<(), LocalPlaybackError> {
        sessions.require_current(&prepared.session)?;
        self.start_prepared(
            &prepared.prepared,
            TrackOrigin::Authorized(prepared.session.clone()),
        )
    }

    /// Recent catalog plays started without an account activation in this session.
    pub fn recent_history(&self) -> Vec<HistoryEntry> {
        self.recent_history.entries()
    }

    fn record_active_catalog_play(&self) {
        let Some(content) = self.active.as_ref().map(|track| &track.content) else {
            return;
        };
        if let Some(track) = &content.catalog_track {
            match &content.origin {
                TrackOrigin::Authorized(lease) => lease.recent_history().record(track),
                TrackOrigin::Direct | TrackOrigin::Queue(_) => self.recent_history.record(track),
            }
        }
    }

    pub fn state(&self) -> PlaybackState {
        if self.output.fault.get().is_some() {
            return PlaybackState::Faulted;
        }
        match &self.active {
            Some(track) if track.player.empty() => PlaybackState::Ended,
            Some(track) if track.player.is_paused() => PlaybackState::Paused,
            Some(_) => PlaybackState::Playing,
            None if self.stopped => PlaybackState::Stopped,
            None => PlaybackState::Idle,
        }
    }

    /// Reads the current source and position in the original WAV timeline.
    pub fn playback_snapshot(&self) -> PlaybackSnapshot {
        self.snapshot_with_state(self.state())
    }

    fn snapshot_with_state(&self, state: PlaybackState) -> PlaybackSnapshot {
        PlaybackSnapshot {
            state,
            local_path: self.current().map(Path::to_owned),
            video_id: self.current_video_id().map(str::to_owned),
            queue_entry_id: self.current_queue_entry_id(),
            position: self.position(),
            duration: self.duration(),
        }
    }

    /// Subscribes to future snapshots from playback commands and regular `update` calls.
    /// A lagging receiver can catch up using `playback_snapshot`.
    pub fn subscribe_playback(&self) -> broadcast::Receiver<PlaybackSnapshot> {
        self.playback_events.subscribe()
    }

    fn publish_playback(&mut self) -> PlaybackState {
        let state = self.state();
        if self.playback_events.receiver_count() > 0 {
            let snapshot = self.snapshot_with_state(state);
            if snapshot != self.last_snapshot {
                let _ = self.playback_events.send(snapshot.clone());
                self.last_snapshot = snapshot;
            }
        }
        state
    }

    /// Returns the path of the active local file, if any.
    pub fn current(&self) -> Option<&Path> {
        self.active.as_ref()?.content.path.as_deref()
    }

    pub fn current_source(&self) -> Option<PlaybackSource<'_>> {
        let track = self.active.as_ref()?;
        Some(match track.content.path.as_deref() {
            Some(path) => PlaybackSource::Local(path),
            None => PlaybackSource::Remote,
        })
    }

    /// Returns the catalog version ID of a track started through `play_target`.
    pub fn current_video_id(&self) -> Option<&str> {
        Some(
            self.active
                .as_ref()?
                .content
                .catalog_track
                .as_ref()?
                .video_id
                .as_str(),
        )
    }

    /// Identifies the active occurrence when it was started from the queue.
    pub fn current_queue_entry_id(&self) -> Option<QueueEntryId> {
        match self.active.as_ref()?.content.origin {
            TrackOrigin::Queue(id) => Some(id),
            TrackOrigin::Direct | TrackOrigin::Authorized(_) => None,
        }
    }

    pub fn duration(&self) -> Option<Duration> {
        self.active.as_ref()?.duration
    }

    /// Captures preferences independently of the current track and pending queue.
    pub fn preferences(&self) -> PlaybackPreferences {
        PlaybackPreferences {
            volume: self.audio.volume,
            speed: self.audio.speed,
            preserve_pitch: self.audio.preserve_pitch,
            normalize_loudness: self.audio.normalize_loudness,
            equalizer: self.equalizer(),
            repeat_mode: self.repeat_mode(),
            shuffle: self.shuffle_enabled(),
            auto_prefetch: self.auto_prefetch_enabled(),
        }
    }

    /// Applies a complete preference set, preserving the active track and queue.
    /// An error leaves the session's previous preferences in place.
    pub fn apply_preferences(
        &mut self,
        preferences: PlaybackPreferences,
    ) -> Result<(), LocalPlaybackError> {
        preferences.equalizer.validate()?;
        self.apply_audio_settings(preferences.audio())?;
        self.equalizer.replace(preferences.equalizer);
        self.set_repeat_mode(preferences.repeat_mode);
        self.set_shuffle(preferences.shuffle);
        self.set_auto_prefetch(preferences.auto_prefetch);
        Ok(())
    }

    /// Returns the session's linear gain, from silence (0) to full gain (1).
    pub fn volume(&self) -> f32 {
        self.audio.volume
    }

    /// Changes the linear gain of the current and subsequent tracks.
    pub fn set_volume(&mut self, volume: f32) -> Result<(), LocalPlaybackError> {
        self.apply_audio_settings(AudioSettings {
            volume,
            ..self.audio
        })
    }

    /// Whether the session applies per-track loudness normalization.
    pub fn normalization_enabled(&self) -> bool {
        self.audio.normalize_loudness
    }

    /// Integrated loudness of the current WAV in LUFS, when measured and above the gate.
    pub fn track_loudness_lufs(&self) -> Option<f64> {
        self.active.as_ref()?.content.loudness?.lufs
    }

    /// Normalizes tracks toward −14 LUFS, with up to 12 dB of boost and a −1 dBFS sample-peak ceiling.
    /// This can synchronously analyze the active track. The manual volume remains independent.
    pub fn set_normalization(&mut self, enabled: bool) -> Result<(), LocalPlaybackError> {
        self.apply_audio_settings(AudioSettings {
            normalize_loudness: enabled,
            ..self.audio
        })
    }

    /// Returns the configured bass, midrange and treble gains.
    pub fn equalizer(&self) -> EqualizerSettings {
        self.equalizer.settings()
    }

    /// Changes the equalizer of the current and subsequent tracks without seeking.
    pub fn set_equalizer(&mut self, settings: EqualizerSettings) -> Result<(), LocalPlaybackError> {
        self.equalizer.set(settings)
    }

    pub fn playback_speed(&self) -> f32 {
        self.audio.speed
    }

    /// Sets the rate to 0.5×–2×. Pitch is preserved only when configured.
    /// An active track resumes at its last reported source position with the same pause state.
    pub fn set_playback_speed(&mut self, speed: f32) -> Result<(), LocalPlaybackError> {
        self.apply_audio_settings(AudioSettings {
            speed,
            ..self.audio
        })
    }

    /// Reports whether the pitch-preserving tempo mode is enabled.
    pub fn preserves_pitch(&self) -> bool {
        self.audio.preserve_pitch
    }

    /// Enables pitch preservation for mono or stereo WAVs at 8–48 kHz.
    /// Changing it on an active track can synchronously prepare new samples.
    pub fn set_preserve_pitch(&mut self, preserve_pitch: bool) -> Result<(), LocalPlaybackError> {
        self.apply_audio_settings(AudioSettings {
            preserve_pitch,
            ..self.audio
        })
    }

    fn apply_audio_settings(&mut self, audio: AudioSettings) -> Result<(), LocalPlaybackError> {
        audio.validate()?;
        let tempo_changed = audio.speed != self.audio.speed
            || audio.resampling_speed() != self.audio.resampling_speed();
        if let Some(track) = &self.active
            && tempo_changed
            && !track.player.empty()
        {
            self.output.check()?;
            let (track, source) =
                Self::prepare_resume(track, &self.output, audio, &self.equalizer)?;
            self.output.check()?;
            self.install_track(track, source);
        } else if let Some(track) = &mut self.active {
            if audio.normalize_loudness {
                track.content.measure_loudness()?;
            }
            track.player.set_volume(track.content.output_gain(audio));
        }
        self.audio = audio;
        Ok(())
    }

    pub fn position(&self) -> Option<Duration> {
        self.active.as_ref().map(ActiveTrack::position)
    }

    pub fn repeat_mode(&self) -> RepeatMode {
        self.repeat_mode
    }

    /// Changes how a finished track advances. Manual `skip` follows the queue.
    pub fn set_repeat_mode(&mut self, mode: RepeatMode) {
        self.repeat_mode = mode;
    }

    pub fn shuffle_enabled(&self) -> bool {
        self.shuffle_remaining.is_some()
    }

    /// Selects future entries in random order. The relative order of unplayed entries is kept.
    pub fn set_shuffle(&mut self, enabled: bool) {
        if enabled {
            self.shuffle_remaining.get_or_insert(0);
        } else {
            self.shuffle_remaining = None;
        }
    }

    /// Schedules a stop on the first `update` at or after the requested delay.
    /// A zero delay stops immediately. The countdown continues during pauses.
    pub fn set_sleep_timer(&mut self, delay: Duration) -> Result<(), LocalPlaybackError> {
        if delay.is_zero() {
            self.stop();
        } else {
            self.sleep_deadline = Some(
                Instant::now()
                    .checked_add(delay)
                    .ok_or(LocalPlaybackError::InvalidSleepDuration)?,
            );
        }
        Ok(())
    }

    /// Cancels the pending stop and reports whether a timer was set.
    pub fn cancel_sleep_timer(&mut self) -> bool {
        self.sleep_deadline.take().is_some()
    }

    /// A due timer reports zero until `update` applies it.
    pub fn sleep_timer_remaining(&self) -> Option<Duration> {
        self.sleep_deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    /// Changes the position in the current WAV without reloading it or changing the queue.
    /// A paused or finished track stays paused until `play` is called.
    pub fn seek(&mut self, position: Duration) -> Result<(), LocalPlaybackError> {
        self.output.check()?;
        self.restart_current(position, true)
    }

    fn restart_current(
        &mut self,
        position: Duration,
        preserve_pause: bool,
    ) -> Result<(), LocalPlaybackError> {
        let track = self
            .active
            .as_ref()
            .ok_or(LocalPlaybackError::NoActiveTrack)?;
        self.start_content(
            track.content.clone(),
            position,
            preserve_pause && (track.player.is_paused() || track.player.empty()),
        )
    }

    /// Plays or resumes the current file, or advances according to the repeat mode.
    /// Returns `false` when there is nothing to play.
    pub fn play(&mut self) -> Result<bool, LocalPlaybackError> {
        self.output.check()?;
        if let Some(track) = &self.active
            && !track.player.empty()
        {
            track.player.play();
            self.publish_playback();
            return Ok(true);
        }
        self.advance_after_end()
    }

    /// Pauses a playing file and returns whether the state changed.
    pub fn pause(&mut self) -> bool {
        if self.output.fault.get().is_none()
            && let Some(track) = &self.active
            && !track.player.empty()
            && !track.player.is_paused()
        {
            track.player.pause();
            self.publish_playback();
            return true;
        }
        false
    }

    /// Discards the current file and cancels the sleep timer. Keeps the remaining queue.
    pub fn stop(&mut self) {
        self.active = None;
        self.version_selection = Arc::new(());
        self.navigation = None;
        self.stopped = true;
        self.sleep_deadline = None;
        self.publish_playback();
    }

    /// Replays the preceding selection from the start and preserves pause.
    /// The next advance can resume the displaced track at its previous position.
    pub fn previous(&mut self) -> Result<bool, LocalPlaybackError> {
        self.output.check()?;
        let Some(TrackNavigation::Previous(previous)) = &self.navigation else {
            return Ok(false);
        };
        previous.validate_authorization()?;
        let mut previous = previous.clone();
        if matches!(previous.origin, TrackOrigin::Queue(_)) {
            // A recalled track may already be waiting at the end of a repeating queue.
            previous.origin = TrackOrigin::Direct;
        }
        let resume = self.active.as_ref().map(|track| TrackNavigation::Resume {
            content: track.content.clone(),
            position: track.resume_position(),
        });
        let paused = self.state() == PlaybackState::Paused;
        self.start_content(previous, Duration::ZERO, paused)?;
        self.version_selection = Arc::new(());
        self.navigation = resume;
        self.record_active_catalog_play();
        Ok(true)
    }

    /// Starts the next file, preserving pause. Queue repeat can cycle the active file.
    /// A file that fails to load is consumed and the current file is kept.
    pub fn skip(&mut self) -> Result<bool, LocalPlaybackError> {
        self.output.check()?;
        let paused = self.state() == PlaybackState::Paused;
        if self.start_next(paused)? {
            return Ok(true);
        }
        self.stop();
        Ok(false)
    }

    /// Applies the sleep timer, reports output failure or advances after natural completion.
    /// Returns whether a track started, including a repeat of the same track.
    pub fn update(&mut self) -> Result<bool, LocalPlaybackError> {
        self.update_at(Instant::now())
    }

    pub(crate) fn update_at(&mut self, now: Instant) -> Result<bool, LocalPlaybackError> {
        if self
            .discarded_prefetch
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
        {
            self.discarded_prefetch = None;
        }
        if self.sleep_deadline.is_some_and(|deadline| now >= deadline) {
            self.stop();
        }
        let state = self.publish_playback();
        if let Err(error) = self.output.check() {
            self.publish_playback();
            return Err(error);
        }
        let started = match state {
            PlaybackState::Ended => self.advance_after_end()?,
            _ => false,
        };
        if self.auto_prefetch
            && (state == PlaybackState::Playing || started)
            && self.repeat_mode != RepeatMode::Track
        {
            // Prefetch is opportunistic. Normal playback can still load the entry directly.
            let _ = self.prefetch_next();
        }
        Ok(started)
    }

    fn advance_after_end(&mut self) -> Result<bool, LocalPlaybackError> {
        if self.repeat_mode == RepeatMode::Track
            && self
                .active
                .as_ref()
                .is_some_and(|track| track.content.validate_authorization().is_ok())
        {
            self.restart_current(Duration::ZERO, false)?;
            return Ok(true);
        }
        self.start_next(false)
    }

    fn load_local(path: &Path) -> Result<SamplesBuffer, LocalPlaybackError> {
        let file = File::open(path).map_err(|source| LocalPlaybackError::File {
            path: path.to_owned(),
            source,
        })?;
        let decoder = Decoder::try_from(file).map_err(|source| LocalPlaybackError::Decode {
            path: path.to_owned(),
            source,
        })?;
        collect_samples(decoder).ok_or_else(|| LocalPlaybackError::TrackTooLarge(path.to_owned()))
    }

    fn load_authorized_wav(
        wav: Option<AuthorizedWav<'_>>,
    ) -> Result<(Option<PathBuf>, SamplesBuffer), LocalPlaybackError> {
        match wav.ok_or(LocalPlaybackError::SourceUnavailable)? {
            AuthorizedWav::Local(path) => Ok((Some(path.to_owned()), Self::load_local(path)?)),
            AuthorizedWav::Remote(wav) => Ok((None, wav.samples.clone())),
        }
    }

    fn start_next(&mut self, paused: bool) -> Result<bool, LocalPlaybackError> {
        if let Some(TrackNavigation::Resume { content, position }) = &self.navigation {
            if content.validate_authorization().is_ok() {
                self.start_selection(content.clone(), *position, paused)?;
                return Ok(true);
            }
            self.navigation = None;
        }
        if let Some(entry) = self.pop_next_queued() {
            self.start_queued_entry(entry, paused)?;
            return Ok(true);
        }
        if self.repeat_mode == RepeatMode::Queue && self.current_queue_entry_id().is_some() {
            self.restart_current(Duration::ZERO, paused)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn start_queued_entry(
        &mut self,
        entry: QueuedEntry,
        paused: bool,
    ) -> Result<(), LocalPlaybackError> {
        let QueuedEntry { id, track } = entry;
        let _ = self.queue_events.send(QueueChange::Taken(id));
        let (path, source) = match track {
            QueuedTrack::Local { path, prefetched } => {
                let source = match prefetched.and_then(|worker| worker.join().ok().flatten()) {
                    Some(samples) => samples,
                    None => Self::load_local(&path)?,
                };
                (Some(path), source)
            }
            QueuedTrack::Remote(samples) => (None, samples),
        };
        let returning = if self.repeat_mode == RepeatMode::Queue {
            self.current_queue_entry_id()
                .zip(self.active.as_ref())
                .map(|(id, track)| QueuedEntry {
                    id,
                    track: track.queued_source(),
                })
        } else {
            None
        };
        self.start_track(
            path,
            None,
            TrackOrigin::Queue(id),
            source,
            Duration::ZERO,
            paused,
        )?;
        if let Some(track) = returning {
            self.push_queued_track(track);
        }
        Ok(())
    }

    fn pop_next_queued(&mut self) -> Option<QueuedEntry> {
        if self.queue.is_empty() {
            return None;
        }
        let index = if let Some(remaining) = &mut self.shuffle_remaining {
            if *remaining == 0 {
                *remaining = self.queue.len();
            }
            // Rotated and newly enqueued tracks wait behind the current round.
            rand::random_range(0..*remaining)
        } else {
            0
        };
        self.take_queued(index)
    }

    fn take_queued(&mut self, index: usize) -> Option<QueuedEntry> {
        let entry = self.queue.remove(index)?;
        if matches!(entry.track, QueuedTrack::Remote(_)) {
            self.queued_remote_tracks -= 1;
        }
        if let Some(remaining) = &mut self.shuffle_remaining
            && index < *remaining
        {
            *remaining -= 1;
        }
        Some(entry)
    }

    fn start_track(
        &mut self,
        path: Option<PathBuf>,
        catalog_track: Option<Track>,
        origin: TrackOrigin,
        samples: SamplesBuffer,
        start_position: Duration,
        paused: bool,
    ) -> Result<(), LocalPlaybackError> {
        self.start_selection(
            TrackContent {
                path,
                catalog_track,
                origin,
                samples,
                loudness: None,
            },
            start_position,
            paused,
        )
    }

    fn start_selection(
        &mut self,
        content: TrackContent,
        position: Duration,
        paused: bool,
    ) -> Result<(), LocalPlaybackError> {
        let previous = self
            .active
            .as_ref()
            .map(|track| TrackNavigation::Previous(track.content.clone()));
        self.start_content(content, position, paused)?;
        self.version_selection = Arc::new(());
        self.navigation = previous;
        self.record_active_catalog_play();
        Ok(())
    }

    fn start_content(
        &mut self,
        content: TrackContent,
        start_position: Duration,
        paused: bool,
    ) -> Result<(), LocalPlaybackError> {
        let (track, output) = self.prepare_content(content, start_position, paused)?;
        self.install_track(track, output);
        Ok(())
    }

    fn prepare_content(
        &self,
        content: TrackContent,
        start_position: Duration,
        paused: bool,
    ) -> Result<(ActiveTrack, impl Source + use<>), LocalPlaybackError> {
        self.output.check()?;
        self.output.check_sample_rate(
            &content.samples,
            content.path.as_deref(),
            self.audio.resampling_speed(),
        )?;
        let (track, output) =
            Self::prepare_track(content, start_position, paused, self.audio, &self.equalizer)?;
        self.output.check()?;
        Ok((track, output))
    }

    fn prepare_resume(
        track: &ActiveTrack,
        output: &PlaybackOutput,
        audio: AudioSettings,
        equalizer: &equalizer::Control,
    ) -> Result<(ActiveTrack, impl Source + use<>), LocalPlaybackError> {
        output.check_sample_rate(
            &track.content.samples,
            track.content.path.as_deref(),
            audio.resampling_speed(),
        )?;
        Self::prepare_track(
            track.content.clone(),
            track.resume_position(),
            track.player.is_paused(),
            audio,
            equalizer,
        )
    }

    fn prepare_track(
        mut content: TrackContent,
        start_position: Duration,
        paused: bool,
        audio: AudioSettings,
        equalizer: &equalizer::Control,
    ) -> Result<(ActiveTrack, impl Source + use<>), LocalPlaybackError> {
        let duration = content.samples.total_duration();
        if duration.is_some_and(|duration| start_position >= duration) {
            return Err(LocalPlaybackError::PositionOutsideSource);
        }
        let mut source = content.samples.clone();
        if !start_position.is_zero() {
            source
                .try_seek(start_position)
                .map_err(LocalPlaybackError::InitialSeek)?;
        }
        if source.len() == 0 {
            return Err(LocalPlaybackError::PositionOutsideSource);
        }
        if audio.normalize_loudness {
            content.measure_loudness()?;
        }
        let stretch = audio.preserve_pitch && audio.speed != 1.0;
        let source_samples = source.len();
        let source = if stretch {
            pitch::stretch(source, audio.speed)?
        } else {
            source
        };
        let source = source.speed(audio.resampling_speed());
        // The player reports output time, while seeks and duration use the original WAV time.
        let source_time_ratio = if stretch {
            source_samples as f64 / source.len() as f64
        } else {
            f64::from(source.sample_rate().get()) / f64::from(content.samples.sample_rate().get())
        };
        let (player, output) = Player::new();
        let retired = Arc::new(AtomicBool::new(false));
        let output_retired = Arc::clone(&retired);
        // Stop reading the old source without waiting for Player's control polling.
        let output = output
            .stoppable()
            .periodic_access(Duration::ZERO, move |output| {
                if output_retired.load(Ordering::Acquire) {
                    output.stop();
                }
            });
        player.pause();
        player.set_volume(content.output_gain(audio));
        player.append(equalizer::Equalized::new(source, equalizer));
        if !paused {
            player.play();
        }
        let track = ActiveTrack {
            content,
            player,
            duration,
            start_position,
            source_time_ratio,
            retired,
        };
        Ok((track, output))
    }

    fn install_track(&mut self, track: ActiveTrack, source: impl Source + Send + 'static) {
        self.active = None;
        self.output.mixer.add(source);
        self.active = Some(track);
        self.publish_playback();
    }
}

fn compatible_sample_rates(input: u32, output: u32) -> bool {
    let (mut divisor, mut remainder) = (input, output);
    while remainder != 0 {
        (divisor, remainder) = (remainder, divisor % remainder);
    }
    // Rodio multiplies the reduced rates during interpolation using u32.
    (input / divisor)
        .checked_mul(output / divisor - 1)
        .is_some()
}

fn collect_samples(mut source: impl Source) -> Option<SamplesBuffer> {
    let channels = source.channels();
    let sample_rate = source.sample_rate();
    let samples: Vec<_> = source.by_ref().take(MAX_TRACK_SAMPLES).collect();
    if source.next().is_some() {
        return None;
    }
    Some(SamplesBuffer::new(channels, sample_rate, samples))
}

pub(crate) fn record_output_error(fault: &OnceLock<StreamError>, error: StreamError) {
    if error != StreamError::BufferUnderrun {
        let _ = fault.set(error);
    }
}
