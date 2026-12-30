//! Personal music library operations through an authorized provider.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use tokio::sync::{Mutex as AsyncMutex, MutexGuard as AsyncMutexGuard, broadcast};

use crate::auth::{SessionError, SessionLease, SessionManager};
use crate::{Track, is_youtube_video_id};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaylistSummary {
    pub browse_id: String,
    pub title: String,
}

/// Who can access a playlist on YouTube Music.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistPrivacy {
    Private,
    Unlisted,
    Public,
}

/// Selected metadata changes for an existing playlist.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlaylistMetadataEdit<'a> {
    /// An empty string clears the description.
    pub description: Option<&'a str>,
    pub privacy: Option<PlaylistPrivacy>,
}

/// The exact playlist ID whose deletion the provider confirmed.
pub struct PlaylistDeletion {
    pub browse_id: String,
}

#[derive(Debug, thiserror::Error)]
pub enum LibraryError<E> {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("la playlist no pertenece a la lista guardada de esta sesión")]
    UnknownPlaylist,
    #[error("la playlist ya fue eliminada de esta sesión")]
    DeletedPlaylist,
    #[error("la entrada no pertenece a la página de esta playlist")]
    UnknownPlaylistEntry,
    #[error("el destino debe ser otra entrada de la playlist o el final")]
    InvalidPlaylistDestination,
    #[error("indica un título para la playlist")]
    InvalidPlaylistTitle,
    #[error("el proveedor devolvió una confirmación de playlist inválida")]
    InvalidPlaylistResponse,
    #[error("indica un ID de canción válido")]
    InvalidTrack,
    #[error("la playlist cambió y la página ya no se puede continuar")]
    StalePlaylistPage,
    #[error("ya hay una edición en curso para esta playlist")]
    PlaylistUpdateInProgress,
    #[error("ya hay un cambio de favoritos en curso para esta sesión")]
    FavoriteUpdateInProgress,
    #[error("el proveedor no pudo completar la operación de biblioteca")]
    Provider(#[source] E),
}

/// A playlist result bound to the account activation that requested it.
pub struct SavedPlaylists {
    session: SessionLease,
    items: Vec<PlaylistSummary>,
}

impl SavedPlaylists {
    /// Validates the session before calling the provider and discards stale responses.
    pub async fn load<E>(
        session: SessionLease,
        provider: impl AsyncFnOnce(&SessionLease) -> Result<Vec<PlaylistSummary>, E>,
    ) -> Result<Self, LibraryError<E>> {
        session.validate()?;
        let result = provider(&session).await;
        session.validate()?;
        Ok(Self {
            session,
            items: result.map_err(LibraryError::Provider)?,
        })
    }

    /// Replaces the saved list with a current provider snapshot for the same activation.
    pub async fn refresh<E>(
        &mut self,
        provider: impl AsyncFnOnce(&SessionLease) -> Result<Vec<PlaylistSummary>, E>,
    ) -> Result<(), LibraryError<E>> {
        let refreshed = Self::load(self.session.clone(), provider).await?;
        self.items = refreshed.items;
        Ok(())
    }

    /// Exposes results only while the requesting activation is still current.
    pub fn items(&self, sessions: &SessionManager) -> Result<Vec<PlaylistSummary>, SessionError> {
        sessions.require_current(&self.session)?;
        Ok(self.session.playlist_versions().visible(&self.items))
    }

    /// Creates a playlist through the provider and adds the confirmed result to this list.
    /// Returns the provider's browse ID. The provider may have created the playlist if
    /// a request was sent and then cancelled or failed without a definitive response.
    pub async fn create<E>(
        &mut self,
        title: &str,
        provider: impl AsyncFnOnce(&SessionLease, &str) -> Result<PlaylistSummary, E>,
    ) -> Result<String, LibraryError<E>> {
        self.session.validate()?;
        let title = validated_playlist_title(title)?;

        let result = provider(&self.session, title).await;
        self.session.validate()?;
        let playlist = result.map_err(LibraryError::Provider)?;
        if playlist.browse_id.trim().is_empty() || playlist.title.trim().is_empty() {
            return Err(LibraryError::InvalidPlaylistResponse);
        }

        let browse_id = playlist.browse_id.clone();
        self.session
            .playlist_versions()
            .for_id(&browse_id)
            .check_exists()?;
        if let Some(existing) = self
            .items
            .iter_mut()
            .find(|item| item.browse_id == browse_id)
        {
            *existing = playlist;
        } else {
            self.items.insert(0, playlist);
        }
        Ok(browse_id)
    }

    /// Renames a saved playlist when the provider confirms its identity and title.
    pub async fn rename<E>(
        &mut self,
        browse_id: &str,
        title: &str,
        provider: impl AsyncFnOnce(&SessionLease, &str, &str) -> Result<PlaylistSummary, E>,
    ) -> Result<(), LibraryError<E>> {
        self.session.validate()?;
        let title = validated_playlist_title(title)?;
        let existing = self
            .items
            .iter_mut()
            .find(|item| item.browse_id == browse_id)
            .ok_or(LibraryError::UnknownPlaylist)?;
        let version = self.session.playlist_versions().for_id(browse_id);
        let _pending = version.begin_edit()?;
        let result = provider(&self.session, browse_id, title).await;
        self.session.validate()?;
        let confirmed = result.map_err(LibraryError::Provider)?;
        if confirmed.browse_id != browse_id || confirmed.title.trim().is_empty() {
            return Err(LibraryError::InvalidPlaylistResponse);
        }
        existing.title = confirmed.title;
        Ok(())
    }

    /// Deletes a saved playlist after confirmation of its exact ID.
    /// The provider must verify that the activation can delete the playlist itself.
    /// A sent request may still complete if the operation is cancelled.
    pub async fn delete<E>(
        &mut self,
        browse_id: &str,
        provider: impl AsyncFnOnce(&SessionLease, &str) -> Result<PlaylistDeletion, E>,
    ) -> Result<(), LibraryError<E>> {
        self.require_saved(browse_id)?;
        let version = self.session.playlist_versions().for_id(browse_id);
        let _pending = version.begin_edit()?;
        let result = provider(&self.session, browse_id).await;
        self.session.validate()?;
        let confirmed = result.map_err(LibraryError::Provider)?;
        if confirmed.browse_id != browse_id {
            return Err(LibraryError::InvalidPlaylistResponse);
        }
        version.deleted.store(true, Ordering::Release);
        self.items
            .retain(|playlist| playlist.browse_id != browse_id);
        Ok(())
    }

    /// Loads a playlist from this saved list without exposing a continuation to the caller.
    pub async fn load_tracks<E>(
        &self,
        browse_id: &str,
        provider: impl AsyncFnOnce(&SessionLease, &str, Option<&str>) -> Result<PlaylistPageData, E>,
    ) -> Result<PlaylistTracks, LibraryError<E>> {
        self.load_playlist(browse_id, provider)
            .await
            .map(PlaylistTracks)
    }

    /// Loads playlist occurrences with the exact entry IDs used by the provider.
    pub async fn load_entries<E>(
        &self,
        browse_id: &str,
        provider: impl AsyncFnOnce(
            &SessionLease,
            &str,
            Option<&str>,
        ) -> Result<PlaylistEntryPageData, E>,
    ) -> Result<PlaylistEntries, LibraryError<E>> {
        let page = self.load_playlist(browse_id, provider).await?;
        PlaylistEntries::from_page(page)
    }

    async fn load_playlist<D: PageData, E>(
        &self,
        browse_id: &str,
        provider: impl AsyncFnOnce(&SessionLease, &str, Option<&str>) -> Result<D, E>,
    ) -> Result<PlaylistView<D>, LibraryError<E>> {
        self.require_saved(browse_id)?;
        PlaylistView::load(self.session.clone(), browse_id, provider).await
    }

    fn require_saved<E>(&self, browse_id: &str) -> Result<(), LibraryError<E>> {
        self.session.validate()?;
        if !self
            .items
            .iter()
            .any(|playlist| playlist.browse_id == browse_id)
        {
            return Err(LibraryError::UnknownPlaylist);
        }
        Ok(())
    }
}

fn validated_playlist_title<E>(title: &str) -> Result<&str, LibraryError<E>> {
    let title = title.trim();
    if title.is_empty() {
        return Err(LibraryError::InvalidPlaylistTitle);
    }
    Ok(title)
}

/// Tracks and an optional opaque continuation supplied by the provider.
pub struct TrackPageData {
    pub tracks: Vec<Track>,
    pub continuation: Option<String>,
}

/// Provider response for a saved playlist.
pub type PlaylistPageData = TrackPageData;

/// An append confirmed by the provider, with the updated first page if available.
pub struct PlaylistAppend {
    pub browse_id: String,
    pub first_page: Option<PlaylistPageData>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistEditOutcome {
    Updated,
    RefreshRequired,
}

pub use PlaylistEditOutcome as PlaylistAppendOutcome;

/// A page tied to its playlist and the activation that loaded it.
pub struct PlaylistTracks(PlaylistView<PlaylistPageData>);

impl PlaylistTracks {
    /// Returns this page's track snapshot for its original activation.
    pub fn tracks<'a>(&'a self, sessions: &'a SessionManager) -> Result<&'a [Track], SessionError> {
        self.0.page.tracks(sessions)
    }

    /// Reads the first page again, including after a confirmed edit invalidates this page.
    pub async fn refresh<E>(
        &mut self,
        provider: impl AsyncFnOnce(&SessionLease, &str, Option<&str>) -> Result<PlaylistPageData, E>,
    ) -> Result<(), LibraryError<E>> {
        self.0 = self.0.refreshed(provider).await?;
        Ok(())
    }

    /// Adds a track at the end, replacing this page if the provider also refreshed it.
    /// A confirmed append invalidates older cursors even when refresh is unavailable.
    pub async fn append_track<E>(
        &mut self,
        video_id: &str,
        provider: impl AsyncFnOnce(&SessionLease, &str, &str) -> Result<PlaylistAppend, E>,
    ) -> Result<PlaylistAppendOutcome, LibraryError<E>> {
        self.0.page.session.validate()?;
        if !is_youtube_video_id(video_id) {
            return Err(LibraryError::InvalidTrack);
        }
        self.0
            .edit(async |session, browse_id| {
                let confirmed = provider(session, browse_id, video_id)
                    .await
                    .map_err(LibraryError::Provider)?;
                if confirmed.browse_id != browse_id {
                    return Err(LibraryError::InvalidPlaylistResponse);
                }
                Ok(confirmed.first_page)
            })
            .await
    }

    /// Requests the next page with the same activation, playlist and provider cursor.
    pub async fn next_page<E>(
        &self,
        provider: impl AsyncFnOnce(&SessionLease, &str, Option<&str>) -> Result<PlaylistPageData, E>,
    ) -> Result<Option<Self>, LibraryError<E>> {
        Ok(self.0.next_page(provider).await?.map(Self))
    }
}

/// An individual playlist occurrence, including the provider's opaque entry ID.
#[derive(Debug, PartialEq, Eq)]
pub struct PlaylistEntry {
    pub entry_id: String,
    pub track: Track,
}

pub struct PlaylistEntryPageData {
    pub entries: Vec<PlaylistEntry>,
    pub continuation: Option<String>,
}

impl PlaylistEntryPageData {
    fn has_unique_entry_ids(&self) -> bool {
        let mut ids = HashSet::new();
        self.entries
            .iter()
            .all(|entry| !entry.entry_id.trim().is_empty() && ids.insert(entry.entry_id.as_str()))
    }

    fn matches_position(&self, entry_id: &str, before_entry_id: Option<&str>) -> bool {
        let Some(before_entry_id) = before_entry_id else {
            return self.continuation.is_some()
                || self
                    .entries
                    .last()
                    .is_some_and(|entry| entry.entry_id == entry_id);
        };
        let Some(destination) = self
            .entries
            .iter()
            .position(|entry| entry.entry_id == before_entry_id)
        else {
            return self.continuation.is_some();
        };
        destination
            .checked_sub(1)
            .and_then(|index| self.entries.get(index))
            .is_some_and(|entry| entry.entry_id == entry_id)
    }
}

/// A removal confirmed by the provider, with its updated first page if available.
pub struct PlaylistRemoval {
    pub browse_id: String,
    pub entry_id: String,
    pub first_page: Option<PlaylistEntryPageData>,
}

/// A move confirmed by the provider. An absent destination means the end of the playlist.
pub struct PlaylistMove {
    pub browse_id: String,
    pub entry_id: String,
    pub before_entry_id: Option<String>,
    pub first_page: Option<PlaylistEntryPageData>,
}

/// A page of editable playlist occurrences.
pub struct PlaylistEntries(PlaylistView<PlaylistEntryPageData>);

impl PlaylistEntries {
    fn from_page<E>(page: PlaylistView<PlaylistEntryPageData>) -> Result<Self, LibraryError<E>> {
        if !page.page.data.has_unique_entry_ids() {
            return Err(LibraryError::InvalidPlaylistResponse);
        }
        Ok(Self(page))
    }

    pub fn entries<'a>(
        &'a self,
        sessions: &'a SessionManager,
    ) -> Result<&'a [PlaylistEntry], SessionError> {
        Ok(&self.0.page.visible_data(sessions)?.entries)
    }

    /// Reads the first page again and checks its occurrence IDs before replacing this view.
    pub async fn refresh<E>(
        &mut self,
        provider: impl AsyncFnOnce(
            &SessionLease,
            &str,
            Option<&str>,
        ) -> Result<PlaylistEntryPageData, E>,
    ) -> Result<(), LibraryError<E>> {
        *self = Self::from_page(self.0.refreshed(provider).await?)?;
        Ok(())
    }

    pub async fn next_page<E>(
        &self,
        provider: impl AsyncFnOnce(
            &SessionLease,
            &str,
            Option<&str>,
        ) -> Result<PlaylistEntryPageData, E>,
    ) -> Result<Option<Self>, LibraryError<E>> {
        self.0
            .next_page(provider)
            .await?
            .map(Self::from_page)
            .transpose()
    }

    /// Removes the selected occurrence after the provider confirms its exact ID.
    pub async fn remove_entry<E>(
        &mut self,
        entry_id: &str,
        provider: impl AsyncFnOnce(&SessionLease, &str, &str) -> Result<PlaylistRemoval, E>,
    ) -> Result<PlaylistEditOutcome, LibraryError<E>> {
        self.require_entry(entry_id)?;
        self.0
            .edit(async |session, browse_id| {
                let confirmed = provider(session, browse_id, entry_id)
                    .await
                    .map_err(LibraryError::Provider)?;
                if confirmed.browse_id != browse_id || confirmed.entry_id != entry_id {
                    return Err(LibraryError::InvalidPlaylistResponse);
                }
                Ok(confirmed.first_page.filter(|page| {
                    page.has_unique_entry_ids()
                        && !page.entries.iter().any(|entry| entry.entry_id == entry_id)
                }))
            })
            .await
    }

    /// Moves an occurrence before the specified entry in this playlist, or to the end.
    pub async fn move_entry<E>(
        &mut self,
        entry_id: &str,
        before_entry_id: Option<&str>,
        provider: impl AsyncFnOnce(&SessionLease, &str, &str, Option<&str>) -> Result<PlaylistMove, E>,
    ) -> Result<PlaylistEditOutcome, LibraryError<E>> {
        self.require_entry(entry_id)?;
        if before_entry_id.is_some_and(|before| before == entry_id || before.trim().is_empty()) {
            return Err(LibraryError::InvalidPlaylistDestination);
        }
        self.0
            .edit(async |session, browse_id| {
                let confirmed = provider(session, browse_id, entry_id, before_entry_id)
                    .await
                    .map_err(LibraryError::Provider)?;
                if confirmed.browse_id != browse_id
                    || confirmed.entry_id != entry_id
                    || confirmed.before_entry_id.as_deref() != before_entry_id
                {
                    return Err(LibraryError::InvalidPlaylistResponse);
                }
                Ok(confirmed.first_page.filter(|page| {
                    page.has_unique_entry_ids() && page.matches_position(entry_id, before_entry_id)
                }))
            })
            .await
    }

    fn require_entry<E>(&self, entry_id: &str) -> Result<(), LibraryError<E>> {
        self.0.page.session.validate()?;
        self.0.version.check(self.0.revision)?;
        if !self
            .0
            .page
            .data
            .entries
            .iter()
            .any(|entry| entry.entry_id == entry_id)
        {
            return Err(LibraryError::UnknownPlaylistEntry);
        }
        Ok(())
    }
}

struct PlaylistView<D> {
    browse_id: String,
    page: SessionPage<D>,
    version: Arc<PlaylistVersion>,
    revision: u64,
}

impl<D: PageData> PlaylistView<D> {
    async fn load<E>(
        session: SessionLease,
        browse_id: &str,
        provider: impl AsyncFnOnce(&SessionLease, &str, Option<&str>) -> Result<D, E>,
    ) -> Result<Self, LibraryError<E>> {
        session.validate()?;
        let version = session.playlist_versions().for_id(browse_id);
        version.check_exists()?;
        let revision = version.revision.load(Ordering::Acquire);
        let page = SessionPage::load(session, None, async |session, cursor| {
            provider(session, browse_id, cursor).await
        })
        .await?;
        version.check(revision)?;
        Ok(Self {
            browse_id: browse_id.to_owned(),
            page,
            version,
            revision,
        })
    }

    async fn refreshed<E>(
        &self,
        provider: impl AsyncFnOnce(&SessionLease, &str, Option<&str>) -> Result<D, E>,
    ) -> Result<Self, LibraryError<E>> {
        Self::load(self.page.session.clone(), &self.browse_id, provider).await
    }

    async fn edit<E>(
        &mut self,
        provider: impl AsyncFnOnce(&SessionLease, &str) -> Result<Option<D>, LibraryError<E>>,
    ) -> Result<PlaylistEditOutcome, LibraryError<E>> {
        self.page.session.validate()?;
        let _pending = self.version.begin_edit()?;
        self.version.check(self.revision)?;
        let result = provider(&self.page.session, &self.browse_id).await;
        self.page.session.validate()?;
        let first_page = result?;
        let revision = self.version.revision.fetch_add(1, Ordering::AcqRel) + 1;
        let Some(first_page) = first_page else {
            return Ok(PlaylistEditOutcome::RefreshRequired);
        };
        self.page.data = first_page;
        self.revision = revision;
        Ok(PlaylistEditOutcome::Updated)
    }

    async fn next_page<E>(
        &self,
        provider: impl AsyncFnOnce(&SessionLease, &str, Option<&str>) -> Result<D, E>,
    ) -> Result<Option<Self>, LibraryError<E>> {
        self.page.session.validate()?;
        self.version.check(self.revision)?;
        let page = self
            .page
            .next_page(async |session, cursor| provider(session, &self.browse_id, cursor).await)
            .await?;
        self.version.check(self.revision)?;
        Ok(page.map(|page| Self {
            browse_id: self.browse_id.clone(),
            page,
            version: Arc::clone(&self.version),
            revision: self.revision,
        }))
    }
}

#[derive(Default)]
pub(crate) struct PlaylistVersions(Mutex<HashMap<String, Arc<PlaylistVersion>>>);

impl PlaylistVersions {
    fn for_id(&self, browse_id: &str) -> Arc<PlaylistVersion> {
        let mut versions = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(versions.entry(browse_id.to_owned()).or_default())
    }

    fn visible(&self, items: &[PlaylistSummary]) -> Vec<PlaylistSummary> {
        let versions = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        items
            .iter()
            .filter(|playlist| {
                versions
                    .get(&playlist.browse_id)
                    .is_none_or(|version| !version.deleted.load(Ordering::Acquire))
            })
            .cloned()
            .collect()
    }
}

#[derive(Default)]
struct PlaylistVersion {
    revision: AtomicU64,
    deleted: AtomicBool,
    pending: AsyncMutex<()>,
}

impl PlaylistVersion {
    fn check_exists<E>(&self) -> Result<(), LibraryError<E>> {
        if self.deleted.load(Ordering::Acquire) {
            return Err(LibraryError::DeletedPlaylist);
        }
        Ok(())
    }

    fn check<E>(&self, revision: u64) -> Result<(), LibraryError<E>> {
        self.check_exists()?;
        if self.revision.load(Ordering::Acquire) != revision {
            return Err(LibraryError::StalePlaylistPage);
        }
        Ok(())
    }

    fn begin_edit<E>(&self) -> Result<AsyncMutexGuard<'_, ()>, LibraryError<E>> {
        let pending = self
            .pending
            .try_lock()
            .map_err(|_| LibraryError::PlaylistUpdateInProgress)?;
        self.check_exists()?;
        Ok(pending)
    }
}

/// A page of favorite songs tied to the activation that loaded it.
pub struct FavoriteTracks {
    page: TrackPage,
    first_page: bool,
    revision: u64,
}

impl FavoriteTracks {
    pub async fn load<E>(
        session: SessionLease,
        provider: impl AsyncFnOnce(&SessionLease, Option<&str>) -> Result<TrackPageData, E>,
    ) -> Result<Self, LibraryError<E>> {
        let revision = session.favorite_changes().revision();
        let page = TrackPage::load(session, None, provider).await?;
        Ok(Self {
            page,
            first_page: true,
            revision,
        })
    }

    /// Returns the page with the activation's confirmed favorite changes applied.
    pub fn tracks(&self, sessions: &SessionManager) -> Result<Vec<Track>, SessionError> {
        let tracks = self.page.tracks(sessions)?;
        Ok(self
            .page
            .session
            .favorite_changes()
            .apply(tracks, self.first_page, self.revision))
    }

    pub async fn next_page<E>(
        &self,
        provider: impl AsyncFnOnce(&SessionLease, Option<&str>) -> Result<TrackPageData, E>,
    ) -> Result<Option<Self>, LibraryError<E>> {
        let next = self.page.next_page(provider).await?;
        Ok(next.map(|page| Self {
            page,
            first_page: false,
            revision: self.revision,
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FavoriteStatus {
    Saved,
    Removed,
}

/// Requests an absolute favorite status and applies it only after provider confirmation.
/// Only one favorite change per activation may be in flight at a time.
/// Dropping the future cannot undo a request already sent by the provider.
pub async fn set_favorite<E>(
    session: &SessionLease,
    track: &Track,
    status: FavoriteStatus,
    provider: impl AsyncFnOnce(&SessionLease, &str, FavoriteStatus) -> Result<(), E>,
) -> Result<(), LibraryError<E>> {
    session.validate()?;
    if !is_youtube_video_id(&track.video_id) {
        return Err(LibraryError::InvalidTrack);
    }
    let changes = session.favorite_changes();
    let _pending = changes
        .pending
        .try_lock()
        .map_err(|_| LibraryError::FavoriteUpdateInProgress)?;
    let result = provider(session, &track.video_id, status).await;
    session.validate()?;
    result.map_err(LibraryError::Provider)?;
    changes.confirm(track, status);
    Ok(())
}

enum FavoriteChange {
    Saved(Track),
    Removed(String),
}

impl FavoriteChange {
    fn video_id(&self) -> &str {
        match self {
            Self::Saved(track) => &track.video_id,
            Self::Removed(id) => id,
        }
    }
}

#[derive(Default)]
pub(crate) struct FavoriteChanges {
    pending: AsyncMutex<()>,
    confirmed: Mutex<ConfirmedFavorites>,
}

#[derive(Default)]
struct ConfirmedFavorites {
    revision: u64,
    changes: Vec<(u64, FavoriteChange)>,
}

impl FavoriteChanges {
    fn revision(&self) -> u64 {
        self.confirmed
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .revision
    }

    fn confirm(&self, track: &Track, status: FavoriteStatus) {
        let mut confirmed = self
            .confirmed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        confirmed
            .changes
            .retain(|(_, change)| change.video_id() != track.video_id);
        let change = match status {
            FavoriteStatus::Saved => FavoriteChange::Saved(track.clone()),
            FavoriteStatus::Removed => FavoriteChange::Removed(track.video_id.clone()),
        };
        confirmed.revision += 1;
        let revision = confirmed.revision;
        confirmed.changes.insert(0, (revision, change));
    }

    fn apply(&self, provider_tracks: &[Track], first_page: bool, revision: u64) -> Vec<Track> {
        let confirmed = self
            .confirmed
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let end = confirmed
            .changes
            .partition_point(|(changed_at, _)| *changed_at > revision);
        let changes = &confirmed.changes[..end];
        let changed_ids: HashSet<_> = changes
            .iter()
            .map(|(_, change)| change.video_id())
            .collect();
        let mut tracks = Vec::new();
        if first_page {
            tracks.extend(changes.iter().filter_map(|(_, change)| match change {
                FavoriteChange::Saved(track) => Some(track.clone()),
                FavoriteChange::Removed(_) => None,
            }));
        }
        tracks.extend(
            provider_tracks
                .iter()
                .filter(|track| !changed_ids.contains(track.video_id.as_str()))
                .cloned(),
        );
        tracks
    }
}

/// One playback reported by the provider. The same track can appear multiple times.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub track: Track,
    pub played_at: Option<SystemTime>,
}

/// History entries in newest-first order and an optional opaque continuation.
/// Continuations must keep the same order across pages.
pub struct HistoryPageData {
    pub entries: Vec<HistoryEntry>,
    pub continuation: Option<String>,
}

/// A page of individual plays, including repeated plays of the same track.
#[derive(Debug)]
#[non_exhaustive]
pub struct HistoryOccurrencesPage {
    pub occurrences: Vec<HistoryOccurrence>,
    pub continuation: Option<String>,
}

/// A play in the account's history and its optional removal action.
#[derive(Debug)]
#[non_exhaustive]
pub struct HistoryOccurrence {
    pub entry: HistoryEntry,
    pub removal_token: Option<HistoryRemovalToken>,
}

/// An opaque removal action for one play and the activation that loaded it.
pub struct HistoryRemovalToken {
    pub(crate) feedback_token: String,
    pub(crate) session: SessionLease,
}

impl std::fmt::Debug for HistoryRemovalToken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HistoryRemovalToken([REDACTED])")
    }
}

/// Recent songs, keeping the first occurrence of each video ID across pages.
pub struct PlaybackHistory {
    page: SessionPage<HistoryPageData>,
    seen_ids: HashSet<String>,
    first_page: bool,
}

impl PlaybackHistory {
    pub async fn load<E>(
        session: SessionLease,
        provider: impl AsyncFnOnce(&SessionLease, Option<&str>) -> Result<HistoryPageData, E>,
    ) -> Result<Self, LibraryError<E>> {
        let page = SessionPage::load(session, None, provider).await?;
        Ok(Self::recent_songs(page, HashSet::new(), true))
    }

    /// Returns the current view, incorporating native playback since loading the page.
    pub fn entries(&self, sessions: &SessionManager) -> Result<Vec<HistoryEntry>, SessionError> {
        let data = self.page.visible_data(sessions)?;
        let mut recent = self.page.session.recent_history().entries();
        if self.first_page && !recent.is_empty() {
            let provider_dates: HashMap<_, _> = data
                .entries
                .iter()
                .filter_map(|entry| Some((entry.track.video_id.as_str(), entry.played_at?)))
                .collect();
            recent.retain(|entry| {
                !entry
                    .played_at
                    .zip(provider_dates.get(entry.track.video_id.as_str()))
                    .is_some_and(|(local, provider)| local < *provider)
            });
        }
        let recent_ids: HashSet<_> = recent
            .iter()
            .map(|entry| entry.track.video_id.as_str())
            .collect();
        let older: Vec<_> = data
            .entries
            .iter()
            .filter(|entry| !recent_ids.contains(entry.track.video_id.as_str()))
            .cloned()
            .collect();
        if !self.first_page || recent.is_empty() {
            return Ok(older);
        }

        let mut result = Vec::with_capacity(recent.len() + older.len());
        let mut recent = recent.into_iter().peekable();
        for entry in older {
            while recent.peek().is_some_and(|local| {
                local
                    .played_at
                    .zip(entry.played_at)
                    .is_none_or(|(local, provider)| local >= provider)
            }) {
                result.extend(recent.next());
            }
            result.push(entry);
        }
        result.extend(recent);
        Ok(result)
    }

    /// Signals the caller to read the current view again without querying the provider.
    pub fn subscribe_updates(
        &self,
        sessions: &SessionManager,
    ) -> Result<broadcast::Receiver<()>, SessionError> {
        sessions.require_current(&self.page.session)?;
        Ok(self.page.session.recent_history().updates.subscribe())
    }

    pub async fn next_page<E>(
        &self,
        provider: impl AsyncFnOnce(&SessionLease, Option<&str>) -> Result<HistoryPageData, E>,
    ) -> Result<Option<Self>, LibraryError<E>> {
        let next = self.page.next_page(provider).await?;
        Ok(next.map(|page| Self::recent_songs(page, self.seen_ids.clone(), false)))
    }

    fn recent_songs(
        mut page: SessionPage<HistoryPageData>,
        mut seen_ids: HashSet<String>,
        first_page: bool,
    ) -> Self {
        page.data
            .entries
            .retain(|entry| seen_ids.insert(entry.track.video_id.clone()));
        Self {
            page,
            seen_ids,
            first_page,
        }
    }
}

pub(crate) struct RecentHistory {
    entries: Mutex<Vec<HistoryEntry>>,
    updates: broadcast::Sender<()>,
}

impl Default for RecentHistory {
    fn default() -> Self {
        Self {
            entries: Mutex::new(Vec::new()),
            updates: broadcast::channel(16).0,
        }
    }
}

impl RecentHistory {
    pub(crate) fn entries(&self) -> Vec<HistoryEntry> {
        self.entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg(feature = "local-playback")]
    pub(crate) fn record(&self, track: &Track) {
        {
            let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
            entries.retain(|entry| entry.track.video_id != track.video_id);
            entries.insert(
                0,
                HistoryEntry {
                    track: track.clone(),
                    played_at: Some(SystemTime::now()),
                },
            );
        }
        let _ = self.updates.send(());
    }
}

trait PageData {
    fn continuation(&self) -> Option<&str>;
}

impl PageData for TrackPageData {
    fn continuation(&self) -> Option<&str> {
        self.continuation.as_deref()
    }
}

impl PageData for PlaylistEntryPageData {
    fn continuation(&self) -> Option<&str> {
        self.continuation.as_deref()
    }
}

impl PageData for HistoryPageData {
    fn continuation(&self) -> Option<&str> {
        self.continuation.as_deref()
    }
}

type TrackPage = SessionPage<TrackPageData>;

impl SessionPage<TrackPageData> {
    fn tracks<'a>(&'a self, sessions: &'a SessionManager) -> Result<&'a [Track], SessionError> {
        Ok(&self.visible_data(sessions)?.tracks)
    }
}

struct SessionPage<D> {
    session: SessionLease,
    data: D,
}

impl<D: PageData> SessionPage<D> {
    async fn load<E>(
        session: SessionLease,
        cursor: Option<&str>,
        provider: impl AsyncFnOnce(&SessionLease, Option<&str>) -> Result<D, E>,
    ) -> Result<Self, LibraryError<E>> {
        session.validate()?;
        let result = provider(&session, cursor).await;
        session.validate()?;
        Ok(Self {
            session,
            data: result.map_err(LibraryError::Provider)?,
        })
    }

    fn visible_data<'a>(&'a self, sessions: &'a SessionManager) -> Result<&'a D, SessionError> {
        sessions.require_current(&self.session)?;
        Ok(&self.data)
    }

    async fn next_page<E>(
        &self,
        provider: impl AsyncFnOnce(&SessionLease, Option<&str>) -> Result<D, E>,
    ) -> Result<Option<Self>, LibraryError<E>> {
        let Some(cursor) = self.data.continuation() else {
            self.session.validate()?;
            return Ok(None);
        };
        Self::load(self.session.clone(), Some(cursor), provider)
            .await
            .map(Some)
    }
}
