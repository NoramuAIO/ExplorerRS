//! Secure credential storage backed by Windows Credential Manager and an in-memory test store.

use std::collections::HashMap;
use std::fmt;
use std::ptr;
use std::sync::atomic::{Ordering, compiler_fence};

use parking_lot::RwLock;
use windows::Win32::Foundation::{ERROR_NOT_FOUND, WIN32_ERROR};
use windows::Win32::Security::Credentials::{
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW,
    CredWriteW,
};
use windows::core::{PCWSTR, PWSTR};

use crate::FsError;

/// Prefix applied to all Windows Credential Manager target names managed by `ExplorerRS`.
pub const CREDENTIAL_TARGET_PREFIX: &str = "ExplorerRS/";

/// Thread-safe abstraction over secret persistence for AI provider API keys and tokens.
pub trait CredentialStore: Send + Sync {
    /// Stores or overwrites `secret` under logical `key`.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Credential`] if `key` is invalid or the backing store rejects the write.
    fn set_secret(&self, key: &str, secret: &str) -> Result<(), FsError>;

    /// Retrieves the stored secret for `key`, returning `Ok(None)` when no credential is stored.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Credential`] if `key` is invalid, the stored payload is not valid UTF-8,
    /// or the backing store reports an error other than missing credential.
    fn get_secret(&self, key: &str) -> Result<Option<String>, FsError>;

    /// Removes the stored secret for `key`. Deleting a missing key succeeds without error.
    ///
    /// # Errors
    ///
    /// Returns [`FsError::Credential`] if `key` is invalid or the backing store reports an error
    /// other than missing credential.
    fn delete_secret(&self, key: &str) -> Result<(), FsError>;
}

/// Credential store persisted in the host Windows Credential Manager (`CredWriteW`, `CredReadW`,
/// and `CredDeleteW`) under the `"ExplorerRS/"` target prefix (`CRED_TYPE_GENERIC`,
/// `CRED_PERSIST_LOCAL_MACHINE`).
#[derive(Debug, Default, Copy, Clone)]
pub struct WindowsCredentialStore;

impl WindowsCredentialStore {
    /// Creates a new [`WindowsCredentialStore`] handle.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

struct CredGuard(*mut CREDENTIALW);

impl Drop for CredGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            #[expect(
                unsafe_code,
                reason = "Freeing CREDENTIALW buffer allocated by Win32 CredReadW via CredFree"
            )]
            // SAFETY: `self.0` was returned by a successful `CredReadW` call and is freed once.
            unsafe {
                CredFree(self.0.cast());
            }
        }
    }
}

impl CredentialStore for WindowsCredentialStore {
    fn set_secret(&self, key: &str, secret: &str) -> Result<(), FsError> {
        let mut target_wide = encode_target_wide(key)?;
        let blob_len = u32::try_from(secret.len()).map_err(|_| {
            FsError::Credential("credential secret exceeds maximum Win32 blob length".to_owned())
        })?;
        let mut blob = secret.as_bytes().to_vec();

        let cred = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target_wide.as_mut_ptr()),
            CredentialBlobSize: blob_len,
            CredentialBlob: if blob.is_empty() {
                ptr::null_mut()
            } else {
                blob.as_mut_ptr()
            },
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..CREDENTIALW::default()
        };

        #[expect(
            unsafe_code,
            reason = "Persisting generic credential into Windows Credential Manager via CredWriteW"
        )]
        // SAFETY: `cred` references live stack-owned `target_wide` (NUL-terminated) and `blob`
        // buffers for the entire duration of the `CredWriteW` call.
        let result = unsafe { CredWriteW(&raw const cred, 0) };

        zeroize_bytes(&mut blob);

        result.map_err(|err| {
            FsError::Credential(format!(
                "CredWriteW failed with code 0x{:08x}",
                win32_code_from_error(&err)
            ))
        })
    }

    fn get_secret(&self, key: &str) -> Result<Option<String>, FsError> {
        let target_wide = encode_target_wide(key)?;
        let mut raw_ptr: *mut CREDENTIALW = ptr::null_mut();

        #[expect(
            unsafe_code,
            reason = "Reading generic credential from Windows Credential Manager via CredReadW"
        )]
        // SAFETY: `target_wide` is a NUL-terminated UTF-16 string and `&raw mut raw_ptr` points to
        // a valid stack slot that receives the allocated `CREDENTIALW` pointer on success.
        let result = unsafe {
            CredReadW(
                PCWSTR(target_wide.as_ptr()),
                CRED_TYPE_GENERIC,
                None,
                &raw mut raw_ptr,
            )
        };

        if let Err(err) = result {
            if WIN32_ERROR::from_error(&err) == Some(ERROR_NOT_FOUND) {
                return Ok(None);
            }
            return Err(FsError::Credential(format!(
                "CredReadW failed with code 0x{:08x}",
                win32_code_from_error(&err)
            )));
        }

        let guard = CredGuard(raw_ptr);
        if guard.0.is_null() {
            return Ok(None);
        }

        #[expect(
            unsafe_code,
            reason = "Reading CredentialBlob bytes from the CREDENTIALW returned by CredReadW"
        )]
        // SAFETY: `guard.0` is non-null and points to a valid `CREDENTIALW` owned until `guard`
        // drops; `CredentialBlob` is valid for `CredentialBlobSize` bytes when non-null.
        let bytes = unsafe {
            let cred = &*guard.0;
            if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
                Vec::new()
            } else {
                let len = usize::try_from(cred.CredentialBlobSize).map_err(|_| {
                    FsError::Credential("stored credential length overflows usize".to_owned())
                })?;
                std::slice::from_raw_parts(cred.CredentialBlob, len).to_vec()
            }
        };

        let secret = String::from_utf8(bytes).map_err(|err| {
            let mut raw = err.into_bytes();
            zeroize_bytes(&mut raw);
            FsError::Credential("stored credential is not valid UTF-8".to_owned())
        })?;
        Ok(Some(secret))
    }

    fn delete_secret(&self, key: &str) -> Result<(), FsError> {
        let target_wide = encode_target_wide(key)?;

        #[expect(
            unsafe_code,
            reason = "Deleting generic credential from Windows Credential Manager via CredDeleteW"
        )]
        // SAFETY: `target_wide` is a valid NUL-terminated UTF-16 buffer for the duration of the
        // `CredDeleteW` call.
        let result = unsafe { CredDeleteW(PCWSTR(target_wide.as_ptr()), CRED_TYPE_GENERIC, None) };

        match result {
            Ok(()) => Ok(()),
            Err(err) if WIN32_ERROR::from_error(&err) == Some(ERROR_NOT_FOUND) => Ok(()),
            Err(err) => Err(FsError::Credential(format!(
                "CredDeleteW failed with code 0x{:08x}",
                win32_code_from_error(&err)
            ))),
        }
    }
}

/// In-memory [`CredentialStore`] implementation intended for unit tests and ephemeral runs without
/// mutating the host Windows Credential Manager.
#[derive(Default)]
pub struct MemoryCredentialStore {
    entries: RwLock<HashMap<String, String>>,
}

impl MemoryCredentialStore {
    /// Creates an empty in-memory credential store.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
        }
    }
}

impl fmt::Debug for MemoryCredentialStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Deliberately omit secret values from debug logs.
        f.debug_struct("MemoryCredentialStore")
            .field("entry_count", &self.entries.read().len())
            .finish()
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn set_secret(&self, key: &str, secret: &str) -> Result<(), FsError> {
        let target = normalize_target_name(key)?;
        self.entries.write().insert(target, secret.to_owned());
        Ok(())
    }

    fn get_secret(&self, key: &str) -> Result<Option<String>, FsError> {
        let target = normalize_target_name(key)?;
        Ok(self.entries.read().get(&target).cloned())
    }

    fn delete_secret(&self, key: &str) -> Result<(), FsError> {
        let target = normalize_target_name(key)?;
        self.entries.write().remove(&target);
        Ok(())
    }
}

fn normalize_target_name(key: &str) -> Result<String, FsError> {
    if key.contains('\0') {
        return Err(FsError::Credential(
            "credential key must not contain NUL bytes".to_owned(),
        ));
    }

    let suffix = key.strip_prefix(CREDENTIAL_TARGET_PREFIX).unwrap_or(key);
    if suffix.trim().is_empty() {
        return Err(FsError::Credential(
            "credential key must not be empty".to_owned(),
        ));
    }

    Ok(format!("{CREDENTIAL_TARGET_PREFIX}{suffix}"))
}

fn encode_target_wide(key: &str) -> Result<Vec<u16>, FsError> {
    let target = normalize_target_name(key)?;
    let mut wide: Vec<u16> = target.encode_utf16().collect();
    wide.push(0);
    Ok(wide)
}

fn zeroize_bytes(buf: &mut [u8]) {
    for byte in buf {
        #[expect(
            unsafe_code,
            reason = "Using volatile byte writes so LLVM cannot elide secret buffer zeroization"
        )]
        // SAFETY: `byte` is a valid, aligned, exclusively borrowed mutable reference to an element
        // inside `buf`.
        unsafe {
            ptr::write_volatile(byte, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

fn win32_code_from_error(err: &windows::core::Error) -> u32 {
    WIN32_ERROR::from_error(err).map_or_else(|| err.code().0.cast_unsigned(), |code| code.0)
}

#[cfg(test)]
mod tests {
    use super::{
        CREDENTIAL_TARGET_PREFIX, CredentialStore, MemoryCredentialStore, WindowsCredentialStore,
        normalize_target_name, zeroize_bytes,
    };
    use crate::FsError;

    fn assert_send_sync<T: Send + Sync>() {}

    #[test]
    fn credential_stores_are_send_and_sync() {
        assert_send_sync::<MemoryCredentialStore>();
        assert_send_sync::<WindowsCredentialStore>();
    }

    #[test]
    fn normalize_target_name_enforces_prefix_and_rejects_empty_or_nul() {
        assert_eq!(
            normalize_target_name("openai").unwrap(),
            format!("{CREDENTIAL_TARGET_PREFIX}openai")
        );
        assert_eq!(
            normalize_target_name("ExplorerRS/test-ephemeral").unwrap(),
            "ExplorerRS/test-ephemeral"
        );

        for bad in ["", "   ", "ExplorerRS/", "ExplorerRS/   ", "bad\0key"] {
            assert!(
                matches!(normalize_target_name(bad), Err(FsError::Credential(_))),
                "expected Credential error for `{bad}`"
            );
        }
    }

    #[test]
    fn memory_credential_store_debug_does_not_leak_secrets() {
        let store = MemoryCredentialStore::new();
        store.set_secret("gemini", "super-secret-api-key").unwrap();
        let debug_output = format!("{store:?}");
        assert!(!debug_output.contains("super-secret-api-key"));
        assert!(debug_output.contains("entry_count: 1"));
    }

    #[test]
    fn zeroize_bytes_scrubs_buffer_to_all_zeroes() {
        let mut secret_buf = b"sk-live-secret-token".to_vec();
        zeroize_bytes(&mut secret_buf);
        assert!(secret_buf.iter().all(|&b| b == 0));
    }
}
