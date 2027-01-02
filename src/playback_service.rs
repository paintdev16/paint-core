//! Independent playback service for native applications.

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::Read;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::auth::{SessionError, SessionLease, SessionManager};
use crate::native_range::{RangeSource, ReaderGuard};
use crate::native_source::stream_with_quality;
pub use crate::native_source::{AudioCodec, AudioFormatOption, AudioQuality};
use crate::session::native_audio::{
    AacPlaybackError, AacQueue, Equalizer10Bits, EqualizerBits, LoudnessBits, PlaybackSpeed,
    PreparedAac, PreparedOpus, PreparedStream, QueuedAac, Volume, detect_container_codec,
    is_opus_container,
};
pub use crate::session::native_audio::{DecodedOpus, OpusDecoder};
pub use crate::session::{
    EQUALIZER_10_FREQUENCIES, Equalizer10Settings, EqualizerPreset, EqualizerSettings, RepeatMode,
};
use crate::{Client, PlaylistContinuation, Track, TrackVersions};

mod playlist_queue;
mod radio_queue;
use playlist_queue::PendingQueue;
#[cfg(test)]
use radio_queue::{RadioBatch, RadioRequest};
use radio_queue::{RadioLoader, RadioQueue};

const UPDATE_EVERY: Duration = Duration::from_millis(20);
const COMMAND_CAPACITY: usize = 32;
const MAX_RECOVERY_ATTEMPTS: u8 = 3;
const RECOVERY_RESET_AFTER: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaybackServiceState {
    #[default]
    Idle,
    Loading,
    Playing,
    Paused,
    Seeking,
    Failed,
}

/// One occurrence of a track. Requeuing the same video creates a distinct entry.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlaybackEntry {
    pub id: u64,
    pub video_id: String,
    /// Catalog information when supplied with this entry.
    pub track: Option<Arc<Track>>,
}

impl PlaybackEntry {
    fn new(id: u64, video_id: impl Into<String>) -> Self {
        Self {
            id,
            video_id: video_id.into(),
            track: None,
        }
    }

    fn from_track(id: u64, track: Track) -> Self {
        Self {
            id,
            video_id: track.video_id.clone(),
            track: Some(Arc::new(track)),
        }
    }
}

/// Serializable materialized entries in the pending manual queue.
///
/// The current track, playback history, autoplay and unresolved playlist pages
/// are omitted. Occurrences are stored in their visible queue order.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PendingPlaybackQueue {
    pub tracks: Vec<PendingPlaybackTrack>,
}

/// One pending occurrence with or without catalog metadata.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum PendingPlaybackTrack {
    Id(String),
    Catalog(Track),
}

impl PendingPlaybackTrack {
    fn video_id(&self) -> &str {
        match self {
            Self::Id(id) => id,
            Self::Catalog(track) => &track.video_id,
        }
    }
}

/// Maximum encoded size for an authorized local file read by [`PlaybackService`].
const MAX_AUTHORIZED_FILE_BYTES: u64 = 64 * 1024 * 1024;

/// Media payload supplied by the consuming application for an authorized playback entry.
///
/// Authorization, login and credential storage stay in the consuming application.
#[derive(Clone)]
#[non_exhaustive]
pub enum AuthorizedMedia {
    /// Complete encoded audio bytes (WAV or M4A/AAC) already fetched or synthesized.
    Bytes(Arc<[u8]>),
    /// Path to a local file (WAV or M4A/AAC) authorized for the active account.
    LocalFile(PathBuf),
}

impl AuthorizedMedia {
    pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
        Self::Bytes(bytes.into().into())
    }

    pub fn from_shared_bytes(bytes: Arc<[u8]>) -> Self {
        Self::Bytes(bytes)
    }

    pub fn from_file(path: impl Into<PathBuf>) -> Self {
        Self::LocalFile(path.into())
    }
}

/// Error returned by [`AuthorizedServiceSource::resolve`].
#[derive(Debug, thiserror::Error)]
pub enum AuthorizedServiceError<E> {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("indica un ID de video de YouTube de 11 caracteres")]
    InvalidId,
    #[error("el proveedor no pudo preparar la fuente autorizada")]
    Provider(#[source] E),
}

/// An authorized audio source bound to the account activation that obtained it.
pub struct AuthorizedServiceSource {
    video_id: String,
    track: Option<Track>,
    media: AuthorizedMedia,
    lease: SessionLease,
}

impl AuthorizedServiceSource {
    /// Wraps an authorized media payload for a valid YouTube video ID and active lease.
    pub fn new(
        video_id: impl Into<String>,
        lease: SessionLease,
        media: AuthorizedMedia,
    ) -> Result<Self, PlaybackServiceError> {
        lease.validate()?;
        let video_id = video_id.into();
        if !crate::is_youtube_video_id(&video_id) {
            return Err(PlaybackServiceError::InvalidId);
        }
        Ok(Self {
            video_id,
            track: None,
            media,
            lease,
        })
    }

    /// Wraps an authorized media payload along with catalog track metadata.
    pub fn from_track(
        track: Track,
        lease: SessionLease,
        media: AuthorizedMedia,
    ) -> Result<Self, PlaybackServiceError> {
        lease.validate()?;
        if !crate::is_youtube_video_id(&track.video_id) {
            return Err(PlaybackServiceError::InvalidId);
        }
        Ok(Self {
            video_id: track.video_id.clone(),
            track: Some(track),
            media,
            lease,
        })
    }

    /// Checks the lease before and after calling the application's provider.
    pub async fn resolve<E>(
        video_id: impl Into<String>,
        lease: SessionLease,
        provider: impl AsyncFnOnce(&str, SessionLease) -> Result<AuthorizedMedia, E>,
    ) -> Result<Self, AuthorizedServiceError<E>> {
        lease.validate()?;
        let video_id = video_id.into();
        if !crate::is_youtube_video_id(&video_id) {
            return Err(AuthorizedServiceError::InvalidId);
        }
        let media = provider(&video_id, lease.clone())
            .await
            .map_err(AuthorizedServiceError::Provider)?;
        lease.validate()?;
        Ok(Self {
            video_id,
            track: None,
            media,
            lease,
        })
    }

    pub fn video_id(&self) -> &str {
        &self.video_id
    }

    pub fn lease(&self) -> &SessionLease {
        &self.lease
    }
}

/// Request passed to an application-provided authorized source resolver.
#[derive(Clone)]
pub struct AuthorizedSourceRequest {
    pub video_id: String,
    pub lease: SessionLease,
    pub quality: AudioQuality,
    pub preferred_codec: Option<AudioCodec>,
}

/// Callback supplied by the consuming application to resolve authorized playback by ID.
pub type AuthorizedSourceProvider = Arc<
    dyn Fn(
            AuthorizedSourceRequest,
        ) -> Pin<Box<dyn Future<Output = Result<AuthorizedMedia, String>> + Send>>
        + Send
        + Sync,
>;

/// A–B loop interval within the active track's timeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbRepeat {
    pub start: Duration,
    pub end: Duration,
}

impl AbRepeat {
    pub fn new(start: Duration, end: Duration) -> Result<Self, PlaybackServiceError> {
        if start >= end {
            return Err(PlaybackServiceError::InvalidAbRepeat);
        }
        Ok(Self { start, end })
    }
}

/// Result of switching between linked audio and official video versions.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct VersionSwitchOutcome {
    pub video_id: String,
    pub position: Duration,
    /// `true` when InnerTube supplied an alignment offset (`segmentMap`).
    /// `false` when the same second was kept without confirmed relative alignment.
    pub alignment_confirmed: bool,
    pub offset_ms: Option<i64>,
}

const MAX_CROSSFADE: Duration = Duration::from_secs(12);
const SILENCE_SKIP_THRESHOLD: Duration = Duration::from_millis(500);

/// The current native player state and its remaining queue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlaybackServiceSnapshot {
    pub state: PlaybackServiceState,
    pub repeat_mode: RepeatMode,
    pub shuffle: bool,
    /// Whether smart shuffle interleaves autoplay recommendations with manual tracks.
    pub smart_shuffle: bool,
    /// Waiting for the remaining playlist IDs before choosing a shuffled track.
    pub shuffle_preparing: bool,
    pub current: Option<PlaybackEntry>,
    /// Whether the active entry is bound to an authorized account activation.
    pub current_authorized: bool,
    /// Configured quality preference for streaming resolution.
    pub quality: AudioQuality,
    /// Optional preferred codec for streaming resolution.
    pub preferred_codec: Option<AudioCodec>,
    /// Codec of the active track when reported by the source loader.
    pub active_codec: Option<AudioCodec>,
    /// Bitrate of the active track in bits per second when known.
    pub active_bitrate_bps: Option<u32>,
    /// Active crossfade duration between consecutive tracks (0 disables crossfade).
    pub crossfade: Duration,
    /// Whether trailing silence near track end triggers an early advance.
    pub skip_silence: bool,
    /// Active A–B loop interval, if any.
    pub ab_repeat: Option<AbRepeat>,
    /// Whether pitch-preserving tempo stretching (WSOLA) is enabled.
    pub preserve_pitch: bool,
    /// Real-time pitch transposition in semitones (`-12..=12`).
    pub pitch_semitones: i32,
    /// Active 10-band equalizer preset.
    pub equalizer_preset: EqualizerPreset,
    /// Entries heard before the current position in the active queue, oldest first.
    pub played: Arc<Vec<PlaybackEntry>>,
    pub queue: Vec<PlaybackEntry>,
    /// Upcoming entries in playback order, including entries restored by going back.
    pub up_next: Vec<PlaybackEntry>,
    pub can_go_previous: bool,
    /// Whether the session can extend playback with a YouTube Music mix.
    pub autoplay: bool,
    /// Recommendations after the manual queue, in the order supplied by the mix.
    pub autoplay_queue: Vec<PlaybackEntry>,
    pub autoplay_loading: bool,
    /// Alternate mix chips reported by YouTube Music for the active radio.
    pub radio_chips: Vec<crate::RadioChip>,
    /// Selected alternate mix ID (`RDAT...`), or `None` for the default song radio.
    pub active_radio_mix: Option<String>,
    /// Playlists with tracks still to be loaded into the visible queue.
    pub pending_playlists: Vec<String>,
    pub position: Duration,
    pub duration: Option<Duration>,
    /// Whether per-track EBU R128 loudness normalization is requested.
    pub normalization_enabled: bool,
    volume: Volume,
    speed: PlaybackSpeed,
    equalizer: EqualizerBits,
    equalizer_10: Equalizer10Bits,
    pub(crate) waveform: u64,
    pub(crate) local_audio: Option<bool>,
    loudness_lufs: LoudnessBits,
    sleep_deadline: Option<Instant>,
}

impl PlaybackServiceSnapshot {
    /// The current linear output gain, from silence (0) to full gain (1).
    pub fn volume(&self) -> f32 {
        self.volume.linear()
    }

    /// The current playback speed multiplier (0.5× to 2.0×).
    pub fn playback_speed(&self) -> f32 {
        self.speed.rate()
    }

    /// Whether pitch-preserving WSOLA tempo stretching is enabled.
    pub fn preserves_pitch(&self) -> bool {
        self.preserve_pitch
    }

    /// The current 3-band equalizer settings in dB.
    pub fn equalizer(&self) -> EqualizerSettings {
        self.equalizer.settings()
    }

    /// The current 10-band graphic equalizer settings in dB.
    pub fn equalizer_10(&self) -> Equalizer10Settings {
        self.equalizer_10.settings()
    }

    /// The active 10-band equalizer preset.
    pub fn equalizer_preset(&self) -> EqualizerPreset {
        self.equalizer_preset
    }

    /// Whether per-track / streaming EBU R128 loudness normalization is enabled.
    pub fn normalization_enabled(&self) -> bool {
        self.normalization_enabled
    }

    /// Integrated loudness of the active track in LUFS when measured (WAV upfront or
    /// streaming EBU R128 as samples play).
    pub fn track_loudness_lufs(&self) -> Option<f64> {
        self.loudness_lufs.lufs()
    }

    /// Remaining time before the sleep timer stops playback, if armed.
    /// A due timer reports zero until the service tick stops playback.
    pub fn sleep_timer_remaining(&self) -> Option<Duration> {
        self.sleep_deadline
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }
}

/// Playback notifications. Use snapshots for continuous position and queue updates.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum PlaybackServiceEvent {
    Started(PlaybackEntry),
    Finished(PlaybackEntry),
    Failed {
        entry: Option<PlaybackEntry>,
        message: String,
    },
    /// A seek failed. The active occurrence and queue are retained.
    SeekFailed {
        entry: PlaybackEntry,
        position: Duration,
        message: String,
    },
    /// Preparing the upcoming occurrence failed. It stays in the queue.
    PrefetchFailed {
        entry: PlaybackEntry,
        message: String,
    },
    PlaylistFailed {
        playlist_id: String,
        message: String,
    },
    AutoplayFailed {
        seed_video_id: String,
        message: String,
    },
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PlaybackServiceError {
    #[error("indica un ID de video de YouTube de 11 caracteres")]
    InvalidId,
    #[error("el recurso no está disponible sin conexión")]
    OfflineUnavailable,
    #[error("indica un ID de playlist de YouTube Music válido")]
    InvalidPlaylistId,
    #[error("el servicio de reproducción está cerrado")]
    Closed,
    #[error("no hay una pista activa")]
    NoTrack,
    #[error("no hay una pista anterior en esta sesión")]
    NoPreviousTrack,
    #[error("la pista activa cambió desde que se solicitó el control")]
    StaleEntry,
    #[error("la entrada seleccionada ya no está en la cola pendiente")]
    QueueEntryUnavailable,
    #[error("la pista todavía se está preparando")]
    NotReady,
    #[error("la posición indicada supera la duración del audio")]
    Position,
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("la duración del temporizador supera el rango admitido")]
    InvalidSleepDuration,
    #[error("la duración de crossfade debe ser entre 0 y 12 segundos")]
    InvalidCrossfade,
    #[error("el tramo A–B debe cumplir inicio < fin y caber en la pista")]
    InvalidAbRepeat,
    #[error("la relación de versiones no corresponde a la pista activa")]
    VersionSourceMismatch,
    #[error("no hay una versión vinculada para cambiar la fuente")]
    VersionCounterpartUnavailable,
    #[error("no se pudo iniciar el servicio de reproducción")]
    Thread(#[from] std::io::Error),
    #[error(transparent)]
    Output(#[from] AacPlaybackError),
}

/// A handle to one native YouTube Music session. It can run from a GUI executor.
#[derive(Clone)]
pub struct PlaybackService {
    offline: Option<Arc<crate::OfflineMediaStore>>,
    commands: mpsc::Sender<Command>,
    snapshots: watch::Receiver<PlaybackServiceSnapshot>,
    events: Arc<broadcast::Receiver<PlaybackServiceEvent>>,
    next_id: Arc<AtomicU64>,
}

type Loader = Arc<
    dyn Fn(
            String,
            AudioQuality,
            Option<AudioCodec>,
            bool,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<(Audio, Option<AudioCodec>, Option<u32>), String>>
                    + Send,
            >,
        > + Send
        + Sync,
>;

type PlaylistLoader = Arc<
    dyn Fn(PlaylistRequest) -> Pin<Box<dyn Future<Output = Result<PlaylistBatch, String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
enum PlaylistRequest {
    First(String),
    Next(PlaylistContinuation),
}

struct PlaylistBatch {
    tracks: Vec<Track>,
    continuation: Option<PlaylistContinuation>,
}

#[cfg(test)]
type FixtureLoader = Arc<
    dyn Fn(String) -> Pin<Box<dyn Future<Output = Result<Vec<u8>, String>> + Send>> + Send + Sync,
>;

impl PlaybackService {
    /// Opens one default audio output and starts the service on its own thread and runtime.
    /// Requests use the configured source provider or the anonymous resolver.
    pub async fn open_default() -> Result<Self, PlaybackServiceError> {
        Self::open(None).await
    }

    /// Only plays verified downloads by store ID. Remote playlists and radio are disabled.
    pub async fn open_offline(
        store: Arc<crate::OfflineMediaStore>,
    ) -> Result<Self, PlaybackServiceError> {
        Self::open(Some(store)).await
    }

    fn configured(offline: Option<Arc<crate::OfflineMediaStore>>) -> (Self, ActorChannels, Loader) {
        let (mut service, channels) = Self::channels();
        service.offline = offline.clone();
        let loader: Loader = Arc::new(move |id, quality, preferred_codec, allow_opus| {
            let store = offline.clone();
            Box::pin(async move {
                if let Some(store) = store {
                    return tokio::task::spawn_blocking(move || {
                        store
                            .read_verified(&id)
                            .map(|data| (Audio::Local(data.into()), None, None))
                    })
                    .await
                    .map_err(|error| error.to_string())?
                    .map_err(|error| error.to_string());
                }
                stream_with_quality(&id, quality, preferred_codec, allow_opus)
                    .await
                    .map(|(source, codec, bitrate)| (Audio::Remote(source), Some(codec), bitrate))
                    .map_err(|error| error.to_string())
            })
        });
        (service, channels, loader)
    }

    async fn open(
        offline: Option<Arc<crate::OfflineMediaStore>>,
    ) -> Result<Self, PlaybackServiceError> {
        let is_offline = offline.is_some();
        let (service, channels, loader) = Self::configured(offline);
        let (ready, opened) = oneshot::channel::<Result<(), PlaybackServiceError>>();
        std::thread::Builder::new()
            .name("paint-core-playback".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready.send(Err(error.into()));
                        return;
                    }
                };
                runtime.block_on(async move {
                    let output = match AacQueue::open_default() {
                        Ok(output) => output,
                        Err(error) => {
                            let _ = ready.send(Err(error.into()));
                            return;
                        }
                    };
                    if ready.send(Ok(())).is_err() {
                        return;
                    }
                    if !is_offline {
                        crate::native_source::prewarm();
                    }
                    Actor::new(output, loader, channels).run().await;
                });
            })?;
        opened.await.map_err(|_| PlaybackServiceError::Closed)??;
        Ok(service)
    }

    /// Starts loading an ID immediately and retains the pending queue.
    /// Loading failures are reported via `subscribe_events`.
    pub async fn play_by_id(&self, id: &str) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_entry(Action::Play, self.entry(id)?).await
    }

    /// Starts a track and retains its catalog metadata in playback snapshots.
    pub async fn play_track(&self, track: Track) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_entry(Action::Play, self.entry_with_track(track)?)
            .await
    }

    /// Starts an authorized source only if its lease matches the current activation.
    ///
    /// Anonymous playback and offline mode continue to work independently.
    /// If the session expires or is revoked later, seeks, repeats and returning via
    /// `previous` will refuse to replay this entry.
    pub async fn play_authorized(
        &self,
        source: AuthorizedServiceSource,
        sessions: &SessionManager,
    ) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_authorized(AuthorizedPlacement::Play, source, sessions)
            .await
    }

    /// Appends an authorized source to the pending queue if its lease is current.
    pub async fn enqueue_authorized(
        &self,
        source: AuthorizedServiceSource,
        sessions: &SessionManager,
    ) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_authorized(AuthorizedPlacement::Enqueue, source, sessions)
            .await
    }

    /// Places an authorized source immediately after the active track if its lease is current.
    pub async fn play_authorized_next(
        &self,
        source: AuthorizedServiceSource,
        sessions: &SessionManager,
    ) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_authorized(AuthorizedPlacement::Next, source, sessions)
            .await
    }

    async fn submit_authorized(
        &self,
        placement: AuthorizedPlacement,
        source: AuthorizedServiceSource,
        sessions: &SessionManager,
    ) -> Result<PlaybackEntry, PlaybackServiceError> {
        if self.offline.is_some() {
            return Err(PlaybackServiceError::OfflineUnavailable);
        }
        sessions.require_current(&source.lease)?;
        let entry = match source.track {
            Some(track) => self.entry_with_track(track)?,
            None => self.entry(&source.video_id)?,
        };
        let audio = match source.media {
            AuthorizedMedia::Bytes(bytes) => Audio::Local(bytes),
            AuthorizedMedia::LocalFile(path) => Audio::LocalFile(path),
        };
        let data = AuthorizedEntry {
            audio,
            lease: source.lease,
        };
        self.send(Action::Authorized {
            placement,
            entry: entry.clone(),
            data,
        })
        .await?;
        Ok(entry)
    }

    /// Adds an ID to the pending queue. An idle queue starts when resumed.
    pub async fn enqueue(&self, id: &str) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_entry(Action::Enqueue, self.entry(id)?).await
    }

    /// Adds a track with its catalog metadata to the end of the queue.
    pub async fn enqueue_track(&self, track: Track) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_entry(Action::Enqueue, self.entry_with_track(track)?)
            .await
    }

    /// Removes one occurrence from the pending queue by [`PlaybackEntry::id`].
    pub async fn remove_queued(&self, id: u64) -> Result<(), PlaybackServiceError> {
        self.send(Action::RemoveQueued(id)).await
    }

    /// Moves a pending occurrence immediately before another, or to the end
    /// with `None`. Both IDs must still be in the pending queue.
    pub async fn move_queued(
        &self,
        id: u64,
        before: Option<u64>,
    ) -> Result<(), PlaybackServiceError> {
        self.send(Action::MoveQueued { id, before }).await
    }

    /// Plays a track immediately after the current one, ahead of the pending queue.
    /// Starts playback when the session is idle.
    pub async fn play_next(&self, id: &str) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_entry(Action::PlayNext, self.entry(id)?).await
    }

    /// Queues a track as the next entry, retaining its catalog metadata.
    pub async fn play_track_next(
        &self,
        track: Track,
    ) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.submit_entry(Action::PlayNext, self.entry_with_track(track)?)
            .await
    }

    /// Replaces the current queue and starts the playlist from its first playable track.
    /// Pages are requested in the background as playback advances.
    pub async fn play_playlist(
        &self,
        client: Arc<Client>,
        playlist_id: &str,
    ) -> Result<(), PlaybackServiceError> {
        self.add_playlist(client, playlist_id, PlaylistPlacement::Replace)
            .await
    }

    /// Appends a playlist after the existing queue without disrupting the current track.
    /// An idle queue starts when resumed.
    pub async fn enqueue_playlist(
        &self,
        client: Arc<Client>,
        playlist_id: &str,
    ) -> Result<(), PlaybackServiceError> {
        self.add_playlist(client, playlist_id, PlaylistPlacement::Append)
            .await
    }

    /// Plays the playlist immediately after the current track, preserving that
    /// position for every page. Starts playback when the session is idle.
    pub async fn play_playlist_next(
        &self,
        client: Arc<Client>,
        playlist_id: &str,
    ) -> Result<(), PlaybackServiceError> {
        self.add_playlist(client, playlist_id, PlaylistPlacement::Next)
            .await
    }

    async fn add_playlist(
        &self,
        client: Arc<Client>,
        playlist_id: &str,
        placement: PlaylistPlacement,
    ) -> Result<(), PlaybackServiceError> {
        if self.offline.is_some() {
            return Err(PlaybackServiceError::OfflineUnavailable);
        }
        let playlist_id = crate::public_playlist_id(playlist_id.trim())
            .ok_or(PlaybackServiceError::InvalidPlaylistId)?
            .to_owned();
        let loader: PlaylistLoader = Arc::new(move |request| {
            let client = Arc::clone(&client);
            Box::pin(async move {
                let (tracks, continuation) = match request {
                    PlaylistRequest::First(id) => {
                        let page = client
                            .playlist(&id)
                            .await
                            .map_err(|error| error.to_string())?;
                        (page.tracks, page.continuation)
                    }
                    PlaylistRequest::Next(cursor) => {
                        let page = client
                            .next_playlist_page(&cursor)
                            .await
                            .map_err(|error| error.to_string())?;
                        (page.tracks, page.continuation)
                    }
                };
                Ok(PlaylistBatch {
                    tracks,
                    continuation,
                })
            })
        });
        self.send(Action::Playlist {
            playlist_id,
            loader,
            placement,
        })
        .await
    }

    pub async fn pause(&self) -> Result<(), PlaybackServiceError> {
        self.send(Action::Pause).await
    }

    pub async fn resume(&self) -> Result<(), PlaybackServiceError> {
        self.send(Action::Resume).await
    }

    /// Configures the active account lease and authorized source provider used
    /// when resolving tracks by ID (`play_by_id`, `enqueue`, `play_next`).
    ///
    /// Passing `(None, None)` returns to anonymous streaming (or offline store
    /// when opened via `open_offline`). Explicit `play_authorized` calls keep
    /// working independently.
    pub async fn set_authorized_session(
        &self,
        lease: Option<SessionLease>,
        provider: Option<AuthorizedSourceProvider>,
    ) -> Result<(), PlaybackServiceError> {
        if self.offline.is_some() && (lease.is_some() || provider.is_some()) {
            return Err(PlaybackServiceError::OfflineUnavailable);
        }
        if let Some(lease) = &lease {
            lease.validate()?;
        }
        self.send(Action::SetAuthorizedSession { lease, provider })
            .await
    }

    /// Configures an [`AuthenticatedClient`](crate::AuthenticatedClient) so `PlaybackService`
    /// resolves remote stream URLs directly with the signed-in session (for restricted tracks,
    /// private uploads, or member-only audio). Pass `None` to return to anonymous resolution.
    pub async fn set_authenticated_client(
        &self,
        client: Option<Arc<crate::AuthenticatedClient>>,
    ) -> Result<(), PlaybackServiceError> {
        if self.offline.is_some() && client.is_some() {
            return Err(PlaybackServiceError::OfflineUnavailable);
        }
        self.send(Action::SetAuthenticatedClient(client)).await
    }

    /// Replaces the built-in decoder for remote and local Opus sources.
    /// Pass `None` to disable Opus and prefer AAC for subsequent remote loads.
    pub async fn set_opus_decoder(
        &self,
        decoder: Option<Arc<dyn OpusDecoder>>,
    ) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetOpusDecoder(decoder)).await
    }

    /// Sets the preferred audio quality tier for subsequent streaming resolutions.
    pub async fn set_audio_quality(
        &self,
        quality: AudioQuality,
    ) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetAudioQuality(quality)).await
    }

    /// Sets an optional codec preference (`Aac` or `Opus`) for subsequent resolutions.
    /// Remote Opus decoding falls back to AAC when the selected source fails.
    pub async fn set_preferred_codec(
        &self,
        codec: Option<AudioCodec>,
    ) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetPreferredCodec(codec)).await
    }

    /// Switches the active track to its linked song or official video version.
    ///
    /// Keeps pause state, pending queue, and active audio settings.
    /// When `versions.counterpart_offset_ms` is present, applies the confirmed
    /// offset and returns `alignment_confirmed: true`. Otherwise preserves the
    /// current second and returns `alignment_confirmed: false`.
    pub async fn switch_version(
        &self,
        versions: &TrackVersions,
    ) -> Result<VersionSwitchOutcome, PlaybackServiceError> {
        let counterpart = versions
            .linked_counterpart()
            .ok_or(PlaybackServiceError::VersionCounterpartUnavailable)?;
        let snapshot = self.snapshot();
        let current = snapshot.current.ok_or(PlaybackServiceError::NoTrack)?;
        if current.video_id != versions.selected.track.video_id {
            return Err(PlaybackServiceError::VersionSourceMismatch);
        }
        let (position, alignment_confirmed, offset_ms) = match versions.counterpart_offset_ms {
            Some(offset_ms) => {
                let abs = Duration::from_millis(offset_ms.unsigned_abs());
                let pos = if offset_ms < 0 {
                    snapshot.position.saturating_sub(abs)
                } else {
                    snapshot.position.saturating_add(abs)
                };
                if counterpart
                    .track
                    .duration_seconds
                    .is_some_and(|dur| pos > Duration::from_secs(u64::from(dur)))
                {
                    return Err(PlaybackServiceError::Position);
                }
                (pos, true, Some(offset_ms))
            }
            None => {
                let pos = snapshot.position;
                if counterpart
                    .track
                    .duration_seconds
                    .is_some_and(|dur| pos > Duration::from_secs(u64::from(dur)))
                {
                    return Err(PlaybackServiceError::Position);
                }
                (pos, false, None)
            }
        };
        let entry = self.entry_with_track(counterpart.track.clone())?;
        self.send(Action::SwitchVersion {
            expected_id: current.id,
            entry,
            at: position,
        })
        .await?;
        Ok(VersionSwitchOutcome {
            video_id: counterpart.track.video_id.clone(),
            position,
            alignment_confirmed,
            offset_ms,
        })
    }

    /// Changes the linear output gain for the active and subsequent tracks.
    /// Values outside the finite range from 0 to 1 are rejected.
    pub async fn set_volume(&self, volume: f32) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetVolume(volume)).await
    }

    /// Changes the playback speed between 0.5× and 2.0× in real time for streaming
    /// AAC, local AAC and offline WAV tracks without interrupting playback.
    pub async fn set_playback_speed(&self, speed: f32) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetPlaybackSpeed(speed)).await
    }

    /// Enables or disables real-time pitch preservation (WSOLA) for tempo changes.
    /// Applied cleanly for mono/stereo audio between 8 and 48 kHz without restarting the track.
    pub async fn set_preserve_pitch(&self, enabled: bool) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetPreservePitch(enabled)).await
    }

    /// Transposes playback pitch in semitones (`-12..=12`) in real time using `TempoSource`.
    pub async fn set_pitch_semitones(&self, semitones: i32) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetPitchSemitones(semitones)).await
    }

    /// Adjusts bass, midrange and treble between −12 dB and +12 dB in real time.
    /// Compatible with streaming AAC, local AAC and offline WAV playback.
    pub async fn set_equalizer(
        &self,
        settings: EqualizerSettings,
    ) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetEqualizer(settings)).await
    }

    /// Applies a 10-band graphic equalizer curve (−12 to +12 dB per band) in real time
    /// without interrupting or displacing the active track.
    pub async fn set_equalizer_10(
        &self,
        settings: Equalizer10Settings,
    ) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetEqualizer10(settings)).await
    }

    /// Applies one of the built-in 10-band equalizer presets in real time.
    pub async fn set_equalizer_preset(
        &self,
        preset: EqualizerPreset,
    ) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetEqualizerPreset(preset)).await
    }

    /// Enables or disables EBU R128 loudness normalization toward −14 LUFS
    /// (up to +12 dB boost, −1 dBFS sample-peak ceiling).
    ///
    /// Measures local/offline WAV files upfront and normalizes progressive AAC
    /// streams smoothly in real time as samples play.
    pub async fn set_normalization(&self, enabled: bool) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetNormalization(enabled)).await
    }

    /// Sets the crossfade duration (0 to 12 seconds) for automatic track transitions.
    /// Manual `skip()` and `stop()` still transition immediately.
    pub async fn set_crossfade(&self, duration: Duration) -> Result<(), PlaybackServiceError> {
        if duration > MAX_CROSSFADE {
            return Err(PlaybackServiceError::InvalidCrossfade);
        }
        self.send(Action::SetCrossfade(duration)).await
    }

    /// Enables or disables skipping trailing silence below −50 dBFS near track end.
    pub async fn set_skip_silence(&self, enabled: bool) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetSkipSilence(enabled)).await
    }

    /// Configures or clears an A–B loop interval within the active track.
    /// Automatically cleared when changing or stopping tracks.
    pub async fn set_ab_repeat(&self, range: Option<AbRepeat>) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetAbRepeat(range)).await
    }

    /// Enables or disables smart shuffle, which interleaves autoplay recommendations
    /// with manual queue entries when `RepeatMode::Off` is active.
    pub async fn set_smart_shuffle(&self, enabled: bool) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetSmartShuffle(enabled)).await
    }

    /// Schedules playback to stop after `delay`. A zero delay stops immediately.
    /// The countdown continues during pauses and is cancelled by `stop()`.
    pub async fn set_sleep_timer(&self, delay: Duration) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetSleepTimer(delay)).await
    }

    /// Cancels an active sleep timer, if any.
    pub async fn cancel_sleep_timer(&self) -> Result<(), PlaybackServiceError> {
        self.send(Action::CancelSleepTimer).await
    }

    /// Changes how natural completion advances the current track or queue.
    pub async fn set_repeat_mode(&self, mode: RepeatMode) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetRepeatMode(mode)).await
    }

    /// Changes the order of upcoming tracks without interrupting the active one.
    /// When enabled, playlist pages are loaded before choosing a shuffled track.
    pub async fn set_shuffle(&self, enabled: bool) -> Result<(), PlaybackServiceError> {
        self.send(Action::SetShuffle(enabled)).await
    }

    /// Enables automatic mixes with the shared catalog client, or disables them with `None`.
    /// The default is disabled. Changing this setting keeps the current track and manual queue.
    pub async fn set_autoplay(
        &self,
        client: Option<Arc<Client>>,
    ) -> Result<(), PlaybackServiceError> {
        if self.offline.is_some() && client.is_some() {
            return Err(PlaybackServiceError::OfflineUnavailable);
        }
        self.send(Action::SetAutoplay(client.map(radio_queue::loader)))
            .await
    }

    /// Enables automatic mixes that prefer the active authenticated session (falling back
    /// to the anonymous catalog client) and resolve audio song counterparts before seeding.
    pub async fn set_autoplay_with_auth(
        &self,
        client: Arc<Client>,
        auth_provider: Arc<dyn Fn() -> Option<Arc<crate::AuthenticatedClient>> + Send + Sync>,
    ) -> Result<(), PlaybackServiceError> {
        if self.offline.is_some() {
            return Err(PlaybackServiceError::OfflineUnavailable);
        }
        self.send(Action::SetAutoplay(Some(radio_queue::loader_with_auth(
            client,
            auth_provider,
        ))))
        .await
    }

    /// Switches the active radio queue to an alternate YouTube Music mix chip (`RDAT...`),
    /// or restores the default song radio when `mix_id` is `None`.
    pub async fn set_radio_mix(&self, mix_id: Option<String>) -> Result<(), PlaybackServiceError> {
        if self.offline.is_some() && mix_id.is_some() {
            return Err(PlaybackServiceError::OfflineUnavailable);
        }
        self.send(Action::SetRadioMix(mix_id)).await
    }

    /// Requests a seek in the loaded track. Playback continues until the new position is ready.
    pub async fn seek(&self, position: Duration) -> Result<(), PlaybackServiceError> {
        self.seek_entry(self.current_id()?, position).await
    }

    /// Seeks only if the entry displayed by the caller is still current.
    pub async fn seek_entry(
        &self,
        id: u64,
        position: Duration,
    ) -> Result<(), PlaybackServiceError> {
        self.send(Action::Seek(id, position)).await
    }

    /// Discards the active occurrence and advances without changing the pause state.
    pub async fn skip(&self) -> Result<(), PlaybackServiceError> {
        self.skip_entry(self.current_id()?).await
    }

    /// Skips only if the entry displayed by the caller is still current.
    pub async fn skip_entry(&self, id: u64) -> Result<(), PlaybackServiceError> {
        self.send(Action::Skip(id)).await
    }

    /// Returns to the preceding occurrence in this session, including recommendations.
    /// After natural completion, this can restart the last occurrence.
    pub async fn previous(&self) -> Result<(), PlaybackServiceError> {
        let current = self
            .snapshots
            .borrow()
            .current
            .as_ref()
            .map(|entry| entry.id);
        self.send(Action::Previous(current)).await
    }

    /// Goes back only if the entry displayed by the caller is still current.
    pub async fn previous_entry(&self, id: u64) -> Result<(), PlaybackServiceError> {
        self.send(Action::Previous(Some(id))).await
    }

    /// Stops playback and retains the pending entries for a later resume.
    pub async fn stop(&self) -> Result<(), PlaybackServiceError> {
        self.send(Action::Stop).await
    }

    pub fn snapshot(&self) -> PlaybackServiceSnapshot {
        self.snapshots.borrow().clone()
    }

    /// Captures the last published manual queue for storage by the caller.
    pub fn export_pending_queue(&self) -> PendingPlaybackQueue {
        let snapshot = self.snapshots.borrow();
        PendingPlaybackQueue {
            tracks: snapshot
                .queue
                .iter()
                .map(|entry| match &entry.track {
                    Some(track) => PendingPlaybackTrack::Catalog(track.as_ref().clone()),
                    None => PendingPlaybackTrack::Id(entry.video_id.clone()),
                })
                .collect(),
        }
    }

    /// Replaces all manual pending entries in a single command and returns after publication.
    ///
    /// Each restored occurrence receives a new session ID. The order in the
    /// supplied queue is used even with shuffle enabled. Unresolved pages of
    /// the previous manual queue are discarded. The active track keeps playing
    /// or stays paused, and an idle service stays idle until resumed.
    pub async fn replace_pending_queue(
        &self,
        queue: PendingPlaybackQueue,
    ) -> Result<(), PlaybackServiceError> {
        for entry in &queue.tracks {
            self.validate_id(entry.video_id())?;
        }
        self.send(Action::ReplacePendingQueue(queue)).await
    }

    pub fn subscribe(&self) -> watch::Receiver<PlaybackServiceSnapshot> {
        self.snapshots.clone()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<PlaybackServiceEvent> {
        self.events.resubscribe()
    }

    fn current_id(&self) -> Result<u64, PlaybackServiceError> {
        self.snapshots
            .borrow()
            .current
            .as_ref()
            .map(|entry| entry.id)
            .ok_or(PlaybackServiceError::NoTrack)
    }

    fn validate_id(&self, id: &str) -> Result<(), PlaybackServiceError> {
        if let Some(store) = &self.offline {
            if store.get(id).is_none() {
                return Err(PlaybackServiceError::OfflineUnavailable);
            }
        } else if !crate::is_youtube_video_id(id) {
            return Err(PlaybackServiceError::InvalidId);
        }
        Ok(())
    }

    fn entry(&self, id: &str) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.validate_id(id)?;
        Ok(PlaybackEntry::new(
            self.next_id.fetch_add(1, Ordering::Relaxed),
            id,
        ))
    }

    fn entry_with_track(&self, track: Track) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.validate_id(&track.video_id)?;
        Ok(PlaybackEntry::from_track(
            self.next_id.fetch_add(1, Ordering::Relaxed),
            track,
        ))
    }

    async fn submit_entry(
        &self,
        action: fn(PlaybackEntry) -> Action,
        entry: PlaybackEntry,
    ) -> Result<PlaybackEntry, PlaybackServiceError> {
        self.send(action(entry.clone())).await?;
        Ok(entry)
    }

    async fn send(&self, action: Action) -> Result<(), PlaybackServiceError> {
        let (reply, result) = oneshot::channel();
        self.commands
            .send(Command { action, reply })
            .await
            .map_err(|_| PlaybackServiceError::Closed)?;
        result.await.map_err(|_| PlaybackServiceError::Closed)?
    }

    fn channels() -> (Self, ActorChannels) {
        let (commands, inbox) = mpsc::channel(COMMAND_CAPACITY);
        let (snapshots, watch) = watch::channel(PlaybackServiceSnapshot::default());
        let (events, receiver) = broadcast::channel(COMMAND_CAPACITY);
        let next_id = Arc::new(AtomicU64::new(1));
        (
            Self {
                offline: None,
                commands,
                snapshots: watch,
                events: Arc::new(receiver),
                next_id: Arc::clone(&next_id),
            },
            ActorChannels {
                inbox,
                snapshots,
                events,
                next_id,
            },
        )
    }

    #[cfg(test)]
    fn from_test_output(output: AacQueue, loader: FixtureLoader) -> Self {
        let (service, channels) = Self::channels();
        let loader: Loader = Arc::new(move |id, _quality, _codec, _allow_opus| {
            let load = loader(id);
            Box::pin(async move {
                load.await
                    .map(|bytes| (Audio::Local(bytes.into()), None, None))
            })
        });
        tokio::task::spawn_local(Actor::new(output, loader, channels).run());
        service
    }
}

struct ActorChannels {
    inbox: mpsc::Receiver<Command>,
    snapshots: watch::Sender<PlaybackServiceSnapshot>,
    events: broadcast::Sender<PlaybackServiceEvent>,
    next_id: Arc<AtomicU64>,
}

struct Command {
    action: Action,
    reply: oneshot::Sender<Result<(), PlaybackServiceError>>,
}

enum AuthorizedPlacement {
    Play,
    Enqueue,
    Next,
}

#[derive(Clone)]
struct AuthorizedEntry {
    audio: Audio,
    lease: SessionLease,
}

enum Action {
    Play(PlaybackEntry),
    Authorized {
        placement: AuthorizedPlacement,
        entry: PlaybackEntry,
        data: AuthorizedEntry,
    },
    Enqueue(PlaybackEntry),
    ReplacePendingQueue(PendingPlaybackQueue),
    RemoveQueued(u64),
    MoveQueued {
        id: u64,
        before: Option<u64>,
    },
    PlayNext(PlaybackEntry),
    Playlist {
        playlist_id: String,
        loader: PlaylistLoader,
        placement: PlaylistPlacement,
    },
    Pause,
    Resume,
    SetAuthorizedSession {
        lease: Option<SessionLease>,
        provider: Option<AuthorizedSourceProvider>,
    },
    SetAuthenticatedClient(Option<Arc<crate::AuthenticatedClient>>),
    SetAudioQuality(AudioQuality),
    SetPreferredCodec(Option<AudioCodec>),
    SetOpusDecoder(Option<Arc<dyn OpusDecoder>>),
    SwitchVersion {
        expected_id: u64,
        entry: PlaybackEntry,
        at: Duration,
    },
    SetVolume(f32),
    SetPlaybackSpeed(f32),
    SetPreservePitch(bool),
    SetPitchSemitones(i32),
    SetEqualizer(EqualizerSettings),
    SetEqualizer10(Equalizer10Settings),
    SetEqualizerPreset(EqualizerPreset),
    SetNormalization(bool),
    SetCrossfade(Duration),
    SetSkipSilence(bool),
    SetAbRepeat(Option<AbRepeat>),
    SetSmartShuffle(bool),
    SetSleepTimer(Duration),
    CancelSleepTimer,
    SetRepeatMode(RepeatMode),
    SetShuffle(bool),
    SetAutoplay(Option<RadioLoader>),
    SetRadioMix(Option<String>),
    Seek(u64, Duration),
    Skip(u64),
    Previous(Option<u64>),
    Stop,
}

enum PlaylistPlacement {
    Replace,
    Append,
    Next,
}

type Job = JoinHandle<Result<Loaded, String>>;

#[derive(Clone)]
enum Audio {
    Remote(RangeSource),
    Hls(crate::hls_audio::HlsSource),
    Dash(crate::dash_audio::DashSource),
    Local(Arc<[u8]>),
    LocalFile(PathBuf),
    BufferedOpus {
        bytes: Arc<[u8]>,
        bitrate_bps: Option<u32>,
    },
}

#[derive(Clone)]
enum LoadingSource {
    Range(RangeSource),
    Hls(crate::hls_audio::HlsSource),
    Dash(crate::dash_audio::DashSource),
}

#[derive(Clone, Default)]
struct LoadingCancel {
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    source: Arc<std::sync::Mutex<Option<LoadingSource>>>,
}

impl LoadingCancel {
    fn attach_range(&self, source: RangeSource) {
        if self.cancelled.load(Ordering::Acquire) {
            source.cancel();
        } else {
            *self
                .source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(LoadingSource::Range(source));
        }
    }

    fn attach_hls(&self, source: crate::hls_audio::HlsSource) {
        if self.cancelled.load(Ordering::Acquire) {
            source.cancel();
        } else {
            *self
                .source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(LoadingSource::Hls(source));
        }
    }

    fn attach_dash(&self, source: crate::dash_audio::DashSource) {
        if self.cancelled.load(Ordering::Acquire) {
            source.cancel();
        } else {
            *self
                .source
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(LoadingSource::Dash(source));
        }
    }

    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(source) = self
            .source
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            match source {
                LoadingSource::Range(s) => s.cancel(),
                LoadingSource::Hls(s) => s.cancel(),
                LoadingSource::Dash(s) => s.cancel(),
            }
        }
    }
}

enum Prepared {
    Remote(PreparedStream),
    Local(PreparedAac),
    Opus(PreparedOpus),
}

struct Loaded {
    audio: Audio,
    prepared: Prepared,
    reader: Option<ReaderGuard>,
    codec: Option<AudioCodec>,
    bitrate_bps: Option<u32>,
}

struct Slot {
    entry: PlaybackEntry,
    at: Duration,
    phase: Phase,
    automatic: bool,
    revisiting: Option<PreviousVisit>,
    authorized: Option<SessionLease>,
}

#[derive(Clone, Copy)]
struct PreviousVisit {
    cycle: u64,
    started: bool,
}

#[derive(Clone)]
struct Visited {
    entry: PlaybackEntry,
    automatic: bool,
    cycle: u64,
    started: bool,
}

struct Displaced {
    track: Visited,
    priority_sequence: u64,
}

enum Phase {
    Loading(Job, LoadingCancel),
    Failed {
        audio: Option<Audio>,
    },
    Ready {
        ticket: QueuedAac,
        audio: Audio,
        duration: Option<Duration>,
        loudness_lufs: LoudnessBits,
        codec: Option<AudioCodec>,
        bitrate_bps: Option<u32>,
        announced: bool,
        _reader: Option<ReaderGuard>,
    },
    Suspended {
        audio: Option<Audio>,
        duration: Option<Duration>,
        loudness_lufs: LoudnessBits,
        codec: Option<AudioCodec>,
        bitrate_bps: Option<u32>,
        announced: bool,
    },
}

impl Slot {
    fn visited(&self, cycle: u64) -> Visited {
        Visited {
            entry: self.entry.clone(),
            automatic: self.automatic,
            cycle: self.revisiting.map_or(cycle, |visit| visit.cycle),
            started: self.revisiting.is_some_and(|visit| visit.started)
                || matches!(&self.phase, Phase::Ready { ticket, announced, .. } if *announced || ticket.started())
                || matches!(&self.phase, Phase::Suspended { announced, .. } if *announced),
        }
    }

    fn position(&self) -> Duration {
        let elapsed = match &self.phase {
            Phase::Ready { ticket, .. } => ticket.elapsed(),
            Phase::Loading(_, _) | Phase::Failed { .. } | Phase::Suspended { .. } => Duration::ZERO,
        };
        self.at.saturating_add(elapsed)
    }

    fn stop(self) -> PlaybackEntry {
        match &self.phase {
            Phase::Ready {
                audio: Audio::Remote(source),
                ..
            } => source.cancel(),
            Phase::Ready {
                audio: Audio::Hls(source),
                ..
            } => source.cancel(),
            Phase::Ready {
                audio: Audio::Dash(source),
                ..
            } => source.cancel(),
            Phase::Loading(_, cancel) => cancel.cancel(),
            _ => {}
        }
        self.cancel()
    }

    fn cancel(self) -> PlaybackEntry {
        match self.phase {
            Phase::Loading(job, cancel) => {
                cancel.cancel();
                job.abort();
            }
            Phase::Ready { ticket, .. } => ticket.cancel(),
            Phase::Failed { .. } | Phase::Suspended { .. } => {}
        }
        self.entry
    }
}

enum Improve {
    Loading(Slot),
    Aligning {
        entry: PlaybackEntry,
        at: Duration,
        automatic: bool,
        revisiting: Option<PreviousVisit>,
        authorized: Option<SessionLease>,
        loaded: Loaded,
        align_tries: u32,
        job: JoinHandle<Result<f64, crate::improve_align::Unsure>>,
    },
    Ready {
        entry: PlaybackEntry,
        at: Duration,
        automatic: bool,
        revisiting: Option<PreviousVisit>,
        authorized: Option<SessionLease>,
        loaded: Loaded,
        align_tries: u32,
        aligned: bool,
        next_align_at: Duration,
    },
}

impl Improve {
    fn cancel(self) {
        match self {
            Self::Loading(slot) => {
                let _ = slot.cancel();
            }
            Self::Aligning { loaded, job, .. } => {
                job.abort();
                match loaded.audio {
                    Audio::Remote(source) => source.cancel(),
                    Audio::Hls(hls) => hls.cancel(),
                    Audio::Dash(dash) => dash.cancel(),
                    _ => {}
                }
            }
            Self::Ready { loaded, .. } => match loaded.audio {
                Audio::Remote(source) => source.cancel(),
                Audio::Hls(hls) => hls.cancel(),
                Audio::Dash(dash) => dash.cancel(),
                _ => {}
            },
        }
    }
}

const IMPROVE_LEAD: Duration = Duration::from_secs(3);
const IMPROVE_IN_HAND_SECS: f64 = 10.0;
const IMPROVE_MIN_LEFT: Duration = Duration::from_secs(20);
const IMPROVE_FADE_MS: u32 = 30;
const IMPROVE_ALIGN_TRIES: u32 = 4;
const IMPROVE_ALIGN_NEXT: Duration = Duration::from_secs(4);

const RESOLVE_BUDGET: Duration = if cfg!(target_os = "android") {
    Duration::from_secs(25)
} else {
    Duration::from_secs(45)
};
const OUTPUT_STALL_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_STALL_REOPENS: u8 = 3;
const IDLE_DEVICE_RELEASE_AFTER: Duration = Duration::from_secs(15);

#[derive(Default)]
struct OutputWatchdog {
    last_ticks: u64,
    stalled_since: Option<Instant>,
    reopen_attempts: u8,
}

#[derive(Debug, PartialEq, Eq)]
enum StallStatus {
    Ok,
    Reopen,
    Exhausted,
}

impl OutputWatchdog {
    fn reset(&mut self, current_ticks: u64) {
        self.last_ticks = current_ticks;
        self.stalled_since = None;
    }

    fn clear_attempts(&mut self) {
        self.reopen_attempts = 0;
    }

    fn observe(&mut self, active: bool, current_ticks: u64, now: Instant) -> StallStatus {
        if !active {
            self.reset(current_ticks);
            return StallStatus::Ok;
        }
        if current_ticks != self.last_ticks {
            self.last_ticks = current_ticks;
            self.stalled_since = None;
            self.reopen_attempts = 0;
            return StallStatus::Ok;
        }
        let started = *self.stalled_since.get_or_insert(now);
        if now.duration_since(started) < OUTPUT_STALL_TIMEOUT {
            return StallStatus::Ok;
        }
        if self.reopen_attempts >= MAX_STALL_REOPENS {
            self.stalled_since = None;
            return StallStatus::Exhausted;
        }
        self.reopen_attempts += 1;
        self.stalled_since = None;
        StallStatus::Reopen
    }
}

fn local_audio_for_suspend(audio: &Audio) -> Option<Audio> {
    match audio {
        Audio::Local(_) | Audio::LocalFile(_) | Audio::BufferedOpus { .. } => Some(audio.clone()),
        Audio::Remote(_) | Audio::Hls(_) | Audio::Dash(_) => None,
    }
}

struct Actor {
    output: AacQueue,
    output_released: bool,
    paused_since: Option<Instant>,
    output_watchdog: OutputWatchdog,
    loader: Loader,
    decoder: Arc<Semaphore>,
    bg_decoder: Arc<Semaphore>,
    channels: ActorChannels,
    current: Option<Slot>,
    staged: Option<Slot>,
    pending: PendingQueue,
    radio: RadioQueue,
    authorized: HashMap<u64, AuthorizedEntry>,
    active_lease: Option<SessionLease>,
    authorized_provider: Option<AuthorizedSourceProvider>,
    authenticated_client: Option<Arc<crate::AuthenticatedClient>>,
    quality: AudioQuality,
    preferred_codec: Option<AudioCodec>,
    opus_decoder: Option<Arc<dyn OpusDecoder>>,
    custom_opus_decoder: bool,
    crossfade: Duration,
    crossfade_active: Option<u64>,
    skip_silence: bool,
    ab_repeat: Option<AbRepeat>,
    smart_shuffle: bool,
    smart_shuffle_turn: bool,
    repeat_mode: RepeatMode,
    played: Vec<PlaybackEntry>,
    played_history: Arc<Vec<PlaybackEntry>>,
    previous: Vec<Visited>,
    forward: Vec<Displaced>,
    cycle: u64,
    seek: Option<Slot>,
    seek_origin: Option<Duration>,
    improve: Option<Improve>,
    improve_attempted_for: Option<u64>,
    recovered_entry: Option<u64>,
    recovery_count: u8,
    recovery_origin: Option<Duration>,
    events: Vec<PlaybackServiceEvent>,
    sleep_deadline: Option<Instant>,
    running: bool,
    paused: bool,
    failed: bool,
    failed_position: Duration,
}

impl Actor {
    fn new(output: AacQueue, loader: Loader, channels: ActorChannels) -> Self {
        Self {
            output,
            output_released: false,
            paused_since: None,
            output_watchdog: OutputWatchdog::default(),
            loader,
            decoder: Arc::new(Semaphore::new(2)),
            bg_decoder: Arc::new(Semaphore::new(2)),
            channels,
            current: None,
            staged: None,
            pending: PendingQueue::default(),
            radio: RadioQueue::default(),
            authorized: HashMap::new(),
            active_lease: None,
            authorized_provider: None,
            authenticated_client: None,
            quality: AudioQuality::default(),
            preferred_codec: None,
            opus_decoder: Some(Arc::new(crate::opus_audio::BuiltinOpusDecoder)),
            custom_opus_decoder: false,
            crossfade: Duration::ZERO,
            crossfade_active: None,
            skip_silence: false,
            ab_repeat: None,
            smart_shuffle: false,
            smart_shuffle_turn: false,
            repeat_mode: RepeatMode::Off,
            played: Vec::new(),
            played_history: Arc::default(),
            previous: Vec::new(),
            forward: Vec::new(),
            cycle: 0,
            seek: None,
            seek_origin: None,
            improve: None,
            improve_attempted_for: None,
            recovered_entry: None,
            recovery_count: 0,
            recovery_origin: None,
            events: Vec::new(),
            sleep_deadline: None,
            running: false,
            paused: false,
            failed: false,
            failed_position: Duration::ZERO,
        }
    }

    async fn run(mut self) {
        let mut tick = tokio::time::interval(UPDATE_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                command = self.channels.inbox.recv() => {
                    let Some(Command {action, reply}) = command else { break; };
                    if self.sleep_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        self.stop_playback();
                    }
                    self.update_transitions();
                    self.advance();
                    let result = self.apply(action);
                    self.update_output_pause();
                    self.start_jobs();
                    self.publish();
                    let _ = reply.send(result);
                }
                _ = tick.tick() => {
                    if !self.output_released {
                        if let Err(error) = self.output.check_output() {
                            crate::android_diag(&format!("output check failed: {error}; attempting reopen"));
                            self.handle_output_failure(&error.to_string(), false);
                            self.publish();
                            continue;
                        }
                        if self.paused && self.seek.is_none() && self.improve.is_none() {
                            self.suspend_output_if_idle();
                        }
                        let stall_active = self.output.has_device()
                            && !self.paused
                            && self.running
                            && matches!(self.current, Some(Slot { phase: Phase::Ready { .. }, .. }));
                        match self.output_watchdog.observe(
                            stall_active,
                            self.output.callback_ticks(),
                            Instant::now(),
                        ) {
                            StallStatus::Ok => {}
                            StallStatus::Reopen => {
                                crate::android_diag("output callback stalled; attempting reopen");
                                self.handle_output_failure(
                                    "la salida de audio dejó de responder",
                                    false,
                                );
                                self.publish();
                                continue;
                            }
                            StallStatus::Exhausted => {
                                crate::android_diag("output callback stall exhausted reopens; pausing");
                                self.handle_output_failure(
                                    "la salida de audio no responde; vuelve a pulsar reproducir",
                                    true,
                                );
                                self.publish();
                                continue;
                            }
                        }
                    } else {
                        self.output_watchdog.reset(0);
                    }
                    if self.sleep_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                        self.stop_playback();
                    }
                    self.update_transitions();
                    self.advance();
                    self.complete_seek().await;
                    self.complete_improve().await;
                    self.update_output_pause();
                    let current = self.current.take();
                    self.current = self.complete_slot(current, false).await;
                    if self.seek.is_none() && self.current.is_some() && let Some(staged) = self.staged.take() {
                        let automatic = staged.automatic;
                        let revisiting = staged.revisiting;
                        self.staged = self.complete_slot(Some(staged), true).await;
                        if self.staged.is_none() {
                            self.finish_staged(automatic, revisiting.is_some());
                        }
                    }
                    if self.running && let Some((playlist_id, message)) = self.pending.poll(&self.channels.next_id).await {
                        self.failed = true;
                        self.events.push(PlaybackServiceEvent::PlaylistFailed { playlist_id, message });
                    }
                    self.poll_radio().await;
                    self.start_jobs();
                    self.publish();
                }
            }
        }
        self.reset();
    }

    fn apply(&mut self, action: Action) -> Result<(), PlaybackServiceError> {
        match action {
            Action::Play(entry) => {
                self.output_watchdog.clear_attempts();
                if !self.ensure_output() {
                    return Ok(());
                }
                self.reset();
                self.forward.clear();
                self.played.clear();
                self.ab_repeat = None;
                self.running = true;
                self.paused = false;
                self.paused_since = None;
                self.failed = false;
                self.output_watchdog.reset(self.output.callback_ticks());
                self.current = Some(self.prepare(entry, Duration::ZERO, None));
                self.prune_authorized();
            }
            Action::Authorized {
                placement,
                entry,
                data,
            } => {
                data.lease.validate()?;
                if matches!(placement, AuthorizedPlacement::Play) {
                    self.output_watchdog.clear_attempts();
                    if !self.ensure_output() {
                        return Ok(());
                    }
                }
                self.authorized.insert(entry.id, data);
                match placement {
                    AuthorizedPlacement::Play => {
                        self.reset();
                        self.forward.clear();
                        self.played.clear();
                        self.running = true;
                        self.paused = false;
                        self.paused_since = None;
                        self.failed = false;
                        self.output_watchdog.reset(self.output.callback_ticks());
                        self.current = Some(self.prepare(entry, Duration::ZERO, None));
                        self.prune_authorized();
                    }
                    AuthorizedPlacement::Enqueue => {
                        self.defer_unstarted_radio();
                        self.radio.exclude(&entry.video_id);
                        self.pending.push_back(entry);
                    }
                    AuthorizedPlacement::Next => {
                        self.make_room_next();
                        self.radio.exclude(&entry.video_id);
                        self.pending.push_front(entry);
                    }
                }
            }
            Action::Enqueue(entry) => {
                self.defer_unstarted_radio();
                self.radio.exclude(&entry.video_id);
                self.pending.push_back(entry);
            }
            Action::ReplacePendingQueue(queue) => {
                if self.staged.as_ref().is_some_and(|slot| {
                    slot.revisiting.is_none() && (!slot.automatic || !queue.tracks.is_empty())
                }) {
                    self.requeue_staged();
                }
                let entries = queue.tracks.into_iter().map(|track| {
                    self.radio.exclude(track.video_id());
                    let id = self.channels.next_id.fetch_add(1, Ordering::Relaxed);
                    match track {
                        PendingPlaybackTrack::Id(video_id) => PlaybackEntry::new(id, video_id),
                        PendingPlaybackTrack::Catalog(track) => {
                            PlaybackEntry::from_track(id, track)
                        }
                    }
                });
                self.pending.replace_tracks(entries);
            }
            Action::RemoveQueued(id) => {
                if self.staged_id() == Some(id) {
                    self.requeue_staged();
                }
                if !self.pending.remove(id) {
                    return Err(PlaybackServiceError::QueueEntryUnavailable);
                }
                self.prune_authorized();
                self.revalidate_staged_order();
            }
            Action::MoveQueued { id, before } => {
                self.move_queued(id, before)?;
                self.revalidate_staged_order();
            }
            Action::PlayNext(entry) => {
                self.make_room_next();
                self.radio.exclude(&entry.video_id);
                self.pending.push_front(entry);
            }
            Action::Playlist {
                playlist_id,
                loader,
                placement,
            } => match placement {
                PlaylistPlacement::Replace => {
                    self.output_watchdog.clear_attempts();
                    if !self.ensure_output() {
                        return Ok(());
                    }
                    self.reset();
                    self.forward.clear();
                    self.played.clear();
                    let shuffle = self.pending.shuffle_enabled();
                    self.pending = PendingQueue::default();
                    self.pending.set_shuffle(shuffle);
                    self.running = true;
                    self.paused = false;
                    self.paused_since = None;
                    self.failed = false;
                    self.output_watchdog.reset(self.output.callback_ticks());
                    self.pending.push_playlist(playlist_id, loader);
                }
                PlaylistPlacement::Append => {
                    if self.pending.shuffle_enabled() {
                        self.requeue_staged();
                    }
                    self.defer_unstarted_radio();
                    self.pending.push_playlist(playlist_id, loader);
                }
                PlaylistPlacement::Next => {
                    self.make_room_next();
                    self.pending.push_playlist_front(playlist_id, loader);
                }
            },
            Action::Pause => {
                self.paused = true;
                self.paused_since.get_or_insert_with(Instant::now);
                self.output_watchdog.reset(self.output.callback_ticks());
            }
            Action::Resume => {
                self.output_watchdog.clear_attempts();
                if !self.ensure_output() {
                    return Ok(());
                }
                if let Some(slot) = self.current.as_ref() {
                    match &slot.phase {
                        Phase::Failed { audio } => {
                            self.recovered_entry = None;
                            self.recovery_count = 0;
                            self.recovery_origin = None;
                            let local = audio.as_ref().and_then(local_audio_for_suspend);
                            self.current = Some(self.continue_slot(slot, slot.at, local));
                        }
                        Phase::Suspended { audio, .. } => {
                            self.recovered_entry = None;
                            self.recovery_count = 0;
                            self.recovery_origin = None;
                            let local = audio.as_ref().and_then(local_audio_for_suspend);
                            self.current = Some(self.continue_slot(slot, slot.at, local));
                        }
                        _ => {}
                    }
                }
                if !self.running
                    && self.current.is_none()
                    && self.forward.is_empty()
                    && !self.pending.is_empty()
                {
                    self.radio.clear();
                    self.clear_previous();
                }
                self.running = true;
                self.paused = false;
                self.paused_since = None;
                self.failed = false;
                self.output_watchdog.reset(self.output.callback_ticks());
            }
            Action::SetAuthorizedSession { lease, provider } => {
                self.active_lease = lease;
                self.authorized_provider = provider;
            }
            Action::SetAuthenticatedClient(client) => {
                self.authenticated_client = client;
            }
            Action::SetAudioQuality(quality) => {
                self.quality = quality;
            }
            Action::SetPreferredCodec(codec) => {
                self.preferred_codec = codec;
            }
            Action::SetOpusDecoder(decoder) => {
                self.custom_opus_decoder = decoder.is_some();
                self.opus_decoder = decoder;
            }
            Action::SwitchVersion {
                expected_id,
                entry,
                at,
            } => {
                if self.output_released && !self.paused && !self.ensure_output() {
                    return Ok(());
                }
                let current = self
                    .current
                    .take_if(|slot| slot.entry.id == expected_id)
                    .ok_or(PlaybackServiceError::StaleEntry)?;
                current.stop();
                self.cancel_seek();
                self.ab_repeat = None;
                self.failed = false;
                self.output_watchdog.reset(self.output.callback_ticks());
                self.current = Some(self.prepare(entry, at, None));
                self.prune_authorized();
            }
            Action::SetVolume(volume) => self.output.set_volume(volume)?,
            Action::SetPlaybackSpeed(speed) => self.output.set_playback_speed(speed)?,
            Action::SetPreservePitch(enabled) => self.output.set_preserve_pitch(enabled),
            Action::SetPitchSemitones(semitones) => self.output.set_pitch_semitones(semitones),
            Action::SetEqualizer(settings) => self.output.set_equalizer(settings)?,
            Action::SetEqualizer10(settings) => self.output.set_equalizer_10(settings)?,
            Action::SetEqualizerPreset(preset) => self.output.set_equalizer_preset(preset)?,
            Action::SetNormalization(enabled) => self.output.set_normalization(enabled),
            Action::SetCrossfade(duration) => {
                if duration > MAX_CROSSFADE {
                    return Err(PlaybackServiceError::InvalidCrossfade);
                }
                self.crossfade = duration;
            }
            Action::SetSkipSilence(enabled) => {
                self.skip_silence = enabled;
            }
            Action::SetAbRepeat(range) => {
                if let Some(range) = range {
                    if range.start >= range.end {
                        return Err(PlaybackServiceError::InvalidAbRepeat);
                    }
                    if let Some(Slot {
                        phase:
                            Phase::Ready {
                                duration: Some(duration),
                                ..
                            },
                        ..
                    }) = &self.current
                        && range.end > *duration
                    {
                        return Err(PlaybackServiceError::InvalidAbRepeat);
                    }
                }
                self.ab_repeat = range;
            }
            Action::SetSmartShuffle(enabled) => {
                if self.smart_shuffle != enabled {
                    self.smart_shuffle = enabled;
                    self.smart_shuffle_turn = false;
                    if enabled && !self.pending.shuffle_enabled() {
                        self.requeue_staged();
                        self.pending.set_shuffle(true);
                    }
                }
            }
            Action::SetSleepTimer(delay) => {
                if delay.is_zero() {
                    self.stop_playback();
                } else {
                    self.sleep_deadline = Some(
                        Instant::now()
                            .checked_add(delay)
                            .ok_or(PlaybackServiceError::InvalidSleepDuration)?,
                    );
                }
            }
            Action::CancelSleepTimer => {
                self.sleep_deadline = None;
            }
            Action::SetRepeatMode(mode) => {
                if mode == RepeatMode::Track && self.repeat_mode != mode {
                    self.requeue_staged();
                    self.defer_unstarted_radio();
                }
                self.repeat_mode = mode;
                if mode == RepeatMode::Queue {
                    self.defer_unstarted_radio();
                }
            }
            Action::SetShuffle(enabled) => {
                if self.pending.shuffle_enabled() != enabled {
                    self.requeue_staged();
                    self.pending.set_shuffle(enabled);
                }
            }
            Action::SetAutoplay(loader) => {
                self.defer_unstarted_radio();
                self.radio.set_loader(loader);
            }
            Action::SetRadioMix(mix_id) => {
                self.defer_unstarted_radio();
                self.radio.set_mix(mix_id);
            }
            Action::Seek(id, position) => {
                let track = self
                    .current
                    .as_ref()
                    .filter(|slot| slot.entry.id == id)
                    .ok_or(PlaybackServiceError::StaleEntry)?;
                if let Some(lease) = &track.authorized {
                    lease.validate()?;
                }
                if let Phase::Suspended { duration, .. } = &track.phase {
                    if duration.is_some_and(|d| position >= d) {
                        return Err(PlaybackServiceError::Position);
                    }
                    if let Some(slot) = self.current.as_mut() {
                        slot.at = position;
                    }
                    return Ok(());
                }
                let Phase::Ready {
                    ticket,
                    audio,
                    duration,
                    ..
                } = &track.phase
                else {
                    return Err(PlaybackServiceError::NotReady);
                };
                if duration.is_some_and(|duration| position >= duration) {
                    return Err(PlaybackServiceError::Position);
                }
                let was_crossfading = self.crossfade_active.is_some();
                if !was_crossfading && ticket.try_seek_buffered(position) {
                    self.cancel_seek();
                    return Ok(());
                }
                let origin = self.seek_origin.unwrap_or_else(|| track.position());
                let seek_audio = audio.clone();
                let staged = if let Some(Slot {
                    entry,
                    phase: Phase::Ready { ticket, audio, .. },
                    automatic,
                    revisiting,
                    authorized,
                    ..
                }) = &self.staged
                {
                    if !ticket.cancel_before_output() && !was_crossfading {
                        if self
                            .sleep_deadline
                            .is_some_and(|deadline| Instant::now() >= deadline)
                        {
                            self.stop_playback();
                        }
                        self.update_transitions();
                        self.advance();
                        return Err(PlaybackServiceError::StaleEntry);
                    }
                    if was_crossfading {
                        ticket.cancel();
                    }
                    Some((
                        entry.clone(),
                        audio.clone(),
                        *automatic,
                        *revisiting,
                        authorized.clone(),
                    ))
                } else {
                    None
                };
                ticket.cancel_buffered_seek();
                if was_crossfading {
                    self.output.cancel_crossfade();
                    self.crossfade_active = None;
                }
                self.cancel_seek();
                self.seek_origin = Some(origin);
                self.cancel_improve();
                self.seek = self
                    .current
                    .as_ref()
                    .map(|slot| self.continue_slot(slot, position, Some(seek_audio)));
                if let Some((entry, audio, automatic, revisiting, authorized)) = staged {
                    // Reuse its download, but keep it out of the mixer until the seek resolves.
                    self.staged = Some(Slot {
                        automatic,
                        revisiting,
                        ..self.prepare_bound(entry, Duration::ZERO, Some(audio), Some(authorized))
                    });
                }
            }
            Action::Skip(id) => {
                let current = self
                    .current
                    .take_if(|slot| slot.entry.id == id)
                    .ok_or(PlaybackServiceError::StaleEntry)?;
                let can_promote = self.crossfade_active.is_none()
                    && matches!(
                        &self.staged,
                        Some(Slot {
                            at,
                            phase: Phase::Ready { ticket, .. },
                            ..
                        }) if at.is_zero() && !ticket.started() && ticket.promote_as_current()
                    );
                self.crossfade_active = None;
                self.output.cancel_crossfade();
                self.remember(current.visited(self.cycle), true);
                current.stop();
                self.cancel_seek();
                self.ab_repeat = None;
                self.running = true;
                self.failed = false;
                self.current = self.take_staged().map(|slot| {
                    if let Phase::Ready { ticket, audio, .. } = &slot.phase {
                        // Promote a ready pre-buffered track directly for instant skips.
                        if can_promote && ticket.promote_as_current() {
                            return slot;
                        }
                        let replacement =
                            self.continue_slot(&slot, Duration::ZERO, Some(audio.clone()));
                        slot.cancel();
                        replacement
                    } else {
                        slot
                    }
                });
            }
            Action::Previous(id) => self.go_previous(id)?,
            Action::Stop => {
                self.stop_playback();
            }
        }
        Ok(())
    }

    fn stop_playback(&mut self) {
        self.reset();
        self.forward.retain(|item| !item.track.automatic);
        for item in &mut self.forward {
            item.track.cycle = self.cycle;
            item.priority_sequence = self.pending.priority_sequence();
        }
        self.pending.cancel_loads();
        self.played.clear();
        self.ab_repeat = None;
        self.crossfade_active = None;
        self.sleep_deadline = None;
        self.running = false;
        self.paused = false;
        self.paused_since = None;
        self.failed = false;
        self.output_watchdog.reset(self.output.callback_ticks());
        self.prune_authorized();
    }

    fn prune_authorized(&mut self) {
        if self.authorized.is_empty() {
            return;
        }
        let mut live = HashSet::new();
        if let Some(slot) = &self.current {
            live.insert(slot.entry.id);
        }
        if let Some(slot) = &self.staged {
            live.insert(slot.entry.id);
        }
        if let Some(slot) = &self.seek {
            live.insert(slot.entry.id);
        }
        for entry in self.pending.entries() {
            live.insert(entry.id);
        }
        for track in &self.previous {
            live.insert(track.entry.id);
        }
        for item in &self.forward {
            live.insert(item.track.entry.id);
        }
        self.authorized.retain(|id, _| live.contains(id));
    }

    fn remember(&mut self, track: Visited, include_in_repeat: bool) {
        if include_in_repeat && !track.automatic && track.cycle == self.cycle {
            self.played.push(track.entry.clone());
        }
        if track.started {
            Arc::make_mut(&mut self.played_history).push(track.entry.clone());
        }
        self.previous.push(track);
    }

    fn clear_previous(&mut self) {
        self.previous.clear();
        self.played_history = Arc::default();
    }

    fn go_previous(&mut self, id: Option<u64>) -> Result<(), PlaybackServiceError> {
        let current_id = |actor: &Self| actor.current.as_ref().map(|slot| slot.entry.id);
        if current_id(self) != id {
            return Err(PlaybackServiceError::StaleEntry);
        }
        if self.previous.is_empty() {
            return Err(PlaybackServiceError::NoPreviousTrack);
        }
        self.requeue_staged();
        if current_id(self) != id {
            return Err(PlaybackServiceError::StaleEntry);
        }
        self.cancel_seek();
        self.ab_repeat = None;
        if let Some(current) = self.current.take() {
            self.forward.push(Displaced {
                track: current.visited(self.cycle),
                priority_sequence: self.pending.priority_sequence(),
            });
            current.stop();
        }
        self.output.clear();
        let previous = self
            .previous
            .last()
            .expect("previous occurrence checked above");
        if let Some(auth) = self.authorized.get(&previous.entry.id) {
            auth.lease.validate()?;
        }
        let previous = self
            .previous
            .pop()
            .expect("previous occurrence checked above");
        if previous.started {
            Arc::make_mut(&mut self.played_history).pop();
        }
        if previous.cycle == self.cycle
            && self
                .played
                .last()
                .is_some_and(|entry| entry.id == previous.entry.id)
        {
            self.played.pop();
        }
        self.current = Some(self.prepare_visited(previous));
        self.running = true;
        self.failed = false;
        Ok(())
    }

    fn staged_id(&self) -> Option<u64> {
        self.staged
            .as_ref()
            .filter(|slot| !slot.automatic && slot.revisiting.is_none())
            .map(|slot| slot.entry.id)
    }

    fn defer_unstarted_radio(&mut self) {
        if self
            .staged
            .as_ref()
            .is_some_and(|slot| slot.automatic && slot.revisiting.is_none())
        {
            self.requeue_staged();
        }
        // A repeat can be preparing the same recommendation the listener already heard.
        if self.repeat_mode == RepeatMode::Track {
            return;
        }
        let Some(slot) = self
            .current
            .as_ref()
            .filter(|slot| slot.automatic && slot.revisiting.is_none())
        else {
            return;
        };
        if let Phase::Ready {
            ticket, announced, ..
        } = &slot.phase
            && (*announced || !ticket.cancel_before_output())
        {
            return;
        }
        self.requeue_staged();
        self.cancel_seek();
        self.output.clear();
        let slot = self.current.take().expect("pending recommendation");
        self.radio.return_to_front(slot.stop());
    }

    fn finish_staged(&mut self, automatic: bool, revisiting: bool) {
        if revisiting {
            self.forward.pop();
        } else if automatic {
            self.radio.pop_front();
        } else {
            self.pending.finish_reservation();
        }
    }

    fn move_queued(&mut self, id: u64, before: Option<u64>) -> Result<(), PlaybackServiceError> {
        let staged = self.staged_id();
        let contains = |id| staged == Some(id) || self.pending.contains(id);
        if !contains(id) || before.is_some_and(|anchor| !contains(anchor)) {
            return Err(PlaybackServiceError::QueueEntryUnavailable);
        }
        if before == Some(id) {
            return Ok(());
        }
        if staged.is_some_and(|staged| staged == id || before == Some(staged)) {
            self.requeue_staged();
        }
        if !self.pending.move_before(id, before) {
            return Err(PlaybackServiceError::QueueEntryUnavailable);
        }
        Ok(())
    }

    fn requeue_staged(&mut self) {
        if let Some(Slot {
            phase: Phase::Ready { ticket, .. },
            ..
        }) = &self.staged
            && !ticket.cancel_before_output()
        {
            // The mixer reached the staged recording while handling this command.
            // Collect the previous completion before changing the next entry.
            self.advance();
            return;
        }
        if let Some(staged) = self.staged.take() {
            // Clearing the mixer also removes a current source it has not reached yet.
            if let Some(Slot {
                phase: Phase::Ready { ticket, .. },
                ..
            }) = &self.current
                && ticket.started()
            {
                self.output.clear();
            }
            staged.stop();
            self.pending.release_reservation();
        }
    }

    fn take_staged(&mut self) -> Option<Slot> {
        let staged = self.staged.take()?;
        if let Phase::Ready { audio, .. } = &staged.phase {
            match audio {
                Audio::Remote(src) => {
                    src.set_head_only(false);
                    src.set_yield_to(None);
                }
                Audio::Hls(hls) => hls.set_head_only(false),
                _ => {}
            }
        }
        self.finish_staged(staged.automatic, staged.revisiting.is_some());
        if let Phase::Failed { audio } = &staged.phase {
            return Some(self.continue_slot(&staged, staged.at, audio.clone()));
        }
        Some(staged)
    }

    fn make_room_next(&mut self) {
        self.requeue_staged();
        self.defer_unstarted_radio();
        if !self.running && self.current.is_none() {
            self.radio.clear();
            self.clear_previous();
            self.running = true;
            self.paused = false;
            self.failed = false;
        }
    }

    fn prepare(&self, entry: PlaybackEntry, at: Duration, audio: Option<Audio>) -> Slot {
        self.prepare_bound(entry, at, audio, None)
    }

    fn prepare_background(&self, entry: PlaybackEntry) -> Slot {
        self.prepare_bound_with_codec(entry, Duration::ZERO, None, None, None, true)
    }

    fn continue_slot(&self, slot: &Slot, at: Duration, audio: Option<Audio>) -> Slot {
        self.continue_slot_with_codec(slot, at, audio, None)
    }

    fn continue_slot_with_codec(
        &self,
        slot: &Slot,
        at: Duration,
        audio: Option<Audio>,
        codec_override: Option<AudioCodec>,
    ) -> Slot {
        Slot {
            automatic: slot.automatic,
            revisiting: slot.revisiting,
            ..self.prepare_bound_with_codec(
                slot.entry.clone(),
                at,
                audio,
                Some(slot.authorized.clone()),
                codec_override,
                false,
            )
        }
    }

    fn prepare_bound(
        &self,
        entry: PlaybackEntry,
        at: Duration,
        audio: Option<Audio>,
        binding: Option<Option<SessionLease>>,
    ) -> Slot {
        self.prepare_bound_with_codec(entry, at, audio, binding, None, false)
    }

    fn prepare_bound_with_codec(
        &self,
        entry: PlaybackEntry,
        at: Duration,
        audio: Option<Audio>,
        binding: Option<Option<SessionLease>>,
        codec_override: Option<AudioCodec>,
        background: bool,
    ) -> Slot {
        let retry_remote = binding.is_some() && audio.is_some();
        let fallback_track_duration = entry
            .track
            .as_ref()
            .and_then(|t| t.duration_seconds)
            .filter(|&s| s > 0)
            .map(|s| Duration::from_secs(u64::from(s)));
        let id = entry.video_id.clone();
        let entry_track = entry.track.clone();
        let authorized_entry = self.authorized.get(&entry.id).cloned();
        let session_lease = authorized_entry
            .as_ref()
            .map(|item| item.lease.clone())
            .or_else(|| self.active_lease.clone());
        let session_provider = if authorized_entry.is_none() {
            self.authorized_provider.clone()
        } else {
            None
        };
        let auth_client = if authorized_entry.is_none() && session_provider.is_none() {
            self.authenticated_client.clone().filter(|client| {
                binding.as_ref().is_none_or(|binding| {
                    binding.as_ref().is_some_and(|expected| {
                        client
                            .stream_cache_scope()
                            .is_ok_and(|(_, lease)| lease.matches(expected))
                    })
                })
            })
        } else {
            None
        };
        let authorized_lease = binding.unwrap_or_else(|| {
            (authorized_entry.is_some() || session_provider.is_some())
                .then_some(session_lease)
                .flatten()
        });
        let preset_audio =
            audio.or_else(|| authorized_entry.as_ref().map(|item| item.audio.clone()));
        let loader = Arc::clone(&self.loader);
        let decoder = if background {
            Arc::clone(&self.bg_decoder)
        } else {
            Arc::clone(&self.decoder)
        };
        let format = self.output.stream_format();
        let quality = self.quality;
        let preferred_codec = codec_override.or(self.preferred_codec);
        let opus_decoder = self.opus_decoder.clone();
        let custom_opus_decoder = self.custom_opus_decoder;
        let allow_opus = opus_decoder.is_some();
        let measure_wav_loudness = self.output.normalization_enabled();
        let task_lease = authorized_lease.clone();
        let loading_cancel = LoadingCancel::default();
        let task_cancel = loading_cancel.clone();
        let task = tokio::spawn(async move {
            if let Some(lease) = &task_lease {
                lease.validate().map_err(|error| error.to_string())?;
            }
            let resolve_remote = async |preferred, allow_opus| {
                if let Some(auth) = auth_client.clone() {
                    crate::native_source::stream_with_quality_and_auth(
                        &id,
                        quality,
                        preferred,
                        allow_opus,
                        Some(auth),
                    )
                    .await
                    .map(|(source, codec, bitrate)| (Audio::Remote(source), Some(codec), bitrate))
                    .map_err(|error| error.to_string())
                } else {
                    loader(id.clone(), quality, preferred, allow_opus).await
                }
            };
            let preset_audio = match preset_audio {
                Some(Audio::Remote(ref source))
                    if source.is_refused() && codec_override.is_none() =>
                {
                    crate::native_source::enable_visionos_hls();
                    crate::native_source::invalidate_cached_video(&id);
                    crate::android_diag(&format!(
                        "prepare_bound replacing refused remote with HLS vid={id} at={at:?}"
                    ));
                    None
                }
                other => other,
            };
            let (mut audio, mut codec, mut bitrate_bps) = match preset_audio {
                Some(audio) => {
                    let (detected, bitrate) = match &audio {
                        Audio::Local(bytes) => (detect_container_codec(bytes), None),
                        Audio::Remote(source) => source.audio_format(),
                        Audio::Hls(_) => (Some(AudioCodec::Aac), None),
                        Audio::Dash(_) => (None, None),
                        Audio::BufferedOpus { bitrate_bps, .. } => {
                            (Some(AudioCodec::Opus), *bitrate_bps)
                        }
                        _ => (None, None),
                    };
                    (audio, detected, bitrate)
                }
                None => {
                    if let (Some(provider), Some(lease)) = (session_provider, task_lease.clone()) {
                        let media = provider(AuthorizedSourceRequest {
                            video_id: id.clone(),
                            lease,
                            quality,
                            preferred_codec,
                        })
                        .await?;
                        let (audio, detected) = match media {
                            AuthorizedMedia::Bytes(bytes) => {
                                let detected = detect_container_codec(&bytes);
                                (Audio::Local(bytes), detected)
                            }
                            AuthorizedMedia::LocalFile(path) => (Audio::LocalFile(path), None),
                        };
                        (audio, detected, None)
                    } else if let Some(found) = if codec_override.is_none()
                        && crate::user_sources::has_enabled()
                        && let Some(ref track) = entry_track
                    {
                        crate::user_sources::find_stream_for_track(track).await
                    } else {
                        None
                    } {
                        match found {
                            crate::user_sources::FoundUserStream::File {
                                url,
                                length,
                                duration,
                                client,
                            } => (
                                Audio::Remote(RangeSource::with_duration(
                                    client, url, length, duration,
                                )),
                                None,
                                None,
                            ),
                            crate::user_sources::FoundUserStream::Dash {
                                manifest,
                                track,
                                duration,
                                local,
                                client,
                            } => (
                                Audio::Dash(crate::dash_audio::DashSource::new(
                                    client, manifest, track, duration, local,
                                )),
                                None,
                                None,
                            ),
                        }
                    } else if let Some((cached_header, cached_bytes)) = crate::audio_cache::get(&id)
                        && (cached_header.codec == "aac" || opus_decoder.is_some())
                    {
                        crate::android_diag(&format!(
                            "audio_cache hit vid={id} codec={} len={}",
                            cached_header.codec,
                            cached_bytes.len()
                        ));
                        (
                            Audio::Local(Arc::<[u8]>::from(cached_bytes)),
                            Some(if cached_header.codec == "opus" {
                                AudioCodec::Opus
                            } else {
                                AudioCodec::Aac
                            }),
                            cached_header.bitrate_bps,
                        )
                    } else if crate::native_source::visionos_hls_enabled()
                        && codec_override.is_none()
                    {
                        tokio::time::timeout(RESOLVE_BUDGET, async {
                            match crate::native_source::stream_hls_audio(&id, auth_client.clone())
                                .await
                            {
                                Ok((hls, c, br)) => Ok((Audio::Hls(hls), Some(c), br)),
                                Err(err) => {
                                    crate::android_diag(&format!(
                                        "hls primary fallback failed vid={id}: {err}"
                                    ));
                                    resolve_remote(preferred_codec, allow_opus).await
                                }
                            }
                        })
                        .await
                        .map_err(|_| "tiempo de espera agotado al preparar el audio".to_owned())??
                    } else {
                        tokio::time::timeout(
                            RESOLVE_BUDGET,
                            resolve_remote(preferred_codec, allow_opus),
                        )
                        .await
                        .map_err(|_| "tiempo de espera agotado al preparar el audio".to_owned())??
                    }
                }
            };
            if let Audio::Hls(hls) = &audio {
                task_cancel.attach_hls(hls.clone());
                let permit = Arc::clone(&decoder)
                    .acquire_owned()
                    .await
                    .map_err(|error| error.to_string())?;
                let hls_clone = hls.clone();
                let prepared = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    PreparedStream::decode_hls(hls_clone, at, format)
                })
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
                return Ok(Loaded {
                    audio,
                    prepared: Prepared::Remote(prepared),
                    reader: None,
                    codec: Some(AudioCodec::Aac),
                    bitrate_bps,
                });
            }
            if let Audio::Dash(dash) = &audio {
                task_cancel.attach_dash(dash.clone());
                let permit = Arc::clone(&decoder)
                    .acquire_owned()
                    .await
                    .map_err(|error| error.to_string())?;
                let dash_clone = dash.clone();
                let prepared = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    PreparedStream::decode_dash(dash_clone, at, format)
                })
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
                return Ok(Loaded {
                    audio,
                    prepared: Prepared::Remote(prepared),
                    reader: None,
                    codec: None,
                    bitrate_bps: None,
                });
            }
            let mut retry = retry_remote;
            let mut first_failure = None;
            while let Audio::Remote(source) = &audio {
                task_cancel.attach_range(source.clone());
                let selected = codec.unwrap_or(AudioCodec::Aac);
                let permit = Arc::clone(&decoder)
                    .acquire_owned()
                    .await
                    .map_err(|error| error.to_string())?;
                let mut reader = source.reader();
                let guard = reader.guard();
                let length = source.len();
                let loudness_db = source.loudness_db();
                let fallback_duration = source.duration().or(fallback_track_duration);
                let opus = opus_decoder.clone();
                let result = tokio::task::spawn_blocking(move || {
                    let _permit = permit;
                    if selected == AudioCodec::Aac {
                        return PreparedStream::decode_with_duration(
                            reader,
                            length,
                            at,
                            format,
                            fallback_duration,
                        )
                        .map(|prepared| {
                            (
                                Prepared::Remote(prepared.with_loudness_db(loudness_db)),
                                None,
                            )
                        });
                    }
                    if !custom_opus_decoder {
                        return PreparedStream::decode_opus_progressive(
                            reader,
                            length,
                            at,
                            format,
                            fallback_duration,
                        )
                        .map(|prepared| {
                            (
                                Prepared::Remote(prepared.with_loudness_db(loudness_db)),
                                None,
                            )
                        });
                    }
                    let opus = opus.as_deref().ok_or(AacPlaybackError::Cancelled)?;
                    let mut bytes = Vec::with_capacity(length);
                    reader.read_to_end(&mut bytes).map_err(|error| {
                        rodio::decoder::DecoderError::IoError(error.to_string())
                    })?;
                    let prepared = PreparedOpus::decode(&bytes, opus, at, measure_wav_loudness)?;
                    Ok((Prepared::Opus(prepared), Some(Arc::<[u8]>::from(bytes))))
                })
                .await
                .map_err(|error| error.to_string())?;
                match result {
                    Ok((prepared, buffered)) => {
                        if let Some(lease) = &task_lease {
                            lease.validate().map_err(|error| error.to_string())?;
                        }
                        let (audio, reader) = if let Some(bytes) = buffered {
                            (Audio::BufferedOpus { bytes, bitrate_bps }, None)
                        } else {
                            (
                                Audio::Remote(
                                    source.clone().with_audio_format(selected, bitrate_bps),
                                ),
                                Some(guard),
                            )
                        };
                        return Ok(Loaded {
                            audio,
                            prepared,
                            reader,
                            codec: Some(selected),
                            bitrate_bps,
                        });
                    }
                    Err(AacPlaybackError::Incomplete | AacPlaybackError::Decode(_)) if retry => {
                        retry = false;
                        drop(guard);
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    Err(error) => {
                        if source.is_refused() && codec_override.is_none() {
                            crate::native_source::enable_visionos_hls();
                            crate::native_source::invalidate_cached_video(&id);
                            drop(guard);
                            if let Ok((hls, hls_codec, hls_br)) =
                                crate::native_source::stream_hls_audio(&id, auth_client.clone())
                                    .await
                            {
                                task_cancel.attach_hls(hls.clone());
                                let permit = Arc::clone(&decoder)
                                    .acquire_owned()
                                    .await
                                    .map_err(|e| e.to_string())?;
                                let hls_clone = hls.clone();
                                if let Ok(Ok(prepared)) = tokio::task::spawn_blocking(move || {
                                    let _permit = permit;
                                    PreparedStream::decode_hls(hls_clone, at, format)
                                })
                                .await
                                {
                                    crate::android_diag(&format!(
                                        "prepare_bound recovered refused seek via HLS vid={id} at={at:?}"
                                    ));
                                    return Ok(Loaded {
                                        audio: Audio::Hls(hls),
                                        prepared: Prepared::Remote(prepared),
                                        reader: None,
                                        codec: Some(hls_codec),
                                        bitrate_bps: hls_br,
                                    });
                                }
                            }
                            return Err(format!("{selected:?}: {error}"));
                        }
                        crate::android_diag(&format!(
                            "prepare_bound err vid={id} codec={selected:?} at={at:?} first={:?} err={error:?}",
                            first_failure.is_some()
                        ));
                        let detail = format!("{selected:?}: {error}");
                        if let Some(first) = first_failure {
                            return Err(format!("{first}. {detail}"));
                        }
                        let alternate = match selected {
                            AudioCodec::Aac if allow_opus => AudioCodec::Opus,
                            AudioCodec::Opus => AudioCodec::Aac,
                            _ => return Err(detail),
                        };
                        if retry_remote
                            || !matches!(
                                error,
                                AacPlaybackError::Incomplete
                                    | AacPlaybackError::Decode(_)
                                    | AacPlaybackError::Empty
                            )
                        {
                            return Err(detail);
                        }

                        // Release the reader and range worker before opening an alternative format.
                        drop(guard);
                        drop(audio);
                        if let Some(lease) = &task_lease {
                            lease.validate().map_err(|error| error.to_string())?;
                        }
                        (audio, codec, bitrate_bps) =
                            resolve_remote(Some(alternate), alternate == AudioCodec::Opus)
                                .await
                                .map_err(|error| format!("{detail}. {alternate:?}: {error}"))?;
                        if matches!(audio, Audio::Remote(_)) && codec != Some(alternate) {
                            return Err(format!(
                                "{detail}. No se encontró una fuente {alternate:?} alternativa"
                            ));
                        }
                        first_failure = Some(detail);
                    }
                }
            }
            let permit = decoder
                .acquire_owned()
                .await
                .map_err(|error| error.to_string())?;
            // Keep one shared copy for the active Android slot. A seek revalidates its
            // lease above and can reuse these bytes instead of opening the file again.
            let mut original_path = None;
            if let Audio::LocalFile(path) = &audio {
                original_path = Some(path.clone());
                let path = path.clone();
                let bytes = tokio::task::spawn_blocking(move || {
                    let metadata = std::fs::metadata(&path).map_err(|error| {
                        AacPlaybackError::Output(crate::session::LocalPlaybackError::File {
                            path: path.clone(),
                            source: error,
                        })
                    })?;
                    if metadata.len() > MAX_AUTHORIZED_FILE_BYTES {
                        return Err(AacPlaybackError::Output(
                            crate::session::LocalPlaybackError::TrackTooLarge(path),
                        ));
                    }
                    let bytes: Arc<[u8]> = std::fs::read(&path)
                        .map_err(|error| {
                            AacPlaybackError::Output(crate::session::LocalPlaybackError::File {
                                path: path.clone(),
                                source: error,
                            })
                        })?
                        .into();
                    Ok::<_, AacPlaybackError>(bytes)
                })
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
                audio = Audio::Local(bytes);
            }
            let job = match &audio {
                Audio::Local(bytes) | Audio::BufferedOpus { bytes, .. } => {
                    let bytes = Arc::clone(bytes);
                    let opus = opus_decoder.clone();
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        if is_opus_container(&bytes) {
                            let Some(decoder) = opus.as_deref() else {
                                return Err(AacPlaybackError::Decode(
                                    rodio::decoder::DecoderError::IoError(
                                        "el contenedor Opus/WebM requiere un decodificador Opus"
                                            .into(),
                                    ),
                                ));
                            };
                            return PreparedOpus::decode(&bytes, decoder, at, measure_wav_loudness)
                                .map(Prepared::Opus);
                        }
                        PreparedAac::decode_shared_with_loudness(
                            bytes,
                            at,
                            None,
                            measure_wav_loudness,
                        )
                        .map(Prepared::Local)
                    })
                }
                Audio::Remote(_) | Audio::Hls(_) | Audio::Dash(_) => {
                    unreachable!("remote audio is prepared separately")
                }
                Audio::LocalFile(_) => unreachable!("local files are loaded before decoding"),
            };
            let prepared = job
                .await
                .map_err(|error| error.to_string())?
                .map_err(|error| error.to_string())?;
            if let Some(lease) = &task_lease {
                lease.validate().map_err(|error| error.to_string())?;
            }
            if !cfg!(target_os = "android")
                && let Some(path) = original_path
            {
                audio = Audio::LocalFile(path);
            }
            Ok(Loaded {
                audio,
                prepared,
                reader: None,
                codec,
                bitrate_bps,
            })
        });
        Slot {
            entry,
            at,
            phase: Phase::Loading(task, loading_cancel),
            automatic: false,
            revisiting: None,
            authorized: authorized_lease,
        }
    }

    fn prepare_visited(&self, track: Visited) -> Slot {
        Slot {
            automatic: track.automatic,
            revisiting: Some(PreviousVisit {
                cycle: track.cycle,
                started: track.started,
            }),
            ..self.prepare(track.entry, Duration::ZERO, None)
        }
    }

    fn update_transitions(&mut self) {
        if self.paused {
            return;
        }
        // 0. Mirror grapedjuice/aeri's `go_on_elsewhere` + `AudioCmd::Improve`: when the
        // active progressive stream is refused past 1 MiB (HTTP 403) while audio is still
        // buffered, open HLS silently `IMPROVE_LEAD` (3s) ahead of the current playhead
        // without entering `Seeking` state, and swap exactly as playback reaches that spot.
        if self.seek.is_none()
            && self.improve.is_none()
            && let Some(current) = &self.current
            && self.improve_attempted_for != Some(current.entry.id)
            && let Phase::Ready {
                audio: Audio::Remote(source),
                duration,
                ..
            } = &current.phase
            && source.is_refused()
        {
            let pos = current.position();
            let enough_left = duration.is_none_or(|d| d.saturating_sub(pos) >= IMPROVE_MIN_LEFT);
            if enough_left {
                let target = duration.map_or(pos + IMPROVE_LEAD, |d| {
                    (pos + IMPROVE_LEAD).min(d.saturating_sub(Duration::from_secs(1)))
                });
                self.improve_attempted_for = Some(current.entry.id);
                crate::native_source::enable_visionos_hls();
                crate::native_source::invalidate_cached_video(&current.entry.video_id);
                let entry = current.entry.clone();
                let automatic = current.automatic;
                let revisiting = current.revisiting;
                crate::android_diag(&format!(
                    "improve HLS start vid={} pos={pos:?} target={target:?}",
                    entry.video_id
                ));
                self.improve = Some(Improve::Loading(Slot {
                    automatic,
                    revisiting,
                    ..self.prepare(entry, target, None)
                }));
                return;
            }
        }
        // 1. A–B repeat loop.
        if let Some(ab) = self.ab_repeat
            && let Some(current) = &self.current
            && let Phase::Ready {
                ticket,
                audio,
                duration,
                ..
            } = &current.phase
        {
            let pos = current.position();
            if pos >= ab.end
                && duration.is_none_or(|d| ab.start < d)
                && !ticket.try_seek_buffered(ab.start)
                && self.seek.is_none()
            {
                let entry = current.entry.clone();
                let automatic = current.automatic;
                let revisiting = current.revisiting;
                let audio = audio.clone();
                ticket.cancel_buffered_seek();
                self.seek = Some(Slot {
                    automatic,
                    revisiting,
                    ..self.prepare(entry, ab.start, Some(audio))
                });
            }
            return;
        }

        // 2. Real two-track overlapping crossfade when approaching the end of the active track.
        if !self.crossfade.is_zero()
            && self.repeat_mode != RepeatMode::Track
            && self.crossfade_active.is_none()
            && let Some(current) = &self.current
            && let Phase::Ready {
                ticket: out_ticket,
                duration: Some(duration),
                ..
            } = &current.phase
        {
            let remaining = duration.saturating_sub(current.position());
            if remaining <= self.crossfade
                && !remaining.is_zero()
                && out_ticket.started()
                && let Some(staged) = &mut self.staged
                && let Phase::Ready {
                    ticket: staged_ticket,
                    audio: staged_audio,
                    ..
                } = &mut staged.phase
                && staged_ticket.cancel_before_output()
            {
                let overlap = self.crossfade.min(remaining);
                let format = self.output.stream_format();
                let measure_wav_loudness = self.output.normalization_enabled();
                let opus = self.opus_decoder.clone();
                let xfade_ticket = match staged_audio {
                    Audio::Local(bytes) | Audio::BufferedOpus { bytes, .. } => {
                        if is_opus_container(bytes) {
                            opus.as_deref()
                                .ok_or(AacPlaybackError::Cancelled)
                                .and_then(|dec| {
                                    PreparedOpus::decode(
                                        bytes,
                                        dec,
                                        Duration::ZERO,
                                        measure_wav_loudness,
                                    )
                                })
                                .and_then(|prep| self.output.start_crossfade_opus(prep, overlap))
                        } else {
                            PreparedAac::decode_shared_with_loudness(
                                Arc::clone(bytes),
                                Duration::ZERO,
                                None,
                                measure_wav_loudness,
                            )
                            .and_then(|prep| self.output.start_crossfade_prepared(prep, overlap))
                        }
                    }
                    Audio::Remote(source) => {
                        let reader = source.reader();
                        let len = source.len();
                        let fallback_duration = source.duration();
                        let prepared = if source.audio_format().0 == Some(AudioCodec::Opus) {
                            PreparedStream::decode_opus_progressive(
                                reader,
                                len,
                                Duration::ZERO,
                                format,
                                fallback_duration,
                            )
                        } else {
                            PreparedStream::decode_with_duration(
                                reader,
                                len,
                                Duration::ZERO,
                                format,
                                fallback_duration,
                            )
                        };
                        prepared.and_then(|prep| self.output.start_crossfade_stream(prep, overlap))
                    }
                    Audio::Hls(hls) => {
                        PreparedStream::decode_hls(hls.clone(), Duration::ZERO, format)
                            .and_then(|prep| self.output.start_crossfade_stream(prep, overlap))
                    }
                    Audio::Dash(dash) => {
                        PreparedStream::decode_dash(dash.clone(), Duration::ZERO, format)
                            .and_then(|prep| self.output.start_crossfade_stream(prep, overlap))
                    }
                    Audio::LocalFile(_) => Err(AacPlaybackError::Cancelled),
                };
                if let Ok(ticket) = xfade_ticket {
                    out_ticket.set_fade_gain(1.0);
                    *staged_ticket = ticket;
                    self.crossfade_active = Some(staged.entry.id);
                }
            }
        }

        // 3. Skip trailing silence near the end of a track.
        if self.skip_silence
            && let Some(current) = &self.current
            && let Phase::Ready {
                ticket,
                duration: Some(duration),
                ..
            } = &current.phase
        {
            let channels = u64::from(self.output.stream_format().0.get());
            let silent = ticket.trailing_silence_duration(channels);
            let remaining = duration.saturating_sub(current.position());
            if silent >= SILENCE_SKIP_THRESHOLD
                && remaining <= Duration::from_secs(10)
                && ticket.started()
                && (self.staged.is_some() || self.repeat_mode != RepeatMode::Off)
            {
                let id = current.entry.id;
                let _ = self.apply(Action::Skip(id));
            }
        }
    }

    fn prepare_next(&mut self, staged: bool) -> Option<Slot> {
        if self.next_is_displaced() {
            let track = if staged {
                self.forward.last().map(|item| item.track.clone())
            } else {
                self.forward.pop().map(|item| item.track)
            };
            return track.map(|track| self.prepare_visited(track));
        }
        if self.smart_shuffle && self.repeat_mode == RepeatMode::Off && self.radio.front().is_some()
        {
            let pick_radio = self.smart_shuffle_turn || self.pending.is_empty();
            if pick_radio {
                self.smart_shuffle_turn = false;
                let entry = if staged {
                    self.radio.front().cloned()
                } else {
                    self.radio.pop_front()
                }?;
                return Some(Slot {
                    automatic: true,
                    ..if staged {
                        self.prepare_background(entry)
                    } else {
                        self.prepare(entry, Duration::ZERO, None)
                    }
                });
            }
            self.smart_shuffle_turn = true;
        }
        let manual = if staged {
            self.pending.reserve_next()
        } else {
            self.pending.pop_front()
        };
        if let Some(entry) = manual {
            self.radio.exclude(&entry.video_id);
            return Some(if staged {
                self.prepare_background(entry)
            } else {
                self.prepare(entry, Duration::ZERO, None)
            });
        }
        if self.repeat_mode != RepeatMode::Off || !self.pending.is_empty() {
            return None;
        }
        let entry = if staged {
            self.radio.front().cloned()
        } else {
            self.radio.pop_front()
        }?;
        Some(Slot {
            automatic: true,
            ..if staged {
                self.prepare_background(entry)
            } else {
                self.prepare(entry, Duration::ZERO, None)
            }
        })
    }

    fn next_is_displaced(&self) -> bool {
        self.forward.last().is_some_and(|item| {
            self.pending
                .front_priority()
                .is_none_or(|priority| priority <= item.priority_sequence)
        })
    }

    fn revalidate_staged_order(&mut self) {
        if self
            .staged
            .as_ref()
            .is_some_and(|slot| slot.revisiting.is_some())
            && !self.next_is_displaced()
        {
            self.requeue_staged();
        }
    }

    fn start_jobs(&mut self) {
        if !self.running {
            self.pending.update_shuffle();
            return;
        }
        // A playlist continuation also occupies a pending position until it resolves.
        if self.repeat_mode == RepeatMode::Queue
            && self.current.is_none()
            && self.staged.is_none()
            && self.forward.is_empty()
            && self.pending.is_empty()
        {
            if !self.played.is_empty() {
                self.cycle += 1;
            }
            self.pending.refill(self.played.drain(..));
        }
        self.pending.update_shuffle();
        let radio_active = self.repeat_mode == RepeatMode::Off;
        if self.current.is_none() {
            self.current = self.take_staged().or_else(|| self.prepare_next(false));
        }
        if self.repeat_mode != RepeatMode::Track
            && self.staged.is_none()
            && self
                .current
                .as_ref()
                .is_some_and(|slot| matches!(slot.phase, Phase::Ready { .. }))
        {
            self.staged = self.prepare_next(true);
        }
        if radio_active {
            self.radio.start(
                self.current
                    .as_ref()
                    .map(|slot| slot.entry.video_id.as_str()),
            );
        }
        if self.current.is_none()
            && self.pending.is_empty()
            && self.forward.is_empty()
            && !(radio_active && self.radio.is_loading())
        {
            self.running = false;
            self.played.clear();
        }
    }

    async fn poll_radio(&mut self) {
        let excluded = |id: &str| {
            self.current
                .as_ref()
                .is_some_and(|slot| slot.entry.video_id == id)
                || self
                    .previous
                    .iter()
                    .chain(self.forward.iter().map(|item| &item.track))
                    .map(|track| &track.entry)
                    .chain(self.pending.entries())
                    .any(|entry| entry.video_id == id)
                || self
                    .staged
                    .as_ref()
                    .is_some_and(|slot| slot.entry.video_id == id)
        };
        if let Some((seed_video_id, message)) =
            self.radio.poll(&self.channels.next_id, excluded).await
        {
            self.events.push(PlaybackServiceEvent::AutoplayFailed {
                seed_video_id,
                message,
            });
        }
    }

    fn cancel_improve(&mut self) {
        if let Some(improve) = self.improve.take() {
            improve.cancel();
        }
    }

    fn cancel_seek(&mut self) {
        self.cancel_improve();
        if let Some(seek) = self.seek.take() {
            seek.cancel();
        }
        self.seek_origin = None;
    }

    fn reset(&mut self) {
        self.cancel_seek();
        if let Some(staged) = self.staged.take() {
            staged.stop();
            self.pending.release_reservation();
        }
        self.output.clear();
        if let Some(current) = self.current.take() {
            current.stop();
        }
        self.radio.clear();
        self.clear_previous();
        self.recovered_entry = None;
        self.recovery_count = 0;
        self.recovery_origin = None;
        self.improve_attempted_for = None;
    }

    fn update_output_pause(&self) {
        self.output.set_paused(self.paused);
    }

    fn advance(&mut self) {
        while let Some(Slot {
            entry,
            at,
            automatic,
            revisiting,
            phase:
                Phase::Ready {
                    ticket,
                    announced,
                    audio,
                    ..
                },
            ..
        }) = &mut self.current
        {
            // The old segment can reach EOF while its replacement is still being decoded.
            // Keep its completion available in case the requested seek fails.
            let result = if self.seek.is_some() {
                None
            } else {
                ticket.try_finish()
            };
            if ticket.started() && !*announced {
                *announced = true;
                self.events
                    .push(PlaybackServiceEvent::Started(entry.clone()));
            }
            if let Some(origin) = self.recovery_origin
                && ticket.started()
                && self.recovered_entry == Some(entry.id)
                && at.saturating_add(ticket.elapsed())
                    >= origin.saturating_add(RECOVERY_RESET_AFTER)
            {
                self.recovered_entry = None;
                self.recovery_count = 0;
                self.recovery_origin = None;
            }
            let Some(result) = result else {
                break;
            };
            let entry = entry.clone();
            let automatic = *automatic;
            let previous_visit = PreviousVisit {
                cycle: revisiting.map_or(self.cycle, |visit| visit.cycle),
                started: *announced || revisiting.is_some_and(|visit| visit.started),
            };
            let repeated = match result {
                Ok(_) => {
                    self.events
                        .push(PlaybackServiceEvent::Finished(entry.clone()));
                    if self.repeat_mode == RepeatMode::Track {
                        Some((entry, audio.clone()))
                    } else {
                        self.remember(
                            Visited {
                                entry,
                                automatic,
                                cycle: previous_visit.cycle,
                                started: previous_visit.started,
                            },
                            true,
                        );
                        None
                    }
                }
                Err(error) => {
                    self.recover_playback(error);
                    break;
                }
            };
            self.cancel_seek();
            self.crossfade_active = None;
            if let Some((entry, audio)) = repeated {
                let binding = self.current.as_ref().map(|slot| slot.authorized.clone());
                self.current = Some(Slot {
                    automatic,
                    revisiting: Some(previous_visit),
                    ..self.prepare_bound(entry, Duration::ZERO, Some(audio), binding)
                });
                break;
            }
            self.current = self.take_staged();
        }
    }

    fn ensure_output(&mut self) -> bool {
        if !self.output_released {
            return true;
        }
        match self.reopen_output() {
            Ok(reopened) => {
                self.suspend_current_slot();
                self.output = reopened;
                self.output_released = false;
                self.output_watchdog.reset(self.output.callback_ticks());
                crate::android_diag("output reopened after idle pause");
                true
            }
            Err(error) => {
                self.report_error(
                    self.current.as_ref().map(|slot| slot.entry.clone()),
                    error.to_string(),
                );
                self.paused = true;
                self.paused_since.get_or_insert_with(Instant::now);
                false
            }
        }
    }

    fn suspend_current_slot(&mut self) {
        self.cancel_seek();
        if let Some(staged) = self.staged.take() {
            staged.stop();
            self.pending.release_reservation();
        }
        self.output.clear();
        if let Some(slot) = self.current.take() {
            let pos = slot.position();
            let Slot {
                entry,
                automatic,
                revisiting,
                authorized,
                phase,
                ..
            } = slot;
            let phase = match phase {
                Phase::Ready {
                    ticket,
                    audio,
                    duration,
                    loudness_lufs,
                    codec,
                    bitrate_bps,
                    announced,
                    ..
                } => {
                    let keep_audio = local_audio_for_suspend(&audio);
                    match &audio {
                        Audio::Remote(src) => src.cancel(),
                        Audio::Hls(src) => src.cancel(),
                        Audio::Dash(src) => src.cancel(),
                        _ => {}
                    }
                    ticket.cancel();
                    Phase::Suspended {
                        audio: keep_audio,
                        duration,
                        loudness_lufs,
                        codec,
                        bitrate_bps,
                        announced,
                    }
                }
                Phase::Loading(job, cancel) => {
                    cancel.cancel();
                    job.abort();
                    Phase::Suspended {
                        audio: None,
                        duration: None,
                        loudness_lufs: LoudnessBits::default(),
                        codec: None,
                        bitrate_bps: None,
                        announced: false,
                    }
                }
                other @ (Phase::Failed { .. } | Phase::Suspended { .. }) => other,
            };
            self.current = Some(Slot {
                entry,
                at: pos,
                phase,
                automatic,
                revisiting,
                authorized,
            });
        }
    }

    fn suspend_output_if_idle(&mut self) {
        if self.output_released || !self.output.has_device() {
            return;
        }
        if !self
            .paused_since
            .is_some_and(|since| since.elapsed() >= IDLE_DEVICE_RELEASE_AFTER)
        {
            return;
        }
        self.suspend_current_slot();
        self.output.release_device();
        self.output_released = true;
        self.output_watchdog.reset(0);
        crate::android_diag("output released after idle pause");
    }

    fn handle_output_failure(&mut self, reason: &str, force_pause: bool) {
        if !force_pause {
            let resume_slot = self.current.as_ref().map(|slot| {
                let local = match &slot.phase {
                    Phase::Ready { audio, .. } => local_audio_for_suspend(audio),
                    Phase::Suspended { audio, .. } | Phase::Failed { audio } => {
                        audio.as_ref().and_then(local_audio_for_suspend)
                    }
                    Phase::Loading(_, _) => None,
                };
                (
                    slot.entry.clone(),
                    slot.position(),
                    !self.paused,
                    local,
                    slot.automatic,
                    slot.revisiting,
                    slot.authorized.clone(),
                )
            });
            if let Ok(reopened) = self.reopen_output() {
                self.output = reopened;
                self.output_released = false;
                self.output_watchdog.reset(self.output.callback_ticks());
                if let Some((entry, pos, was_playing, local, automatic, revisiting, authorized)) =
                    resume_slot
                {
                    self.cancel_seek();
                    if let Some(staged) = self.staged.take() {
                        staged.stop();
                        self.pending.release_reservation();
                    }
                    if let Some(prev) = self.current.take() {
                        prev.stop();
                    }
                    self.current = Some(Slot {
                        automatic,
                        revisiting,
                        ..self.prepare_bound(entry, pos, local, authorized.map(Some))
                    });
                    self.running = was_playing;
                    self.paused = !was_playing;
                    self.paused_since = if was_playing {
                        None
                    } else {
                        Some(Instant::now())
                    };
                }
                return;
            }
        }
        self.report_error(
            self.current.as_ref().map(|slot| slot.entry.clone()),
            reason.to_owned(),
        );
        self.suspend_current_slot();
        self.output.release_device();
        self.output_released = true;
        self.output_watchdog.reset(0);
        self.paused = true;
        self.paused_since = Some(Instant::now());
    }

    fn reopen_output(&self) -> Result<AacQueue, AacPlaybackError> {
        let reopened = AacQueue::open_default()?;
        let _ = reopened.set_volume(self.output.volume().linear());
        let _ = reopened.set_playback_speed(self.output.playback_speed().rate());
        reopened.set_preserve_pitch(self.output.preserves_pitch());
        reopened.set_pitch_semitones(self.output.pitch_semitones());
        reopened.set_normalization(self.output.normalization_enabled());
        let _ = reopened.set_equalizer_10(self.output.equalizer_10().settings());
        let _ = reopened.set_equalizer_preset(self.output.equalizer_preset());
        reopened.set_paused(self.paused);
        Ok(reopened)
    }

    fn recover_playback(&mut self, error: AacPlaybackError) {
        let Some(mut slot) = self.current.take() else {
            return;
        };
        let position = slot.position();
        let Phase::Ready {
            audio, duration, ..
        } = &slot.phase
        else {
            unreachable!("only a ready track can report a completion");
        };
        let audio = audio.clone();
        let position = if duration.is_some_and(|duration| position >= duration) {
            slot.at
        } else {
            position
        };
        let visit = slot.visited(self.cycle);
        if visit.started {
            slot.revisiting = Some(PreviousVisit {
                cycle: visit.cycle,
                started: true,
            });
        }
        self.crossfade_active = None;
        self.output.cancel_crossfade();
        if let Some(staged) = self.staged.take() {
            staged.stop();
            self.pending.release_reservation();
        }
        if self.recovered_entry != Some(slot.entry.id) {
            self.recovered_entry = Some(slot.entry.id);
            self.recovery_count = 0;
            self.recovery_origin = None;
        }
        let remote_refused = matches!(&audio, Audio::Remote(source) if source.is_refused());
        if remote_refused {
            // Fresh visionOS file URLs returned 403 past all retries (YouTube's 1 MiB
            // cutoff experiment). Switch the entire session to HLS `itag 234`!
            crate::native_source::enable_visionos_hls();
        }
        let is_recoverable_remote =
            matches!(audio, Audio::Remote(_) | Audio::Hls(_) | Audio::Dash(_));
        if matches!(
            error,
            AacPlaybackError::Incomplete | AacPlaybackError::Decode(_)
        ) && is_recoverable_remote
            && self.recovery_count < MAX_RECOVERY_ATTEMPTS
        {
            self.recovery_count += 1;
            self.recovery_origin = Some(position);
            // Drop any cached URL for this track so recovery never reuses a throttled/broken URL.
            crate::native_source::invalidate_cached_video(&slot.entry.video_id);
            // If YouTube refused the progressive file (403), prefer HLS (codec_override = None).
            // Otherwise on repeated mid-stream cutoffs, switch codecs (AAC <-> Opus) when supported.
            let codec_override = if !remote_refused
                && !crate::native_source::visionos_hls_enabled()
                && self.recovery_count >= 2
                && self.opus_decoder.is_some()
            {
                match &audio {
                    Audio::Remote(source) => match source.audio_format().0 {
                        Some(AudioCodec::Aac) => Some(AudioCodec::Opus),
                        Some(AudioCodec::Opus) => Some(AudioCodec::Aac),
                        None => None,
                    },
                    _ => None,
                }
            } else {
                None
            };
            crate::android_diag(&format!(
                "recover_playback id={} vid={} pos={position:?} attempt={}/{} refused={remote_refused} hls={} override={codec_override:?} err={error:?}",
                slot.entry.id,
                slot.entry.video_id,
                self.recovery_count,
                MAX_RECOVERY_ATTEMPTS,
                crate::native_source::visionos_hls_enabled()
            ));
            self.current =
                Some(self.continue_slot_with_codec(&slot, position, None, codec_override));
        } else {
            let entry = slot.entry.clone();
            let has_next =
                !self.pending.is_empty() || !self.forward.is_empty() || self.radio.enabled();
            if has_next {
                // Report the broken track and keep the queue moving instead of freezing playback.
                crate::android_diag(&format!(
                    "skipping failed track id={} vid={} pos={position:?} err={error:?}",
                    entry.id, entry.video_id
                ));
                self.remember(visit, true);
                self.events.push(PlaybackServiceEvent::Failed {
                    entry: Some(entry),
                    message: error.to_string(),
                });
                self.recovered_entry = None;
                self.recovery_count = 0;
                self.recovery_origin = None;
                self.current = None;
            } else {
                self.running = false;
                slot.at = position;
                slot.phase = Phase::Failed { audio: Some(audio) };
                self.current = Some(slot);
                self.report_error(Some(entry), error.to_string());
            }
        }
    }

    fn install(
        &self,
        entry: PlaybackEntry,
        at: Duration,
        loaded: Loaded,
        announced: bool,
        authorized: Option<SessionLease>,
    ) -> Result<Slot, AacPlaybackError> {
        self.install_after(entry, at, loaded, announced, authorized, None)
    }

    fn install_after(
        &self,
        entry: PlaybackEntry,
        at: Duration,
        loaded: Loaded,
        announced: bool,
        authorized: Option<SessionLease>,
        previous: Option<&QueuedAac>,
    ) -> Result<Slot, AacPlaybackError> {
        let (duration, loudness_lufs, ticket) = match loaded.prepared {
            Prepared::Remote(prepared) => (
                prepared.duration(),
                LoudnessBits::from_option(prepared.loudness_lufs()),
                if let Some(previous) = previous {
                    self.output.enqueue_stream_after(prepared, Some(previous))?
                } else {
                    self.output.enqueue_stream(prepared)?
                },
            ),
            Prepared::Local(prepared) => {
                let lufs = LoudnessBits::from_option(prepared.loudness_lufs());
                let duration = prepared.duration();
                let ticket = if let Some(previous) = previous {
                    self.output.enqueue_after(prepared, Some(previous))?
                } else {
                    self.output.enqueue(prepared)?
                };
                (duration, lufs, ticket)
            }
            Prepared::Opus(prepared) => {
                let lufs = LoudnessBits::from_option(prepared.loudness_lufs());
                (
                    prepared.duration(),
                    lufs,
                    if let Some(previous) = previous {
                        self.output.enqueue_opus_after(prepared, Some(previous))?
                    } else {
                        self.output.enqueue_opus(prepared)?
                    },
                )
            }
        };
        Ok(Slot {
            entry,
            at,
            automatic: false,
            revisiting: None,
            authorized,
            phase: Phase::Ready {
                ticket,
                audio: loaded.audio,
                duration,
                loudness_lufs,
                codec: loaded.codec,
                bitrate_bps: loaded.bitrate_bps,
                announced,
                _reader: loaded.reader,
            },
        })
    }

    async fn complete_slot(&mut self, slot: Option<Slot>, prefetch: bool) -> Option<Slot> {
        let slot = slot?;
        if !matches!(&slot.phase, Phase::Loading(job, _) if job.is_finished()) {
            return Some(slot);
        }
        let Slot {
            entry,
            at,
            automatic,
            revisiting,
            authorized,
            phase: Phase::Loading(job, _),
        } = slot
        else {
            unreachable!()
        };
        let loaded = match job.await {
            Ok(result) => result,
            Err(error) => Err(error.to_string()),
        };
        let loaded = loaded.and_then(|loaded| {
            if let Some(lease) = &authorized {
                lease.validate().map_err(|error| error.to_string())?;
            }
            Ok(loaded)
        });
        let previous = if prefetch {
            self.current.as_ref().and_then(|slot| match &slot.phase {
                Phase::Ready { ticket, .. } => Some(ticket),
                _ => None,
            })
        } else {
            None
        };
        let audio = loaded.as_ref().ok().map(|loaded| loaded.audio.clone());
        if let Some(audio_ref) = &audio {
            match audio_ref {
                Audio::Remote(src) => {
                    src.set_head_only(prefetch);
                    if prefetch {
                        let yield_target = self.current.as_ref().and_then(|s| match &s.phase {
                            Phase::Ready {
                                audio: Audio::Remote(cur),
                                ..
                            } => Some(cur.clone()),
                            _ => None,
                        });
                        src.set_yield_to(yield_target);
                        if !at.is_zero() {
                            let warm = src.clone();
                            tokio::task::spawn_blocking(move || {
                                let _ = warm.warm_at(at);
                            });
                        }
                    } else {
                        src.set_yield_to(None);
                    }
                }
                Audio::Hls(hls) => hls.set_head_only(prefetch),
                _ => {}
            }
        }
        match loaded.and_then(|loaded| {
            self.install_after(
                entry.clone(),
                at,
                loaded,
                false,
                authorized.clone(),
                previous,
            )
            .map_err(|error| error.to_string())
        }) {
            Ok(slot) => {
                if !prefetch {
                    self.failed = false;
                }
                Some(Slot {
                    automatic,
                    revisiting,
                    ..slot
                })
            }
            Err(message) => {
                if prefetch {
                    self.events.push(PlaybackServiceEvent::PrefetchFailed {
                        entry: entry.clone(),
                        message,
                    });
                } else {
                    self.running = false;
                    self.failed_position = at;
                    self.failed = true;
                    self.events.push(PlaybackServiceEvent::Failed {
                        entry: Some(entry.clone()),
                        message,
                    });
                }
                Some(Slot {
                    entry,
                    at,
                    phase: Phase::Failed { audio },
                    automatic,
                    revisiting,
                    authorized,
                })
            }
        }
    }

    async fn complete_seek(&mut self) {
        if !matches!(&self.seek, Some(Slot { phase: Phase::Loading(job, _), .. }) if job.is_finished())
        {
            return;
        }
        let Some(Slot {
            entry,
            at,
            automatic,
            revisiting,
            authorized,
            phase: Phase::Loading(job, _),
        }) = self.seek.take()
        else {
            unreachable!()
        };
        let origin = self.seek_origin.take();
        let Some(Slot {
            entry: current,
            phase: Phase::Ready { announced, .. },
            ..
        }) = &self.current
        else {
            return;
        };
        if current.id != entry.id {
            return;
        }
        let announced = *announced;
        let prepared = job
            .await
            .map_err(|error| error.to_string())
            .and_then(|result| result)
            .and_then(|loaded| {
                if let Some(lease) = &authorized {
                    lease.validate().map_err(|error| error.to_string())?;
                }
                Ok(loaded)
            });
        match prepared.and_then(|loaded| {
            self.install(entry.clone(), at, loaded, announced, authorized.clone())
                .map_err(|error| error.to_string())
        }) {
            Ok(slot) => {
                self.recovered_entry = None;
                self.recovery_count = 0;
                self.recovery_origin = None;
                if let Some(current) = self.current.replace(Slot {
                    automatic,
                    revisiting,
                    ..slot
                }) {
                    current.cancel();
                }
            }
            Err(message) => {
                self.events.push(PlaybackServiceEvent::SeekFailed {
                    entry,
                    position: at,
                    message,
                });
                self.recover_after_failed_seek(origin);
            }
        }
    }

    /// Completes a silent background stream replacement (`AudioCmd::Improve` equivalent).
    /// Prepares HLS `IMPROVE_LEAD` (3s) ahead of the playhead, aligns it by audio content
    /// strictly from memory (`improve_align`), and swaps seamlessly with a micro-fade-in.
    async fn complete_improve(&mut self) {
        if let Some(Improve::Loading(Slot {
            phase: Phase::Loading(job, _),
            ..
        })) = &self.improve
            && job.is_finished()
        {
            let Some(Improve::Loading(Slot {
                entry,
                at,
                automatic,
                revisiting,
                authorized,
                phase: Phase::Loading(job, _),
            })) = self.improve.take()
            else {
                unreachable!()
            };
            let prepared = job
                .await
                .map_err(|error| error.to_string())
                .and_then(|result| result)
                .and_then(|loaded| {
                    if let Some(lease) = &authorized {
                        lease.validate().map_err(|error| error.to_string())?;
                    }
                    Ok(loaded)
                });
            match prepared {
                Ok(loaded) if matches!(loaded.audio, Audio::Hls(_)) => {
                    self.improve = Some(Improve::Ready {
                        entry,
                        at,
                        automatic,
                        revisiting,
                        authorized,
                        loaded,
                        align_tries: 0,
                        aligned: false,
                        next_align_at: at.saturating_sub(Duration::from_secs(2)),
                    });
                }
                Ok(loaded) => {
                    // Never replace a refused progressive stream with another progressive stream.
                    match loaded.audio {
                        Audio::Remote(src) => src.cancel(),
                        Audio::Hls(hls) => hls.cancel(),
                        Audio::Dash(dash) => dash.cancel(),
                        _ => {}
                    }
                    crate::android_diag(&format!(
                        "improve HLS skipped non-HLS fallback vid={} at={at:?}",
                        entry.video_id
                    ));
                    return;
                }
                Err(message) => {
                    crate::android_diag(&format!(
                        "improve HLS failed vid={} at={at:?}: {message}",
                        entry.video_id
                    ));
                    return;
                }
            }
        }
        if let Some(Improve::Aligning { job, .. }) = &self.improve
            && job.is_finished()
        {
            let Some(Improve::Aligning {
                entry,
                at,
                automatic,
                revisiting,
                authorized,
                mut loaded,
                mut align_tries,
                job,
            }) = self.improve.take()
            else {
                unreachable!()
            };
            let pos = self.current.as_ref().map_or(at, Slot::position);
            match job.await {
                Ok(Ok(offset_s)) => {
                    crate::android_diag(&format!(
                        "improve HLS aligned vid={} offset={:+.1}ms at={at:?}",
                        entry.video_id,
                        offset_s * 1000.0
                    ));
                    if offset_s.abs() > 0.002
                        && let Audio::Hls(ref hls) = loaded.audio
                    {
                        let aligned_at =
                            Duration::from_secs_f64((at.as_secs_f64() + offset_s).max(0.0));
                        let format = self.output.stream_format();
                        let hls_clone = hls.clone();
                        if let Ok(Ok(realigned)) = tokio::task::spawn_blocking(move || {
                            PreparedStream::decode_hls(hls_clone, aligned_at, format)
                        })
                        .await
                        {
                            loaded.prepared = Prepared::Remote(realigned);
                        }
                    }
                    self.improve = Some(Improve::Ready {
                        entry,
                        at,
                        automatic,
                        revisiting,
                        authorized,
                        loaded,
                        align_tries,
                        aligned: true,
                        next_align_at: at,
                    });
                }
                Ok(Err(crate::improve_align::Unsure::Never(why))) => {
                    crate::android_diag(&format!(
                        "improve HLS align rejected vid={}: {why}",
                        entry.video_id
                    ));
                    if let Audio::Hls(hls) = loaded.audio {
                        hls.cancel();
                    }
                    return;
                }
                Ok(Err(crate::improve_align::Unsure::Here(why))) => {
                    align_tries = align_tries.saturating_add(1);
                    let exhausted = align_tries >= IMPROVE_ALIGN_TRIES || pos >= at;
                    crate::android_diag(&format!(
                        "improve HLS align retry={align_tries}/{IMPROVE_ALIGN_TRIES} vid={}: {why}",
                        entry.video_id
                    ));
                    self.improve = Some(Improve::Ready {
                        entry,
                        at,
                        automatic,
                        revisiting,
                        authorized,
                        loaded,
                        align_tries,
                        aligned: exhausted,
                        next_align_at: pos.saturating_add(IMPROVE_ALIGN_NEXT),
                    });
                }
                Err(_) => {
                    self.improve = Some(Improve::Ready {
                        entry,
                        at,
                        automatic,
                        revisiting,
                        authorized,
                        loaded,
                        align_tries,
                        aligned: true,
                        next_align_at: at,
                    });
                }
            }
        }
        let action = match (&self.improve, &self.current) {
            (
                Some(Improve::Ready {
                    entry,
                    at,
                    loaded,
                    aligned,
                    next_align_at,
                    ..
                }),
                Some(current),
            ) if self.seek.is_none()
                && current.entry.id == entry.id
                && matches!(
                    current.phase,
                    Phase::Ready {
                        audio: Audio::Remote(_),
                        ..
                    }
                ) =>
            {
                let pos = current.position();
                let in_hand_ready = match &loaded.audio {
                    Audio::Hls(hls) => {
                        hls.buffered_ahead_secs(*at) >= IMPROVE_IN_HAND_SECS || pos >= *at
                    }
                    _ => true,
                };
                if !in_hand_ready {
                    None
                } else if !*aligned && pos >= *next_align_at {
                    let old_range = match &current.phase {
                        Phase::Ready {
                            audio: Audio::Remote(src),
                            ..
                        } => Some(src.clone()),
                        _ => None,
                    };
                    old_range.map(|src| (false, src))
                } else if *aligned && pos.saturating_add(UPDATE_EVERY) >= *at {
                    match &current.phase {
                        Phase::Ready {
                            audio: Audio::Remote(src),
                            ..
                        } => Some((true, src.clone())),
                        _ => None,
                    }
                } else {
                    None
                }
            }
            (Some(Improve::Ready { .. }), _) => {
                self.cancel_improve();
                return;
            }
            (Some(Improve::Aligning { entry, .. }), Some(current))
                if current.entry.id != entry.id
                    || !matches!(
                        current.phase,
                        Phase::Ready {
                            audio: Audio::Remote(_),
                            ..
                        }
                    ) =>
            {
                self.cancel_improve();
                return;
            }
            (Some(Improve::Aligning { .. }), None) => {
                self.cancel_improve();
                return;
            }
            _ => return,
        };
        let Some((do_swap, old_range)) = action else {
            return;
        };
        if !do_swap {
            let Some(Improve::Ready {
                entry,
                at,
                automatic,
                revisiting,
                authorized,
                loaded,
                align_tries,
                ..
            }) = self.improve.take()
            else {
                unreachable!()
            };
            let Audio::Hls(ref hls) = loaded.audio else {
                unreachable!()
            };
            let hls_clone = hls.clone();
            let job = tokio::task::spawn_blocking(move || {
                crate::improve_align::offset_range_to_hls(&old_range, &hls_clone, at)
            });
            self.improve = Some(Improve::Aligning {
                entry,
                at,
                automatic,
                revisiting,
                authorized,
                loaded,
                align_tries,
                job,
            });
            return;
        }
        let Some(Improve::Ready {
            entry,
            at,
            automatic,
            revisiting,
            authorized,
            loaded,
            ..
        }) = self.improve.take()
        else {
            unreachable!()
        };
        let announced = matches!(
            &self.current,
            Some(Slot {
                phase: Phase::Ready {
                    announced: true,
                    ..
                },
                ..
            })
        );
        match self.install(entry.clone(), at, loaded, announced, authorized) {
            Ok(slot) => {
                if let Phase::Ready { ticket, .. } = &slot.phase {
                    let rate = self.output.stream_format().1.get();
                    ticket.start_micro_fade_in(IMPROVE_FADE_MS, rate);
                }
                crate::android_diag(&format!(
                    "improve HLS swapped seamlessly vid={} at={at:?}",
                    entry.video_id
                ));
                self.recovered_entry = None;
                self.recovery_count = 0;
                self.recovery_origin = None;
                if let Some(current) = self.current.replace(Slot {
                    automatic,
                    revisiting,
                    ..slot
                }) {
                    current.cancel();
                }
            }
            Err(error) => {
                crate::android_diag(&format!(
                    "improve HLS install err vid={} at={at:?}: {error}",
                    entry.video_id
                ));
            }
        }
    }

    fn recover_after_failed_seek(&mut self, origin: Option<Duration>) {
        let Some(current) = &mut self.current else {
            return;
        };
        let position = current.position();
        let Phase::Ready {
            ticket,
            audio,
            duration,
            ..
        } = &mut current.phase
        else {
            return;
        };
        let Some(end) = ticket.try_finish() else {
            return;
        };
        let position = if end.is_ok() || duration.is_some_and(|duration| position >= duration) {
            origin.unwrap_or(current.at)
        } else {
            position
        };
        let audio = audio.clone();
        let replacement = self.continue_slot(self.current.as_ref().unwrap(), position, Some(audio));
        if let Some(current) = self.current.replace(replacement) {
            current.cancel();
        }
    }
    fn report_error(&mut self, entry: Option<PlaybackEntry>, message: String) {
        self.failed_position = self.current.as_ref().map_or(Duration::ZERO, Slot::position);
        self.failed = true;
        self.events
            .push(PlaybackServiceEvent::Failed { entry, message });
    }

    fn publish(&mut self) {
        let normalization_enabled = self.output.normalization_enabled();
        let mut snapshot = PlaybackServiceSnapshot {
            volume: self.output.volume(),
            speed: self.output.playback_speed(),
            preserve_pitch: self.output.preserves_pitch(),
            pitch_semitones: self.output.pitch_semitones(),
            equalizer: self.output.equalizer(),
            equalizer_10: self.output.equalizer_10(),
            equalizer_preset: self.output.equalizer_preset(),
            normalization_enabled,
            quality: self.quality,
            preferred_codec: self.preferred_codec,
            crossfade: self.crossfade,
            skip_silence: self.skip_silence,
            ab_repeat: self.ab_repeat,
            smart_shuffle: self.smart_shuffle,
            sleep_deadline: self.sleep_deadline,
            repeat_mode: self.repeat_mode,
            shuffle: self.pending.shuffle_enabled(),
            shuffle_preparing: self.running && self.pending.shuffle_preparing(),
            played: Arc::clone(&self.played_history),
            queue: self
                .staged
                .iter()
                .filter(|slot| !slot.automatic && slot.revisiting.is_none())
                .map(|slot| &slot.entry)
                .chain(self.pending.entries())
                .cloned()
                .collect(),
            autoplay: self.radio.enabled(),
            autoplay_queue: self.radio.entries().cloned().collect(),
            autoplay_loading: self.radio.is_loading(),
            radio_chips: self.radio.chips(),
            active_radio_mix: self.radio.active_mix(),
            can_go_previous: !self.previous.is_empty(),
            pending_playlists: self.pending.playlist_ids().map(str::to_owned).collect(),
            ..PlaybackServiceSnapshot::default()
        };
        let mut queued = snapshot.queue.iter().peekable();
        for item in self.forward.iter().rev() {
            while queued.peek().is_some_and(|entry| {
                self.pending
                    .priority_of(entry.id)
                    .is_some_and(|priority| priority > item.priority_sequence)
            }) {
                snapshot.up_next.extend(queued.next().cloned());
            }
            snapshot.up_next.push(item.track.entry.clone());
        }
        snapshot.up_next.extend(queued.cloned());
        if self.repeat_mode == RepeatMode::Off {
            snapshot
                .up_next
                .extend(snapshot.autoplay_queue.iter().cloned());
        }
        if let Some(slot) = &self.current {
            snapshot.current = Some(slot.entry.clone());
            snapshot.current_authorized = slot.authorized.is_some();
            snapshot.position = slot.at;
            snapshot.state = PlaybackServiceState::Loading;
            if let Phase::Ready {
                ticket,
                audio,
                duration,
                loudness_lufs,
                codec,
                bitrate_bps,
                ..
            } = &slot.phase
            {
                snapshot.waveform = ticket.waveform();
                snapshot.local_audio = Some(matches!(audio, Audio::Local(_) | Audio::LocalFile(_)));
                snapshot.duration = *duration;
                snapshot.active_codec = *codec;
                snapshot.active_bitrate_bps = *bitrate_bps;
                if normalization_enabled {
                    let effective = loudness_lufs.lufs().or_else(|| ticket.live_loudness_lufs());
                    snapshot.loudness_lufs = LoudnessBits::from_option(effective);
                }
                snapshot.position = snapshot.position.saturating_add(ticket.elapsed());
                if let Some(duration) = duration {
                    snapshot.position = snapshot.position.min(*duration);
                }
                if ticket.started() {
                    snapshot.state = PlaybackServiceState::Playing;
                }
            } else if let Phase::Suspended {
                audio,
                duration,
                loudness_lufs,
                codec,
                bitrate_bps,
                ..
            } = &slot.phase
            {
                snapshot.local_audio = audio
                    .as_ref()
                    .map(|a| matches!(a, Audio::Local(_) | Audio::LocalFile(_)));
                snapshot.duration = *duration;
                snapshot.active_codec = *codec;
                snapshot.active_bitrate_bps = *bitrate_bps;
                if normalization_enabled {
                    snapshot.loudness_lufs = *loudness_lufs;
                }
                if let Some(duration) = duration {
                    snapshot.position = snapshot.position.min(*duration);
                }
                snapshot.state = PlaybackServiceState::Paused;
            }
            if matches!(slot.phase, Phase::Failed { .. }) {
                snapshot.state = PlaybackServiceState::Failed;
            } else if self.paused {
                snapshot.state = PlaybackServiceState::Paused;
            } else if self.seek.is_some() {
                snapshot.state = PlaybackServiceState::Seeking;
            }
        } else if self.running && (!self.pending.is_empty() || self.radio.is_loading()) {
            snapshot.state = if self.paused {
                PlaybackServiceState::Paused
            } else {
                PlaybackServiceState::Loading
            };
        } else if self.failed {
            snapshot.state = PlaybackServiceState::Failed;
            snapshot.position = self.failed_position;
        }
        self.channels.snapshots.send_if_modified(|published| {
            if *published == snapshot {
                return false;
            }
            *published = snapshot;
            true
        });
        for event in self.events.drain(..) {
            let _ = self.channels.events.send(event);
        }
    }
}

#[cfg(test)]
#[path = "playback_service_tests.rs"]
mod tests;
