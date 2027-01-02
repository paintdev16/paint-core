//! Native JNI bridge for Android (Kotlin / Jetpack Compose) and JVM hosts.
//!
//! Uses only the standard library and existing locked dependencies (`serde_json`,
//! `tokio`, `playback_service`, `auth`, `client`). No new crates are required.
//!
//! All methods exchange UTF-8 JSON envelopes so Kotlin receives strongly typed
//! models and structured errors without risking unwinding across the FFI boundary.

use std::collections::{HashMap, VecDeque};
use std::ffi::{c_int, c_void};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering, compiler_fence};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

use crate::auth::{SessionError, SessionManager, SessionStatus};
use crate::library::FavoriteStatus;
use crate::playback_service::{
    AuthorizedMedia, AuthorizedServiceSource, EqualizerPreset, PlaybackEntry, PlaybackService,
    PlaybackServiceEvent, PlaybackServiceSnapshot, PlaybackServiceState, RepeatMode,
};
use crate::{
    AuthenticatedClient, AuthenticatedError, Client, ClientConfig, ClientContext, HomePage,
    LibraryCollectionCursor, LibraryCollectionItem, LibraryCollectionKind, LibraryCollectionPage,
    OfflineMediaStore, PersonalRadioContinuation, RadioTuning, SearchCategory, SuggestionHit,
    Track, TrackThumbnail,
};

const MAX_EVENTS_BUFFERED: usize = 256;

#[cfg(target_os = "android")]
static ANDROID_APPLICATION: std::sync::OnceLock<jni::objects::GlobalRef> =
    std::sync::OnceLock::new();

// Minimal JNI 1.6 function table offsets used by our bridge.
// Layout verified against the official JNI Specification (`jni.h` `JNINativeInterface_`).
#[allow(private_interfaces)]
#[repr(C)]
pub struct JniNativeInterface {
    _reserved: [*const c_void; 163],
    new_string:
        unsafe extern "system" fn(env: *mut JniEnv, units: *const u16, len: c_int) -> JString,
    get_string_length: unsafe extern "system" fn(env: *mut JniEnv, string: JString) -> c_int,
    get_string_chars: unsafe extern "system" fn(
        env: *mut JniEnv,
        string: JString,
        is_copy: *mut u8,
    ) -> *const u16,
    release_string_chars:
        unsafe extern "system" fn(env: *mut JniEnv, string: JString, units: *const u16),
    _reserved2: [*const c_void; 61],
    exception_check: unsafe extern "system" fn(env: *mut JniEnv) -> JBoolean,
}

type JniEnv = *const JniNativeInterface;
type JClass = *mut c_void;
type JString = *mut c_void;
type JLong = i64;
type JDouble = f64;
type JBoolean = u8;

unsafe fn read_jstring(env: *mut JniEnv, value: JString) -> Result<String, String> {
    if env.is_null() || value.is_null() {
        return Err("cadena nula".into());
    }
    let table = unsafe { &**env };
    if unsafe { (table.exception_check)(env) } != 0 {
        return Err("excepción JNI pendiente".into());
    }
    let length = usize::try_from(unsafe { (table.get_string_length)(env, value) })
        .map_err(|_| "longitud de cadena JNI inválida".to_owned())?;
    let ptr = unsafe { (table.get_string_chars)(env, value, std::ptr::null_mut()) };
    if ptr.is_null() {
        return Err("no se pudo leer la cadena JNI".into());
    }
    let result = String::from_utf16(unsafe { std::slice::from_raw_parts(ptr, length) })
        .map_err(|_| "la cadena JNI no es UTF-16 válida".to_owned());
    unsafe { (table.release_string_chars)(env, value, ptr) };
    result
}

unsafe fn write_jstring(env: *mut JniEnv, text: &str) -> JString {
    if env.is_null() {
        return std::ptr::null_mut();
    }
    let table = unsafe { &**env };
    if unsafe { (table.exception_check)(env) } != 0 {
        return std::ptr::null_mut();
    }
    let units = text.encode_utf16().collect::<Vec<_>>();
    let Ok(length) = c_int::try_from(units.len()) else {
        return std::ptr::null_mut();
    };
    unsafe { (table.new_string)(env, units.as_ptr(), length) }
}

fn ok_json(data: Value) -> String {
    json!({ "ok": true, "data": data }).to_string()
}

fn err_json(code: &str, message: impl Into<String>) -> String {
    json!({
        "ok": false,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
    .to_string()
}

fn guard_handle(handle: JLong) -> Option<&'static AndroidSdk> {
    if handle == 0 {
        None
    } else {
        Some(unsafe { &*(handle as *const AndroidSdk) })
    }
}

struct ActiveAccount {
    client: Arc<AuthenticatedClient>,
    account_id: String,
    expires_at_epoch_ms: u64,
}

#[derive(Default)]
struct AuthCursors {
    next_id: AtomicU64,
    library: Mutex<HashMap<u64, LibraryCollectionCursor>>,
    radio: Mutex<HashMap<u64, PersonalRadioContinuation>>,
}

impl AuthCursors {
    fn store_library(&self, cursor: LibraryCollectionCursor) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut map = self.library.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= 64 {
            map.clear();
        }
        map.insert(id, cursor);
        id
    }

    fn take_library(&self, id: u64) -> Option<LibraryCollectionCursor> {
        self.library
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id)
            .cloned()
    }

    fn store_radio(&self, cursor: PersonalRadioContinuation) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut map = self.radio.lock().unwrap_or_else(PoisonError::into_inner);
        if map.len() >= 64 {
            map.clear();
        }
        map.insert(id, cursor);
        id
    }

    fn clear(&self) {
        self.library
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        self.radio
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }
}

fn zeroize_bytes(bytes: &mut [u8]) {
    bytes.fill(0);
    compiler_fence(Ordering::SeqCst);
}

#[derive(Default)]
struct SpeedDialPoolCache {
    account_id: Option<String>,
    history_tracks: Vec<Track>,
    history_events: Vec<crate::ListeningEvent>,
    collections: Vec<crate::CatalogRow>,
    related_tracks: Vec<Track>,
    previous_ids: Vec<String>,
    recently_evicted_ids: VecDeque<String>,
    pinned_ids: Vec<String>,
    refresh_seq: u64,
    sources_expires_at: Option<std::time::Instant>,
}

const SPEED_DIAL_COOLDOWN_CAP: usize = 18;
const SPEED_DIAL_PIN_CAP: usize = 27;

struct AndroidSdk {
    runtime: Runtime,
    client: Arc<Client>,
    player: Mutex<Option<PlaybackService>>,
    sessions: Mutex<SessionManager>,
    local_sessions: Mutex<SessionManager>,
    auth: Arc<Mutex<Option<ActiveAccount>>>,
    cursors: AuthCursors,
    home_cache: crate::HomeFeedCache,
    speed_dial_cache: Mutex<SpeedDialPoolCache>,
    lyrics_offsets: Mutex<crate::LyricsOffsetStore>,
    lyrics_offsets_path: Mutex<Option<PathBuf>>,
    offline_store: Mutex<Option<Arc<OfflineMediaStore>>>,
    download_manager: Mutex<Option<Arc<crate::DownloadManager>>>,
    download_events: Arc<Mutex<VecDeque<crate::DownloadEvent>>>,
    events: Arc<Mutex<VecDeque<Value>>>,
    event_task: Mutex<Option<JoinHandle<()>>>,
    history_task: Mutex<Option<JoinHandle<()>>>,
    closed: Mutex<bool>,
}

impl Drop for AndroidSdk {
    fn drop(&mut self) {
        self.close();
    }
}

impl AndroidSdk {
    fn new(
        base_url: String,
        client_version: String,
        language: String,
        region: String,
    ) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(|e| format!("no se pudo crear runtime Tokio: {e}"))?;
        let client = Client::new(ClientConfig {
            base_url,
            context: ClientContext {
                client_version,
                language,
                region,
                visitor_data: None,
            },
            timeout: Duration::from_secs(15),
        })
        .map_err(|e| e.to_string())?;
        Ok(Self {
            runtime,
            client: Arc::new(client),
            player: Mutex::new(None),
            sessions: Mutex::new(SessionManager::default()),
            local_sessions: Mutex::new(SessionManager::default()),
            auth: Arc::new(Mutex::new(None)),
            cursors: AuthCursors::default(),
            home_cache: crate::HomeFeedCache::default(),
            speed_dial_cache: Mutex::new(SpeedDialPoolCache::default()),
            lyrics_offsets: Mutex::new(crate::LyricsOffsetStore::new()),
            lyrics_offsets_path: Mutex::new(None),
            offline_store: Mutex::new(None),
            download_manager: Mutex::new(None),
            download_events: Arc::new(Mutex::new(VecDeque::new())),
            events: Arc::new(Mutex::new(VecDeque::new())),
            event_task: Mutex::new(None),
            history_task: Mutex::new(None),
            closed: Mutex::new(false),
        })
    }

    fn ensure_open(&self) -> Result<(), String> {
        if *self.closed.lock().unwrap_or_else(PoisonError::into_inner) {
            Err("el SDK ya está cerrado".into())
        } else {
            Ok(())
        }
    }

    fn active_player(&self) -> Result<PlaybackService, String> {
        self.ensure_open()?;
        self.player
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .ok_or_else(|| "el reproductor no está abierto".into())
    }

    fn attach_player(&self, service: PlaybackService) {
        self.detach_event_task();
        let rx = service.subscribe_events();
        let events = Arc::clone(&self.events);
        let task = self.runtime.spawn(forward_events(rx, events));
        *self
            .event_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(task);
        let history_task = self.runtime.spawn(report_history_events(
            Arc::clone(&self.auth),
            service.subscribe_events(),
            service.subscribe(),
        ));
        *self
            .history_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(history_task);
        *self.player.lock().unwrap_or_else(PoisonError::into_inner) = Some(service);
    }

    fn detach_event_task(&self) {
        if let Some(task) = self
            .event_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
        if let Some(task) = self
            .history_task
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            task.abort();
        }
    }

    fn close_player(&self) {
        self.detach_event_task();
        let service = self
            .player
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(service) = service {
            let _ = self.runtime.block_on(service.stop());
        }
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    fn close(&self) {
        *self.closed.lock().unwrap_or_else(PoisonError::into_inner) = true;
        self.sign_out();
        self.close_player();
    }

    fn ensure_local_lease(&self) -> Result<crate::auth::SessionLease, String> {
        let mut sessions = self
            .local_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Ok(lease) = sessions.lease() {
            return Ok(lease);
        }
        let expiry = SystemTime::now() + Duration::from_secs(365 * 24 * 60 * 60);
        sessions
            .activate("android-local", expiry)
            .map_err(|e| e.to_string())?;
        sessions.lease().map_err(|e| e.to_string())
    }

    fn activate_session(
        &self,
        account_id: String,
        mut cookie: Vec<u8>,
        expires_at_epoch_ms: u64,
        session_index: u32,
        page_id: Option<String>,
    ) -> Result<Value, (&'static str, String)> {
        if let Err(e) = self.ensure_open() {
            zeroize_bytes(&mut cookie);
            return Err(("closed", e));
        }
        let expires_at = UNIX_EPOCH + Duration::from_millis(expires_at_epoch_ms);
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let result = (|| {
            if let Err(err) = sessions.activate(&account_id, expires_at) {
                return Err(map_session_error(err));
            }
            let lease = sessions.lease().map_err(map_session_error)?;
            let client = self
                .client
                .authenticated(lease, &cookie, session_index, page_id.as_deref())
                .map_err(|err| {
                    sessions.sign_out();
                    map_auth_error(err)
                })?;
            Ok(Arc::new(client))
        })();
        zeroize_bytes(&mut cookie);
        let client = result?;
        self.cursors.clear();
        self.home_cache.clear();
        *self
            .speed_dial_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = SpeedDialPoolCache::default();
        let cache_id = client.cache_id().to_owned();
        let active_page_id = client.page_id().map(str::to_owned);
        *self.auth.lock().unwrap_or_else(PoisonError::into_inner) = Some(ActiveAccount {
            client: Arc::clone(&client),
            account_id: account_id.clone(),
            expires_at_epoch_ms,
        });
        self.sync_player_auth(Some(Arc::clone(&client)));
        if let Some(dm) = self
            .download_manager
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            dm.set_authenticated_client(Some(Arc::clone(&client)));
        }
        #[cfg(feature = "native-youtube")]
        {
            // Proactive RotateCookies in the background right after session activation,
            // matching `grapedjuice/aeri`.
            let rotate_client = Arc::clone(&client);
            self.runtime.spawn(async move {
                if let Ok(http) = crate::native_source::http_client().await {
                    let _ = rotate_client.rotate_cookies_endpoint(&http, false).await;
                }
            });
        }
        Ok(json!({
            "status": "authenticated",
            "accountId": account_id,
            "expiresAtEpochMs": expires_at_epoch_ms,
            "pageId": active_page_id,
            "cacheId": cache_id,
            "userId": Value::Null,
        }))
    }

    fn sign_out(&self) {
        self.cursors.clear();
        self.home_cache.clear();
        *self
            .speed_dial_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = SpeedDialPoolCache::default();
        *self.auth.lock().unwrap_or_else(PoisonError::into_inner) = None;
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sign_out();
        self.sync_player_auth(None);
        if let Some(dm) = self
            .download_manager
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            dm.set_authenticated_client(None);
        }
        crate::network::reset_clients();
        #[cfg(feature = "native-youtube")]
        crate::native_source::reset_session_state();
    }

    fn sync_player_auth(&self, client: Option<Arc<AuthenticatedClient>>) {
        let player = self
            .player
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(player) = player {
            let _ = self
                .runtime
                .block_on(player.set_authenticated_client(client));
        }
    }

    fn load_playlist(&self, playlist_id: &str) -> Result<Value, (&'static str, String)> {
        self.ensure_open().map_err(|e| ("closed", e))?;
        let active_auth = self
            .auth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|a| Arc::clone(&a.client));
        let pl = if let Some(auth) = active_auth {
            self.runtime
                .block_on(auth.playlist(playlist_id))
                .map_err(map_auth_error)?
        } else {
            self.runtime
                .block_on(self.client.playlist(playlist_id))
                .map_err(|e| ("catalog", e.to_string()))?
        };
        Ok(json!({
            "playlistId": pl.playlist_id,
            "title": pl.title,
            "author": pl.author,
            "description": pl.description,
            "tracks": pl.tracks,
            "thumbnails": pl.thumbnails,
            "hasMore": pl.continuation.is_some(),
            "continuation": pl.continuation.as_ref().map(|cursor| &cursor.0),
        }))
    }

    fn load_next_playlist_page(
        &self,
        cursor: &crate::PlaylistContinuation,
    ) -> Result<Value, (&'static str, String)> {
        self.ensure_open().map_err(|e| ("closed", e))?;
        let active_auth = self
            .auth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|a| Arc::clone(&a.client));
        let page = if let Some(auth) = active_auth {
            self.runtime
                .block_on(auth.next_playlist_page(cursor))
                .map_err(map_auth_error)?
        } else {
            self.runtime
                .block_on(self.client.next_playlist_page(cursor))
                .map_err(|e| ("catalog", e.to_string()))?
        };
        Ok(json!({
            "tracks": page.tracks,
            "continuation": page.continuation.as_ref().map(|next| &next.0),
        }))
    }

    fn session_status(&self) -> Value {
        let status = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status();
        let active = self.auth.lock().unwrap_or_else(PoisonError::into_inner);
        match status {
            SessionStatus::Authenticated => json!({
                "status": "authenticated",
                "accountId": active.as_ref().map(|a| a.account_id.as_str()),
                "expiresAtEpochMs": active.as_ref().map(|a| a.expires_at_epoch_ms),
                "pageId": active.as_ref().and_then(|a| a.client.page_id()),
                "cacheId": active.as_ref().map(|a| a.client.cache_id()),
                "userId": active.as_ref().and_then(|a| a.client.user_id()),
            }),
            SessionStatus::Expired => json!({
                "status": "expired",
                "accountId": active.as_ref().map(|a| a.account_id.as_str()),
                "expiresAtEpochMs": active.as_ref().map(|a| a.expires_at_epoch_ms),
                "pageId": active.as_ref().and_then(|a| a.client.page_id()),
                "cacheId": active.as_ref().map(|a| a.client.cache_id()),
                "userId": active.as_ref().and_then(|a| a.client.user_id()),
            }),
            SessionStatus::Anonymous => json!({
                "status": "anonymous",
                "accountId": Value::Null,
                "expiresAtEpochMs": Value::Null,
                "pageId": Value::Null,
                "cacheId": Value::Null,
                "userId": Value::Null,
            }),
        }
    }

    fn active_auth_client(&self) -> Result<Arc<AuthenticatedClient>, (&'static str, String)> {
        self.active_auth_account().map(|(client, _)| client)
    }

    fn active_auth_account(
        &self,
    ) -> Result<(Arc<AuthenticatedClient>, String), (&'static str, String)> {
        self.ensure_open().map_err(|e| ("closed", e))?;
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let _lease = sessions.lease().map_err(map_session_error)?;
        self.auth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map(|a| (Arc::clone(&a.client), a.account_id.clone()))
            .ok_or_else(|| {
                (
                    "session_anonymous",
                    "la operación requiere una sesión activa".into(),
                )
            })
    }

    fn build_local_speed_dial_section(
        &self,
        auth: &Arc<AuthenticatedClient>,
        account_id: &str,
        seed: u64,
        force_refresh: bool,
    ) -> Option<crate::HomeFeedSection> {
        let now = std::time::Instant::now();
        let (
            sources_fresh,
            mut history_tracks,
            mut history_events,
            mut collections,
            mut related_tracks,
            previous_ids,
            cooldown_ids,
            pinned_ids,
        ) = {
            let mut cache = self
                .speed_dial_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if cache.account_id.as_deref() != Some(account_id) {
                let preserved_pins = std::mem::take(&mut cache.pinned_ids);
                *cache = SpeedDialPoolCache {
                    account_id: Some(account_id.to_owned()),
                    pinned_ids: preserved_pins,
                    ..Default::default()
                };
            }
            let fresh = !force_refresh && cache.sources_expires_at.is_some_and(|exp| now < exp);
            (
                fresh,
                cache.history_tracks.clone(),
                cache.history_events.clone(),
                cache.collections.clone(),
                cache.related_tracks.clone(),
                cache.previous_ids.clone(),
                cache.recently_evicted_ids.iter().cloned().collect::<Vec<_>>(),
                cache.pinned_ids.clone(),
            )
        };

        let mut hist_status: String = if sources_fresh {
            "cached".to_owned()
        } else {
            "skipped".to_owned()
        };

        if !sources_fresh {
            let public_client = Arc::clone(&self.client);
            let auth_client = Arc::clone(auth);
            let fetched = self.runtime.block_on(async move {
                let (hist_res, pl_res, fav_res) = tokio::join!(
                    tokio::time::timeout(Duration::from_secs(8), auth_client.history_page(None)),
                    tokio::time::timeout(Duration::from_secs(6), auth_client.saved_playlists()),
                    tokio::time::timeout(
                        Duration::from_secs(6),
                        auth_client.favorite_tracks_page(None)
                    ),
                );

                let mut seen_tracks = std::collections::HashSet::new();
                let mut tracks = Vec::new();
                let mut events = Vec::new();
                fn push_history(
                    entries: Vec<crate::library::HistoryEntry>,
                    seen_tracks: &mut std::collections::HashSet<String>,
                    tracks: &mut Vec<Track>,
                    events: &mut Vec<crate::ListeningEvent>,
                ) {
                    for entry in entries {
                        let played_at_unix = entry
                            .played_at
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map(|d| d.as_secs())
                            .unwrap_or(0);
                        events.push(crate::ListeningEvent {
                            video_id: entry.track.video_id.clone(),
                            title: Some(entry.track.title.clone()),
                            artists: entry.track.artists.clone(),
                            listened_seconds: 0,
                            played_at_unix,
                        });
                        if seen_tracks.insert(entry.track.video_id.clone()) {
                            tracks.push(entry.track);
                        }
                    }
                }

                let mut next_history_cursor = None;
                let (h_ok, h_status) = match hist_res {
                    Ok(Ok(page)) => {
                        let count = page.entries.len();
                        next_history_cursor = page.continuation;
                        push_history(page.entries, &mut seen_tracks, &mut tracks, &mut events);
                        (true, format!("ok({count})"))
                    }
                    Ok(Err(err)) => {
                        let (code, _) = map_auth_error(err);
                        (false, format!("err({code})"))
                    }
                    Err(_) => (false, "timeout".to_owned()),
                };
                if tracks.len() < 20
                    && let Some(cursor) = next_history_cursor.filter(|c| !c.trim().is_empty())
                    && let Ok(Ok(page2)) = tokio::time::timeout(
                        Duration::from_secs(6),
                        auth_client.history_page(Some(&cursor)),
                    )
                    .await
                {
                    push_history(page2.entries, &mut seen_tracks, &mut tracks, &mut events);
                }

                let mut cols = Vec::new();
                let mut has_lm = false;
                if let Ok(Ok(playlists)) = pl_res {
                    for summary in playlists.into_iter().take(12) {
                        if summary.browse_id.trim().is_empty() || summary.title.trim().is_empty() {
                            continue;
                        }
                        if summary.browse_id == "LM" || summary.browse_id == "VLLM" {
                            has_lm = true;
                        }
                        cols.push(crate::CatalogRow {
                            hit: crate::SuggestionHit::Playlist(crate::PlaylistResult {
                                playlist_id: summary.browse_id,
                                title: summary.title,
                                author: None,
                                thumbnails: Vec::new(),
                            }),
                            subtitle: None,
                            credits_browse_id: None,
                        });
                    }
                }
                if !has_lm
                    && let Ok(Ok(fav_page)) = fav_res
                    && let Some(first_fav) = fav_page.tracks.first()
                {
                    cols.insert(
                        0,
                        crate::CatalogRow {
                            hit: crate::SuggestionHit::Playlist(crate::PlaylistResult {
                                playlist_id: "LM".to_owned(),
                                title: "Música que te gusta".to_owned(),
                                author: Some("YouTube Music".to_owned()),
                                thumbnails: first_fav.thumbnails.clone(),
                            }),
                            subtitle: None,
                            credits_browse_id: None,
                        },
                    );
                }

                let mut seen_artists = std::collections::HashSet::new();
                let mut seeds = Vec::new();
                for track in &tracks {
                    if seeds.len() >= 4 {
                        break;
                    }
                    let artist_key = track
                        .artists
                        .first()
                        .map(|a| a.trim().to_lowercase())
                        .unwrap_or_default();
                    if artist_key.is_empty() || seen_artists.insert(artist_key) {
                        seeds.push(track.video_id.clone());
                    }
                }

                let mut related = Vec::new();
                let mut seen_related = seen_tracks;
                let fetch_radio = |video_id: Option<&String>| {
                    let client = Arc::clone(&public_client);
                    let id = video_id.cloned();
                    async move {
                        let id = id?;
                        tokio::time::timeout(Duration::from_secs(4), client.radio(&id))
                            .await
                            .ok()?
                            .ok()
                    }
                };
                let (r1, r2, r3, r4) = tokio::join!(
                    fetch_radio(seeds.first()),
                    fetch_radio(seeds.get(1)),
                    fetch_radio(seeds.get(2)),
                    fetch_radio(seeds.get(3)),
                );
                for page in [r1, r2, r3, r4].into_iter().flatten() {
                    for track in page.tracks {
                        if !track.video_id.is_empty()
                            && seen_related.insert(track.video_id.clone())
                        {
                            related.push(track);
                        }
                    }
                }

                (tracks, events, cols, related, h_ok, h_status)
            });

            if !fetched.0.is_empty() {
                history_tracks = fetched.0;
                history_events = fetched.1;
            }
            if !fetched.2.is_empty() {
                collections = fetched.2;
            }
            if !fetched.3.is_empty() {
                related_tracks = fetched.3;
            }
            let hist_ok = fetched.4;
            hist_status = fetched.5;

            let mut cache = self
                .speed_dial_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if cache.account_id.as_deref() == Some(account_id) {
                cache.history_tracks = history_tracks.clone();
                cache.history_events = history_events.clone();
                cache.collections = collections.clone();
                cache.related_tracks = related_tracks.clone();
                // Do not cache transient history errors/timeouts so the next Home load retries.
                cache.sources_expires_at = if !history_tracks.is_empty() {
                    Some(std::time::Instant::now() + Duration::from_secs(15 * 60))
                } else if hist_ok {
                    Some(std::time::Instant::now() + Duration::from_secs(120))
                } else {
                    None
                };
            }
        }

        crate::android_diag(&format!(
            "speed_dial sources fresh={sources_fresh} force={force_refresh} hist={hist_status} hist_n={} cols_n={} related_n={} pinned_n={}",
            history_tracks.len(),
            collections.len(),
            related_tracks.len(),
            pinned_ids.len()
        ));

        if history_tracks.is_empty() && history_events.is_empty() {
            return None;
        }

        let effective_seed = {
            let mut cache = self
                .speed_dial_cache
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if cache.account_id.as_deref() != Some(account_id) {
                return None;
            }
            if force_refresh || seed > 0 {
                cache.refresh_seq = cache.refresh_seq.wrapping_add(1).max(1);
                if seed > 0 {
                    seed
                } else {
                    cache.refresh_seq
                }
            } else {
                cache.refresh_seq
            }
        };

        let section = crate::home_feed::generators::build_speed_dial_pool_with_state(
            &history_tracks,
            &history_events,
            &collections,
            &related_tracks,
            &previous_ids,
            effective_seed,
            crate::home_feed::generators::SpeedDialPoolState {
                cooldown_ids: &cooldown_ids,
                pinned_ids: &pinned_ids,
            },
            &crate::home_feed::generators::SpeedDialPoolConfig::default(),
        )?;

        let new_ids: Vec<String> = section
            .items
            .iter()
            .map(|item| item.row.hit.dedup_key().1.to_owned())
            .collect();
        let new_id_set: std::collections::HashSet<&str> =
            new_ids.iter().map(String::as_str).collect();
        let mut cache = self
            .speed_dial_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if cache.account_id.as_deref() == Some(account_id) {
            if force_refresh || seed > 0 {
                for prev in &previous_ids {
                    if !new_id_set.contains(prev.as_str()) {
                        cache.recently_evicted_ids.retain(|id| id != prev);
                        cache.recently_evicted_ids.push_back(prev.clone());
                        while cache.recently_evicted_ids.len() > SPEED_DIAL_COOLDOWN_CAP {
                            cache.recently_evicted_ids.pop_front();
                        }
                    }
                }
            }
            cache.previous_ids = new_ids;
        }
        crate::android_diag(&format!(
            "speed_dial built items={} seed={effective_seed}",
            section.items.len()
        ));
        Some(section)
    }
}

/// Replaces the in-memory pinned Speed Dial catalog IDs for the active session.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetSpeedDialPins(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    ids_json: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let raw = if ids_json.is_null() {
            "[]".to_owned()
        } else {
            match unsafe { read_jstring(env, ids_json) } {
                Ok(text) => text,
                Err(e) => return err_json("invalid_arg", e),
            }
        };
        let parsed: Vec<String> = match serde_json::from_str(&raw) {
            Ok(list) => list,
            Err(e) => return err_json("invalid_arg", format!("JSON inválido de pines: {e}")),
        };
        let mut seen = std::collections::HashSet::new();
        let clean: Vec<String> = parsed
            .into_iter()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty() && seen.insert(id.clone()))
            .take(SPEED_DIAL_PIN_CAP)
            .collect();
        let count = clean.len();
        sdk.speed_dial_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pinned_ids = clean;
        ok_json(json!({ "pinnedCount": count }))
    });
    unsafe { write_jstring(env, &json) }
}

fn map_session_error(err: SessionError) -> (&'static str, String) {
    let code = match err {
        SessionError::Anonymous => "session_anonymous",
        SessionError::Expired => "session_expired",
        SessionError::Revoked => "session_revoked",
        SessionError::InvalidAccount => "invalid_credential",
        SessionError::DifferentSession => "session_revoked",
    };
    (code, err.to_string())
}

fn map_auth_error(err: AuthenticatedError) -> (&'static str, String) {
    match err {
        AuthenticatedError::Session(s) => map_session_error(s),
        AuthenticatedError::InvalidCredential => ("invalid_credential", err.to_string()),
        AuthenticatedError::Rejected => ("auth_rejected", err.to_string()),
        other => ("catalog", other.to_string()),
    }
}

fn serialize_home_page(home: &HomePage) -> Value {
    let rich = crate::HomeFeedPage::from_legacy(home);
    serialize_home_feed_page(&rich)
}

fn serialize_home_feed_page(page: &crate::HomeFeedPage) -> Value {
    let chips: Vec<Value> = page
        .chips
        .iter()
        .map(|chip| {
            json!({
                "id": chip.id,
                "title": chip.title,
                "params": chip.params,
                "browseId": chip.browse_id,
                "selected": chip.selected,
            })
        })
        .collect();
    let sections: Vec<Value> = page
        .sections
        .iter()
        .map(|section| {
            let presentation = match section.presentation {
                crate::HomeSectionPresentation::HorizontalCarousel => "horizontal_carousel",
                crate::HomeSectionPresentation::VerticalList => "vertical_list",
                crate::HomeSectionPresentation::Grid => "grid",
                crate::HomeSectionPresentation::FeaturedCard => "featured_card",
                crate::HomeSectionPresentation::MultiRowHorizontalList => {
                    "multi_row_horizontal_list"
                }
                crate::HomeSectionPresentation::Unknown => "unknown",
            };
            let provenance = match section.provenance {
                crate::HomeSectionProvenance::Official => "official",
                crate::HomeSectionProvenance::LocalGenerated => "local_generated",
            };
            let navigation = section.navigation.as_ref().map(|nav| {
                json!({
                    "browseId": nav.browse_id,
                    "params": nav.params,
                    "playlistId": nav.playlist_id,
                    "label": nav.label,
                })
            });
            let items: Vec<Value> = section
                .items
                .iter()
                .map(|item| {
                    let mut value = serialize_catalog_item(&item.row.hit);
                    value["subtitle"] = json!(item.row.subtitle);
                    value["creditsBrowseId"] = json!(item.row.credits_browse_id);
                    value["radioAvailable"] = json!(item.radio_available);
                    value
                })
                .collect();
            json!({
                "id": section.id,
                "title": section.title,
                "subtitle": section.subtitle,
                "thumbnail": section.thumbnail,
                "own": section.own,
                "kind": section.kind.as_str(),
                "presentation": presentation,
                "itemsPerColumn": section.items_per_column,
                "provenance": provenance,
                "rawRenderer": section.raw_renderer,
                "navigation": navigation,
                "items": items,
            })
        })
        .collect();
    let composition_mode = match page.composition_mode {
        crate::HomeCompositionMode::Original => "original",
        crate::HomeCompositionMode::Personalized => "personalized",
    };
    json!({
        "chips": chips,
        "sections": sections,
        "continuation": page.continuation,
        "compositionMode": composition_mode,
        "stale": page.stale,
    })
}

fn parse_home_composition_mode(raw: Option<&str>) -> crate::HomeCompositionMode {
    match raw.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("personalized") => crate::HomeCompositionMode::Personalized,
        _ => crate::HomeCompositionMode::Original,
    }
}

fn serialize_library_collection(page: &LibraryCollectionPage, cursors: &AuthCursors) -> Value {
    let kind = match page.kind {
        LibraryCollectionKind::Songs => "songs",
        LibraryCollectionKind::Albums => "albums",
        LibraryCollectionKind::FollowedArtists => "artists",
        LibraryCollectionKind::Podcasts => "podcasts",
        LibraryCollectionKind::SavedEpisodes => "episodes",
        LibraryCollectionKind::UploadedSongs => "uploaded_songs",
    };
    let items: Vec<Value> = page
        .items
        .iter()
        .map(|item| match item {
            LibraryCollectionItem::Song(song) => json!({
                "type": "song",
                "id": song.track.video_id,
                "title": song.track.title,
                "thumbnails": song.track.thumbnails,
                "track": song.track,
                "durationSeconds": song.track.duration_seconds,
            }),
            LibraryCollectionItem::Album(album) => json!({
                "type": "album",
                "id": album.browse_id,
                "title": album.title,
                "artists": album.subtitle.as_deref().into_iter().collect::<Vec<_>>(),
                "thumbnails": album.thumbnails,
            }),
            LibraryCollectionItem::Artist(artist) => json!({
                "type": "artist",
                "id": artist.channel_id,
                "title": artist.title,
                "thumbnails": artist.thumbnails,
            }),
            LibraryCollectionItem::Podcast(show) => json!({
                "type": "podcast_show",
                "id": show.browse_id,
                "title": show.title,
                "thumbnails": show.thumbnails,
            }),
            LibraryCollectionItem::Episode(ep) => json!({
                "type": "podcast_episode",
                "id": ep.episode.video_id,
                "title": ep.episode.title,
                "thumbnails": ep.episode.thumbnails,
                "durationSeconds": ep.episode.duration_seconds,
            }),
            LibraryCollectionItem::UploadedSong(song) => json!({
                "type": "uploaded_song",
                "id": song.track.video_id,
                "entityId": song.entity_id,
                "title": song.track.title,
                "thumbnails": song.track.thumbnails,
                "track": song.track,
                "durationSeconds": song.track.duration_seconds,
            }),
        })
        .collect();
    let cursor_id = page
        .continuation
        .as_ref()
        .map(|c| cursors.store_library(c.clone()));
    json!({
        "kind": kind,
        "items": items,
        "cursorId": cursor_id,
    })
}

fn parse_library_kind(kind: &str) -> Result<LibraryCollectionKind, String> {
    match kind.trim().to_ascii_lowercase().as_str() {
        "songs" => Ok(LibraryCollectionKind::Songs),
        "albums" => Ok(LibraryCollectionKind::Albums),
        "artists" | "followed_artists" | "followedartists" => {
            Ok(LibraryCollectionKind::FollowedArtists)
        }
        "podcasts" => Ok(LibraryCollectionKind::Podcasts),
        "episodes" | "saved_episodes" | "savedepisodes" => Ok(LibraryCollectionKind::SavedEpisodes),
        "uploaded" | "uploaded_songs" | "uploadedsongs" => Ok(LibraryCollectionKind::UploadedSongs),
        _ => Err(format!("colección de biblioteca inválida: {kind}")),
    }
}

async fn forward_events(
    mut rx: broadcast::Receiver<PlaybackServiceEvent>,
    sink: Arc<Mutex<VecDeque<Value>>>,
) {
    loop {
        match rx.recv().await {
            Ok(event) => {
                let value = serialize_event(&event);
                let mut queue = sink.lock().unwrap_or_else(PoisonError::into_inner);
                if queue.len() >= MAX_EVENTS_BUFFERED {
                    queue.pop_front();
                }
                queue.push_back(value);
            }
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

fn auth_still_matches(
    auth_slot: &Arc<Mutex<Option<ActiveAccount>>>,
    client: &Arc<AuthenticatedClient>,
) -> bool {
    auth_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|active| Arc::ptr_eq(&active.client, client))
}

#[cfg(target_os = "android")]
fn log_history(message: &str) {
    use std::ffi::{CString, c_char};
    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }
    const ANDROID_LOG_INFO: c_int = 4;
    if let (Ok(tag), Ok(text)) = (CString::new("PaintCoreHistory"), CString::new(message)) {
        unsafe {
            __android_log_write(ANDROID_LOG_INFO, tag.as_ptr(), text.as_ptr());
        }
    }
}

#[cfg(not(target_os = "android"))]
fn log_history(_message: &str) {}

fn advance_history_generation(tx: &tokio::sync::watch::Sender<u64>) -> u64 {
    let generation = (*tx.borrow()).wrapping_add(1);
    // The next playback task subscribes after this update, possibly with no live receivers.
    tx.send_replace(generation);
    generation
}

async fn report_history_events(
    auth_slot: Arc<Mutex<Option<ActiveAccount>>>,
    mut events: broadcast::Receiver<PlaybackServiceEvent>,
    snapshots: tokio::sync::watch::Receiver<PlaybackServiceSnapshot>,
) {
    let (gen_tx, _) = tokio::sync::watch::channel(0u64);
    loop {
        match events.recv().await {
            Ok(PlaybackServiceEvent::Started(entry)) => {
                let active_gen = advance_history_generation(&gen_tx);
                if !crate::is_youtube_video_id(&entry.video_id) {
                    log_history(&format!("skip non_yt id={} vid={}", entry.id, entry.video_id));
                    continue;
                }
                let is_local_current = {
                    let snap = snapshots.borrow();
                    snap.current.as_ref().is_some_and(|cur| cur.id == entry.id)
                        && snap.local_audio == Some(true)
                };
                let Some(auth) = auth_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .map(|active| Arc::clone(&active.client))
                else {
                    log_history(&format!(
                        "skip no_auth id={} vid={} local={is_local_current}",
                        entry.id, entry.video_id
                    ));
                    continue;
                };
                log_history(&format!(
                    "started id={} vid={} local={is_local_current}",
                    entry.id, entry.video_id
                ));
                tokio::spawn(report_single_play(
                    Arc::clone(&auth_slot),
                    auth,
                    entry.id,
                    entry.video_id,
                    is_local_current,
                    active_gen,
                    gen_tx.subscribe(),
                    snapshots.clone(),
                ));
            }
            Ok(PlaybackServiceEvent::Finished(_)) => {
                advance_history_generation(&gen_tx);
            }
            Ok(_) => {}
            Err(broadcast::error::RecvError::Lagged(_)) => continue,
            Err(broadcast::error::RecvError::Closed) => {
                advance_history_generation(&gen_tx);
                break;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn report_single_play(
    auth_slot: Arc<Mutex<Option<ActiveAccount>>>,
    auth: Arc<AuthenticatedClient>,
    entry_id: u64,
    video_id: String,
    is_local: bool,
    my_gen: u64,
    mut gen_rx: tokio::sync::watch::Receiver<u64>,
    snapshots: tokio::sync::watch::Receiver<PlaybackServiceSnapshot>,
) {
    if !auth_still_matches(&auth_slot, &auth) {
        log_history(&format!("abort auth_changed_start vid={video_id}"));
        return;
    }
    if !is_local {
        // Let the first audio block finish downloading before fetching base.js for sts.
        tokio::select! {
            changed = gen_rx.changed() => {
                if changed.is_err() || *gen_rx.borrow() != my_gen {
                    log_history(&format!("abort replaced_early vid={video_id}"));
                    return;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
    }
    if !auth_still_matches(&auth_slot, &auth) {
        log_history(&format!("abort auth_changed_post_delay vid={video_id}"));
        return;
    }
    #[cfg(feature = "native-youtube")]
    let sts = match crate::network::shared_client("PaintMusic") {
        Ok(http) => match tokio::time::timeout(
            Duration::from_secs(25),
            crate::jsc::global_solver().web_sts(&http),
        )
        .await
        {
            Ok(Ok(sts)) => {
                log_history(&format!("sts ok vid={video_id} sts={sts}"));
                Some(sts)
            }
            Ok(Err(err)) => {
                log_history(&format!("sts err vid={video_id} err={err}"));
                None
            }
            Err(_) => {
                log_history(&format!("sts timeout vid={video_id}"));
                None
            }
        },
        Err(err) => {
            log_history(&format!("sts client_err vid={video_id} err={err}"));
            None
        }
    };
    #[cfg(not(feature = "native-youtube"))]
    let sts: Option<u32> = None;

    if *gen_rx.borrow() != my_gen || !auth_still_matches(&auth_slot, &auth) {
        log_history(&format!("abort superseded_after_sts vid={video_id}"));
        return;
    }
    let session = match auth.report_play_start(&video_id, sts).await {
        Ok(session) => {
            log_history(&format!(
                "play_start ok vid={video_id} sts={sts:?} flush={:?}",
                session.flush_at
            ));
            session
        }
        Err(AuthenticatedError::Request(
            err @ (crate::Error::Timeout | crate::Error::Transport),
        )) => {
            log_history(&format!("play_start retry vid={video_id} err={err}"));
            tokio::select! {
                changed = gen_rx.changed() => {
                    if changed.is_err() || *gen_rx.borrow() != my_gen {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            if !auth_still_matches(&auth_slot, &auth) {
                return;
            }
            match auth.report_play_start(&video_id, sts).await {
                Ok(session) => {
                    log_history(&format!("play_start_retry ok vid={video_id}"));
                    session
                }
                Err(err) => {
                    log_history(&format!("play_start_retry err vid={video_id} err={err}"));
                    return;
                }
            }
        }
        Err(err) => {
            log_history(&format!("play_start err vid={video_id} sts={sts:?} err={err}"));
            return;
        }
    };
    let mut flush = session.flush_at.iter().copied();
    let mut due = flush.next().unwrap_or(session.flush_every);
    let initial_pos = snapshots.borrow().position.as_secs_f64();
    let (mut from, mut at) = (initial_pos, initial_pos);
    let mut active_secs = 0.0f64;
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.tick().await;

    loop {
        let mut gone = false;
        tokio::select! {
            changed = gen_rx.changed() => {
                if changed.is_err() || *gen_rx.borrow() != my_gen {
                    gone = true;
                }
            }
            _ = ticker.tick() => {}
        }
        if !gone {
            let snap = snapshots.borrow();
            let still_current = snap.current.as_ref().is_some_and(|cur| cur.id == entry_id);
            if !still_current {
                gone = true;
            } else if snap.state == PlaybackServiceState::Playing {
                active_secs += 1.0;
                let now = snap.position.as_secs_f64();
                if now < at || now > at + 5.0 {
                    from = now;
                }
                at = now;
            }
        }
        if !auth_still_matches(&auth_slot, &auth) {
            return;
        }
        if gone || active_secs >= due as f64 {
            if at > from || gone {
                match auth
                    .report_watchtime(&session, from, at, active_secs, gone)
                    .await
                {
                    Ok(()) => log_history(&format!(
                        "watchtime ok vid={video_id} from={from:.1} to={at:.1} final={gone}"
                    )),
                    Err(err) => log_history(&format!(
                        "watchtime err vid={video_id} from={from:.1} to={at:.1} final={gone} err={err}"
                    )),
                }
                from = at;
            }
            if gone {
                return;
            }
            due = flush.next().unwrap_or(due + session.flush_every);
        }
    }
}

fn serialize_entry(entry: &PlaybackEntry) -> Value {
    json!({
        "id": entry.id,
        "videoId": entry.video_id,
        "title": entry.track.as_ref().map(|t| t.title.as_str()),
        "artists": entry.track.as_ref().map(|t| t.artists.clone()).unwrap_or_default(),
        "albumTitle": entry.track.as_ref().and_then(|t| t.album_title.as_deref()),
        "durationSeconds": entry.track.as_ref().and_then(|t| t.duration_seconds),
        "thumbnails": entry.track.as_ref().map(|t| &t.thumbnails),
    })
}

fn serialize_snapshot(snapshot: &PlaybackServiceSnapshot) -> Value {
    let state = match snapshot.state {
        PlaybackServiceState::Idle => "idle",
        PlaybackServiceState::Loading => "loading",
        PlaybackServiceState::Playing => "playing",
        PlaybackServiceState::Paused => "paused",
        PlaybackServiceState::Seeking => "seeking",
        PlaybackServiceState::Failed => "failed",
    };
    let repeat_mode = match snapshot.repeat_mode {
        RepeatMode::Off => "off",
        RepeatMode::Track => "track",
        RepeatMode::Queue => "queue",
    };
    let active_codec = snapshot
        .active_codec
        .map(|c| format!("{c:?}").to_lowercase());
    let eq_preset = format!("{:?}", snapshot.equalizer_preset()).to_lowercase();
    let active_quality = snapshot.active_codec.map(|codec| {
        let q_codec = match codec {
            crate::native_source::AudioCodec::Aac => crate::quality::Codec::Aac,
            crate::native_source::AudioCodec::Opus => crate::quality::Codec::Opus,
        };
        let origin = if snapshot.local_audio == Some(true) {
            crate::quality::Origin::Downloaded {
                ext: match q_codec {
                    crate::quality::Codec::Opus => "opus".into(),
                    _ => "m4a".into(),
                },
            }
        } else {
            crate::quality::Origin::Stream
        };
        let kbps = snapshot.active_bitrate_bps.map(|b| (b + 500) / 1000);
        let info = crate::quality::StreamInfo::new(q_codec, None, kbps, origin);
        json!({
            "codec": info.codec.display_name().unwrap_or("Audio"),
            "origin": match &info.origin {
                crate::quality::Origin::Downloaded { .. } => "downloaded",
                crate::quality::Origin::Premium => "premium",
                crate::quality::Origin::Cached { .. } => "cached",
                crate::quality::Origin::Source { .. } => "source",
                crate::quality::Origin::Podcast => "podcast",
                crate::quality::Origin::Stream => "stream",
            },
            "itag": info.itag,
            "kbps": info.kbps,
            "sampleRate": info.sample_rate,
        })
    });
    json!({
        "state": state,
        "repeatMode": repeat_mode,
        "shuffle": snapshot.shuffle,
        "smartShuffle": snapshot.smart_shuffle,
        "current": snapshot.current.as_ref().map(serialize_entry),
        "currentAuthorized": snapshot.current_authorized,
        "played": snapshot.played.iter().map(serialize_entry).collect::<Vec<_>>(),
        "queue": snapshot.queue.iter().map(serialize_entry).collect::<Vec<_>>(),
        "upNext": snapshot.up_next.iter().map(serialize_entry).collect::<Vec<_>>(),
        "autoplay": snapshot.autoplay,
        "autoplayQueue": snapshot.autoplay_queue.iter().map(serialize_entry).collect::<Vec<_>>(),
        "autoplayLoading": snapshot.autoplay_loading,
        "radioChips": snapshot.radio_chips.iter().map(|c| json!({
            "title": c.title,
            "mix": c.mix,
            "selected": c.selected,
        })).collect::<Vec<_>>(),
        "activeRadioMix": snapshot.active_radio_mix,
        "canGoPrevious": snapshot.can_go_previous,
        "positionMs": snapshot.position.as_millis() as u64,
        "durationMs": snapshot.duration.map(|d| d.as_millis() as u64),
        "volume": snapshot.volume(),
        "speed": snapshot.playback_speed(),
        "preservePitch": snapshot.preserves_pitch(),
        "pitchSemitones": snapshot.pitch_semitones,
        "normalizationEnabled": snapshot.normalization_enabled(),
        "waveform": snapshot.waveform,
        "localAudio": snapshot.local_audio,
        "loudnessLufs": snapshot.track_loudness_lufs(),
        "crossfadeMs": snapshot.crossfade.as_millis() as u64,
        "skipSilence": snapshot.skip_silence,
        "equalizerPreset": eq_preset,
        "activeCodec": active_codec,
        "activeBitrateBps": snapshot.active_bitrate_bps,
        "activeQuality": active_quality,
    })
}

fn serialize_event(event: &PlaybackServiceEvent) -> Value {
    match event {
        PlaybackServiceEvent::Started(entry) => json!({
            "type": "started",
            "entry": serialize_entry(entry),
        }),
        PlaybackServiceEvent::Finished(entry) => json!({
            "type": "finished",
            "entry": serialize_entry(entry),
        }),
        PlaybackServiceEvent::Failed { entry, message } => json!({
            "type": "failed",
            "entry": entry.as_ref().map(serialize_entry),
            "message": message,
        }),
        PlaybackServiceEvent::SeekFailed {
            entry,
            position,
            message,
        } => json!({
            "type": "seek_failed",
            "entry": serialize_entry(entry),
            "positionMs": position.as_millis() as u64,
            "message": message,
        }),
        PlaybackServiceEvent::PrefetchFailed { entry, message } => json!({
            "type": "prefetch_failed",
            "entry": serialize_entry(entry),
            "message": message,
        }),
        PlaybackServiceEvent::PlaylistFailed {
            playlist_id,
            message,
        } => json!({
            "type": "playlist_failed",
            "playlistId": playlist_id,
            "message": message,
        }),
        PlaybackServiceEvent::AutoplayFailed {
            seed_video_id,
            message,
        } => json!({
            "type": "autoplay_failed",
            "seedVideoId": seed_video_id,
            "message": message,
        }),
    }
}

fn serialize_catalog_item(hit: &SuggestionHit) -> Value {
    fn hit_fields(kind: &str, id: &str, title: &str, thumbnails: &[TrackThumbnail]) -> Value {
        json!({
            "type": kind,
            "id": id,
            "title": title,
            "thumbnails": thumbnails,
        })
    }

    match hit {
        SuggestionHit::Track(track) => {
            let mut value = hit_fields("track", &track.video_id, &track.title, &track.thumbnails);
            value["track"] = json!(track);
            value["durationSeconds"] = json!(track.duration_seconds);
            value
        }
        SuggestionHit::Artist {
            browse_id,
            title,
            thumbnails,
        } => hit_fields("artist", browse_id, title, thumbnails),
        SuggestionHit::Album {
            browse_id,
            title,
            thumbnails,
        } => hit_fields("album", browse_id, title, thumbnails),
        SuggestionHit::Playlist(playlist) => {
            let mut value = hit_fields(
                "playlist",
                &playlist.playlist_id,
                &playlist.title,
                &playlist.thumbnails,
            );
            value["author"] = json!(playlist.author);
            value
        }
        SuggestionHit::PodcastShow(show) => hit_fields(
            "podcast_show",
            &show.browse_id,
            &show.title,
            &show.thumbnails,
        ),
        SuggestionHit::PodcastEpisode(episode) => {
            let mut value = hit_fields(
                "podcast_episode",
                &episode.video_id,
                &episode.title,
                &episode.thumbnails,
            );
            value["durationSeconds"] = json!(episode.duration_seconds);
            value
        }
    }
}

fn serialize_catalog_row(row: &crate::CatalogRow) -> Value {
    let mut value = serialize_catalog_item(&row.hit);
    value["subtitle"] = json!(row.subtitle);
    value
}

fn serialize_catalog_search_page(page: &crate::CatalogSearchPage) -> Value {
    let featured = page.featured.as_ref().map(|featured| {
        json!({
            "result": serialize_catalog_row(&featured.result),
            "relatedTitle": featured.related.as_ref().and_then(|section| section.title.clone()),
            "related": featured.related.as_ref().map(|section| {
                section.rows.iter().map(serialize_catalog_row).collect::<Vec<_>>()
            }).unwrap_or_default(),
        })
    });
    let sections: Vec<Value> = page
        .sections
        .iter()
        .map(|section| {
            json!({
                "title": section.title,
                "items": section.rows.iter().map(serialize_catalog_row).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "hitCount": page.hits.len(),
        "hasMore": page.continuation.is_some(),
        "hits": page.hits.iter().map(|h| format!("{h:?}")).collect::<Vec<_>>(),
        "items": page.hits.iter().map(serialize_catalog_item).collect::<Vec<_>>(),
        "featured": featured,
        "sections": sections,
    })
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| e.to_string())
}

fn parse_category(category: &str) -> SearchCategory {
    match category.trim().to_ascii_lowercase().as_str() {
        "songs" => SearchCategory::Songs,
        "videos" => SearchCategory::Videos,
        "artists" => SearchCategory::Artists,
        "albums" => SearchCategory::Albums,
        "community_playlists" | "communityplaylists" => SearchCategory::CommunityPlaylists,
        "featured_playlists" | "featuredplaylists" => SearchCategory::FeaturedPlaylists,
        "podcasts" => SearchCategory::Podcasts,
        "episodes" => SearchCategory::Episodes,
        _ => SearchCategory::All,
    }
}

fn parse_repeat_mode(mode: &str) -> Result<RepeatMode, String> {
    match mode.trim().to_ascii_lowercase().as_str() {
        "off" => Ok(RepeatMode::Off),
        "track" => Ok(RepeatMode::Track),
        "queue" => Ok(RepeatMode::Queue),
        _ => Err(format!("modo de repetición inválido: {mode}")),
    }
}

fn parse_eq_preset(name: &str) -> Result<EqualizerPreset, String> {
    match name.trim().to_ascii_lowercase().as_str() {
        "flat" => Ok(EqualizerPreset::Flat),
        "bass_boost" | "bassboost" => Ok(EqualizerPreset::BassBoost),
        "treble_boost" | "trebleboost" => Ok(EqualizerPreset::TrebleBoost),
        "vocal" => Ok(EqualizerPreset::Vocal),
        "rock" => Ok(EqualizerPreset::Rock),
        "pop" => Ok(EqualizerPreset::Pop),
        "jazz" => Ok(EqualizerPreset::Jazz),
        "classical" => Ok(EqualizerPreset::Classical),
        "electronic" => Ok(EqualizerPreset::Electronic),
        "acoustic" => Ok(EqualizerPreset::Acoustic),
        _ => Err(format!("preset de ecualizador inválido: {name}")),
    }
}

fn build_local_track(video_id: &str, title: String, artist: String) -> Track {
    Track {
        video_id: video_id.to_owned(),
        title,
        artists: if artist.trim().is_empty() {
            Vec::new()
        } else {
            vec![artist]
        },
        album_title: None,
        duration_seconds: None,
        thumbnails: Vec::new(),
        suggestion_details: None,
    }
}

fn catch_json(f: impl FnOnce() -> String) -> String {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| err_json("panic", "error interno inesperado en paint-core"))
}

// ============================================================================
// JNI Entry Points for `com.paintcore.NativeBridge`
// ============================================================================

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeCreate(
    env: *mut JniEnv,
    _class: JClass,
    base_url: JString,
    client_version: JString,
    language: JString,
    region: JString,
) -> JLong {
    let result = (|| -> Result<JLong, String> {
        let base_url = unsafe { read_jstring(env, base_url)? };
        let client_version = unsafe { read_jstring(env, client_version)? };
        let language = unsafe { read_jstring(env, language)? };
        let region = unsafe { read_jstring(env, region)? };
        let sdk = Box::new(AndroidSdk::new(base_url, client_version, language, region)?);
        Ok(Box::into_raw(sdk) as JLong)
    })();
    result.unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeDestroy(
    _env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) {
    if handle != 0 {
        let sdk = unsafe { Box::from_raw(handle as *mut AndroidSdk) };
        sdk.close();
        drop(sdk);
    }
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_paintcore_NativeBridge_nativeInitializeAndroidContext(
    env: jni::JNIEnv<'_>,
    _class: jni::objects::JClass<'_>,
    application: jni::objects::JObject<'_>,
) -> JBoolean {
    if ANDROID_APPLICATION.get().is_some() {
        return 1;
    }
    if application.is_null() {
        return 0;
    }
    let (Ok(vm), Ok(global)) = (env.get_java_vm(), env.new_global_ref(application)) else {
        return 0;
    };
    ANDROID_APPLICATION.get_or_init(|| {
        // CPAL uses these pointers from audio threads for the lifetime of the process.
        unsafe {
            ndk_context::initialize_android_context(
                vm.get_java_vm_pointer().cast(),
                global.as_obj().as_raw().cast(),
            );
        }
        global
    });
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeOpenPlayer(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        if let Err(e) = sdk.ensure_open() {
            return err_json("closed", e);
        }
        #[cfg(target_os = "android")]
        if ANDROID_APPLICATION.get().is_none() {
            return err_json("init", "se requiere el contexto de la aplicación Android");
        }
        match sdk.runtime.block_on(PlaybackService::open_default()) {
            Ok(service) => {
                let auth_client = sdk
                    .auth
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .map(|a| Arc::clone(&a.client));
                if auth_client.is_some() {
                    let _ = sdk
                        .runtime
                        .block_on(service.set_authenticated_client(auth_client));
                }
                sdk.attach_player(service);
                ok_json(json!({ "opened": true }))
            }
            Err(e) => err_json("output", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeOpenOfflinePlayer(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    directory: JString,
    max_bytes: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let directory = match unsafe { read_jstring(env, directory) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let Some(limit) = NonZeroUsize::new(max_bytes.max(1) as usize) else {
            return err_json("invalid_arg", "maxBytes inválido");
        };
        let store = match OfflineMediaStore::open(directory, limit) {
            Ok(store) => Arc::new(store),
            Err(e) => return err_json("io", e.to_string()),
        };
        #[cfg(target_os = "android")]
        if ANDROID_APPLICATION.get().is_none() {
            return err_json("init", "se requiere el contexto de la aplicación Android");
        }
        match sdk.runtime.block_on(PlaybackService::open_offline(store)) {
            Ok(service) => {
                sdk.attach_player(service);
                ok_json(json!({ "opened": true, "offline": true }))
            }
            Err(e) => err_json("output", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeClosePlayer(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        sdk.close_player();
        ok_json(json!({ "closed": true }))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSearchSongs(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    query: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        if let Err(e) = sdk.ensure_open() {
            return err_json("closed", e);
        }
        let query = match unsafe { read_jstring(env, query) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(sdk.client.search_audio_tracks(&query)) {
            Ok(tracks) => match to_value(&tracks) {
                Ok(tracks) => ok_json(json!({
                    "tracks": tracks,
                    "hasMore": false,
                })),
                Err(e) => err_json("serialize", e),
            },
            Err(e) => err_json("catalog", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSearchCatalog(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    query: JString,
    category: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        if let Err(e) = sdk.ensure_open() {
            return err_json("closed", e);
        }
        let query = match unsafe { read_jstring(env, query) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let cat = match unsafe { read_jstring(env, category) } {
            Ok(v) => parse_category(&v),
            Err(e) => return err_json("invalid_arg", e),
        };
        let active_auth = sdk.active_auth_client().ok();
        let result = if let Some(auth) = active_auth {
            match sdk.runtime.block_on(auth.search_catalog(&query, cat)) {
                Ok(page) => Ok(page),
                Err(_) => sdk.runtime.block_on(sdk.client.search_catalog(&query, cat)),
            }
        } else {
            sdk.runtime.block_on(sdk.client.search_catalog(&query, cat))
        };
        match result {
            Ok(page) => ok_json(serialize_catalog_search_page(&page)),
            Err(e) => err_json("catalog", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSearchSuggestions(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    prefix: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        if let Err(e) = sdk.ensure_open() {
            return err_json("closed", e);
        }
        let prefix = match unsafe { read_jstring(env, prefix) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(sdk.client.search_suggestions(&prefix)) {
            Ok(res) => ok_json(json!({
                "terms": res.terms,
                "hitCount": res.hits.len(),
                "items": res.hits.iter().map(serialize_catalog_item).collect::<Vec<_>>(),
            })),
            Err(e) => err_json("catalog", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativePublicHomeFeed(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        if let Err(error) = sdk.ensure_open() {
            return err_json("closed", error);
        }
        match sdk
            .runtime
            .block_on(sdk.client.public_feed(crate::PublicFeed::Home))
        {
            Ok(page) => {
                let sections: Vec<Value> = page
                    .sections
                    .iter()
                    .map(|section| {
                        let items: Vec<Value> = section
                            .rows
                            .iter()
                            .map(|row| serialize_catalog_item(&row.hit))
                            .collect();
                        json!({"title": section.title, "items": items})
                    })
                    .collect();
                ok_json(json!({"sections": sections}))
            }
            Err(error) => err_json("catalog", error.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeAlbum(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    browse_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let browse_id = match unsafe { read_jstring(env, browse_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(sdk.client.album(&browse_id)) {
            Ok(album) => ok_json(json!({
                "browseId": album.browse_id,
                "title": album.title,
                "artists": album.artists,
                "tracks": album.tracks,
                "thumbnails": album.thumbnails,
            })),
            Err(e) => err_json("catalog", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeArtist(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    browse_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let browse_id = match unsafe { read_jstring(env, browse_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(sdk.client.artist(&browse_id)) {
            Ok(artist) => ok_json(json!({
                "browseId": artist.browse_id,
                "title": artist.title,
                "description": artist.description,
                "topTracks": artist.top_tracks,
                "albums": artist.albums.iter().map(|album| json!({ "browseId": album.browse_id, "title": album.title, "artists": album.artists, "thumbnails": album.thumbnails, })).collect::<Vec<Value>>(),
                "thumbnails": artist.thumbnails,
            })),
            Err(e) => err_json("catalog", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativePlaylist(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    playlist_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let playlist_id = match unsafe { read_jstring(env, playlist_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.load_playlist(&playlist_id) {
            Ok(data) => ok_json(data),
            Err((code, msg)) => err_json(code, msg),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeNextPlaylistPage(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    continuation: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        if let Err(error) = sdk.ensure_open() {
            return err_json("closed", error);
        }
        let cursor = match unsafe { read_jstring(env, continuation) } {
            Ok(value) if !value.trim().is_empty() => crate::PlaylistContinuation(value),
            Ok(_) => return err_json("invalid_arg", "cursor de playlist vacío"),
            Err(error) => return err_json("invalid_arg", error),
        };
        match sdk.load_next_playlist_page(&cursor) {
            Ok(data) => ok_json(data),
            Err((code, msg)) => err_json(code, msg),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativePlayLocalFile(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    path: JString,
    video_id: JString,
    title: JString,
    artist: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        let path = match unsafe { read_jstring(env, path) } {
            Ok(v) => PathBuf::from(v),
            Err(e) => return err_json("invalid_arg", e),
        };
        let video_id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let title = match unsafe { read_jstring(env, title) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let artist = match unsafe { read_jstring(env, artist) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let lease = match sdk.ensure_local_lease() {
            Ok(l) => l,
            Err(e) => return err_json("session", e),
        };
        let track = build_local_track(&video_id, title, artist);
        let source = match AuthorizedServiceSource::from_track(
            track,
            lease,
            AuthorizedMedia::from_file(path),
        ) {
            Ok(s) => s,
            Err(e) => return err_json("playback", e.to_string()),
        };
        let sessions = sdk
            .local_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match sdk
            .runtime
            .block_on(player.play_authorized(source, &sessions))
        {
            Ok(entry) => ok_json(serialize_entry(&entry)),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeEnqueueLocalFile(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    path: JString,
    video_id: JString,
    title: JString,
    artist: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        let path = match unsafe { read_jstring(env, path) } {
            Ok(v) => PathBuf::from(v),
            Err(e) => return err_json("invalid_arg", e),
        };
        let video_id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let title = match unsafe { read_jstring(env, title) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let artist = match unsafe { read_jstring(env, artist) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let lease = match sdk.ensure_local_lease() {
            Ok(l) => l,
            Err(e) => return err_json("session", e),
        };
        let track = build_local_track(&video_id, title, artist);
        let source = match AuthorizedServiceSource::from_track(
            track,
            lease,
            AuthorizedMedia::from_file(path),
        ) {
            Ok(s) => s,
            Err(e) => return err_json("playback", e.to_string()),
        };
        let sessions = sdk
            .local_sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match sdk
            .runtime
            .block_on(player.enqueue_authorized(source, &sessions))
        {
            Ok(entry) => ok_json(serialize_entry(&entry)),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

macro_rules! jni_id_cmd {
    ($fn_name:ident, $method:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $fn_name(
            env: *mut JniEnv,
            _class: JClass,
            handle: JLong,
            video_id: JString,
        ) -> JString {
            let json = catch_json(|| {
                let Some(sdk) = guard_handle(handle) else {
                    return err_json("closed", "handle inválido");
                };
                let player = match sdk.active_player() {
                    Ok(p) => p,
                    Err(e) => return err_json("player", e),
                };
                let video_id = match unsafe { read_jstring(env, video_id) } {
                    Ok(v) => v,
                    Err(e) => return err_json("invalid_arg", e),
                };
                match sdk.runtime.block_on(player.$method(&video_id)) {
                    Ok(entry) => ok_json(serialize_entry(&entry)),
                    Err(e) => err_json("playback", e.to_string()),
                }
            });
            unsafe { write_jstring(env, &json) }
        }
    };
}

jni_id_cmd!(Java_com_paintcore_NativeBridge_nativePlayById, play_by_id);
jni_id_cmd!(Java_com_paintcore_NativeBridge_nativeEnqueue, enqueue);
jni_id_cmd!(Java_com_paintcore_NativeBridge_nativePlayNext, play_next);

macro_rules! jni_unit_cmd {
    ($fn_name:ident, $method:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $fn_name(
            env: *mut JniEnv,
            _class: JClass,
            handle: JLong,
        ) -> JString {
            let json = catch_json(|| {
                let Some(sdk) = guard_handle(handle) else {
                    return err_json("closed", "handle inválido");
                };
                let player = match sdk.active_player() {
                    Ok(p) => p,
                    Err(e) => return err_json("player", e),
                };
                match sdk.runtime.block_on(player.$method()) {
                    Ok(()) => ok_json(json!({})),
                    Err(e) => err_json("playback", e.to_string()),
                }
            });
            unsafe { write_jstring(env, &json) }
        }
    };
}

jni_unit_cmd!(Java_com_paintcore_NativeBridge_nativePause, pause);
jni_unit_cmd!(Java_com_paintcore_NativeBridge_nativeResume, resume);
jni_unit_cmd!(Java_com_paintcore_NativeBridge_nativeStop, stop);
jni_unit_cmd!(Java_com_paintcore_NativeBridge_nativeSkip, skip);
jni_unit_cmd!(Java_com_paintcore_NativeBridge_nativePrevious, previous);

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSeekMs(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    position_ms: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk
            .runtime
            .block_on(player.seek(Duration::from_millis(position_ms.max(0) as u64)))
        {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeRemoveQueued(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    entry_id: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk.runtime.block_on(player.remove_queued(entry_id as u64)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeMoveQueued(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    entry_id: JLong,
    before_entry_id: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        let before = (before_entry_id > 0).then_some(before_entry_id as u64);
        match sdk
            .runtime
            .block_on(player.move_queued(entry_id as u64, before))
        {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetVolume(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    volume: JDouble,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk.runtime.block_on(player.set_volume(volume as f32)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetRepeatMode(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    mode: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        let mode = match unsafe { read_jstring(env, mode) }.and_then(|v| parse_repeat_mode(&v)) {
            Ok(m) => m,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(player.set_repeat_mode(mode)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetShuffle(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    enabled: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk.runtime.block_on(player.set_shuffle(enabled != 0)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetAutoplay(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    enabled: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        let result = if enabled != 0 {
            let client = Arc::clone(&sdk.client);
            let auth_slot = Arc::clone(&sdk.auth);
            let auth_provider = Arc::new(move || {
                auth_slot
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .map(|account| Arc::clone(&account.client))
            });
            sdk.runtime
                .block_on(player.set_autoplay_with_auth(client, auth_provider))
        } else {
            sdk.runtime.block_on(player.set_autoplay(None))
        };
        match result {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetRadioMix(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    mix_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        let mix = if mix_id.is_null() {
            None
        } else {
            match unsafe { read_jstring(env, mix_id) } {
                Ok(v) if !v.trim().is_empty() => Some(v.trim().to_owned()),
                Ok(_) => None,
                Err(e) => return err_json("invalid_arg", e),
            }
        };
        match sdk.runtime.block_on(player.set_radio_mix(mix)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeConfigureJscCacheDir(
    env: *mut JniEnv,
    _class: JClass,
    directory: JString,
) -> JString {
    let json = catch_json(|| {
        let dir = match unsafe { read_jstring(env, directory) } {
            Ok(v) if !v.trim().is_empty() => v,
            Ok(_) => return err_json("invalid_arg", "directorio vacío"),
            Err(e) => return err_json("invalid_arg", e),
        };
        crate::jsc::configure_cache_dir(dir);
        ok_json(json!({}))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeConfigureAudioCache(
    env: *mut JniEnv,
    _class: JClass,
    directory: JString,
    enabled: JBoolean,
    max_bytes: JLong,
) -> JString {
    let json = catch_json(|| {
        let dir = match unsafe { read_jstring(env, directory) } {
            Ok(v) if !v.trim().is_empty() => v,
            Ok(_) => return err_json("invalid_arg", "directorio vacío"),
            Err(e) => return err_json("invalid_arg", e),
        };
        let cap = if max_bytes > 0 { max_bytes as u64 } else { 0 };
        crate::audio_cache::configure(dir, enabled != 0, cap);
        ok_json(json!({}))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeConfigureNetwork(
    env: *mut JniEnv,
    _class: JClass,
    proxy_mode: JString,
    proxy_url: JString,
    doh_provider: JString,
) -> JString {
    let json = catch_json(|| {
        let mode = match unsafe { read_jstring(env, proxy_mode) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let proxy = match mode.as_str() {
            "direct" => crate::network::ProxyMode::Direct,
            "custom" => {
                let raw = match unsafe { read_jstring(env, proxy_url) } {
                    Ok(v) if !v.trim().is_empty() => v,
                    _ => return err_json("invalid_arg", "URL de proxy requerida"),
                };
                crate::network::ProxyMode::Custom(raw)
            }
            _ => crate::network::ProxyMode::System,
        };
        let doh_raw = unsafe { read_jstring(env, doh_provider) }.unwrap_or_default();
        let doh = match doh_raw.as_str() {
            "cloudflare" => crate::network::DohProvider::Cloudflare,
            "google" => crate::network::DohProvider::Google,
            "quad9" => crate::network::DohProvider::Quad9,
            _ => crate::network::DohProvider::Off,
        };
        match crate::network::configure(crate::network::NetworkConfig { proxy, doh }) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("invalid_arg", e),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeResetNetworkClients(
    env: *mut JniEnv,
    _class: JClass,
) -> JString {
    let json = catch_json(|| {
        crate::network::reset_clients();
        crate::native_source::reset_client_health();
        ok_json(json!({}))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeConfigureUserSources(
    env: *mut JniEnv,
    _class: JClass,
    enabled: JBoolean,
    sources_json: JString,
) -> JString {
    let json = catch_json(|| {
        let raw = match unsafe { read_jstring(env, sources_json) } {
            Ok(v) if !v.trim().is_empty() => v,
            _ => "[]".to_owned(),
        };
        let mut sources: Vec<crate::user_sources::UserSource> = match serde_json::from_str(&raw) {
            Ok(list) => list,
            Err(_) => return err_json("invalid_arg", "lista de fuentes inválida"),
        };
        for src in &mut sources {
            let trimmed = src.url.trim().trim_end_matches('/');
            let normalized = trimmed.strip_suffix("/manifest.json").unwrap_or(trimmed);
            if !crate::user_sources::is_source_url_allowed(normalized) {
                return err_json("invalid_arg", "una fuente no cumple la política de red segura");
            }
            src.url = normalized.to_owned();
        }
        crate::user_sources::configure(enabled != 0, sources);
        ok_json(json!({}))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeListUserSources(
    env: *mut JniEnv,
    _class: JClass,
) -> JString {
    let json = catch_json(|| {
        let (enabled, sources) = crate::user_sources::list();
        let redacted: Vec<Value> = sources
            .into_iter()
            .map(|s| {
                json!({
                    "id": s.id,
                    "name": s.name,
                    "host": s.host(),
                    "enabled": s.enabled,
                    "allowDownloads": s.allow_downloads,
                })
            })
            .collect();
        ok_json(json!({
            "enabled": enabled,
            "sources": redacted,
        }))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeProbeUserSource(
    env: *mut JniEnv,
    _class: JClass,
    url: JString,
) -> JString {
    let json = catch_json(|| {
        let raw_url = match unsafe { read_jstring(env, url) } {
            Ok(v) if !v.trim().is_empty() => v,
            _ => return err_json("invalid_arg", "URL de fuente vacía"),
        };
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => return err_json("runtime", "no se pudo iniciar el entorno de red"),
        };
        match rt.block_on(crate::user_sources::probe_manifest(&raw_url)) {
            Ok(probed) => ok_json(json!({
                "id": probed.id,
                "name": probed.name,
                "host": probed.host,
            })),
            Err(message) => err_json("source_error", message),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeTakeRotatedCookie(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let rotated = sdk
            .auth
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|active| active.client.take_rotated_cookie());
        ok_json(json!({ "cookie": rotated }))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetPlaybackSpeed(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    speed: JDouble,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk
            .runtime
            .block_on(player.set_playback_speed(speed as f32))
        {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetPreservePitch(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    enabled: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk
            .runtime
            .block_on(player.set_preserve_pitch(enabled != 0))
        {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetPitchSemitones(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    semitones: c_int,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk
            .runtime
            .block_on(player.set_pitch_semitones(semitones.clamp(-12, 12)))
        {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSponsorBlockSegments(
    env: *mut JniEnv,
    _class: JClass,
    video_id: JString,
) -> JString {
    let json = catch_json(|| {
        let id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) if crate::is_youtube_video_id(&v) => v,
            _ => return err_json("invalid_arg", "video_id inválido"),
        };
        let client = match crate::network::shared_client("PaintMusic") {
            Ok(c) => c,
            Err(e) => return err_json("network", e.to_string()),
        };
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => return err_json("runtime", "no se pudo iniciar el entorno de red"),
        };
        match rt.block_on(crate::sponsorblock::fetch_segments(&client, &id)) {
            Ok(segments) => ok_json(json!({
                "segments": segments.into_iter().map(|s| json!({
                    "startSec": s.start,
                    "endSec": s.end,
                    "videoDurationSec": s.video_duration,
                })).collect::<Vec<_>>(),
            })),
            Err(e) => err_json("network", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeWatchInfo(
    env: *mut JniEnv,
    _class: JClass,
    video_id: JString,
) -> JString {
    let json = catch_json(|| {
        let id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) if crate::is_youtube_video_id(&v) => v,
            _ => return err_json("invalid_arg", "video_id inválido"),
        };
        let client = match crate::network::shared_client("PaintMusic") {
            Ok(c) => c,
            Err(e) => return err_json("network", e.to_string()),
        };
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(_) => return err_json("runtime", "no se pudo iniciar el entorno de red"),
        };
        match rt.block_on(crate::heatmap::fetch_watch_info(&client, &id)) {
            Ok(info) => ok_json(json!({
                "heatmap": info.heatmap.map(|h| json!({
                    "points": h.points,
                    "durationSec": h.secs,
                    "peak": h.peak,
                })),
                "likes": info.likes,
            })),
            Err(e) => err_json("network", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetNormalization(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    enabled: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk.runtime.block_on(player.set_normalization(enabled != 0)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetEqualizerPreset(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    preset: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        let preset = match unsafe { read_jstring(env, preset) }.and_then(|v| parse_eq_preset(&v)) {
            Ok(p) => p,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(player.set_equalizer_preset(preset)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetCrossfadeMs(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    duration_ms: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk
            .runtime
            .block_on(player.set_crossfade(Duration::from_millis(duration_ms.max(0) as u64)))
        {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSnapshot(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        ok_json(serialize_snapshot(&player.snapshot()))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativePollEvents(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let drained: Vec<Value> = sdk
            .events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect();
        ok_json(json!({ "events": drained }))
    });
    unsafe { write_jstring(env, &json) }
}

// ============================================================================
// Authenticated Session & Account Endpoints
// ============================================================================

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeActivateSession(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    account_id: JString,
    cookie: JString,
    expires_at_epoch_ms: JLong,
    session_index: c_int,
    page_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let account_id = match unsafe { read_jstring(env, account_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let cookie_str = match unsafe { read_jstring(env, cookie) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_credential", e),
        };
        let page_id = if page_id.is_null() {
            None
        } else {
            match unsafe { read_jstring(env, page_id) } {
                Ok(v) if !v.trim().is_empty() => Some(v),
                Ok(_) => None,
                Err(e) => return err_json("invalid_arg", e),
            }
        };
        if expires_at_epoch_ms <= 0 {
            return err_json("session_expired", "la sesión expiró");
        }
        match sdk.activate_session(
            account_id,
            cookie_str.into_bytes(),
            expires_at_epoch_ms as u64,
            session_index.max(0) as u32,
            page_id,
        ) {
            Ok(data) => ok_json(data),
            Err((code, msg)) => err_json(code, msg),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSignOut(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        sdk.sign_out();
        ok_json(sdk.session_status())
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSessionStatus(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        ok_json(sdk.session_status())
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetSessionVisitorData(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    visitor_data: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let visitor = if visitor_data.is_null() {
            None
        } else {
            match unsafe { read_jstring(env, visitor_data) } {
                Ok(v) if !v.trim().is_empty() => Some(v.trim().to_owned()),
                Ok(_) => None,
                Err(e) => return err_json("invalid_arg", e),
            }
        };
        #[cfg(feature = "native-youtube")]
        match sdk.active_auth_client() {
            Ok(client) => {
                client.set_visitor_data(visitor);
                ok_json(json!({ "updated": true }))
            }
            Err((code, msg)) => err_json(code, msg),
        }
        #[cfg(not(feature = "native-youtube"))]
        {
            let _ = visitor;
            ok_json(json!({ "updated": false }))
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeRotateCookies(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    force: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        #[cfg(feature = "native-youtube")]
        {
            let auth = match sdk.active_auth_client() {
                Ok(client) => client,
                Err((code, msg)) => return err_json(code, msg),
            };
            let res = sdk.runtime.block_on(async move {
                let http = crate::native_source::http_client()
                    .await
                    .map_err(|_| AuthenticatedError::InvalidCredential)?;
                auth.rotate_cookies_endpoint(&http, force != 0).await
            });
            match res {
                Ok(rotated) => ok_json(json!({ "rotated": rotated })),
                Err(err) => {
                    let (code, msg) = map_auth_error(err);
                    err_json(code, msg)
                }
            }
        }
        #[cfg(not(feature = "native-youtube"))]
        {
            let _ = (sdk, force);
            ok_json(json!({ "rotated": false }))
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeAccountChannels(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(client) => client,
            Err((code, msg)) => return err_json(code, msg),
        };
        match sdk.runtime.block_on(auth.account_channels()) {
            Ok((user_id, channels)) => {
                let current_page_id = auth.page_id().map(str::to_owned);
                let items: Vec<Value> = channels
                    .into_iter()
                    .map(|ch| {
                        json!({
                            "name": ch.name,
                            "handle": ch.handle,
                            "hasChannel": ch.has_channel,
                            "pageId": ch.page_id,
                            "photoUrl": ch.photo_url,
                        })
                    })
                    .collect();
                ok_json(json!({
                    "userId": user_id,
                    "currentPageId": current_page_id,
                    "cacheId": auth.cache_id(),
                    "channels": items,
                }))
            }
            Err(err) => {
                let (code, msg) = map_auth_error(err);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeAccountProfile(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(client) => client,
            Err((code, msg)) => return err_json(code, msg),
        };
        match sdk.runtime.block_on(auth.account_profile()) {
            Ok(profile) => {
                crate::android_diag(&format!(
                    "account_profile name={} handle={} photo={} email={}",
                    profile.name.is_some(),
                    profile.handle.is_some(),
                    profile.photo_url.is_some(),
                    profile.email.is_some(),
                ));
                ok_json(json!({
                    "name": profile.name,
                    "handle": profile.handle,
                    "photoUrl": profile.photo_url,
                    "email": profile.email,
                }))
            }
            Err(err) => {
                let (code, msg) = map_auth_error(err);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSwitchChannel(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    page_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let next_page_id = if page_id.is_null() {
            None
        } else {
            match unsafe { read_jstring(env, page_id) } {
                Ok(v) if !v.trim().is_empty() => Some(v.trim().to_owned()),
                Ok(_) => None,
                Err(e) => return err_json("invalid_arg", e),
            }
        };
        let (current, account_id, expires_at_epoch_ms) = {
            let sessions = sdk.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            if let Err(err) = sessions.lease() {
                let (code, msg) = map_session_error(err);
                return err_json(code, msg);
            }
            let active = sdk.auth.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(account) = active.as_ref() else {
                return err_json("session_anonymous", "la operación requiere una sesión activa");
            };
            (
                Arc::clone(&account.client),
                account.account_id.clone(),
                account.expires_at_epoch_ms,
            )
        };
        let switched = match current.on_channel(next_page_id.as_deref()) {
            Ok(client) => Arc::new(client),
            Err(err) => {
                let (code, msg) = map_auth_error(err);
                return err_json(code, msg);
            }
        };
        sdk.cursors.clear();
        sdk.home_cache.clear();
        *sdk
            .speed_dial_cache
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = SpeedDialPoolCache::default();
        *sdk.auth.lock().unwrap_or_else(PoisonError::into_inner) = Some(ActiveAccount {
            client: Arc::clone(&switched),
            account_id,
            expires_at_epoch_ms,
        });
        sdk.sync_player_auth(Some(Arc::clone(&switched)));
        if let Some(dm) = sdk
            .download_manager
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            dm.set_authenticated_client(Some(switched));
        }
        ok_json(sdk.session_status())
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeAuthenticatedHomeFeed(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        match sdk.runtime.block_on(auth.home(None)) {
            Ok(home) => ok_json(serialize_home_page(&home)),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

/// Fetches the authenticated Home Feed with optional filter chip `params`,
/// composition mode (`"original"` or `"personalized"`), cache control, and deterministic seed.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeAuthenticatedHomeFeedFiltered(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    params: JString,
    mode: JString,
    force_refresh: JBoolean,
    seed: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let (auth, account_id) = match sdk.active_auth_account() {
            Ok(pair) => pair,
            Err((code, msg)) => return err_json(code, msg),
        };
        let params_str = if params.is_null() {
            None
        } else {
            let text = match unsafe { read_jstring(env, params) } {
                Ok(value) => value,
                Err(e) => return err_json("invalid_arg", e),
            };
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let mode_str = if mode.is_null() {
            None
        } else {
            match unsafe { read_jstring(env, mode) } {
                Ok(value) => Some(value),
                Err(e) => return err_json("invalid_arg", e),
            }
        };
        let composition_mode = parse_home_composition_mode(mode_str.as_deref());
        let rotation = crate::HomeRotationConfig {
            mode: composition_mode,
            seed: seed as u64,
            ..Default::default()
        };
        let key = crate::HomeFeedCacheKey::new(account_id.as_str(), params_str.as_deref());
        let now = std::time::Instant::now();
        let compose = |base: &crate::HomeFeedPage| {
            let shown = sdk.home_cache.recently_shown_section_ids();
            let official_sd_items = base
                .sections
                .iter()
                .find(|s| s.kind == crate::HomeSectionKind::SpeedDial)
                .map(|s| s.items.len())
                .unwrap_or(0);
            let local_sections = if params_str.is_none() && official_sd_items == 0 {
                sdk.build_local_speed_dial_section(
                    &auth,
                    &account_id,
                    rotation.seed,
                    force_refresh != 0,
                )
                .into_iter()
                .collect()
            } else {
                Vec::new()
            };
            let composed =
                crate::home_feed::compose_home_feed(base, local_sections, &shown, &rotation);
            let composed_sd_items = composed
                .sections
                .iter()
                .find(|s| s.kind == crate::HomeSectionKind::SpeedDial)
                .map(|s| s.items.len())
                .unwrap_or(0);
            crate::android_diag(&format!(
                "home_feed all={} mode={:?} force={} base_n={} official_sd={} composed_n={} composed_sd={}",
                params_str.is_none(),
                composition_mode,
                force_refresh != 0,
                base.sections.len(),
                official_sd_items,
                composed.sections.len(),
                composed_sd_items
            ));
            composed
        };

        if force_refresh == 0
            && let Some(cached) = sdk.home_cache.get(&key, now)
        {
            return ok_json(serialize_home_feed_page(&compose(&cached)));
        }

        let token = sdk.home_cache.begin_request(&key);
        match sdk
            .runtime
            .block_on(auth.home_feed_page(params_str.as_deref(), None))
        {
            Ok(page) => {
                let _ = sdk
                    .home_cache
                    .finish_request(&token, page.clone(), std::time::Instant::now());
                ok_json(serialize_home_feed_page(&compose(&page)))
            }
            Err(e) => {
                if let Some(stale) = sdk.home_cache.get_stale(&key) {
                    return ok_json(serialize_home_feed_page(&compose(&stale)));
                }
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

/// Loads the next progressive page of the authenticated Home Feed via `continuation`.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeAuthenticatedHomeFeedNextPage(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    continuation: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let token = match unsafe { read_jstring(env, continuation) } {
            Ok(value) => value,
            Err(e) => return err_json("invalid_arg", e),
        };
        if token.trim().is_empty() {
            return err_json("invalid_input", "indica un token de continuación");
        }
        match sdk
            .runtime
            .block_on(auth.home_feed_page(None, Some(token.trim())))
        {
            Ok(page) => ok_json(serialize_home_feed_page(&page)),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

/// Fetches the rich public Home Feed including chips, section metadata, and presentation hints.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativePublicHomeFeedRich(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        if let Err(error) = sdk.ensure_open() {
            return err_json("closed", error);
        }
        match sdk
            .runtime
            .block_on(sdk.client.public_feed(crate::PublicFeed::Home))
        {
            Ok(page) => {
                let legacy = HomePage {
                    chips: page.chips,
                    sections: page.sections,
                };
                ok_json(serialize_home_page(&legacy))
            }
            Err(error) => err_json("catalog", error.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeFavoriteTracks(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    continuation: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let cursor = if continuation.is_null() {
            None
        } else {
            match unsafe { read_jstring(env, continuation) } {
                Ok(v) if !v.trim().is_empty() => Some(v),
                Ok(_) => None,
                Err(e) => return err_json("invalid_arg", e),
            }
        };
        match sdk
            .runtime
            .block_on(auth.favorite_tracks_page(cursor.as_deref()))
        {
            Ok(page) => ok_json(json!({
                "tracks": page.tracks,
                "continuation": page.continuation,
            })),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetFavorite(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    video_id: JString,
    saved: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let video_id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let status = if saved != 0 {
            FavoriteStatus::Saved
        } else {
            FavoriteStatus::Removed
        };
        match sdk
            .runtime
            .block_on(auth.write_favorite_status(&video_id, status))
        {
            Ok(()) => ok_json(json!({ "saved": saved != 0 })),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSavedPlaylists(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        match sdk.runtime.block_on(auth.saved_playlists()) {
            Ok(playlists) => ok_json(json!({
                "playlists": playlists.into_iter().map(|p| json!({
                    "browseId": p.browse_id,
                    "title": p.title,
                })).collect::<Vec<_>>(),
            })),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeEditablePlaylists(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    video_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let video_id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(auth.editable_playlists(&video_id)) {
            Ok(playlists) => ok_json(json!({
                "playlists": playlists.into_iter().map(|p| json!({
                    "browseId": p.browse_id,
                    "title": p.title,
                })).collect::<Vec<_>>(),
            })),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeCreatePlaylist(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    title: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let title = match unsafe { read_jstring(env, title) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(auth.create_playlist(&title)) {
            Ok(p) => ok_json(json!({
                "browseId": p.browse_id,
                "title": p.title,
            })),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeRenamePlaylist(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    playlist_id: JString,
    title: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let playlist_id = match unsafe { read_jstring(env, playlist_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let title = match unsafe { read_jstring(env, title) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk
            .runtime
            .block_on(auth.rename_playlist(&playlist_id, &title))
        {
            Ok(p) => ok_json(json!({
                "browseId": p.browse_id,
                "title": p.title,
            })),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeDeletePlaylist(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    playlist_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let playlist_id = match unsafe { read_jstring(env, playlist_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk.runtime.block_on(auth.delete_playlist(&playlist_id)) {
            Ok(d) => ok_json(json!({ "browseId": d.browse_id })),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeAddTrackToPlaylist(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    playlist_id: JString,
    video_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let playlist_id = match unsafe { read_jstring(env, playlist_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let video_id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk
            .runtime
            .block_on(auth.add_track_to_playlist(&playlist_id, &video_id))
        {
            Ok(()) => ok_json(json!({})),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeRemovePlaylistEntry(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    playlist_id: JString,
    video_id: JString,
    entry_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let playlist_id = match unsafe { read_jstring(env, playlist_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let video_id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let entry_id = match unsafe { read_jstring(env, entry_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match sdk
            .runtime
            .block_on(auth.remove_playlist_entry(&playlist_id, &video_id, &entry_id))
        {
            Ok(()) => ok_json(json!({})),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeLibraryCollection(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    kind: JString,
    cursor_id: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let result = if cursor_id > 0 {
            let Some(cursor) = sdk.cursors.take_library(cursor_id as u64) else {
                return err_json("invalid_arg", "cursor de biblioteca inválido o vencido");
            };
            sdk.runtime.block_on(auth.next_library_collection(&cursor))
        } else {
            let kind = match unsafe { read_jstring(env, kind) }.and_then(|v| parse_library_kind(&v))
            {
                Ok(k) => k,
                Err(e) => return err_json("invalid_arg", e),
            };
            sdk.runtime.block_on(auth.library_collection(kind))
        };
        match result {
            Ok(page) => ok_json(serialize_library_collection(&page, &sdk.cursors)),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativePlaybackHistory(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    continuation: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let cursor = if continuation.is_null() {
            None
        } else {
            match unsafe { read_jstring(env, continuation) } {
                Ok(v) if !v.trim().is_empty() => Some(v),
                Ok(_) => None,
                Err(e) => return err_json("invalid_arg", e),
            }
        };
        match sdk.runtime.block_on(auth.history_page(cursor.as_deref())) {
            Ok(page) => ok_json(json!({
                "entries": page.entries.iter().map(|entry| json!({
                    "track": entry.track,
                })).collect::<Vec<_>>(),
                "continuation": page.continuation,
            })),
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativePersonalRadio(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    seed_video_id: JString,
    cursor_id: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let auth = match sdk.active_auth_client() {
            Ok(c) => c,
            Err((code, msg)) => return err_json(code, msg),
        };
        let result = if cursor_id > 0 {
            let mut map = sdk
                .cursors
                .radio
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(cursor) = map.remove(&(cursor_id as u64)) else {
                return err_json("invalid_arg", "cursor de radio inválido o vencido");
            };
            drop(map);
            sdk.runtime.block_on(auth.next_personal_radio(&cursor))
        } else {
            let seed = match unsafe { read_jstring(env, seed_video_id) } {
                Ok(v) => v,
                Err(e) => return err_json("invalid_arg", e),
            };
            sdk.runtime
                .block_on(auth.personal_radio(&seed, RadioTuning::default()))
        };
        match result {
            Ok(page) => {
                let next_cursor_id = page.continuation.map(|c| sdk.cursors.store_radio(c));
                ok_json(json!({
                    "tracks": page.tracks,
                    "cursorId": next_cursor_id,
                }))
            }
            Err(e) => {
                let (code, msg) = map_auth_error(e);
                err_json(code, msg)
            }
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetEqualizer10(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    bands_json: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let raw = match unsafe { read_jstring(env, bands_json) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let bands: [f32; 10] = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", format!("se requieren 10 bandas dB: {e}")),
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk.runtime.block_on(
            player.set_equalizer_10(crate::session::Equalizer10Settings::from_bands(bands)),
        ) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetSkipSilence(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    enabled: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk.runtime.block_on(player.set_skip_silence(enabled != 0)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetAbRepeatMs(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    start_ms: JLong,
    end_ms: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        let range = if start_ms < 0 || end_ms < 0 {
            None
        } else {
            Some(crate::playback_service::AbRepeat {
                start: Duration::from_millis(start_ms as u64),
                end: Duration::from_millis(end_ms as u64),
            })
        };
        match sdk.runtime.block_on(player.set_ab_repeat(range)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetSmartShuffle(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    enabled: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk.runtime.block_on(player.set_smart_shuffle(enabled != 0)) {
            Ok(()) => ok_json(json!({})),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSwitchVersion(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    current_video_id: JString,
    counterpart_video_id: JString,
    counterpart_kind: JString,
    offset_ms: JLong,
    has_offset: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let cur_id = match unsafe { read_jstring(env, current_video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let other_id = match unsafe { read_jstring(env, counterpart_video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let kind_str = match unsafe { read_jstring(env, counterpart_kind) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let (selected_kind, other_kind) = match kind_str.as_str() {
            "official_video" | "video" => (
                crate::TrackVersionKind::Audio,
                crate::TrackVersionKind::OfficialVideo,
            ),
            "audio" | "song" => (
                crate::TrackVersionKind::OfficialVideo,
                crate::TrackVersionKind::Audio,
            ),
            _ => {
                return err_json(
                    "invalid_arg",
                    "tipo de versión inválido (audio/official_video)",
                );
            }
        };
        let make_track = |video_id: String| Track {
            video_id,
            title: String::new(),
            artists: Vec::new(),
            album_title: None,
            duration_seconds: None,
            thumbnails: Vec::new(),
            suggestion_details: None,
        };
        let versions = crate::TrackVersions {
            selected: crate::TrackVersion {
                track: make_track(cur_id),
                kind: selected_kind,
            },
            counterpart: Some(crate::TrackVersion {
                track: make_track(other_id),
                kind: other_kind,
            }),
            counterpart_offset_ms: (has_offset != 0).then_some(offset_ms),
        };
        let player = match sdk.active_player() {
            Ok(p) => p,
            Err(e) => return err_json("player", e),
        };
        match sdk.runtime.block_on(player.switch_version(&versions)) {
            Ok(outcome) => ok_json(json!({
                "videoId": outcome.video_id,
                "positionMs": outcome.position.as_millis() as u64,
                "alignmentConfirmed": outcome.alignment_confirmed,
                "offsetMs": outcome.offset_ms,
            })),
            Err(e) => err_json("playback", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeLyricsWithFallback(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    video_id: JString,
    title: JString,
    artist: JString,
    album: JString,
    duration_seconds: JLong,
    romanize: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let video_id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let title = match unsafe { read_jstring(env, title) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let artist = unsafe { read_jstring(env, artist) }.unwrap_or_default();
        let album = if album.is_null() {
            None
        } else {
            unsafe { read_jstring(env, album) }
                .ok()
                .filter(|s| !s.is_empty())
        };
        let track = Track {
            video_id: video_id.clone(),
            title,
            artists: if artist.is_empty() {
                Vec::new()
            } else {
                vec![artist]
            },
            album_title: album,
            duration_seconds: (duration_seconds > 0).then_some(duration_seconds as u32),
            thumbnails: Vec::new(),
            suggestion_details: None,
        };
        let offset_ms = sdk
            .lyrics_offsets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&video_id);
        let client = Arc::clone(&sdk.client);
        let result = sdk.runtime.block_on(async move {
            let better = crate::BetterLyricsProvider(&client);
            let lrclib = crate::LrclibLyricsProvider(&client);
            let ytm = crate::YtMusicLyricsProvider(&client);
            crate::lyrics_with_fallback(&track, &[&better, &lrclib, &ytm]).await
        });
        match result {
            Ok(Some(mut lyrics)) => {
                if offset_ms != 0 {
                    lyrics = lyrics.with_offset_ms(offset_ms);
                }
                if romanize != 0 && !lyrics.lines.is_empty() {
                    let rom =
                        crate::LyricsRomanizer::romanize(&crate::BasicRomanizer, &lyrics.lines);
                    lyrics = lyrics.with_romanized(rom);
                }
                ok_json(serde_json::to_value(&lyrics).unwrap_or(Value::Null))
            }
            Ok(None) => ok_json(Value::Null),
            Err(e) => err_json("lyrics", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeOpenLyricsOffsetStore(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    file_path: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let path_str = match unsafe { read_jstring(env, file_path) } {
            Ok(v) if !v.trim().is_empty() => v,
            Ok(_) => return err_json("invalid_arg", "filePath no puede estar vacío"),
            Err(e) => return err_json("invalid_arg", e),
        };
        let path = PathBuf::from(path_str);
        match crate::LyricsOffsetStore::load_from_file(&path) {
            Ok(store) => {
                *sdk.lyrics_offsets
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = store;
                *sdk.lyrics_offsets_path
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(path);
                ok_json(json!({ "opened": true }))
            }
            Err(e) => err_json("lyrics", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeSetLyricOffset(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    video_id: JString,
    offset_ms: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let mut store = sdk
            .lyrics_offsets
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        store.set(id, offset_ms);
        let path = sdk
            .lyrics_offsets_path
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(path) = path
            && let Err(e) = store.save_to_file(&path)
        {
            return err_json("lyrics", e.to_string());
        }
        ok_json(json!({ "offsetMs": offset_ms }))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeGetLyricOffset(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    video_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let id = match unsafe { read_jstring(env, video_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let offset_ms = sdk
            .lyrics_offsets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&id);
        ok_json(json!({ "offsetMs": offset_ms }))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeOpenOfflineStore(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    directory: JString,
    max_bytes: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let dir = match unsafe { read_jstring(env, directory) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let Some(max) = usize::try_from(max_bytes).ok().and_then(NonZeroUsize::new) else {
            return err_json("invalid_arg", "maxBytes debe ser mayor que 0");
        };
        match OfflineMediaStore::open(dir, max) {
            Ok(store) => {
                let store = Arc::new(store);
                *sdk.offline_store
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(&store));
                let manager = crate::DownloadManager::open(
                    store,
                    crate::DownloadManagerConfig::default(),
                );
                if let Ok(dm) = manager {
                    let current_auth = sdk
                        .auth
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .as_ref()
                        .map(|a| Arc::clone(&a.client));
                    dm.set_authenticated_client(current_auth);
                    let mut rx = dm.subscribe_events();
                    let sink = Arc::clone(&sdk.download_events);
                    sdk.runtime.spawn(async move {
                        while let Ok(event) = rx.recv().await {
                            let mut queue = sink.lock().unwrap_or_else(PoisonError::into_inner);
                            if queue.len() >= MAX_EVENTS_BUFFERED {
                                queue.pop_front();
                            }
                            queue.push_back(event);
                        }
                    });
                    *sdk.download_manager
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(dm);
                }
                ok_json(json!({ "opened": true }))
            }
            Err(e) => err_json("offline", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

fn active_download_manager(sdk: &AndroidSdk) -> Result<Arc<crate::DownloadManager>, (&'static str, String)> {
    sdk.download_manager
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
        .ok_or(("offline", "gestor de descargas no inicializado".into()))
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeEnqueueDownload(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    media_id: JString,
    url: JString,
    title: JString,
    quality: JString,
    allow_opus: JBoolean,
    automatic: JBoolean,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let dm = match active_download_manager(sdk) {
            Ok(dm) => dm,
            Err((code, msg)) => return err_json(code, msg),
        };
        let media_id = match unsafe { read_jstring(env, media_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let title = if title.is_null() {
            None
        } else {
            unsafe { read_jstring(env, title) }
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        };
        let source = if !url.is_null() {
            let raw_url = match unsafe { read_jstring(env, url) } {
                Ok(v) => v,
                Err(e) => return err_json("invalid_arg", e),
            };
            if raw_url.trim().is_empty() {
                let q = if quality.is_null() {
                    crate::native_source::AudioQuality::High
                } else {
                    match unsafe { read_jstring(env, quality) }
                        .ok()
                        .as_deref()
                        .map(|s| s.trim().to_ascii_lowercase())
                        .as_deref()
                    {
                        Some("low") => crate::native_source::AudioQuality::Low,
                        Some("medium") => crate::native_source::AudioQuality::Medium,
                        Some("best") => crate::native_source::AudioQuality::Best,
                        _ => crate::native_source::AudioQuality::High,
                    }
                };
                crate::DownloadSource::YouTubeMusic {
                    video_id: media_id.clone(),
                    quality: q,
                    preferred_codec: None,
                    allow_opus: allow_opus != 0,
                }
            } else {
                crate::DownloadSource::DirectUrl { url: raw_url }
            }
        } else {
            let q = if quality.is_null() {
                crate::native_source::AudioQuality::High
            } else {
                match unsafe { read_jstring(env, quality) }
                    .ok()
                    .as_deref()
                    .map(|s| s.trim().to_ascii_lowercase())
                    .as_deref()
                {
                    Some("low") => crate::native_source::AudioQuality::Low,
                    Some("medium") => crate::native_source::AudioQuality::Medium,
                    Some("best") => crate::native_source::AudioQuality::Best,
                    _ => crate::native_source::AudioQuality::High,
                }
            };
            crate::DownloadSource::YouTubeMusic {
                video_id: media_id.clone(),
                quality: q,
                preferred_codec: None,
                allow_opus: allow_opus != 0,
            }
        };
        let request = crate::DownloadRequest {
            media_id,
            source,
            title,
            automatic: automatic != 0,
        };
        let _guard = sdk.runtime.enter();
        match dm.enqueue(request) {
            Ok(snap) => ok_json(serde_json::to_value(&snap).unwrap_or_else(|_| json!({}))),
            Err(e) => err_json("download", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

macro_rules! jni_download_ctrl {
    ($fn_name:ident, $method:ident) => {
        #[unsafe(no_mangle)]
        pub unsafe extern "system" fn $fn_name(
            env: *mut JniEnv,
            _class: JClass,
            handle: JLong,
            media_id: JString,
        ) -> JString {
            let json = catch_json(|| {
                let Some(sdk) = guard_handle(handle) else {
                    return err_json("closed", "handle inválido");
                };
                let dm = match active_download_manager(sdk) {
                    Ok(dm) => dm,
                    Err((code, msg)) => return err_json(code, msg),
                };
                let media_id = match unsafe { read_jstring(env, media_id) } {
                    Ok(v) => v,
                    Err(e) => return err_json("invalid_arg", e),
                };
                let _guard = sdk.runtime.enter();
                match dm.$method(&media_id) {
                    Ok(()) => ok_json(json!({})),
                    Err(e) => err_json("download", e.to_string()),
                }
            });
            unsafe { write_jstring(env, &json) }
        }
    };
}

jni_download_ctrl!(Java_com_paintcore_NativeBridge_nativePauseDownload, pause);
jni_download_ctrl!(Java_com_paintcore_NativeBridge_nativeResumeDownload, resume);
jni_download_ctrl!(Java_com_paintcore_NativeBridge_nativeCancelDownload, cancel);
jni_download_ctrl!(Java_com_paintcore_NativeBridge_nativeRetryDownload, retry);

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeRemoveDownload(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    media_id: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let dm = match active_download_manager(sdk) {
            Ok(dm) => dm,
            Err((code, msg)) => return err_json(code, msg),
        };
        let media_id = match unsafe { read_jstring(env, media_id) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        match dm.remove(&media_id) {
            Ok(removed) => ok_json(json!({ "removed": removed })),
            Err(e) => err_json("download", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeDownloadsSnapshot(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let dm = match active_download_manager(sdk) {
            Ok(dm) => dm,
            Err((code, msg)) => return err_json(code, msg),
        };
        let items = dm.snapshot();
        ok_json(serde_json::to_value(&items).unwrap_or_else(|_| json!([])))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativePollDownloadEvents(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let events: Vec<_> = sdk
            .download_events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
            .collect();
        ok_json(serde_json::to_value(&events).unwrap_or_else(|_| json!([])))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeListOfflineMedia(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let guard = sdk
            .offline_store
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(store) = guard.as_ref() else {
            return err_json("offline", "almacenamiento offline no inicializado");
        };
        let items: Vec<_> = store.list();
        ok_json(serde_json::to_value(&items).unwrap_or_else(|_| json!([])))
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub unsafe extern "system" fn Java_com_paintcore_NativeBridge_nativeExportOfflineCollection(
    env: *mut JniEnv,
    _class: JClass,
    handle: JLong,
    output_dir: JString,
    title: JString,
    items_json: JString,
    format: JString,
) -> JString {
    let json = catch_json(|| {
        let Some(sdk) = guard_handle(handle) else {
            return err_json("closed", "handle inválido");
        };
        let output_dir = match unsafe { read_jstring(env, output_dir) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let title = match unsafe { read_jstring(env, title) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let items_raw = match unsafe { read_jstring(env, items_json) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let fmt_str = match unsafe { read_jstring(env, format) } {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", e),
        };
        let export_format = match fmt_str.to_ascii_lowercase().as_str() {
            "original" => crate::ExportFormat::Original,
            "wav" => crate::ExportFormat::Wav,
            "opus" => crate::ExportFormat::Opus,
            "mp3" => crate::ExportFormat::Mp3,
            "m4a" => crate::ExportFormat::M4a,
            _ => {
                return err_json(
                    "invalid_arg",
                    "formato inválido (original/wav/opus/mp3/m4a)",
                );
            }
        };
        #[derive(serde::Deserialize)]
        struct ItemInput {
            #[serde(rename = "mediaId")]
            media_id: String,
            metadata: crate::TrackExportMetadata,
        }
        let parsed: Vec<ItemInput> = match serde_json::from_str(&items_raw) {
            Ok(v) => v,
            Err(e) => return err_json("invalid_arg", format!("itemsJson inválido: {e}")),
        };
        let items: Vec<crate::ExportItem> = parsed
            .into_iter()
            .map(|i| crate::ExportItem {
                media_id: i.media_id,
                metadata: i.metadata,
            })
            .collect();
        let store = {
            let guard = sdk
                .offline_store
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(store) = guard.as_ref() else {
                return err_json("offline", "almacenamiento offline no inicializado");
            };
            Arc::clone(store)
        };
        match store.export_collection(output_dir, &title, &items, export_format, None) {
            Ok(report) => ok_json(serde_json::to_value(&report).unwrap_or(Value::Null)),
            Err(e) => err_json("offline", e.to_string()),
        }
    });
    unsafe { write_jstring(env, &json) }
}

#[unsafe(no_mangle)]
pub extern "system" fn JNI_OnLoad(_vm: *mut c_void, _reserved: *mut c_void) -> c_int {
    // JNI_VERSION_1_6
    0x0001_0006
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_generation_survives_gaps_between_playback_tasks() {
        let (tx, _) = tokio::sync::watch::channel(0u64);
        let first = advance_history_generation(&tx);
        let listener = tx.subscribe();
        assert_eq!(
            *listener.borrow(),
            first,
            "the first play must not cancel itself"
        );

        let finished = advance_history_generation(&tx);
        assert_ne!(first, finished);
        assert_eq!(*listener.borrow(), finished);
        drop(listener);

        let next = advance_history_generation(&tx);
        assert_ne!(finished, next);
        assert_eq!(*tx.subscribe().borrow(), next, "a new play must survive a gap");
    }

    #[test]
    fn serializes_seek_and_prefetch_failures_as_distinct_events() {
        let entry = PlaybackEntry {
            id: 42,
            video_id: "Kr4EQDVETuA".into(),
            track: None,
        };
        let seek = serialize_event(&PlaybackServiceEvent::SeekFailed {
            entry: entry.clone(),
            position: Duration::from_millis(112_350),
            message: "falló el rango solicitado".into(),
        });
        assert_eq!(seek["type"], "seek_failed");
        assert_eq!(seek["positionMs"], 112_350);
        assert_eq!(seek["entry"]["id"], 42);
        assert_eq!(seek["message"], "falló el rango solicitado");
        let prefetch = serialize_event(&PlaybackServiceEvent::PrefetchFailed {
            entry,
            message: "falló la precarga".into(),
        });
        assert_eq!(prefetch["type"], "prefetch_failed");
        assert_eq!(prefetch["entry"]["videoId"], "Kr4EQDVETuA");
        assert_eq!(prefetch["message"], "falló la precarga");
    }

    #[test]
    fn serializes_selectable_catalog_items_without_debug_strings() {
        let track = build_local_track("video-id", "My song".into(), "Artist".into());
        let track_item = serialize_catalog_item(&SuggestionHit::Track(track));
        assert_eq!(track_item["type"], "track");
        assert_eq!(track_item["id"], "video-id");
        assert_eq!(track_item["track"]["artists"], json!(["Artist"]));
        assert_eq!(track_item["track"]["video_id"], "video-id");

        let playlist = crate::PlaylistResult {
            playlist_id: "playlist-id".into(),
            title: "My list".into(),
            author: None,
            thumbnails: Vec::new(),
        };
        let playlist_item = serialize_catalog_item(&SuggestionHit::Playlist(playlist));
        assert_eq!(playlist_item["type"], "playlist");
        assert_eq!(playlist_item["id"], "playlist-id");
        assert_eq!(playlist_item["author"], Value::Null);
    }

    #[test]
    fn serializes_featured_result_sections_and_subtitles() {
        let featured_track = build_local_track("Ob9dl7Sy2Cg", "Pégate más".into(), "Dyland & Lenny".into());
        let related_track = build_local_track("4p4_xfrpjF0", "Remix".into(), "Dyland & Lenny".into());
        let row_track = build_local_track("BtprzsSbQZ0", "Pégate Más".into(), "Lenny".into());
        let page = crate::CatalogSearchPage {
            hits: vec![
                SuggestionHit::Track(featured_track.clone()),
                SuggestionHit::Track(related_track.clone()),
                SuggestionHit::Track(row_track.clone()),
            ],
            featured: Some(crate::CatalogFeatured {
                result: crate::CatalogRow {
                    hit: SuggestionHit::Track(featured_track),
                    subtitle: Some("Vídeo • Dyland & Lenny • 3:58".into()),
                    credits_browse_id: None,
                },
                related: Some(crate::CatalogSection {
                    title: Some("Más de YouTube".into()),
                    rows: vec![crate::CatalogRow {
                        hit: SuggestionHit::Track(related_track),
                        subtitle: Some("Dyland & Lenny • 3:15".into()),
                        credits_browse_id: None,
                    }],
                }),
            }),
            sections: vec![crate::CatalogSection {
                title: None,
                rows: vec![crate::CatalogRow {
                    hit: SuggestionHit::Track(row_track),
                    subtitle: Some("Canción • Lenny".into()),
                    credits_browse_id: None,
                }],
            }],
            continuation: None,
        };
        let encoded = serialize_catalog_search_page(&page);
        assert_eq!(encoded["hitCount"], 3);
        assert_eq!(encoded["featured"]["result"]["id"], "Ob9dl7Sy2Cg");
        assert_eq!(
            encoded["featured"]["result"]["subtitle"],
            "Vídeo • Dyland & Lenny • 3:58"
        );
        assert_eq!(encoded["featured"]["relatedTitle"], "Más de YouTube");
        assert_eq!(encoded["featured"]["related"][0]["id"], "4p4_xfrpjF0");
        assert_eq!(encoded["sections"][0]["items"][0]["subtitle"], "Canción • Lenny");
    }

    fn test_sdk() -> AndroidSdk {
        AndroidSdk::new(
            crate::MUSIC_ORIGIN.into(),
            "1.test".into(),
            "es".into(),
            "PE".into(),
        )
        .unwrap()
    }

    fn future_epoch_ms(secs: u64) -> u64 {
        (SystemTime::now() + Duration::from_secs(secs))
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    #[test]
    fn session_lifecycle_validates_cookies_and_never_leaks_secrets() {
        let sdk = test_sdk();

        // Starts anonymous even after a local playback lease is obtained.
        assert_eq!(sdk.session_status()["status"], "anonymous");
        let _ = sdk.ensure_local_lease().unwrap();
        assert_eq!(sdk.session_status()["status"], "anonymous");
        assert_eq!(
            sdk.active_auth_client().err().unwrap().0,
            "session_anonymous"
        );

        // Invalid cookie without SAPISID keys is rejected and never echoed back.
        let secret_bad = "SID=super-secret-value-123; HSID=abc";
        let (code, msg) = sdk
            .activate_session(
                "acct-1".into(),
                secret_bad.as_bytes().to_vec(),
                future_epoch_ms(60),
                0,
                None,
            )
            .err()
            .unwrap();
        assert_eq!(code, "invalid_credential");
        assert!(!msg.contains("super-secret-value-123"));
        assert_eq!(sdk.session_status()["status"], "anonymous");

        // Expired session is rejected cleanly.
        let valid_cookie = "SAPISID=my-sapisid-secret-xyz; SID=my-sid-secret";
        let past_ms = SystemTime::now()
            .checked_sub(Duration::from_secs(60))
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let (code, msg) = sdk
            .activate_session(
                "acct-1".into(),
                valid_cookie.as_bytes().to_vec(),
                past_ms,
                0,
                None,
            )
            .err()
            .unwrap();
        assert_eq!(code, "session_expired");
        assert!(!msg.contains("my-sapisid-secret-xyz"));
        assert_eq!(sdk.session_status()["status"], "anonymous");

        // Valid activation succeeds without exposing the cookie in status JSON.
        let expiry = future_epoch_ms(120);
        let active = sdk
            .activate_session(
                "acct-1".into(),
                valid_cookie.as_bytes().to_vec(),
                expiry,
                0,
                None,
            )
            .unwrap();
        assert_eq!(active["status"], "authenticated");
        assert_eq!(active["accountId"], "acct-1");
        assert_eq!(active["expiresAtEpochMs"], expiry);
        assert!(!active.to_string().contains("my-sapisid-secret-xyz"));
        assert!(sdk.active_auth_client().is_ok());
        assert!(!sdk.session_status().to_string().contains("my-sid-secret"));

        // Sign-out revokes the activation and clears in-memory state.
        sdk.sign_out();
        assert_eq!(sdk.session_status()["status"], "anonymous");
        assert_eq!(sdk.session_status()["accountId"], Value::Null);
        assert_eq!(
            sdk.active_auth_client().err().unwrap().0,
            "session_anonymous"
        );

        // Close also leaves the SDK unusable and clears any active session.
        sdk.activate_session(
            "acct-2".into(),
            valid_cookie.as_bytes().to_vec(),
            future_epoch_ms(120),
            0,
            None,
        )
        .unwrap();
        sdk.close();
        assert_eq!(sdk.session_status()["status"], "anonymous");
        assert_eq!(sdk.active_auth_client().err().unwrap().0, "closed");
    }

    #[test]
    fn maps_session_and_auth_rejection_errors_to_structured_codes() {
        assert_eq!(
            map_session_error(SessionError::Anonymous).0,
            "session_anonymous"
        );
        assert_eq!(
            map_session_error(SessionError::Expired).0,
            "session_expired"
        );
        assert_eq!(
            map_session_error(SessionError::Revoked).0,
            "session_revoked"
        );
        assert_eq!(
            map_session_error(SessionError::DifferentSession).0,
            "session_revoked"
        );
        assert_eq!(
            map_auth_error(AuthenticatedError::InvalidCredential).0,
            "invalid_credential"
        );
        assert_eq!(
            map_auth_error(AuthenticatedError::Rejected).0,
            "auth_rejected"
        );
    }

    #[test]
    fn load_playlist_uses_authenticated_client_for_mixes_and_keeps_anonymous_fallback() {
        use wiremock::matchers::{header_exists, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = {
            let rt = tokio::runtime::Runtime::new().unwrap();
            rt.block_on(MockServer::start())
        };
        let sdk = AndroidSdk::new(
            server.uri(),
            "1.20261201.00.00".into(),
            "es".into(),
            "PE".into(),
        )
        .unwrap();

        let mix_id = "RDTMAK5uy_archivemix";
        let browse_empty = json!({
            "header": {
                "musicEditablePlaylistDetailHeaderRenderer": {
                    "header": {
                        "musicResponsiveHeaderRenderer": {
                            "title": { "runs": [{ "text": "Mix de archivo" }] }
                        }
                    }
                }
            },
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "musicPlaylistShelfRenderer": {
                                    "contents": []
                                }
                            }]
                        }
                    }
                }
            }
        });
        let next_mix = json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {
                        "watchNextTabbedResultsRenderer": {
                            "tabs": [{
                                "tabRenderer": {
                                    "content": {
                                        "musicQueueRenderer": {
                                            "content": {
                                                "playlistPanelRenderer": {
                                                    "contents": [{
                                                        "playlistPanelVideoRenderer": {
                                                            "videoId": "Kr4EQDVETuA",
                                                            "title": { "runs": [{ "text": "Canción Mix" }] },
                                                            "longBylineText": { "runs": [{ "text": "Artista Mix" }] },
                                                            "lengthText": { "runs": [{ "text": "3:20" }] }
                                                        }
                                                    }]
                                                }
                                            }
                                        }
                                    }
                                }
                            }]
                        }
                    }
                }
            }
        });

        sdk.runtime.block_on(async {
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/browse"))
                .and(header_exists("authorization"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&browse_empty))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/next"))
                .and(header_exists("authorization"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&next_mix))
                .expect(1)
                .mount(&server)
                .await;
        });

        // Activate authenticated session directly on the loopback mock server.
        let expires_at = SystemTime::now() + Duration::from_secs(300);
        let lease = {
            let mut sessions = sdk.sessions.lock().unwrap();
            sessions.activate("acct-1", expires_at).unwrap();
            sessions.lease().unwrap()
        };
        let auth_client = Arc::new(
            AuthenticatedClient::build_for_test(
                &sdk.client,
                lease,
                b"SAPISID=test-secret; SID=test-sid",
                0,
                None,
            )
            .unwrap(),
        );
        *sdk.auth.lock().unwrap() = Some(ActiveAccount {
            client: auth_client,
            account_id: "acct-1".into(),
            expires_at_epoch_ms: expires_at.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64,
        });

        let data = sdk.load_playlist(mix_id).expect("mix should load via next");
        assert_eq!(data["playlistId"], mix_id);
        assert_eq!(data["title"], "Mix de archivo");
        assert_eq!(data["tracks"][0]["video_id"], "Kr4EQDVETuA");
        assert_eq!(data["tracks"][0]["title"], "Canción Mix");
        assert_eq!(data["hasMore"], false);

        // Verify anonymous fallback works when signed out.
        sdk.sign_out();
        let anon_server = sdk.runtime.block_on(MockServer::start());
        let anon_sdk = AndroidSdk::new(
            anon_server.uri(),
            "1.20261201.00.00".into(),
            "es".into(),
            "PE".into(),
        )
        .unwrap();
        let public_pl = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [{
                                        "musicResponsiveHeaderRenderer": {
                                            "title": { "runs": [{ "text": "Public PL" }] }
                                        }
                                    }]
                                }
                            }
                        }
                    }],
                    "secondaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "musicPlaylistShelfRenderer": {
                                    "contents": [{
                                        "musicResponsiveListItemRenderer": {
                                            "playlistItemData": { "videoId": "dQw4w9WgXcQ" },
                                            "flexColumns": [
                                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Track 1" }] } } },
                                                { "musicResponsiveListItemFlexColumnRenderer": { "text": { "runs": [{ "text": "Artist 1" }] } } }
                                            ]
                                        }
                                    }]
                                }
                            }]
                        }
                    }
                }
            }
        });
        anon_sdk.runtime.block_on(async {
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/browse"))
                .respond_with(ResponseTemplate::new(200).set_body_json(&public_pl))
                .expect(1)
                .mount(&anon_server)
                .await;
        });
        let anon_data = anon_sdk
            .load_playlist("PL1234567890")
            .expect("anonymous playlist should load");
        assert_eq!(anon_data["playlistId"], "PL1234567890");
        assert_eq!(anon_data["tracks"][0]["video_id"], "dQw4w9WgXcQ");

        // Verify HTTP 401 with active session propagates structured auth_rejected.
        let unauth_server = sdk.runtime.block_on(MockServer::start());
        let unauth_sdk = AndroidSdk::new(
            unauth_server.uri(),
            "1.20261201.00.00".into(),
            "es".into(),
            "PE".into(),
        )
        .unwrap();
        let lease2 = {
            let mut sessions = unauth_sdk.sessions.lock().unwrap();
            sessions.activate("acct-2", expires_at).unwrap();
            sessions.lease().unwrap()
        };
        *unauth_sdk.auth.lock().unwrap() = Some(ActiveAccount {
            client: Arc::new(
                AuthenticatedClient::build_for_test(
                    &unauth_sdk.client,
                    lease2,
                    b"SAPISID=test-secret; SID=test-sid",
                    0,
                    None,
                )
                .unwrap(),
            ),
            account_id: "acct-2".into(),
            expires_at_epoch_ms: expires_at.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64,
        });
        unauth_sdk.runtime.block_on(async {
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/browse"))
                .respond_with(ResponseTemplate::new(401))
                .expect(1)
                .mount(&unauth_server)
                .await;
        });
        let (code, _) = unauth_sdk
            .load_playlist(mix_id)
            .expect_err("401 should return auth_rejected");
        assert_eq!(code, "auth_rejected");
    }
}
