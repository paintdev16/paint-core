//! Session storage in Windows Credential Manager for the current Windows user.

use std::io;
use std::ptr::{NonNull, null_mut};
use std::time::{Duration, SystemTime};

use windows_sys::Win32::Foundation::ERROR_NOT_FOUND;
use windows_sys::Win32::Security::Credentials::{
    CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_MAX_GENERIC_TARGET_NAME_LENGTH, CRED_PERSIST_LOCAL_MACHINE,
    CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
};
use zeroize::{Zeroize, Zeroizing};

use super::{SessionStore, StoredSession};

const MAX_BLOB_SIZE: usize = CRED_MAX_CREDENTIAL_BLOB_SIZE as usize;
const MAX_TARGET_LENGTH: usize = CRED_MAX_GENERIC_TARGET_NAME_LENGTH as usize;
const RECORD_VERSION: u8 = 1;
const HEADER_SIZE: usize = 1 + 8 + 4 + 2;
const TARGET_PREFIX: &str = "paint-core:";

/// Opaque credential bytes cleared from their owned memory when dropped.
pub struct WindowsCredential(Zeroizing<Vec<u8>>);

impl WindowsCredential {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_slice()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum WindowsStoreError {
    #[error(
        "indica un espacio de nombres con minúsculas ASCII, números, puntos, guiones o guiones bajos"
    )]
    InvalidNamespace,
    #[error("el identificador de cuenta es inválido para el almacén de Windows")]
    InvalidAccount,
    #[error("el registro de sesión supera el límite de 2560 bytes de Windows")]
    RecordTooLarge,
    #[error("el registro de sesión de Windows tiene un formato inválido")]
    InvalidRecord,
    #[error("el registro de Windows pertenece a otra cuenta")]
    AccountMismatch,
    #[error("falló la operación del Administrador de credenciales de Windows")]
    Windows(#[source] io::Error),
}

/// Uses generic credentials scoped to the current Windows user and computer.
/// Use a stable namespace unique to your application and opaque account IDs.
pub struct WindowsStore {
    namespace: String,
}

impl WindowsStore {
    pub fn new(namespace: &str) -> Result<Self, WindowsStoreError> {
        if namespace.is_empty()
            || namespace.len() > MAX_TARGET_LENGTH - TARGET_PREFIX.len() - 3
            || !namespace.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'.' | b'-' | b'_')
            })
        {
            return Err(WindowsStoreError::InvalidNamespace);
        }
        Ok(Self {
            namespace: namespace.to_owned(),
        })
    }

    fn target(&self, account_id: &str) -> Result<Vec<u16>, WindowsStoreError> {
        let prefix_length = TARGET_PREFIX.len() + self.namespace.len() + 1;
        if account_id.trim().is_empty()
            || account_id.len() > (MAX_TARGET_LENGTH - prefix_length) / 2
        {
            return Err(WindowsStoreError::InvalidAccount);
        }
        let mut target = Vec::with_capacity(prefix_length + account_id.len() * 2 + 1);
        target.extend(TARGET_PREFIX.encode_utf16());
        target.extend(self.namespace.encode_utf16());
        target.push(u16::from(b':'));
        // Windows compares target names without case. Encode every account byte.
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in account_id.bytes() {
            target.push(u16::from(HEX[usize::from(byte >> 4)]));
            target.push(u16::from(HEX[usize::from(byte & 0x0f)]));
        }
        target.push(0);
        Ok(target)
    }
}

impl SessionStore for WindowsStore {
    type Credential = WindowsCredential;
    type Error = WindowsStoreError;

    fn save(&mut self, session: StoredSession<Self::Credential>) -> Result<(), Self::Error> {
        let mut target = self.target(session.account_id())?;
        let mut blob = encode(&session)?;
        let native = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..CREDENTIALW::default()
        };
        // SAFETY: the target is NUL-terminated and both buffers live through the call.
        if unsafe { CredWriteW(&native, 0) } == 0 {
            return Err(WindowsStoreError::Windows(io::Error::last_os_error()));
        }
        Ok(())
    }

    fn load(
        &self,
        account_id: &str,
    ) -> Result<Option<StoredSession<Self::Credential>>, Self::Error> {
        let target = self.target(account_id)?;
        let mut native = null_mut();
        // SAFETY: the target is NUL-terminated and native is an initialized out pointer.
        if unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut native) } == 0 {
            not_found_or_error(io::Error::last_os_error())?;
            return Ok(None);
        }
        let mut native =
            CredentialAllocation(NonNull::new(native).ok_or(WindowsStoreError::InvalidRecord)?);
        let blob = native.blob()?;
        let decoded = decode(account_id, blob);
        blob.zeroize();
        decoded.map(Some)
    }

    fn delete(&mut self, account_id: &str) -> Result<(), Self::Error> {
        let target = self.target(account_id)?;
        // SAFETY: the target is a live NUL-terminated UTF-16 buffer.
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } == 0 {
            return not_found_or_error(io::Error::last_os_error());
        }
        Ok(())
    }
}

struct CredentialAllocation(NonNull<CREDENTIALW>);

impl CredentialAllocation {
    fn blob(&mut self) -> Result<&mut [u8], WindowsStoreError> {
        // SAFETY: CredReadW returned a live CREDENTIALW allocation.
        let native = unsafe { self.0.as_ref() };
        let length = native.CredentialBlobSize as usize;
        if !(HEADER_SIZE..=MAX_BLOB_SIZE).contains(&length) || native.CredentialBlob.is_null() {
            return Err(WindowsStoreError::InvalidRecord);
        }
        // SAFETY: CredReadW owns one allocation including this blob. The wrapper owns it
        // exclusively and the slice cannot outlive its mutable borrow of the wrapper.
        Ok(unsafe { std::slice::from_raw_parts_mut(native.CredentialBlob, length) })
    }
}

impl Drop for CredentialAllocation {
    fn drop(&mut self) {
        // SAFETY: release the base pointer from CredReadW exactly once.
        unsafe { CredFree(self.0.as_ptr().cast()) }
    }
}

fn not_found_or_error(error: io::Error) -> Result<(), WindowsStoreError> {
    if error.raw_os_error() == Some(ERROR_NOT_FOUND as i32) {
        Ok(())
    } else {
        Err(WindowsStoreError::Windows(error))
    }
}

fn encode(
    session: &StoredSession<WindowsCredential>,
) -> Result<Zeroizing<Vec<u8>>, WindowsStoreError> {
    let account = session.account_id().as_bytes();
    let credential = session.credential().as_bytes();
    let body_limit = MAX_BLOB_SIZE - HEADER_SIZE;
    if account.len() > body_limit || credential.len() > body_limit - account.len() {
        return Err(WindowsStoreError::RecordTooLarge);
    }
    let expires = session
        .expires_at()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_err(|_| WindowsStoreError::InvalidRecord)?;
    let mut blob = Zeroizing::new(Vec::with_capacity(
        HEADER_SIZE + account.len() + credential.len(),
    ));
    blob.push(RECORD_VERSION);
    blob.extend_from_slice(&expires.as_secs().to_le_bytes());
    blob.extend_from_slice(&expires.subsec_nanos().to_le_bytes());
    blob.extend_from_slice(&(account.len() as u16).to_le_bytes());
    blob.extend_from_slice(account);
    blob.extend_from_slice(credential);
    Ok(blob)
}

fn decode(
    account_id: &str,
    blob: &[u8],
) -> Result<StoredSession<WindowsCredential>, WindowsStoreError> {
    let Some((&RECORD_VERSION, bytes)) = blob.split_first() else {
        return Err(WindowsStoreError::InvalidRecord);
    };
    let (seconds, bytes) = bytes
        .split_first_chunk()
        .ok_or(WindowsStoreError::InvalidRecord)?;
    let (nanoseconds, bytes) = bytes
        .split_first_chunk()
        .ok_or(WindowsStoreError::InvalidRecord)?;
    let (account_length, bytes) = bytes
        .split_first_chunk()
        .ok_or(WindowsStoreError::InvalidRecord)?;
    let nanoseconds = u32::from_le_bytes(*nanoseconds);
    if nanoseconds >= 1_000_000_000 {
        return Err(WindowsStoreError::InvalidRecord);
    }
    let expires_at = SystemTime::UNIX_EPOCH
        .checked_add(Duration::new(u64::from_le_bytes(*seconds), nanoseconds))
        .ok_or(WindowsStoreError::InvalidRecord)?;
    let (account, credential) = bytes
        .split_at_checked(usize::from(u16::from_le_bytes(*account_length)))
        .ok_or(WindowsStoreError::InvalidRecord)?;
    if account != account_id.as_bytes() {
        return Err(WindowsStoreError::AccountMismatch);
    }
    Ok(StoredSession::new(
        account_id,
        expires_at,
        WindowsCredential::new(credential.to_vec()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_record_version_account_and_expiry() {
        let expiry = SystemTime::UNIX_EPOCH + Duration::new(1_800_000_000, 123_456_700);
        let mut blob = encode(&StoredSession::new(
            "account",
            expiry,
            WindowsCredential::new(vec![0, 1, 255]),
        ))
        .unwrap();
        let restored = decode("account", &blob).unwrap();
        assert_eq!(restored.expires_at(), expiry);
        assert!(restored.credential().as_bytes() == [0, 1, 255]);
        assert!(matches!(
            decode("other", &blob),
            Err(WindowsStoreError::AccountMismatch)
        ));
        assert!(matches!(
            decode("account", &blob[..HEADER_SIZE]),
            Err(WindowsStoreError::InvalidRecord)
        ));
        blob[0] = RECORD_VERSION + 1;
        assert!(matches!(
            decode("account", &blob),
            Err(WindowsStoreError::InvalidRecord)
        ));
        blob[0] = RECORD_VERSION;
        blob[9..13].copy_from_slice(&1_000_000_000_u32.to_le_bytes());
        assert!(matches!(
            decode("account", &blob),
            Err(WindowsStoreError::InvalidRecord)
        ));
    }
}
