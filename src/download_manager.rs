//! Cross-platform asynchronous download manager built on Tokio.
//!
//! Features:
//! - Configurable concurrency via Tokio `Semaphore` (reuses host runtime)
//! - Incremental HTTP `Range` downloads directly to `.part` files (minimal RAM)
//! - Strict `Content-Length` / `Content-Range` validation and truncation detection
//! - Identity verification (`ETag` / `Last-Modified` / `total_bytes`) before resuming
//! - Exponential backoff retries and expired URL refresh (`403`/`410`)
//! - Atomic persistence of queue state (`downloads.json`) for crash recovery
//! - Duplicate prevention, pause/resume/cancel/retry/remove, live progress/speed/ETA

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, broadcast, watch};

use crate::offline_media::{OfflineMediaError, OfflineMediaItem, OfflineMediaStore};
#[cfg(feature = "native-youtube")]
use crate::AuthenticatedClient;
#[cfg(feature = "native-youtube")]
use crate::native_source::{AudioCodec, AudioQuality};

#[cfg(feature = "native-youtube")]
type UrlRefresherSlot = Option<crate::native_range::UrlRefresher>;
#[cfg(not(feature = "native-youtube"))]
type UrlRefresherSlot = ();

#[cfg(feature = "native-youtube")]
async fn try_refresh_url(refresher: &UrlRefresherSlot) -> Option<Url> {
    if let Some(refresh) = refresher {
        refresh(io::ErrorKind::PermissionDenied).await
    } else {
        None
    }
}

#[cfg(not(feature = "native-youtube"))]
async fn try_refresh_url(_refresher: &UrlRefresherSlot) -> Option<Url> {
    None
}

const STATE_FILE: &str = "downloads.json";
const MAX_STATE_BYTES: u64 = 8 * 1024 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(150);

/// Lifecycle state of a managed download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum DownloadState {
    Queued,
    Resolving,
    Downloading,
    Paused,
    Retrying,
    Verifying,
    Completed,
    Failed,
    Cancelled,
}

impl DownloadState {
    fn is_active(self) -> bool {
        matches!(
            self,
            Self::Queued | Self::Resolving | Self::Downloading | Self::Retrying | Self::Verifying
        )
    }
}

/// Source description for a download request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DownloadSource {
    DirectUrl {
        url: String,
    },
    #[cfg(feature = "native-youtube")]
    YouTubeMusic {
        video_id: String,
        #[serde(default)]
        quality: AudioQuality,
        #[serde(default)]
        preferred_codec: Option<AudioCodec>,
        #[serde(default = "default_true")]
        allow_opus: bool,
    },
}

#[cfg(feature = "native-youtube")]
fn default_true() -> bool {
    true
}

/// Input parameters for enqueueing a download.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRequest {
    pub media_id: String,
    pub source: DownloadSource,
    pub title: Option<String>,
    pub automatic: bool,
}

impl DownloadRequest {
    pub fn direct_url(media_id: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            media_id: media_id.into(),
            source: DownloadSource::DirectUrl { url: url.into() },
            title: None,
            automatic: false,
        }
    }

    #[cfg(feature = "native-youtube")]
    pub fn youtube_music(
        video_id: impl Into<String>,
        quality: AudioQuality,
        preferred_codec: Option<AudioCodec>,
        allow_opus: bool,
    ) -> Self {
        let id = video_id.into();
        Self {
            media_id: id.clone(),
            source: DownloadSource::YouTubeMusic {
                video_id: id,
                quality,
                preferred_codec,
                allow_opus,
            },
            title: None,
            automatic: false,
        }
    }
}

/// Configuration for `DownloadManager`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadManagerConfig {
    pub max_concurrent: usize,
    pub max_retries: u32,
    pub initial_retry_delay: Duration,
    pub max_retry_delay: Duration,
    pub max_file_bytes: u64,
}

impl Default for DownloadManagerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            max_retries: 3,
            initial_retry_delay: Duration::from_millis(300),
            max_retry_delay: Duration::from_secs(10),
            max_file_bytes: 512 * 1024 * 1024,
        }
    }
}

/// Read-only view of a download task (never exposes raw URLs or credentials).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DownloadItemSnapshot {
    pub media_id: String,
    pub title: Option<String>,
    pub state: DownloadState,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub speed_bytes_per_sec: u64,
    pub eta_seconds: Option<u64>,
    pub attempts: u32,
    pub automatic: bool,
    pub content_type: Option<String>,
    pub error_kind: Option<String>,
    pub error_message: Option<String>,
}

/// Incremental event emitted by `DownloadManager::subscribe_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum DownloadEvent {
    StateChanged {
        media_id: String,
        state: DownloadState,
    },
    Progress {
        media_id: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bytes_per_sec: u64,
        eta_seconds: Option<u64>,
    },
    Completed {
        media_id: String,
        bytes: u64,
    },
    Failed {
        media_id: String,
        error_kind: String,
        message: String,
    },
    Removed {
        media_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedEntry {
    media_id: String,
    title: Option<String>,
    source: DownloadSource,
    state: DownloadState,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    content_type: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    attempts: u32,
    automatic: bool,
    error_kind: Option<String>,
    error_message: Option<String>,
}

impl PersistedEntry {
    fn snapshot(&self, speed_bytes_per_sec: u64) -> DownloadItemSnapshot {
        let eta_seconds = match (self.total_bytes, speed_bytes_per_sec) {
            (Some(total), speed) if speed > 0 && total > self.downloaded_bytes => {
                Some((total - self.downloaded_bytes) / speed)
            }
            _ => None,
        };
        DownloadItemSnapshot {
            media_id: self.media_id.clone(),
            title: self.title.clone(),
            state: self.state,
            downloaded_bytes: self.downloaded_bytes,
            total_bytes: self.total_bytes,
            speed_bytes_per_sec,
            eta_seconds,
            attempts: self.attempts,
            automatic: self.automatic,
            content_type: self.content_type.clone(),
            error_kind: self.error_kind.clone(),
            error_message: self.error_message.clone(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ControlSignal {
    Run,
    Pause,
    Cancel,
}

struct RuntimeState {
    entries: BTreeMap<String, PersistedEntry>,
    signals: HashMap<String, watch::Sender<ControlSignal>>,
    speeds: HashMap<String, u64>,
    running: HashSet<String>,
}

/// Centralized, cross-platform download manager backed by `OfflineMediaStore`.
pub struct DownloadManager {
    store: Arc<OfflineMediaStore>,
    config: DownloadManagerConfig,
    http: Client,
    semaphore: Arc<Semaphore>,
    state_path: PathBuf,
    state: Mutex<RuntimeState>,
    snapshot_tx: watch::Sender<Vec<DownloadItemSnapshot>>,
    events_tx: broadcast::Sender<DownloadEvent>,
    #[cfg(feature = "native-youtube")]
    auth: Mutex<Option<Arc<AuthenticatedClient>>>,
}

impl DownloadManager {
    /// Opens a `DownloadManager` attached to `store`, recovering persisted entries and
    /// removing orphaned `.part` files not referenced by the persisted queue.
    pub fn open(
        store: Arc<OfflineMediaStore>,
        config: DownloadManagerConfig,
    ) -> io::Result<Arc<Self>> {
        let config = DownloadManagerConfig {
            max_concurrent: config.max_concurrent.max(1),
            ..config
        };
        let state_path = store.root().join(STATE_FILE);
        let mut entries = load_state(&state_path)?;
        let mut keep_parts = HashSet::new();
        for entry in entries.values_mut() {
            if entry.state.is_active() {
                // Tasks interrupted by process exit resume safely as Paused.
                entry.state = DownloadState::Paused;
            }
            if matches!(entry.state, DownloadState::Paused | DownloadState::Failed) {
                let part = store.part_path(&entry.media_id);
                if let Ok(meta) = fs::metadata(&part) {
                    entry.downloaded_bytes = meta.len();
                    keep_parts.insert(entry.media_id.clone());
                } else {
                    entry.downloaded_bytes = 0;
                }
            }
        }
        let _ = store.cleanup_orphan_parts(&keep_parts);

        let initial_snapshots: Vec<_> = entries.values().map(|e| e.snapshot(0)).collect();
        let (snapshot_tx, _) = watch::channel(initial_snapshots);
        let (events_tx, _) = broadcast::channel(256);
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(io::Error::other)?;

        let manager = Arc::new(Self {
            store,
            semaphore: Arc::new(Semaphore::new(config.max_concurrent)),
            config,
            http,
            state_path,
            state: Mutex::new(RuntimeState {
                entries,
                signals: HashMap::new(),
                speeds: HashMap::new(),
                running: HashSet::new(),
            }),
            snapshot_tx,
            events_tx,
            #[cfg(feature = "native-youtube")]
            auth: Mutex::new(None),
        });
        let _ = manager.persist_current();
        Ok(manager)
    }

    #[cfg(feature = "native-youtube")]
    pub fn set_authenticated_client(&self, auth: Option<Arc<AuthenticatedClient>>) {
        *self
            .auth
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = auth;
    }

    /// Enqueues a download. Returns the existing snapshot if already active or completed.
    pub fn enqueue(
        self: &Arc<Self>,
        request: DownloadRequest,
    ) -> Result<DownloadItemSnapshot, OfflineMediaError> {
        validate_media_id(&request.media_id)?;
        match request.source {
            DownloadSource::DirectUrl { ref url } => {
                validate_direct_url(url)?;
            }
            #[cfg(feature = "native-youtube")]
            DownloadSource::YouTubeMusic { .. } => {}
        }

        // Return completed item immediately if already verified on disk.
        if let Some(existing) = self.store.get(&request.media_id) {
            let entry = PersistedEntry {
                media_id: existing.media_id.clone(),
                title: request.title,
                source: request.source,
                state: DownloadState::Completed,
                downloaded_bytes: existing.bytes,
                total_bytes: Some(existing.bytes),
                content_type: existing.content_type,
                etag: None,
                last_modified: None,
                attempts: 0,
                automatic: existing.automatic || request.automatic,
                error_kind: None,
                error_message: None,
            };
            let snap = entry.snapshot(0);
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.entries.insert(entry.media_id.clone(), entry);
            drop(st);
            self.publish();
            return Ok(snap);
        }

        let id = request.media_id.clone();
        let should_spawn = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = st.entries.get(&id)
                && existing.state.is_active()
            {
                return Ok(existing.snapshot(st.speeds.get(&id).copied().unwrap_or(0)));
            }
            let part_len = fs::metadata(self.store.part_path(&id))
                .map(|m| m.len())
                .unwrap_or(0);
            let entry = PersistedEntry {
                media_id: id.clone(),
                title: request.title,
                source: request.source,
                state: DownloadState::Queued,
                downloaded_bytes: part_len,
                total_bytes: None,
                content_type: None,
                etag: None,
                last_modified: None,
                attempts: 0,
                automatic: request.automatic,
                error_kind: None,
                error_message: None,
            };
            st.entries.insert(id.clone(), entry);
            let (tx, _rx) = watch::channel(ControlSignal::Run);
            st.signals.insert(id.clone(), tx);
            st.speeds.insert(id.clone(), 0);
            st.running.insert(id.clone())
        };

        self.persist_current().map_err(OfflineMediaError::Io)?;
        self.emit(DownloadEvent::StateChanged {
            media_id: id.clone(),
            state: DownloadState::Queued,
        });
        self.publish();

        if should_spawn {
            let this = Arc::clone(self);
            let task_id = id.clone();
            tokio::spawn(async move {
                this.run_task(task_id).await;
            });
        }
        self.item_snapshot(&id).ok_or(OfflineMediaError::NotFound)
    }

    pub fn pause(&self, media_id: &str) -> Result<(), OfflineMediaError> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = st
            .entries
            .get_mut(media_id)
            .ok_or(OfflineMediaError::NotFound)?;
        if matches!(entry.state, DownloadState::Completed | DownloadState::Cancelled) {
            return Ok(());
        }
        entry.state = DownloadState::Paused;
        if let Some(tx) = st.signals.get(media_id) {
            let _ = tx.send(ControlSignal::Pause);
        }
        st.speeds.insert(media_id.to_owned(), 0);
        drop(st);
        let _ = self.persist_current();
        self.emit(DownloadEvent::StateChanged {
            media_id: media_id.to_owned(),
            state: DownloadState::Paused,
        });
        self.publish();
        Ok(())
    }

    pub fn resume(self: &Arc<Self>, media_id: &str) -> Result<(), OfflineMediaError> {
        let should_spawn = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let entry = st
                .entries
                .get_mut(media_id)
                .ok_or(OfflineMediaError::NotFound)?;
            if entry.state == DownloadState::Completed {
                return Ok(());
            }
            entry.state = DownloadState::Queued;
            entry.error_kind = None;
            entry.error_message = None;
            let (tx, _) = watch::channel(ControlSignal::Run);
            st.signals.insert(media_id.to_owned(), tx);
            st.speeds.insert(media_id.to_owned(), 0);
            st.running.insert(media_id.to_owned())
        };
        let _ = self.persist_current();
        self.emit(DownloadEvent::StateChanged {
            media_id: media_id.to_owned(),
            state: DownloadState::Queued,
        });
        self.publish();
        if should_spawn {
            let this = Arc::clone(self);
            let id = media_id.to_owned();
            tokio::spawn(async move {
                this.run_task(id).await;
            });
        }
        Ok(())
    }

    pub fn retry(self: &Arc<Self>, media_id: &str) -> Result<(), OfflineMediaError> {
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = st.entries.get_mut(media_id) {
                entry.attempts = 0;
            }
        }
        self.resume(media_id)
    }

    pub fn cancel(&self, media_id: &str) -> Result<(), OfflineMediaError> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = st
            .entries
            .get_mut(media_id)
            .ok_or(OfflineMediaError::NotFound)?;
        entry.state = DownloadState::Cancelled;
        entry.downloaded_bytes = 0;
        entry.error_kind = None;
        entry.error_message = None;
        if let Some(tx) = st.signals.get(media_id) {
            let _ = tx.send(ControlSignal::Cancel);
        }
        st.speeds.insert(media_id.to_owned(), 0);
        drop(st);
        let _ = fs::remove_file(self.store.part_path(media_id));
        let _ = self.persist_current();
        self.emit(DownloadEvent::StateChanged {
            media_id: media_id.to_owned(),
            state: DownloadState::Cancelled,
        });
        self.publish();
        Ok(())
    }

    pub fn remove(&self, media_id: &str) -> Result<bool, OfflineMediaError> {
        let _ = self.cancel(media_id);
        let removed_entry = {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            st.signals.remove(media_id);
            st.speeds.remove(media_id);
            st.entries.remove(media_id).is_some()
        };
        let _ = fs::remove_file(self.store.part_path(media_id));
        let removed_file = self.store.remove(media_id)?;
        let _ = self.persist_current();
        if removed_entry || removed_file {
            self.emit(DownloadEvent::Removed {
                media_id: media_id.to_owned(),
            });
            self.publish();
        }
        Ok(removed_entry || removed_file)
    }

    pub fn snapshot(&self) -> Vec<DownloadItemSnapshot> {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        st.entries
            .values()
            .map(|e| e.snapshot(st.speeds.get(&e.media_id).copied().unwrap_or(0)))
            .collect()
    }

    pub fn subscribe(&self) -> watch::Receiver<Vec<DownloadItemSnapshot>> {
        self.snapshot_tx.subscribe()
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<DownloadEvent> {
        self.events_tx.subscribe()
    }

    fn item_snapshot(&self, media_id: &str) -> Option<DownloadItemSnapshot> {
        let st = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let entry = st.entries.get(media_id)?;
        Some(entry.snapshot(st.speeds.get(media_id).copied().unwrap_or(0)))
    }

    fn current_signal(&self, media_id: &str) -> ControlSignal {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .signals
            .get(media_id)
            .map(|tx| *tx.borrow())
            .unwrap_or(ControlSignal::Cancel)
    }

    fn set_state(&self, media_id: &str, state: DownloadState) {
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(entry) = st.entries.get_mut(media_id) {
                entry.state = state;
            }
            if !matches!(state, DownloadState::Downloading) {
                st.speeds.insert(media_id.to_owned(), 0);
            }
        }
        let _ = self.persist_current();
        self.emit(DownloadEvent::StateChanged {
            media_id: media_id.to_owned(),
            state,
        });
        self.publish();
    }

    fn emit(&self, event: DownloadEvent) {
        let _ = self.events_tx.send(event);
    }

    fn publish(&self) {
        let _ = self.snapshot_tx.send(self.snapshot());
    }

    fn persist_current(&self) -> io::Result<()> {
        let entries: Vec<PersistedEntry> = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .values()
            .cloned()
            .collect();
        let bytes = serde_json::to_vec_pretty(&entries).map_err(io::Error::other)?;
        if bytes.len() as u64 > MAX_STATE_BYTES {
            return Err(io::Error::other("el estado de descargas supera 8 MiB"));
        }
        if let Some(parent) = self.state_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self.state_path.with_extension("json.tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &self.state_path)
    }

    async fn run_task(self: Arc<Self>, media_id: String) {
        struct RunningGuard<'a> {
            manager: &'a DownloadManager,
            id: &'a str,
        }
        impl Drop for RunningGuard<'_> {
            fn drop(&mut self) {
                let mut st = self
                    .manager
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                st.running.remove(self.id);
                st.speeds.insert(self.id.to_owned(), 0);
            }
        }
        let _guard = RunningGuard {
            manager: &self,
            id: &media_id,
        };

        let _permit = match self.semaphore.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return,
        };
        if self.current_signal(&media_id) != ControlSignal::Run {
            return;
        }

        let mut attempt = 0u32;
        loop {
            match self.execute_once(&media_id).await {
                Ok(item) => {
                    {
                        let mut st = self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(entry) = st.entries.get_mut(&media_id) {
                            entry.state = DownloadState::Completed;
                            entry.downloaded_bytes = item.bytes;
                            entry.total_bytes = Some(item.bytes);
                            entry.content_type = item.content_type;
                            entry.error_kind = None;
                            entry.error_message = None;
                        }
                        st.speeds.insert(media_id.clone(), 0);
                    }
                    let _ = self.persist_current();
                    self.emit(DownloadEvent::Completed {
                        media_id: media_id.clone(),
                        bytes: item.bytes,
                    });
                    self.publish();
                    return;
                }
                Err(OfflineMediaError::Cancelled) => {
                    return;
                }
                Err(error) if is_retryable(&error) && attempt < self.config.max_retries => {
                    attempt += 1;
                    {
                        let mut st = self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(entry) = st.entries.get_mut(&media_id) {
                            entry.attempts = attempt;
                            entry.state = DownloadState::Retrying;
                            entry.error_kind = Some(error_kind(&error).to_owned());
                            entry.error_message = Some(error.to_string());
                        }
                    }
                    let _ = self.persist_current();
                    self.emit(DownloadEvent::StateChanged {
                        media_id: media_id.clone(),
                        state: DownloadState::Retrying,
                    });
                    self.publish();

                    let delay = self
                        .config
                        .initial_retry_delay
                        .saturating_mul(1u32 << (attempt - 1).min(6))
                        .min(self.config.max_retry_delay);
                    tokio::time::sleep(delay).await;
                    if self.current_signal(&media_id) != ControlSignal::Run {
                        return;
                    }
                }
                Err(error) => {
                    let kind = error_kind(&error).to_owned();
                    let message = error.to_string();
                    {
                        let mut st = self
                            .state
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        if let Some(entry) = st.entries.get_mut(&media_id) {
                            entry.state = DownloadState::Failed;
                            entry.error_kind = Some(kind.clone());
                            entry.error_message = Some(message.clone());
                        }
                        st.speeds.insert(media_id.clone(), 0);
                    }
                    let _ = self.persist_current();
                    self.emit(DownloadEvent::Failed {
                        media_id: media_id.clone(),
                        error_kind: kind,
                        message,
                    });
                    self.publish();
                    return;
                }
            }
        }
    }

    async fn execute_once(&self, media_id: &str) -> Result<OfflineMediaItem, OfflineMediaError> {
        let entry = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(media_id)
            .cloned()
            .ok_or(OfflineMediaError::Cancelled)?;

        self.set_state(media_id, DownloadState::Resolving);

        #[allow(unused_variables)]
        let (http, mut url, expected_total, mut content_type, refresher): (
            Client,
            Url,
            Option<u64>,
            Option<String>,
            UrlRefresherSlot,
        ) = match entry.source {
            DownloadSource::DirectUrl { ref url } => {
                let parsed = validate_direct_url(url)?;
                (
                    self.http.clone(),
                    parsed,
                    entry.total_bytes,
                    entry.content_type.clone(),
                    Default::default(),
                )
            }
            #[cfg(feature = "native-youtube")]
            DownloadSource::YouTubeMusic {
                ref video_id,
                quality,
                preferred_codec,
                allow_opus,
            } => {
                let auth = self
                    .auth
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let resolved = crate::native_source::resolve_download_source(
                    video_id,
                    quality,
                    preferred_codec,
                    allow_opus,
                    auth,
                )
                .await
                .map_err(map_native_source_error)?;
                (
                    resolved.client,
                    resolved.url,
                    Some(resolved.length),
                    Some(resolved.content_type.to_owned()),
                    Some(resolved.refresher),
                )
            }
        };

        if self.current_signal(media_id) != ControlSignal::Run {
            return Err(OfflineMediaError::Cancelled);
        }

        let part_path = self.store.part_path(media_id);
        let available = self.store.available_bytes(media_id);
        if let Some(total) = expected_total {
            if total > self.config.max_file_bytes {
                return Err(OfflineMediaError::LimitExceeded);
            }
            if total > available {
                return Err(OfflineMediaError::InsufficientStorage {
                    required: total,
                    available,
                });
            }
        }

        let mut offset = fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
        let mut refreshed_once = false;

        let response = loop {
            let mut req = http.get(url.clone());
            if offset > 0 {
                req = req.header(RANGE, format!("bytes={offset}-"));
                if let Some(etag) = entry.etag.as_deref() {
                    req = req.header(IF_RANGE, etag);
                } else if let Some(lm) = entry.last_modified.as_deref() {
                    req = req.header(IF_RANGE, lm);
                }
            }
            let resp = req
                .send()
                .await
                .map_err(crate::offline_media::map_reqwest_error)?;
            let status = resp.status();

            if matches!(status, StatusCode::FORBIDDEN | StatusCode::GONE)
                && !refreshed_once
                && let Some(fresh_url) = try_refresh_url(&refresher).await
            {
                refreshed_once = true;
                url = fresh_url;
                continue;
            }
            break resp;
        };

        let status = response.status();
        let response_etag = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let response_lm = response
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        if content_type.is_none() {
            content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
        }

        let mut total_bytes = expected_total;
        let mut reset_part = false;
        match status {
            StatusCode::OK => {
                if offset > 0 {
                    // Server ignored Range or resource changed: restart cleanly from byte 0.
                    offset = 0;
                    reset_part = true;
                }
                if let Some(cl) = response.content_length() {
                    total_bytes = Some(cl);
                }
            }
            StatusCode::PARTIAL_CONTENT => {
                let cr = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or(OfflineMediaError::Corrupt)?;
                let (start, _end, total) = parse_content_range(cr)?;
                if start != offset {
                    return Err(OfflineMediaError::Corrupt);
                }
                if let Some(expected) = entry.total_bytes
                    && let Some(total) = total
                    && expected != total
                {
                    // Resource size changed: restart from 0 on next attempt.
                    let _ = fs::remove_file(&part_path);
                    return Err(OfflineMediaError::Corrupt);
                }
                if let Some(total) = total {
                    total_bytes = Some(total);
                }
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                if let Some(cr) = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    && let Some(total_str) = cr.strip_prefix("bytes */")
                    && let Ok(total) = total_str.trim().parse::<u64>()
                    && offset == total
                {
                    self.set_state(media_id, DownloadState::Verifying);
                    return self.store.commit_part(
                        media_id,
                        &part_path,
                        Some(total),
                        content_type,
                        entry.automatic,
                    );
                }
                let _ = fs::remove_file(&part_path);
                return Err(OfflineMediaError::Corrupt);
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(OfflineMediaError::AuthRequired(format!(
                    "HTTP {}",
                    status.as_u16()
                )));
            }
            StatusCode::NOT_FOUND | StatusCode::GONE => {
                return Err(OfflineMediaError::Unavailable(format!(
                    "HTTP {}",
                    status.as_u16()
                )));
            }
            other => {
                return Err(OfflineMediaError::HttpStatus(other.as_u16()));
            }
        }

        if let Some(total) = total_bytes {
            if total > self.config.max_file_bytes {
                return Err(OfflineMediaError::LimitExceeded);
            }
            if total > available {
                return Err(OfflineMediaError::InsufficientStorage {
                    required: total,
                    available,
                });
            }
        }

        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(e) = st.entries.get_mut(media_id) {
                e.state = DownloadState::Downloading;
                e.total_bytes = total_bytes;
                e.content_type = content_type.clone();
                if response_etag.is_some() {
                    e.etag = response_etag;
                }
                if response_lm.is_some() {
                    e.last_modified = response_lm;
                }
                e.downloaded_bytes = offset;
            }
        }
        self.emit(DownloadEvent::StateChanged {
            media_id: media_id.to_owned(),
            state: DownloadState::Downloading,
        });
        self.publish();

        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(reset_part)
            .open(&part_path)
            .map_err(crate::offline_media::map_io_error)?;
        if !reset_part && offset > 0 {
            file.seek(SeekFrom::Start(offset))
                .map_err(crate::offline_media::map_io_error)?;
        }

        let mut response = response;
        let mut downloaded = offset;
        let mut window_bytes = 0u64;
        let mut window_start = Instant::now();

        loop {
            if self.current_signal(media_id) != ControlSignal::Run {
                let _ = file.sync_all();
                return Err(OfflineMediaError::Cancelled);
            }
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => {
                    let _ = file.sync_all();
                    self.record_progress(media_id, downloaded, total_bytes, 0);
                    return Err(crate::offline_media::map_reqwest_error(error));
                }
            };
            downloaded = downloaded.saturating_add(chunk.len() as u64);
            if downloaded > self.config.max_file_bytes {
                return Err(OfflineMediaError::LimitExceeded);
            }
            if downloaded > available {
                return Err(OfflineMediaError::InsufficientStorage {
                    required: downloaded,
                    available,
                });
            }
            file.write_all(&chunk)
                .map_err(crate::offline_media::map_io_error)?;
            window_bytes = window_bytes.saturating_add(chunk.len() as u64);

            let elapsed = window_start.elapsed();
            if elapsed >= PROGRESS_EMIT_INTERVAL {
                let speed = ((window_bytes as f64) / elapsed.as_secs_f64()) as u64;
                self.record_progress(media_id, downloaded, total_bytes, speed);
                window_bytes = 0;
                window_start = Instant::now();
            }
        }
        file.sync_all()
            .map_err(crate::offline_media::map_io_error)?;
        drop(file);

        if let Some(expected) = total_bytes
            && downloaded != expected
        {
            self.record_progress(media_id, downloaded, total_bytes, 0);
            return Err(OfflineMediaError::Incomplete {
                received: downloaded,
                expected,
            });
        }
        if downloaded == 0 {
            return Err(OfflineMediaError::Corrupt);
        }

        self.set_state(media_id, DownloadState::Verifying);
        self.store.commit_part(
            media_id,
            &part_path,
            total_bytes,
            content_type,
            entry.automatic,
        )
    }

    fn record_progress(
        &self,
        media_id: &str,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        speed_bytes_per_sec: u64,
    ) {
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(e) = st.entries.get_mut(media_id) {
                e.downloaded_bytes = downloaded_bytes;
                e.total_bytes = total_bytes;
            }
            st.speeds.insert(media_id.to_owned(), speed_bytes_per_sec);
        }
        let eta_seconds = match (total_bytes, speed_bytes_per_sec) {
            (Some(total), speed) if speed > 0 && total > downloaded_bytes => {
                Some((total - downloaded_bytes) / speed)
            }
            _ => None,
        };
        self.emit(DownloadEvent::Progress {
            media_id: media_id.to_owned(),
            downloaded_bytes,
            total_bytes,
            speed_bytes_per_sec,
            eta_seconds,
        });
        self.publish();
    }
}

fn load_state(path: &Path) -> io::Result<BTreeMap<String, PersistedEntry>> {
    match fs::metadata(path) {
        Ok(meta) if meta.len() > MAX_STATE_BYTES => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "downloads.json supera 8 MiB",
            ));
        }
        Ok(_) => {
            let bytes = fs::read(path)?;
            let list: Vec<PersistedEntry> = serde_json::from_slice(&bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            Ok(list.into_iter().map(|e| (e.media_id.clone(), e)).collect())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

fn validate_media_id(media_id: &str) -> Result<(), OfflineMediaError> {
    if media_id.trim().is_empty()
        || media_id.len() > 256
        || media_id.chars().any(char::is_control)
    {
        return Err(OfflineMediaError::InvalidId);
    }
    Ok(())
}

fn validate_direct_url(raw: &str) -> Result<Url, OfflineMediaError> {
    let url = Url::parse(raw).map_err(|_| OfflineMediaError::InvalidUrl)?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(OfflineMediaError::InvalidUrl);
    }
    Ok(url)
}

fn parse_content_range(header: &str) -> Result<(u64, u64, Option<u64>), OfflineMediaError> {
    let rest = header
        .trim()
        .strip_prefix("bytes ")
        .ok_or(OfflineMediaError::Corrupt)?;
    let (range, total_part) = rest.split_once('/').ok_or(OfflineMediaError::Corrupt)?;
    let (start, end) = range.split_once('-').ok_or(OfflineMediaError::Corrupt)?;
    let start: u64 = start.parse().map_err(|_| OfflineMediaError::Corrupt)?;
    let end: u64 = end.parse().map_err(|_| OfflineMediaError::Corrupt)?;
    if end < start {
        return Err(OfflineMediaError::Corrupt);
    }
    let total = if total_part == "*" {
        None
    } else {
        Some(total_part.parse().map_err(|_| OfflineMediaError::Corrupt)?)
    };
    Ok((start, end, total))
}

fn is_retryable(error: &OfflineMediaError) -> bool {
    match error {
        OfflineMediaError::Timeout(_)
        | OfflineMediaError::Transport
        | OfflineMediaError::TransportDetail(_)
        | OfflineMediaError::Incomplete { .. } => true,
        OfflineMediaError::HttpStatus(code) => matches!(*code, 429 | 500 | 502 | 503 | 504),
        _ => false,
    }
}

fn error_kind(error: &OfflineMediaError) -> &'static str {
    match error {
        OfflineMediaError::NotFound => "not_found",
        OfflineMediaError::Corrupt => "corrupt",
        OfflineMediaError::InvalidId => "invalid_id",
        OfflineMediaError::InvalidUrl => "invalid_url",
        OfflineMediaError::LimitExceeded => "limit_exceeded",
        OfflineMediaError::HttpStatus(_) => "http_status",
        OfflineMediaError::Transport | OfflineMediaError::TransportDetail(_) => "transport",
        OfflineMediaError::Timeout(_) => "timeout",
        OfflineMediaError::AuthRequired(_) => "auth_required",
        OfflineMediaError::Unavailable(_) => "unavailable",
        OfflineMediaError::UnsupportedFormat(_) => "unsupported_format",
        OfflineMediaError::Incomplete { .. } => "incomplete",
        OfflineMediaError::InsufficientStorage { .. } => "insufficient_storage",
        OfflineMediaError::PermissionDenied(_) => "permission_denied",
        OfflineMediaError::Cancelled => "cancelled",
        OfflineMediaError::TranscoderRequired(_) => "transcoder_required",
        OfflineMediaError::TranscodeFailed(_) => "transcode_failed",
        OfflineMediaError::Io(_) => "io",
    }
}

#[cfg(feature = "native-youtube")]
fn map_native_source_error(error: crate::native_source::NativeSourceError) -> OfflineMediaError {
    use crate::native_source::NativeSourceError;
    match error {
        NativeSourceError::InvalidId => OfflineMediaError::InvalidId,
        NativeSourceError::Timeout(stage) => OfflineMediaError::Timeout(stage.to_owned()),
        NativeSourceError::Transport { stage, .. } => {
            OfflineMediaError::TransportDetail(stage.to_owned())
        }
        NativeSourceError::Http(status) => OfflineMediaError::HttpStatus(status.as_u16()),
        NativeSourceError::LoginRequired => OfflineMediaError::AuthRequired(error.to_string()),
        NativeSourceError::Unplayable | NativeSourceError::NoAac => {
            OfflineMediaError::Unavailable(error.to_string())
        }
        NativeSourceError::UnsupportedCodec(codec) => {
            OfflineMediaError::UnsupportedFormat(format!("{codec:?}"))
        }
        NativeSourceError::AudioTooLarge => OfflineMediaError::LimitExceeded,
        NativeSourceError::IncompleteAudio => OfflineMediaError::Incomplete {
            received: 0,
            expected: 0,
        },
        other => OfflineMediaError::Unavailable(other.to_string()),
    }
}

#[cfg(test)]
mod tests;
