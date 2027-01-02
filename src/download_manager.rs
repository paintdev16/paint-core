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

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::header::{CONTENT_RANGE, CONTENT_TYPE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use reqwest::{Client, StatusCode, Url};
use serde::{Deserialize, Serialize};
use tokio::sync::{Semaphore, broadcast, watch};
use tokio::task::JoinSet;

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
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(300);
const DEFAULT_RANGE_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
const DEFAULT_MAX_PARALLEL_RANGES: usize = 2;
const MAX_URL_REFRESHES: u32 = 2;
const SPEED_EMA_ALPHA: f64 = 0.30;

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
    /// Bounded HTTP `Range` block size in bytes (default: 2 MiB) to avoid
    /// open-ended stream throttling on hosts such as `googlevideo.com`.
    pub range_chunk_bytes: u64,
    /// Maximum concurrent bounded `Range` requests per download (default: 2).
    pub max_parallel_ranges: usize,
}

impl Default for DownloadManagerConfig {
    fn default() -> Self {
        Self {
            max_concurrent: 2,
            max_retries: 3,
            initial_retry_delay: Duration::from_millis(300),
            max_retry_delay: Duration::from_secs(10),
            max_file_bytes: 512 * 1024 * 1024,
            range_chunk_bytes: DEFAULT_RANGE_CHUNK_BYTES,
            max_parallel_ranges: DEFAULT_MAX_PARALLEL_RANGES,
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
    /// Merged, sorted half-open `[start, end)` byte intervals already synced to `.part`.
    /// Optional for backwards compatibility with older `downloads.json` files.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    completed_ranges: Vec<(u64, u64)>,
}

impl PersistedEntry {
    fn snapshot(&self, speed_bytes_per_sec: u64) -> DownloadItemSnapshot {
        let eta_seconds = compute_eta_seconds(
            self.total_bytes,
            self.downloaded_bytes,
            speed_bytes_per_sec,
        );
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
            range_chunk_bytes: config.range_chunk_bytes.max(1),
            max_parallel_ranges: config.max_parallel_ranges.max(1),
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
                    let file_len = meta.len();
                    if entry.completed_ranges.is_empty() && file_len > 0 {
                        // Legacy sequential downloads.json without completed_ranges.
                        let capped = entry
                            .total_bytes
                            .map_or(file_len, |total| file_len.min(total));
                        if capped > 0 {
                            entry.completed_ranges = vec![(0, capped)];
                        }
                    } else {
                        clamp_and_merge_ranges(&mut entry.completed_ranges, file_len);
                    }
                    entry.downloaded_bytes = total_covered(&entry.completed_ranges);
                    keep_parts.insert(entry.media_id.clone());
                } else {
                    entry.completed_ranges.clear();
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
                completed_ranges: if existing.bytes > 0 {
                    vec![(0, existing.bytes)]
                } else {
                    Vec::new()
                },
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
            let entry = PersistedEntry {
                media_id: id.clone(),
                title: request.title,
                source: request.source,
                state: DownloadState::Queued,
                downloaded_bytes: 0,
                total_bytes: None,
                content_type: None,
                etag: None,
                last_modified: None,
                attempts: 0,
                automatic: request.automatic,
                error_kind: None,
                error_message: None,
                completed_ranges: Vec::new(),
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
        entry.completed_ranges.clear();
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
        #[allow(unused_mut)]
        let mut force_auth = false;
        #[allow(unused_mut, unused_variables)]
        let mut auth_fallback_used = false;
        loop {
            let mut attempt_used_auth = force_auth;
            match self
                .execute_once(&media_id, force_auth, &mut attempt_used_auth)
                .await
            {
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
                    #[cfg(feature = "native-youtube")]
                    if auth_fallback_used {
                        crate::android_diag(&format!(
                            "download_ok vid={media_id} via=auth_fallback bytes={}",
                            item.bytes
                        ));
                    }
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
                #[cfg(feature = "native-youtube")]
                Err(OfflineMediaError::HttpStatus(403))
                    if !auth_fallback_used
                        && !attempt_used_auth
                        && self.youtube_id(&media_id).is_some() =>
                {
                    auth_fallback_used = true;
                    let vid = self.youtube_id(&media_id).unwrap_or_default();
                    let auth = self
                        .auth
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    crate::native_source::invalidate_download_stream(&vid, auth.as_deref()).await;
                    if auth.as_ref().is_some_and(|c| c.stream_cache_scope().is_ok()) {
                        force_auth = true;
                        let _ = fs::remove_file(self.store.part_path(&media_id));
                        self.clear_completed_ranges(&media_id);
                        crate::android_diag(&format!(
                            "download 403 vid={vid}; retrying with authenticated client"
                        ));
                        self.set_state(&media_id, DownloadState::Retrying);
                        continue;
                    }
                    crate::android_diag(&format!(
                        "download_fail vid={vid} kind=http_status status=403 auth_fallback=unavailable"
                    ));
                    let error = OfflineMediaError::HttpStatus(403);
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
                    #[cfg(feature = "native-youtube")]
                    if matches!(error, OfflineMediaError::HttpStatus(403))
                        && let Some(vid) = self.youtube_id(&media_id)
                    {
                        let auth = self
                            .auth
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        crate::native_source::invalidate_download_stream(&vid, auth.as_deref())
                            .await;
                    }
                    let kind = error_kind(&error).to_owned();
                    let message = error.to_string();
                    #[cfg(feature = "native-youtube")]
                    crate::android_diag(&format!(
                        "download_fail vid={media_id} kind={kind} attempts={attempt} force_auth={force_auth} err={}",
                        crate::native_source::sanitize_diag(&message)
                    ));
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

    #[cfg(feature = "native-youtube")]
    fn youtube_id(&self, media_id: &str) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(media_id)
            .and_then(|e| match &e.source {
                DownloadSource::YouTubeMusic { video_id, .. } => Some(video_id.clone()),
                _ => None,
            })
    }

    async fn execute_once(
        &self,
        media_id: &str,
        #[allow(unused_variables)] force_auth: bool,
        #[allow(unused_variables)] used_auth_out: &mut bool,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        let entry = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entries
            .get(media_id)
            .cloned()
            .ok_or(OfflineMediaError::Cancelled)?;

        self.set_state(media_id, DownloadState::Resolving);

        #[cfg(feature = "native-youtube")]
        let is_youtube = matches!(entry.source, DownloadSource::YouTubeMusic { .. });
        #[cfg(not(feature = "native-youtube"))]
        let is_youtube = false;
        let part_path = self.store.part_path(media_id);
        let available = self.store.available_bytes(media_id);

        #[allow(unused_variables)]
        let (http, initial_url, mut total_bytes, mut content_type, refresher): (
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
                // Reuse complete progressive streams already cached during playback.
                if !force_auth
                    && let Some((cached_header, cached_bytes)) = crate::audio_cache::get(video_id)
                {
                    let len = cached_bytes.len() as u64;
                    let codec_ok = allow_opus || cached_header.codec == "aac";
                    if codec_ok
                        && len > 0
                        && len <= self.config.max_file_bytes
                        && len <= available
                    {
                        let ct = if cached_header.codec == "opus" {
                            "audio/webm"
                        } else {
                            "audio/mp4"
                        };
                        if let Ok(mut file) = OpenOptions::new()
                            .create(true)
                            .write(true)
                            .truncate(true)
                            .open(&part_path)
                        {
                            if file.write_all(&cached_bytes).is_ok() && file.sync_all().is_ok() {
                                drop(file);
                                self.set_state(media_id, DownloadState::Verifying);
                                crate::android_diag(&format!(
                                    "download_cache_hit vid={video_id} codec={} bytes={len}",
                                    cached_header.codec
                                ));
                                return self.store.commit_part(
                                    media_id,
                                    &part_path,
                                    Some(len),
                                    Some(ct.to_owned()),
                                    entry.automatic,
                                );
                            }
                        }
                    }
                }
                let auth = self
                    .auth
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let resolved = crate::native_source::resolve_download_source_with_mode(
                    video_id,
                    quality,
                    preferred_codec,
                    allow_opus,
                    auth,
                    force_auth,
                )
                .await
                .map_err(map_native_source_error)?;
                *used_auth_out = resolved.used_auth;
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

        let mut completed = entry.completed_ranges.clone();
        // Reset partial file if switching source/client yielded a different stream size or type.
        if (entry.total_bytes.is_some()
            && total_bytes.is_some()
            && entry.total_bytes != total_bytes)
            || (entry.content_type.is_some()
                && content_type.is_some()
                && entry.content_type != content_type)
        {
            let _ = fs::remove_file(&part_path);
            self.clear_completed_ranges(media_id);
            completed.clear();
        }
        if let Ok(meta) = fs::metadata(&part_path) {
            let file_len = meta.len();
            if completed.is_empty() && file_len > 0 && entry.downloaded_bytes > 0 {
                let capped = total_bytes.map_or(file_len, |total| file_len.min(total));
                if capped > 0 {
                    completed.push((0, capped));
                }
            }
            clamp_and_merge_ranges(&mut completed, file_len);
        } else {
            completed.clear();
        }
        if let Some(total) = total_bytes {
            clamp_and_merge_ranges(&mut completed, total);
            if contiguous_prefix(&completed) == total {
                self.set_state(media_id, DownloadState::Verifying);
                return self.store.commit_part(
                    media_id,
                    &part_path,
                    Some(total),
                    content_type,
                    entry.automatic,
                );
            }
        }

        let refresher = Arc::new(refresher);
        let shared_url = Arc::new(tokio::sync::Mutex::new((initial_url, 0u32)));
        let chunk_size = self.config.range_chunk_bytes.max(1);
        let mut etag = entry.etag.clone();
        let mut last_modified = entry.last_modified.clone();
        let mut tracker = SpeedTracker::new();

        // Start with a bounded Range request so we never open an unthrottled open-ended GET
        // against hosts like googlevideo.com and can detect 200 OK fallback safely.
        let first_start = contiguous_prefix(&completed);
        let first_end = match total_bytes {
            Some(total) => first_start
                .saturating_add(chunk_size - 1)
                .min(total.saturating_sub(1)),
            None => first_start.saturating_add(chunk_size - 1),
        };
        let if_range_token = etag.as_deref().or(last_modified.as_deref());

        // Always return 1st error or check abort; also avoid unused variable warning for response_url_gen
        let (response, _) = fetch_with_refresh(
            &http,
            &shared_url,
            &refresher,
            Some((first_start, first_end)),
            if first_start > 0 {
                if_range_token
            } else {
                None
            },
        )
        .await?;

        let status = response.status();
        if let Some(v) = response
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
        {
            etag = Some(v.to_owned());
        }
        if let Some(v) = response
            .headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok())
        {
            last_modified = Some(v.to_owned());
        }
        if content_type.is_none() {
            content_type = response
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
        }

        match status {
            StatusCode::OK => {
                // Server ignored Range or resource changed: fall back safely to sequential from 0.
                if let Some(cl) = response.content_length() {
                    total_bytes = Some(cl);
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
                self.update_entry_metadata(
                    media_id,
                    DownloadState::Downloading,
                    total_bytes,
                    content_type.clone(),
                    etag.clone(),
                    last_modified.clone(),
                    &[],
                    0,
                );
                tracker.reset();
                return self
                    .download_sequential_full(
                        media_id,
                        response,
                        &part_path,
                        total_bytes,
                        available,
                        content_type,
                        entry.automatic,
                        &mut tracker,
                    )
                    .await;
            }
            StatusCode::PARTIAL_CONTENT => {
                let cr = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or(OfflineMediaError::Corrupt)?;
                let (start, end, total) = parse_content_range(cr)?;
                if start != first_start || end < start || end > first_end {
                    return Err(OfflineMediaError::Corrupt);
                }
                if let Some(known_total) = entry.total_bytes
                    && let Some(resp_total) = total
                    && known_total != resp_total
                {
                    let _ = fs::remove_file(&part_path);
                    self.clear_completed_ranges(media_id);
                    return Err(OfflineMediaError::Corrupt);
                }
                if let Some(resp_total) = total {
                    total_bytes = Some(resp_total);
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

                let covered = total_covered(&completed);
                self.update_entry_metadata(
                    media_id,
                    DownloadState::Downloading,
                    total_bytes,
                    content_type.clone(),
                    etag.clone(),
                    last_modified.clone(),
                    &completed,
                    covered,
                );
                tracker.reset();

                let mut file = OpenOptions::new()
                    .create(true)
                    .write(true)
                    .open(&part_path)
                    .map_err(crate::offline_media::map_io_error)?;
                let expected_block_len = end - start + 1;
                let written = self
                    .write_response_at(
                        media_id,
                        response,
                        &mut file,
                        start,
                        expected_block_len,
                        covered,
                        total_bytes,
                        available,
                        &mut tracker,
                    )
                    .await?;
                if written != expected_block_len {
                    let _ = file.sync_all();
                    return Err(OfflineMediaError::Incomplete {
                        received: written,
                        expected: expected_block_len,
                    });
                }
                file.sync_all()
                    .map_err(crate::offline_media::map_io_error)?;
                drop(file);

                completed.push((start, end + 1));
                merge_ranges(&mut completed);
                let covered = total_covered(&completed);
                self.persist_completed_ranges(media_id, &completed, covered, total_bytes);
                if let Some(speed) = tracker.record(0, true) {
                    self.record_progress(media_id, covered, total_bytes, speed);
                }
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                if let Some(cr) = response
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    && let Some(total_str) = cr.strip_prefix("bytes */")
                    && let Ok(total) = total_str.trim().parse::<u64>()
                    && contiguous_prefix(&completed) == total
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
                self.clear_completed_ranges(media_id);
                return Err(OfflineMediaError::Corrupt);
            }
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                return Err(map_media_http_error(is_youtube, status));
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

        let Some(total) = total_bytes else {
            // Without total_bytes from Content-Range, verify what we have only if complete.
            return Err(OfflineMediaError::Incomplete {
                received: total_covered(&completed),
                expected: 0,
            });
        };

        let remaining = pending_chunks(total, &completed, chunk_size);
        if !remaining.is_empty() {
            let file = OpenOptions::new()
                .create(true)
                .write(true)
                .open(&part_path)
                .map_err(crate::offline_media::map_io_error)?;
            let shared_file = Arc::new(Mutex::new(file));
            let shared_completed = Arc::new(Mutex::new(completed.clone()));
            let queue = Arc::new(tokio::sync::Mutex::new(VecDeque::from(remaining.clone())));
            let in_flight = Arc::new(AtomicU64::new(0));
            let shared_tracker = Arc::new(Mutex::new(tracker));
            let abort = Arc::new(AtomicBool::new(false));
            let first_error: Arc<Mutex<Option<OfflineMediaError>>> = Arc::new(Mutex::new(None));

            let worker_count = self.config.max_parallel_ranges.min(remaining.len()).max(1);
            let mut join_set = JoinSet::new();
            let validator = etag.clone().or_else(|| last_modified.clone());

            for _ in 0..worker_count {
                let http = http.clone();
                let shared_url = Arc::clone(&shared_url);
                let refresher = Arc::clone(&refresher);
                let shared_file = Arc::clone(&shared_file);
                let shared_completed = Arc::clone(&shared_completed);
                let queue = Arc::clone(&queue);
                let in_flight = Arc::clone(&in_flight);
                let shared_tracker = Arc::clone(&shared_tracker);
                let abort = Arc::clone(&abort);
                let first_error = Arc::clone(&first_error);
                let validator = validator.clone();
                let media_id_owned = media_id.to_owned();
                let signals = self
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .signals
                    .get(media_id)
                    .cloned();
                let max_retries = self.config.max_retries;
                let init_delay = self.config.initial_retry_delay;
                let max_delay = self.config.max_retry_delay;
                let events_tx = self.events_tx.clone();
                let part_progress_cb = move |downloaded_bytes: u64, speed: u64| {
                    let eta_seconds = compute_eta_seconds(Some(total), downloaded_bytes, speed);
                    let _ = events_tx.send(DownloadEvent::Progress {
                        media_id: media_id_owned.clone(),
                        downloaded_bytes,
                        total_bytes: Some(total),
                        speed_bytes_per_sec: speed,
                        eta_seconds,
                    });
                };

                join_set.spawn(async move {
                    let is_cancelled = || {
                        abort.load(Ordering::Acquire)
                            || signals
                                .as_ref()
                                .map(|tx| *tx.borrow() != ControlSignal::Run)
                                .unwrap_or(true)
                    };

                    loop {
                        if is_cancelled() {
                            return Err(OfflineMediaError::Cancelled);
                        }
                        let Some((req_start, req_end)) = queue.lock().await.pop_front() else {
                            return Ok(());
                        };
                        let expected_len = req_end - req_start + 1;
                        let mut attempt = 0u32;

                        let block_result = loop {
                            if is_cancelled() {
                                break Err(OfflineMediaError::Cancelled);
                            }
                            let fetch_res = fetch_with_refresh(
                                &http,
                                &shared_url,
                                &refresher,
                                Some((req_start, req_end)),
                                validator.as_deref(),
                            )
                            .await;
                            let resp = match fetch_res {
                                Ok((resp, _)) => resp,
                                Err(err) => {
                                    if is_retryable(&err) && attempt < max_retries && !is_cancelled()
                                    {
                                        attempt += 1;
                                        let delay = init_delay
                                            .saturating_mul(1u32 << (attempt - 1).min(6))
                                            .min(max_delay);
                                        tokio::time::sleep(delay).await;
                                        continue;
                                    }
                                    break Err(err);
                                }
                            };

                            let status = resp.status();
                            match status {
                                StatusCode::PARTIAL_CONTENT => {
                                    let cr = match resp
                                        .headers()
                                        .get(CONTENT_RANGE)
                                        .and_then(|v| v.to_str().ok())
                                    {
                                        Some(v) => v,
                                        None => break Err(OfflineMediaError::Corrupt),
                                    };
                                    let (s, e, resp_total) = match parse_content_range(cr) {
                                        Ok(parsed) => parsed,
                                        Err(err) => break Err(err),
                                    };
                                    if s != req_start
                                        || e != req_end
                                        || resp_total.is_some_and(|rt| rt != total)
                                    {
                                        break Err(OfflineMediaError::Corrupt);
                                    }
                                }
                                StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
                                    break Err(map_media_http_error(is_youtube, status));
                                }
                                StatusCode::NOT_FOUND | StatusCode::GONE => {
                                    break Err(OfflineMediaError::Unavailable(format!(
                                        "HTTP {}",
                                        status.as_u16()
                                    )));
                                }
                                StatusCode::OK => {
                                    // Never overwrite sibling parallel blocks with a full 200 OK body.
                                    break Err(OfflineMediaError::Corrupt);
                                }
                                other => {
                                    let err = OfflineMediaError::HttpStatus(other.as_u16());
                                    if is_retryable(&err) && attempt < max_retries && !is_cancelled()
                                    {
                                        attempt += 1;
                                        let delay = init_delay
                                            .saturating_mul(1u32 << (attempt - 1).min(6))
                                            .min(max_delay);
                                        tokio::time::sleep(delay).await;
                                        continue;
                                    }
                                    break Err(err);
                                }
                            }

                            let mut resp = resp;
                            let mut written = 0u64;
                            let mut write_err: Option<OfflineMediaError> = None;
                            while let Some(chunk_res) = resp.chunk().await.transpose() {
                                if is_cancelled() {
                                    write_err = Some(OfflineMediaError::Cancelled);
                                    break;
                                }
                                let chunk = match chunk_res {
                                    Ok(c) => c,
                                    Err(err) => {
                                        write_err =
                                            Some(crate::offline_media::map_reqwest_error(err));
                                        break;
                                    }
                                };
                                let pos = req_start.saturating_add(written);
                                if written.saturating_add(chunk.len() as u64) > expected_len {
                                    write_err = Some(OfflineMediaError::Corrupt);
                                    break;
                                }
                                {
                                    let mut file = shared_file
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if let Err(err) = file
                                        .seek(SeekFrom::Start(pos))
                                        .and_then(|_| file.write_all(&chunk))
                                    {
                                        write_err =
                                            Some(crate::offline_media::map_io_error(err));
                                        break;
                                    }
                                }
                                let clen = chunk.len() as u64;
                                written = written.saturating_add(clen);
                                let inflight_now =
                                    in_flight.fetch_add(clen, Ordering::Relaxed) + clen;
                                let maybe_speed = shared_tracker
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .record(clen, false);
                                if let Some(speed) = maybe_speed {
                                    let done_bytes = total_covered(
                                        &shared_completed
                                            .lock()
                                            .unwrap_or_else(std::sync::PoisonError::into_inner),
                                    );
                                    part_progress_cb(
                                        done_bytes.saturating_add(inflight_now).min(total),
                                        speed,
                                    );
                                }
                            }
                            in_flight.fetch_sub(written, Ordering::Relaxed);

                            if let Some(err) = write_err {
                                if is_retryable(&err) && attempt < max_retries && !is_cancelled() {
                                    attempt += 1;
                                    let delay = init_delay
                                        .saturating_mul(1u32 << (attempt - 1).min(6))
                                        .min(max_delay);
                                    tokio::time::sleep(delay).await;
                                    continue;
                                }
                                break Err(err);
                            }
                            if written != expected_len {
                                let err = OfflineMediaError::Incomplete {
                                    received: written,
                                    expected: expected_len,
                                };
                                if attempt < max_retries && !is_cancelled() {
                                    attempt += 1;
                                    let delay = init_delay
                                        .saturating_mul(1u32 << (attempt - 1).min(6))
                                        .min(max_delay);
                                    tokio::time::sleep(delay).await;
                                    continue;
                                }
                                break Err(err);
                            }
                            break Ok(());
                        };

                        match block_result {
                            Ok(()) => {
                                // Sync once per completed block instead of every network chunk.
                                if let Err(err) = shared_file
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .sync_all()
                                {
                                    abort.store(true, Ordering::Release);
                                    let mut slot = first_error
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if slot.is_none() {
                                        *slot = Some(crate::offline_media::map_io_error(err));
                                    }
                                    return Err(OfflineMediaError::Cancelled);
                                }
                                let done_bytes = {
                                    let mut done = shared_completed
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    done.push((req_start, req_end + 1));
                                    merge_ranges(&mut done);
                                    total_covered(&done)
                                };
                                let speed = shared_tracker
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                                    .record(0, true)
                                    .unwrap_or(0);
                                part_progress_cb(
                                    done_bytes
                                        .saturating_add(in_flight.load(Ordering::Relaxed))
                                        .min(total),
                                    speed,
                                );
                            }
                            Err(err) => {
                                abort.store(true, Ordering::Release);
                                if !matches!(err, OfflineMediaError::Cancelled) {
                                    let mut slot = first_error
                                        .lock()
                                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                                    if slot.is_none() {
                                        *slot = Some(err);
                                    }
                                }
                                return Err(OfflineMediaError::Cancelled);
                            }
                        }
                    }
                });
            }

            while join_set.join_next().await.is_some() {
                let done_snapshot = shared_completed
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .clone();
                let covered = total_covered(&done_snapshot);
                let speed = shared_tracker
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .ema
                    .map(|v| v.round().max(0.0) as u64)
                    .unwrap_or(0);
                {
                    let mut st = self
                        .state
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(e) = st.entries.get_mut(media_id) {
                        e.completed_ranges = done_snapshot;
                        e.downloaded_bytes = covered;
                        e.total_bytes = Some(total);
                    }
                    st.speeds.insert(media_id.to_owned(), speed);
                }
                let _ = self.persist_current();
                self.publish();
            }

            // Sync once before releasing the shared file handle and persist completed ranges.
            let _ = shared_file
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sync_all();
            drop(shared_file);

            completed = shared_completed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let covered = total_covered(&completed);
            self.persist_completed_ranges(media_id, &completed, covered, Some(total));

            if let Some(err) = first_error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
            {
                return Err(err);
            }
            if self.current_signal(media_id) != ControlSignal::Run {
                return Err(OfflineMediaError::Cancelled);
            }
        }

        if contiguous_prefix(&completed) != total {
            return Err(OfflineMediaError::Incomplete {
                received: total_covered(&completed),
                expected: total,
            });
        }

        self.set_state(media_id, DownloadState::Verifying);
        self.store.commit_part(
            media_id,
            &part_path,
            Some(total),
            content_type,
            entry.automatic,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_sequential_full(
        &self,
        media_id: &str,
        mut response: reqwest::Response,
        part_path: &Path,
        total_bytes: Option<u64>,
        available: u64,
        content_type: Option<String>,
        automatic: bool,
        tracker: &mut SpeedTracker,
    ) -> Result<OfflineMediaItem, OfflineMediaError> {
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .map_err(crate::offline_media::map_io_error)?;
        let mut downloaded = 0u64;
        loop {
            if self.current_signal(media_id) != ControlSignal::Run {
                let _ = file.sync_all();
                self.persist_completed_ranges(
                    media_id,
                    &if downloaded > 0 {
                        vec![(0, downloaded)]
                    } else {
                        Vec::new()
                    },
                    downloaded,
                    total_bytes,
                );
                return Err(OfflineMediaError::Cancelled);
            }
            let chunk = match response.chunk().await {
                Ok(Some(chunk)) => chunk,
                Ok(None) => break,
                Err(error) => {
                    let _ = file.sync_all();
                    self.persist_completed_ranges(
                        media_id,
                        &if downloaded > 0 {
                            vec![(0, downloaded)]
                        } else {
                            Vec::new()
                        },
                        downloaded,
                        total_bytes,
                    );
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
            if let Some(speed) = tracker.record(chunk.len() as u64, false) {
                self.record_progress(media_id, downloaded, total_bytes, speed);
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
            part_path,
            total_bytes,
            content_type,
            automatic,
        )
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_response_at(
        &self,
        media_id: &str,
        mut response: reqwest::Response,
        file: &mut File,
        start: u64,
        expected_len: u64,
        base_completed: u64,
        total_bytes: Option<u64>,
        available: u64,
        tracker: &mut SpeedTracker,
    ) -> Result<u64, OfflineMediaError> {
        file.seek(SeekFrom::Start(start))
            .map_err(crate::offline_media::map_io_error)?;
        let mut written = 0u64;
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
                    return Err(crate::offline_media::map_reqwest_error(error));
                }
            };
            let clen = chunk.len() as u64;
            if written.saturating_add(clen) > expected_len {
                return Err(OfflineMediaError::Corrupt);
            }
            let end_pos = start.saturating_add(written).saturating_add(clen);
            if end_pos > self.config.max_file_bytes {
                return Err(OfflineMediaError::LimitExceeded);
            }
            if end_pos > available {
                return Err(OfflineMediaError::InsufficientStorage {
                    required: end_pos,
                    available,
                });
            }
            file.write_all(&chunk)
                .map_err(crate::offline_media::map_io_error)?;
            written = written.saturating_add(clen);
            if let Some(speed) = tracker.record(clen, false) {
                self.record_progress(
                    media_id,
                    base_completed.saturating_add(written),
                    total_bytes,
                    speed,
                );
            }
        }
        Ok(written)
    }

    #[allow(clippy::too_many_arguments)]
    fn update_entry_metadata(
        &self,
        media_id: &str,
        state: DownloadState,
        total_bytes: Option<u64>,
        content_type: Option<String>,
        etag: Option<String>,
        last_modified: Option<String>,
        completed_ranges: &[(u64, u64)],
        downloaded_bytes: u64,
    ) {
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(e) = st.entries.get_mut(media_id) {
                e.state = state;
                e.total_bytes = total_bytes;
                e.content_type = content_type;
                e.etag = etag;
                e.last_modified = last_modified;
                e.completed_ranges = completed_ranges.to_vec();
                e.downloaded_bytes = downloaded_bytes;
            }
        }
        let _ = self.persist_current();
        self.emit(DownloadEvent::StateChanged {
            media_id: media_id.to_owned(),
            state,
        });
        self.publish();
    }

    fn persist_completed_ranges(
        &self,
        media_id: &str,
        completed: &[(u64, u64)],
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
    ) {
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(e) = st.entries.get_mut(media_id) {
                e.completed_ranges = completed.to_vec();
                e.downloaded_bytes = downloaded_bytes;
                if total_bytes.is_some() {
                    e.total_bytes = total_bytes;
                }
            }
        }
        let _ = self.persist_current();
        self.publish();
    }

    fn clear_completed_ranges(&self, media_id: &str) {
        {
            let mut st = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(e) = st.entries.get_mut(media_id) {
                e.completed_ranges.clear();
                e.downloaded_bytes = 0;
            }
        }
        let _ = self.persist_current();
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
        let eta_seconds = compute_eta_seconds(total_bytes, downloaded_bytes, speed_bytes_per_sec);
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

async fn fetch_with_refresh(
    http: &Client,
    shared_url: &Arc<tokio::sync::Mutex<(Url, u32)>>,
    refresher: &Arc<UrlRefresherSlot>,
    range: Option<(u64, u64)>,
    if_range: Option<&str>,
) -> Result<(reqwest::Response, u32), OfflineMediaError> {
    loop {
        let (current_url, current_gen) = {
            let guard = shared_url.lock().await;
            (guard.0.clone(), guard.1)
        };
        let mut req = http.get(current_url);
        if let Some((start, end)) = range {
            req = req.header(RANGE, format!("bytes={start}-{end}"));
            if let Some(token) = if_range {
                req = req.header(IF_RANGE, token);
            }
        }
        let resp = req
            .send()
            .await
            .map_err(crate::offline_media::map_reqwest_error)?;
        let status = resp.status();
        if matches!(status, StatusCode::FORBIDDEN | StatusCode::GONE)
            && current_gen < MAX_URL_REFRESHES
        {
            let mut guard = shared_url.lock().await;
            if guard.1 > current_gen {
                // Another parallel worker already refreshed the URL; retry immediately.
                continue;
            }
            if let Some(fresh_url) = try_refresh_url(refresher).await {
                guard.0 = fresh_url;
                guard.1 = current_gen + 1;
                drop(guard);
                continue;
            }
        }
        return Ok((resp, current_gen));
    }
}

/// Exponential moving average speed tracker over bounded time windows.
struct SpeedTracker {
    ema: Option<f64>,
    window_bytes: u64,
    window_start: Instant,
}

impl SpeedTracker {
    fn new() -> Self {
        Self {
            ema: None,
            window_bytes: 0,
            window_start: Instant::now(),
        }
    }

    fn reset(&mut self) {
        self.ema = None;
        self.window_bytes = 0;
        self.window_start = Instant::now();
    }

    fn record(&mut self, bytes: u64, force: bool) -> Option<u64> {
        self.window_bytes = self.window_bytes.saturating_add(bytes);
        let elapsed = self.window_start.elapsed();
        if !force && elapsed < PROGRESS_EMIT_INTERVAL {
            return None;
        }
        let out = self.sample_with_elapsed(elapsed);
        self.window_bytes = 0;
        self.window_start = Instant::now();
        out
    }

    #[cfg(test)]
    fn record_at(&mut self, bytes: u64, elapsed: Duration) -> Option<u64> {
        self.window_bytes = self.window_bytes.saturating_add(bytes);
        let out = self.sample_with_elapsed(elapsed);
        self.window_bytes = 0;
        self.window_start = Instant::now();
        out
    }

    fn sample_with_elapsed(&mut self, elapsed: Duration) -> Option<u64> {
        let secs = elapsed.as_secs_f64();
        if !secs.is_finite() || secs <= 0.0 {
            return self.ema.map(|v| v.round().max(0.0) as u64);
        }
        if self.window_bytes == 0 {
            return self.ema.map(|v| v.round().max(0.0) as u64);
        }
        let sample = (self.window_bytes as f64) / secs;
        if !sample.is_finite() {
            return self.ema.map(|v| v.round().max(0.0) as u64);
        }
        let next = match self.ema {
            Some(prev) => SPEED_EMA_ALPHA * sample + (1.0 - SPEED_EMA_ALPHA) * prev,
            None => sample,
        };
        self.ema = Some(next);
        Some(next.round().max(0.0) as u64)
    }
}

fn compute_eta_seconds(
    total_bytes: Option<u64>,
    downloaded_bytes: u64,
    speed_bytes_per_sec: u64,
) -> Option<u64> {
    match (total_bytes, speed_bytes_per_sec) {
        (Some(total), speed) if speed > 0 && total > downloaded_bytes => {
            Some((total - downloaded_bytes) / speed)
        }
        _ => None,
    }
}

/// Merges overlapping or adjacent half-open `[start, end)` byte intervals in place.
fn merge_ranges(ranges: &mut Vec<(u64, u64)>) {
    ranges.retain(|&(start, end)| end > start);
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable();
    let mut write = 0usize;
    for read in 1..ranges.len() {
        let (start, end) = ranges[read];
        if start <= ranges[write].1 {
            ranges[write].1 = ranges[write].1.max(end);
        } else {
            write += 1;
            ranges[write] = (start, end);
        }
    }
    ranges.truncate(write + 1);
}

fn clamp_and_merge_ranges(ranges: &mut Vec<(u64, u64)>, limit: u64) {
    for (start, end) in ranges.iter_mut() {
        *start = (*start).min(limit);
        *end = (*end).min(limit);
    }
    merge_ranges(ranges);
}

fn total_covered(ranges: &[(u64, u64)]) -> u64 {
    ranges
        .iter()
        .fold(0u64, |acc, &(start, end)| acc.saturating_add(end.saturating_sub(start)))
}

fn contiguous_prefix(ranges: &[(u64, u64)]) -> u64 {
    let mut cursor = 0u64;
    for &(start, end) in ranges {
        if start > cursor {
            break;
        }
        if end > cursor {
            cursor = end;
        }
    }
    cursor
}

/// Produces inclusive `(start, end)` bounded chunks for every uncovered gap in `[0, total)`.
fn pending_chunks(total: u64, completed: &[(u64, u64)], chunk_size: u64) -> Vec<(u64, u64)> {
    let chunk_size = chunk_size.max(1);
    let mut out = Vec::new();
    let mut cursor = 0u64;
    for &(start, end) in completed {
        let gap_end = start.min(total);
        while cursor < gap_end {
            let req_end = cursor.saturating_add(chunk_size - 1).min(gap_end - 1);
            out.push((cursor, req_end));
            cursor = req_end.saturating_add(1);
        }
        if end > cursor {
            cursor = end.min(total);
        }
    }
    while cursor < total {
        let req_end = cursor.saturating_add(chunk_size - 1).min(total - 1);
        out.push((cursor, req_end));
        cursor = req_end.saturating_add(1);
    }
    out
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

fn map_media_http_error(is_youtube: bool, status: StatusCode) -> OfflineMediaError {
    if is_youtube && status == StatusCode::FORBIDDEN {
        OfflineMediaError::HttpStatus(status.as_u16())
    } else {
        OfflineMediaError::AuthRequired(format!("HTTP {}", status.as_u16()))
    }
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
