use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use paint_core::auth::{
    SessionError, SessionEvent, SessionManager, SessionStatus, SessionStorageError, SessionStore,
    StoredSession, VerifiedRestoreError, VerifiedSession,
};
use tokio::sync::broadcast::error::TryRecvError;

#[derive(Default)]
struct MemoryStore {
    entries: BTreeMap<String, StoredSession<&'static str>>,
    reject_deletes: bool,
}

impl SessionStore for MemoryStore {
    type Credential = &'static str;
    type Error = std::io::Error;

    fn save(&mut self, session: StoredSession<Self::Credential>) -> Result<(), Self::Error> {
        self.entries
            .insert(session.account_id().to_owned(), session);
        Ok(())
    }

    fn load(
        &self,
        account_id: &str,
    ) -> Result<Option<StoredSession<Self::Credential>>, Self::Error> {
        Ok(self.entries.get(account_id).map(|entry| {
            StoredSession::new(entry.account_id(), entry.expires_at(), *entry.credential())
        }))
    }

    fn delete(&mut self, account_id: &str) -> Result<(), Self::Error> {
        if self.reject_deletes {
            return Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied));
        }
        self.entries.remove(account_id);
        Ok(())
    }
}

#[tokio::test]
async fn restoring_with_a_provider_requires_a_matching_live_session() {
    let mut store = MemoryStore::default();
    let now = SystemTime::now();
    let expires = now + Duration::from_secs(600);
    let provider_expiry = now + Duration::from_secs(60);
    store
        .save(StoredSession::new("restoring", expires, "synthetic"))
        .unwrap();
    store
        .save(StoredSession::new(
            "expired",
            SystemTime::UNIX_EPOCH,
            "synthetic",
        ))
        .unwrap();
    let mut manager = SessionManager::default();
    manager.activate("active", expires).unwrap();
    let current = manager.lease().unwrap();

    let invalid = manager
        .restore_verified(
            &store,
            "expired",
            async |_| -> Result<VerifiedSession, std::io::Error> {
                panic!("the provider must not see expired records");
            },
        )
        .await;
    assert!(matches!(
        invalid,
        Err(VerifiedRestoreError::Storage(SessionStorageError::Session(
            SessionError::Expired
        )))
    ));
    let denied = manager
        .restore_verified(&store, "restoring", async |_| {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        })
        .await;
    assert!(matches!(denied, Err(VerifiedRestoreError::Provider(_))));
    let mismatch = manager
        .restore_verified(&store, "restoring", async |_| {
            Ok::<_, std::io::Error>(VerifiedSession::new("different", expires))
        })
        .await;
    assert!(matches!(
        mismatch,
        Err(VerifiedRestoreError::AccountMismatch)
    ));
    let expired_remotely = manager
        .restore_verified(&store, "restoring", async |_| {
            Ok::<_, std::io::Error>(VerifiedSession::new("restoring", SystemTime::UNIX_EPOCH))
        })
        .await;
    assert!(matches!(
        expired_remotely,
        Err(VerifiedRestoreError::Storage(SessionStorageError::Session(
            SessionError::Expired
        )))
    ));
    let expiring = SystemTime::now() + Duration::from_secs(1);
    store
        .save(StoredSession::new("expiring", expiring, "synthetic"))
        .unwrap();
    let expired_during_verification = manager
        .restore_verified(&store, "expiring", async |_| {
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok::<_, std::io::Error>(VerifiedSession::new("expiring", expires))
        })
        .await;
    assert!(matches!(
        expired_during_verification,
        Err(VerifiedRestoreError::Storage(SessionStorageError::Session(
            SessionError::Expired
        )))
    ));
    let mut verifying = false;
    tokio::select! {
        biased;
        _ = manager.restore_verified(&store, "restoring", async |_| {
            verifying = true;
            std::future::pending::<Result<VerifiedSession, std::io::Error>>().await
        }) => panic!("the provider is intentionally pending"),
        _ = tokio::task::yield_now() => {}
    }
    assert!(verifying);
    assert_eq!(current.validate(), Ok(()));
    assert_eq!(manager.lease().unwrap().account_id(), "active");

    let restored = manager
        .restore_verified(&store, "restoring", async |stored| {
            tokio::task::yield_now().await;
            assert_eq!(stored.account_id(), "restoring");
            assert!(*stored.credential() == "synthetic");
            Ok::<_, std::io::Error>(VerifiedSession::new("restoring", provider_expiry))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored.expires_at(), provider_expiry);
    assert_eq!(manager.lease().unwrap().account_id(), "restoring");
    assert_eq!(current.validate(), Err(SessionError::Revoked));
}

#[test]
fn publishes_session_transitions_to_each_subscriber() {
    let mut sessions = SessionManager::default();
    let mut first = sessions.subscribe();
    let mut second = sessions.subscribe();
    let expires = SystemTime::now() + Duration::from_secs(600);
    sessions.sign_out();
    assert_eq!(first.try_recv(), Err(TryRecvError::Empty));
    sessions.activate("one", expires).unwrap();
    let old = sessions.lease().unwrap();
    assert_eq!(
        sessions.activate(" ", expires),
        Err(SessionError::InvalidAccount)
    );
    sessions.activate("one", expires).unwrap();
    assert_eq!(old.validate(), Err(SessionError::Revoked));
    sessions.activate("two", expires).unwrap();
    sessions.sign_out();
    sessions.sign_out();

    for receiver in [&mut first, &mut second] {
        for expected in [
            SessionEvent::Activated,
            SessionEvent::Reactivated,
            SessionEvent::AccountChanged,
            SessionEvent::SignedOut,
        ] {
            assert_eq!(receiver.try_recv(), Ok(expected));
        }
        assert_eq!(receiver.try_recv(), Err(TryRecvError::Empty));
    }

    sessions.activate("three", expires).unwrap();
    let remaining_lease = sessions.lease().unwrap();
    drop(sessions);
    assert_eq!(remaining_lease.validate(), Err(SessionError::Revoked));
    assert_eq!(first.try_recv(), Ok(SessionEvent::Activated));
    assert_eq!(first.try_recv(), Ok(SessionEvent::SignedOut));
    assert_eq!(first.try_recv(), Err(TryRecvError::Closed));
}

#[tokio::test]
async fn publishes_expiry_once_when_the_activation_is_checked() {
    let mut sessions = SessionManager::default();
    let mut events = sessions.subscribe();
    let expiry = SystemTime::now() + Duration::from_secs(1);
    sessions.activate("short-lived", expiry).unwrap();
    let lease = sessions.lease().unwrap();
    assert_eq!(lease.expires_at(), expiry);
    assert_eq!(events.try_recv(), Ok(SessionEvent::Activated));
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(lease.validate(), Err(SessionError::Expired));
    assert_eq!(events.recv().await.unwrap(), SessionEvent::Expired);
    assert_eq!(sessions.status(), SessionStatus::Expired);
    assert_eq!(lease.validate(), Err(SessionError::Expired));
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn ignores_provider_expiry_for_an_old_activation() {
    let mut sessions = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", expiry).unwrap();
    let old = sessions.lease().unwrap();
    sessions.activate("second", expiry).unwrap();
    let current = sessions.lease().unwrap();
    let mut events = sessions.subscribe();
    assert!(!sessions.report_expired(&old));
    assert_eq!(sessions.status(), SessionStatus::Authenticated);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    assert!(sessions.report_expired(&current));
    assert_eq!(events.try_recv(), Ok(SessionEvent::Expired));
    assert!(!sessions.report_expired(&current));
    assert_eq!(current.validate(), Err(SessionError::Expired));
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn restores_and_forgets_only_the_requested_account() {
    let mut store = MemoryStore::default();
    let expires = SystemTime::now() + Duration::from_secs(600);
    let mut manager = SessionManager::default();
    assert!(matches!(
        manager.save(&mut store, "anonymous"),
        Err(SessionStorageError::Session(SessionError::Anonymous))
    ));
    manager.activate("first", expires).unwrap();
    manager.save(&mut store, "first-test-credential").unwrap();
    manager.activate("second", expires).unwrap();
    manager.save(&mut store, "second-test-credential").unwrap();
    drop(manager);

    let mut restored = SessionManager::default();
    assert!(restored.restore(&store, "missing").unwrap().is_none());
    assert_eq!(restored.status(), SessionStatus::Anonymous);
    let session = restored.restore(&store, "first").unwrap().unwrap();
    assert_eq!(session.account_id(), "first");
    assert_eq!(session.credential(), &"first-test-credential");
    assert_eq!(session.expires_at(), expires);
    let lease = restored.lease().unwrap();
    restored.forget(&mut store, "first").unwrap();
    assert_eq!(lease.validate(), Err(SessionError::Revoked));
    assert!(restored.restore(&store, "first").unwrap().is_none());
    assert_eq!(
        restored
            .restore(&store, "second")
            .unwrap()
            .unwrap()
            .credential(),
        &"second-test-credential"
    );
}

#[test]
fn rejects_expired_or_mismatched_records_without_replacing_the_active_session() {
    let mut store = MemoryStore::default();
    let expires = SystemTime::now() + Duration::from_secs(600);
    store
        .save(StoredSession::new(
            "expired",
            SystemTime::UNIX_EPOCH,
            "test",
        ))
        .unwrap();
    store.entries.insert(
        "wanted".into(),
        StoredSession::new("other", expires, "test"),
    );
    let mut manager = SessionManager::default();
    manager.activate("active", expires).unwrap();
    let current = manager.lease().unwrap();
    assert!(matches!(
        manager.restore(&store, "expired"),
        Err(SessionStorageError::Session(SessionError::Expired))
    ));
    assert!(matches!(
        manager.restore(&store, "wanted"),
        Err(SessionStorageError::AccountMismatch)
    ));
    assert_eq!(manager.lease().unwrap().account_id(), "active");
    assert_eq!(current.validate(), Ok(()));
}

#[test]
fn storage_failure_is_reported_after_revoking_the_active_session() {
    let mut store = MemoryStore::default();
    let mut manager = SessionManager::default();
    manager
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    manager.save(&mut store, "test").unwrap();
    let lease = manager.lease().unwrap();
    store.reject_deletes = true;
    assert!(matches!(
        manager.forget(&mut store, "first"),
        Err(SessionStorageError::Delete(_))
    ));
    assert_eq!(lease.validate(), Err(SessionError::Revoked));
    assert_eq!(manager.status(), SessionStatus::Anonymous);
    assert!(store.load("first").unwrap().is_some());
    store.reject_deletes = false;
    manager.forget(&mut store, "first").unwrap();
    assert!(manager.restore(&store, "first").unwrap().is_none());
}

#[test]
fn signing_in_and_out_revokes_previous_activations() {
    let mut sessions = SessionManager::default();
    let future = SystemTime::now() + Duration::from_secs(600);
    assert_eq!(sessions.status(), SessionStatus::Anonymous);
    assert!(matches!(sessions.lease(), Err(SessionError::Anonymous)));
    assert!(matches!(
        sessions.activate("expired", SystemTime::UNIX_EPOCH),
        Err(SessionError::Expired)
    ));
    sessions.activate("first", future).unwrap();
    let first = sessions.lease().unwrap();
    assert_eq!(first.account_id(), "first");
    assert_eq!(sessions.status(), SessionStatus::Authenticated);

    assert!(matches!(
        sessions.activate("  ", future),
        Err(SessionError::InvalidAccount)
    ));
    assert_eq!(first.validate(), Ok(()));
    sessions.activate("second", future).unwrap();
    assert_eq!(first.validate(), Err(SessionError::Revoked));
    let second = sessions.lease().unwrap();
    assert_eq!(second.account_id(), "second");

    sessions.sign_out();
    assert_eq!(second.validate(), Err(SessionError::Revoked));
    assert_eq!(sessions.status(), SessionStatus::Anonymous);
    sessions.activate("second", future).unwrap();
    assert_eq!(second.validate(), Err(SessionError::Revoked));
    let reactivated = sessions.lease().unwrap();
    drop(sessions);
    assert_eq!(reactivated.validate(), Err(SessionError::Revoked));
}
