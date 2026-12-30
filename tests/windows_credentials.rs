#![cfg(windows)]

use std::process::{self, Command};
use std::time::{Duration, SystemTime};

use paint_core::auth::windows::{WindowsCredential, WindowsStore, WindowsStoreError};
use paint_core::auth::{SessionManager, SessionStore, StoredSession, VerifiedSession};

const NAMESPACE_ENV: &str = "PAINT_CORE_CREDENTIAL_TEST_NAMESPACE";

#[test]
fn rejects_invalid_windows_credential_inputs() {
    assert!(matches!(
        WindowsStore::new("another/account"),
        Err(WindowsStoreError::InvalidNamespace)
    ));
    let mut store = WindowsStore::new("paint-core-validation").unwrap();
    let expires_at = SystemTime::now() + Duration::from_secs(600);
    assert!(matches!(
        store.save(StoredSession::new(
            "unused",
            expires_at,
            WindowsCredential::new(vec![0; 2_561])
        )),
        Err(WindowsStoreError::RecordTooLarge)
    ));
}

struct Cleanup(WindowsStore);

impl Drop for Cleanup {
    fn drop(&mut self) {
        for account in ["Account", "account"] {
            let _ = self.0.delete(account);
        }
    }
}

#[test]
#[ignore = "uses the Windows Credential Manager with synthetic credentials"]
fn windows_credential_round_trip() {
    let now = SystemTime::now();
    let namespace = format!(
        "test-{}-{}",
        process::id(),
        now.duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let mut store = WindowsStore::new(&namespace).unwrap();
    assert!(store.load("Account").unwrap().is_none());
    assert!(store.load("account").unwrap().is_none());
    let mut cleanup = Cleanup(WindowsStore::new(&namespace).unwrap());
    let expires_at = now + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("Account", expires_at).unwrap();
    sessions
        .save(
            &mut store,
            WindowsCredential::new(b"first synthetic credential".to_vec()),
        )
        .unwrap();
    sessions.activate("account", expires_at).unwrap();
    sessions
        .save(
            &mut store,
            WindowsCredential::new(b"second synthetic credential".to_vec()),
        )
        .unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", "windows_credential_child"])
        .env(NAMESPACE_ENV, &namespace)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );

    let lease = sessions.lease().unwrap();
    sessions.forget(&mut store, "account").unwrap();
    assert!(lease.validate().is_err());
    assert!(store.load("account").unwrap().is_none());
    assert!(store.load("Account").unwrap().is_some());
    cleanup.0.delete("Account").unwrap();
    assert!(store.load("Account").unwrap().is_none());
}

#[tokio::test]
#[ignore = "read-only subprocess for windows_credential_round_trip"]
async fn windows_credential_child() {
    let Ok(namespace) = std::env::var(NAMESPACE_ENV) else {
        return;
    };
    assert!(namespace.starts_with("test-"));
    let store = WindowsStore::new(&namespace).unwrap();
    let mut sessions = SessionManager::default();
    for (account, expected) in [
        ("Account", b"first synthetic credential".as_slice()),
        ("account", b"second synthetic credential".as_slice()),
    ] {
        sessions
            .restore_verified(&store, account, async |stored| {
                assert!(stored.credential().as_bytes() == expected);
                Ok::<_, std::convert::Infallible>(VerifiedSession::new(
                    account,
                    stored.expires_at(),
                ))
            })
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sessions.lease().unwrap().account_id(), account);
    }
}
