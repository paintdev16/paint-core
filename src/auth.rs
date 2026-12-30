//! Lifecycle of sessions authorized by the application using the SDK.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::broadcast;

use crate::library::{FavoriteChanges, PlaylistVersions, RecentHistory};

#[cfg(windows)]
pub mod windows;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionStatus {
    Anonymous,
    Authenticated,
    Expired,
}

/// A change to the current activation. Events contain no account IDs or credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEvent {
    Activated,
    Reactivated,
    AccountChanged,
    Expired,
    SignedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("la operación requiere una sesión activa")]
    Anonymous,
    #[error("la sesión expiró")]
    Expired,
    #[error("la sesión fue revocada")]
    Revoked,
    #[error("indica un identificador de cuenta")]
    InvalidAccount,
    #[error("el resultado pertenece a otra activación de sesión")]
    DifferentSession,
}

#[derive(Debug, thiserror::Error)]
pub enum SessionStorageError<E> {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("el registro almacenado pertenece a otra cuenta")]
    AccountMismatch,
    #[error("falló el acceso al almacén de sesiones")]
    Backend(#[source] E),
    #[error("no se eliminó el registro guardado; el borrado sigue pendiente")]
    Delete(#[source] E),
}

#[derive(Debug, thiserror::Error)]
pub enum VerifiedRestoreError<S, V> {
    #[error(transparent)]
    Storage(#[from] SessionStorageError<S>),
    #[error("el proveedor no pudo verificar la sesión guardada")]
    Provider(#[source] V),
    #[error("la identidad verificada pertenece a otra cuenta")]
    AccountMismatch,
}

/// An identity and expiry confirmed by the application's authorization provider.
pub struct VerifiedSession {
    account_id: String,
    expires_at: SystemTime,
}

impl VerifiedSession {
    pub fn new(account_id: impl Into<String>, expires_at: SystemTime) -> Self {
        Self {
            account_id: account_id.into(),
            expires_at,
        }
    }
}

/// The account and expiry stored with an opaque credential. Has no debug representation.
pub struct StoredSession<C> {
    account_id: String,
    expires_at: SystemTime,
    credential: C,
}

impl<C> StoredSession<C> {
    pub fn new(account_id: impl Into<String>, expires_at: SystemTime, credential: C) -> Self {
        Self {
            account_id: account_id.into(),
            expires_at,
            credential,
        }
    }

    pub fn account_id(&self) -> &str {
        &self.account_id
    }

    pub fn expires_at(&self) -> SystemTime {
        self.expires_at
    }

    pub fn credential(&self) -> &C {
        &self.credential
    }

    pub fn into_credential(self) -> C {
        self.credential
    }
}

/// Application-provided storage. Implementations must ensure confidentiality and integrity,
/// keep account keys separate, and avoid including credentials in errors or logs.
pub trait SessionStore {
    type Credential;
    type Error: std::error::Error;

    /// Stores or replaces the entry keyed by its account ID.
    fn save(&mut self, session: StoredSession<Self::Credential>) -> Result<(), Self::Error>;
    fn load(
        &self,
        account_id: &str,
    ) -> Result<Option<StoredSession<Self::Credential>>, Self::Error>;
    /// Removes the account entry. An absent entry counts as success.
    fn delete(&mut self, account_id: &str) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActivationState {
    Valid,
    Expired,
    Revoked,
}

struct Activation {
    account_id: String,
    expires_at: SystemTime,
    activated_at: Instant,
    lifetime: Duration,
    state: Mutex<ActivationState>,
    events: Weak<broadcast::Sender<SessionEvent>>,
    recent_history: RecentHistory,
    favorite_changes: FavoriteChanges,
    playlist_versions: PlaylistVersions,
}

impl Activation {
    fn lock_state(&self) -> MutexGuard<'_, ActivationState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn current_state(&self) -> ActivationState {
        let mut state = self.lock_state();
        if *state == ActivationState::Valid
            && (self.activated_at.elapsed() >= self.lifetime
                || SystemTime::now() >= self.expires_at)
        {
            self.mark_expired(&mut state);
        }
        *state
    }

    fn mark_expired(&self, state: &mut ActivationState) -> bool {
        if *state != ActivationState::Valid {
            return false;
        }
        *state = ActivationState::Expired;
        if let Some(events) = self.events.upgrade() {
            let _ = events.send(SessionEvent::Expired);
        }
        true
    }
}

/// A revocable handle to one activation, containing an account ID and expiry.
#[derive(Clone)]
pub struct SessionLease(Arc<Activation>);

impl SessionLease {
    pub fn account_id(&self) -> &str {
        &self.0.account_id
    }

    pub fn expires_at(&self) -> SystemTime {
        self.0.expires_at
    }

    pub fn validate(&self) -> Result<(), SessionError> {
        match self.0.current_state() {
            ActivationState::Valid => Ok(()),
            ActivationState::Expired => Err(SessionError::Expired),
            ActivationState::Revoked => Err(SessionError::Revoked),
        }
    }

    pub(crate) fn matches(&self, current: &Self) -> bool {
        Arc::ptr_eq(&self.0, &current.0)
    }

    pub(crate) fn mark_expired(&self) -> bool {
        self.0.mark_expired(&mut self.0.lock_state())
    }

    pub(crate) fn recent_history(&self) -> &RecentHistory {
        &self.0.recent_history
    }

    pub(crate) fn favorite_changes(&self) -> &FavoriteChanges {
        &self.0.favorite_changes
    }

    pub(crate) fn playlist_versions(&self) -> &PlaylistVersions {
        &self.0.playlist_versions
    }
}

/// Manages the active account and invalidates its outstanding handles on replacement or logout.
pub struct SessionManager {
    current: Option<SessionLease>,
    events: Arc<broadcast::Sender<SessionEvent>>,
}

impl Default for SessionManager {
    fn default() -> Self {
        Self {
            current: None,
            events: Arc::new(broadcast::channel(16).0),
        }
    }
}

impl SessionManager {
    /// Subscribes to future events. If the receiver lags, read `status` and `lease` again.
    pub fn subscribe(&self) -> broadcast::Receiver<SessionEvent> {
        self.events.subscribe()
    }

    /// Registers an account already authorized by the application.
    /// The account ID is an opaque identifier supplied by that application.
    pub fn activate(
        &mut self,
        account_id: impl Into<String>,
        expires_at: SystemTime,
    ) -> Result<(), SessionError> {
        let account_id = account_id.into();
        validate_account_id(&account_id)?;
        let activated_at = Instant::now();
        let lifetime = remaining_lifetime(expires_at)?;
        let event = match self.revoke_current() {
            None => SessionEvent::Activated,
            Some(current) if current.account_id() == account_id => SessionEvent::Reactivated,
            Some(_) => SessionEvent::AccountChanged,
        };
        self.current = Some(SessionLease(Arc::new(Activation {
            account_id,
            expires_at,
            activated_at,
            lifetime,
            state: Mutex::new(ActivationState::Valid),
            events: Arc::downgrade(&self.events),
            recent_history: RecentHistory::default(),
            favorite_changes: FavoriteChanges::default(),
            playlist_versions: PlaylistVersions::default(),
        })));
        let _ = self.events.send(event);
        Ok(())
    }

    pub fn status(&self) -> SessionStatus {
        match self
            .current
            .as_ref()
            .map(|session| session.0.current_state())
        {
            Some(ActivationState::Valid) => SessionStatus::Authenticated,
            Some(ActivationState::Expired) => SessionStatus::Expired,
            None | Some(ActivationState::Revoked) => SessionStatus::Anonymous,
        }
    }

    /// Records a provider-confirmed expiry only if the request used the current activation.
    pub fn report_expired(&mut self, session: &SessionLease) -> bool {
        self.current
            .as_ref()
            .filter(|current| current.matches(session))
            .is_some_and(SessionLease::mark_expired)
    }

    pub fn lease(&self) -> Result<SessionLease, SessionError> {
        let session = self.current.as_ref().ok_or(SessionError::Anonymous)?;
        session.validate()?;
        Ok(session.clone())
    }

    pub(crate) fn require_current(&self, session: &SessionLease) -> Result<(), SessionError> {
        let current = self.lease()?;
        if !session.matches(&current) {
            return Err(SessionError::DifferentSession);
        }
        Ok(())
    }

    /// Saves the active session. The application must supply that account's credential.
    pub fn save<S: SessionStore>(
        &self,
        store: &mut S,
        credential: S::Credential,
    ) -> Result<(), SessionStorageError<S::Error>> {
        let session = self.lease()?;
        store
            .save(StoredSession::new(
                session.account_id(),
                session.expires_at(),
                credential,
            ))
            .map_err(SessionStorageError::Backend)
    }

    /// Restores a stored activation without contacting its authorization provider.
    /// An absent or invalid record leaves the current activation intact.
    pub fn restore<S: SessionStore>(
        &mut self,
        store: &S,
        account_id: &str,
    ) -> Result<Option<StoredSession<S::Credential>>, SessionStorageError<S::Error>> {
        let Some(stored) = load_stored(store, account_id)? else {
            return Ok(None);
        };
        self.activate(stored.account_id(), stored.expires_at())?;
        Ok(Some(stored))
    }

    /// Restores only after the application's provider confirms the stored credential.
    /// The manager remains borrowed until verification completes or the future is dropped.
    pub async fn restore_verified<S: SessionStore, V>(
        &mut self,
        store: &S,
        account_id: &str,
        verify: impl AsyncFnOnce(&StoredSession<S::Credential>) -> Result<VerifiedSession, V>,
    ) -> Result<Option<StoredSession<S::Credential>>, VerifiedRestoreError<S::Error, V>> {
        let Some(mut stored) = load_stored(store, account_id)? else {
            return Ok(None);
        };
        let checked_at = Instant::now();
        let lifetime =
            remaining_lifetime(stored.expires_at()).map_err(SessionStorageError::Session)?;
        let verified = verify(&stored)
            .await
            .map_err(VerifiedRestoreError::Provider)?;
        if verified.account_id != stored.account_id {
            return Err(VerifiedRestoreError::AccountMismatch);
        }
        if checked_at.elapsed() >= lifetime {
            return Err(SessionStorageError::Session(SessionError::Expired).into());
        }
        stored.expires_at = stored.expires_at.min(verified.expires_at);
        self.activate(stored.account_id(), stored.expires_at())
            .map_err(SessionStorageError::Session)?;
        Ok(Some(stored))
    }

    /// Revokes this account if active and deletes its entry, even in anonymous mode.
    /// If deletion fails, local revocation still applies. Retry with the same account ID.
    pub fn forget<S: SessionStore>(
        &mut self,
        store: &mut S,
        account_id: &str,
    ) -> Result<(), SessionStorageError<S::Error>> {
        validate_account_id(account_id)?;
        if self
            .current
            .as_ref()
            .is_some_and(|session| session.account_id() == account_id)
        {
            self.sign_out();
        }
        store
            .delete(account_id)
            .map_err(SessionStorageError::Delete)
    }

    /// Revokes the local activation and returns the manager to anonymous mode.
    pub fn sign_out(&mut self) {
        if self.revoke_current().is_some() {
            let _ = self.events.send(SessionEvent::SignedOut);
        }
    }

    fn revoke_current(&mut self) -> Option<SessionLease> {
        let session = self.current.take()?;
        *session.0.lock_state() = ActivationState::Revoked;
        Some(session)
    }
}

impl Drop for SessionManager {
    fn drop(&mut self) {
        self.sign_out();
    }
}

fn validate_account_id(account_id: &str) -> Result<(), SessionError> {
    if account_id.trim().is_empty() {
        return Err(SessionError::InvalidAccount);
    }
    Ok(())
}

fn remaining_lifetime(expires_at: SystemTime) -> Result<Duration, SessionError> {
    expires_at
        .duration_since(SystemTime::now())
        .ok()
        .filter(|duration| !duration.is_zero())
        .ok_or(SessionError::Expired)
}

fn load_stored<S: SessionStore>(
    store: &S,
    account_id: &str,
) -> Result<Option<StoredSession<S::Credential>>, SessionStorageError<S::Error>> {
    validate_account_id(account_id)?;
    let stored = store
        .load(account_id)
        .map_err(SessionStorageError::Backend)?;
    if stored
        .as_ref()
        .is_some_and(|session| session.account_id() != account_id)
    {
        return Err(SessionStorageError::AccountMismatch);
    }
    Ok(stored)
}
