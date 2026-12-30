//! OS-protected storage for this device's LAN sync mTLS private key (todo 4.3).
//!
//! Before 0.3.5, `sync_tls_key_pem` lived alongside `sync_tls_cert_pem` in the
//! plaintext SQLite table `local_meta` (and therefore also landed inside every
//! `backups/<ts>/workspace.sqlite3` snapshot). Now the private key is stored in
//! the operating system's credential protection facility:
//!
//! - **macOS**: Login Keychain (`Security.framework` generic password under
//!   service [`KEYCHAIN_SERVICE`], account `<device_id>`, explicitly marked
//!   non-synchronizable so iCloud Keychain never copies a device-bound key to
//!   another Mac).
//! - **Windows**: Windows DPAPI (`CryptProtectData` / `CryptUnprotectData` bound
//!   to the current Windows user logon credential with `<device_id>` as extra
//!   entropy, `CRYPTPROTECT_UI_FORBIDDEN`), persisted atomically in
//!   `<data_dir>/sync-tls-key-<device_id>.dpapi` (outside `workspace.sqlite3`
//!   and excluded from `backups/`).
//! - **Tests / isolated runs**: [`MemoryKeyStore`] keeps test keys in memory so
//!   parallel integration suites never touch or pollute the developer's OS
//!   keychain and work in headless sandboxes.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use zeroize::Zeroizing;

use crate::domain::errors::WorkspaceError;

/// macOS Keychain service name for LAN sync mTLS private keys.
pub const KEYCHAIN_SERVICE: &str = "com.bro.myspace.sync-tls";

/// Backing store for a workspace's device-scoped mTLS private key PEM.
pub trait DeviceKeyStore: Send + Sync + fmt::Debug {
    /// Loads the PEM-encoded PKCS#8 private key for `(data_dir, device_id)`,
    /// returning `Ok(None)` when no key is stored yet.
    fn load_key(
        &self,
        data_dir: &Path,
        device_id: &str,
    ) -> Result<Option<Zeroizing<String>>, WorkspaceError>;

    /// Creates or replaces the PEM-encoded secret for `(data_dir, device_id)`.
    fn store_key(
        &self,
        data_dir: &Path,
        device_id: &str,
        key_pem: &str,
    ) -> Result<(), WorkspaceError>;

    /// Removes a stored secret for `(data_dir, device_id)`, succeeding when it
    /// is already absent.
    fn delete_key(&self, data_dir: &Path, device_id: &str) -> Result<(), WorkspaceError>;
}

/// Ephemeral in-process key store used by unit/integration tests and read-only
/// CLI invocations (`WorkspacePaths::new`).
#[derive(Default)]
pub struct MemoryKeyStore {
    entries: Mutex<HashMap<(PathBuf, String), Zeroizing<String>>>,
}

impl MemoryKeyStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Removes a stored key (used in tests to simulate a wiped OS keychain).
    pub fn remove(&self, data_dir: &Path, device_id: &str) {
        if let Ok(mut guard) = self.entries.lock() {
            guard.remove(&(data_dir.to_path_buf(), device_id.to_string()));
        }
    }
}

impl fmt::Debug for MemoryKeyStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MemoryKeyStore").finish_non_exhaustive()
    }
}

impl DeviceKeyStore for MemoryKeyStore {
    fn load_key(
        &self,
        data_dir: &Path,
        device_id: &str,
    ) -> Result<Option<Zeroizing<String>>, WorkspaceError> {
        let guard = self
            .entries
            .lock()
            .map_err(|_| WorkspaceError::Database("sync key store mutex poisoned".into()))?;
        Ok(guard
            .get(&(data_dir.to_path_buf(), device_id.to_string()))
            .cloned())
    }

    fn store_key(
        &self,
        data_dir: &Path,
        device_id: &str,
        key_pem: &str,
    ) -> Result<(), WorkspaceError> {
        validate_device_token(device_id)?;
        let mut guard = self
            .entries
            .lock()
            .map_err(|_| WorkspaceError::Database("sync key store mutex poisoned".into()))?;
        guard.insert(
            (data_dir.to_path_buf(), device_id.to_string()),
            Zeroizing::new(key_pem.to_string()),
        );
        Ok(())
    }

    fn delete_key(&self, data_dir: &Path, device_id: &str) -> Result<(), WorkspaceError> {
        validate_device_token(device_id)?;
        let mut guard = self
            .entries
            .lock()
            .map_err(|_| WorkspaceError::Database("sync key store mutex poisoned".into()))?;
        guard.remove(&(data_dir.to_path_buf(), device_id.to_string()));
        Ok(())
    }
}

/// Production OS-backed key store: macOS Keychain or Windows DPAPI.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemKeyStore;

impl DeviceKeyStore for SystemKeyStore {
    fn load_key(
        &self,
        data_dir: &Path,
        device_id: &str,
    ) -> Result<Option<Zeroizing<String>>, WorkspaceError> {
        validate_device_token(device_id)?;
        os_store::load_key(data_dir, device_id)
    }

    fn store_key(
        &self,
        data_dir: &Path,
        device_id: &str,
        key_pem: &str,
    ) -> Result<(), WorkspaceError> {
        validate_device_token(device_id)?;
        os_store::store_key(data_dir, device_id, key_pem)
    }

    fn delete_key(&self, data_dir: &Path, device_id: &str) -> Result<(), WorkspaceError> {
        validate_device_token(device_id)?;
        os_store::delete_key(data_dir, device_id)
    }
}

/// Ensures `device_id` is a safe identifier (ASCII alphanumeric, `-`, `_`) so
/// it can never traverse paths on file-backed stores.
pub(crate) fn validate_device_token(device_id: &str) -> Result<(), WorkspaceError> {
    if device_id.is_empty()
        || device_id.len() > 128
        || !device_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(WorkspaceError::ConstraintViolation(format!(
            "sync key store: invalid device id {device_id:?}"
        )));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
mod os_store {
    use std::path::Path;

    use security_framework::passwords::{
        generic_password, set_generic_password_options, PasswordOptions,
    };
    use zeroize::Zeroizing;

    use super::KEYCHAIN_SERVICE;
    use crate::domain::errors::WorkspaceError;

    /// `errSecItemNotFound` in `<Security/SecBase.h>`.
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;

    fn query_options(device_id: &str) -> PasswordOptions {
        let mut opts = PasswordOptions::new_generic_password(KEYCHAIN_SERVICE, device_id);
        // Never sync a device-scoped mTLS private key across Macs via iCloud Keychain.
        opts.set_access_synchronized(Some(false));
        opts
    }

    pub fn load_key(
        _data_dir: &Path,
        device_id: &str,
    ) -> Result<Option<Zeroizing<String>>, WorkspaceError> {
        match generic_password(query_options(device_id)) {
            Ok(bytes) => {
                let raw = Zeroizing::new(bytes);
                let pem = std::str::from_utf8(&raw).map_err(|e| {
                    WorkspaceError::Database(format!(
                        "sync key store: keychain entry is not valid UTF-8: {e}"
                    ))
                })?;
                Ok(Some(Zeroizing::new(pem.to_string())))
            }
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(None),
            Err(err) => Err(WorkspaceError::Database(format!(
                "sync key store: macOS Keychain read failed (OSStatus {}): {err}",
                err.code()
            ))),
        }
    }

    pub fn store_key(
        _data_dir: &Path,
        device_id: &str,
        key_pem: &str,
    ) -> Result<(), WorkspaceError> {
        let mut opts = query_options(device_id);
        opts.set_label("MySpace LAN Sync Device Key");
        set_generic_password_options(key_pem.as_bytes(), opts).map_err(|err| {
            WorkspaceError::Database(format!(
                "sync key store: macOS Keychain write failed (OSStatus {}): {err}",
                err.code()
            ))
        })
    }

    pub fn delete_key(_data_dir: &Path, device_id: &str) -> Result<(), WorkspaceError> {
        use security_framework::passwords::delete_generic_password_options;
        match delete_generic_password_options(query_options(device_id)) {
            Ok(()) => Ok(()),
            Err(err) if err.code() == ERR_SEC_ITEM_NOT_FOUND => Ok(()),
            Err(err) => Err(WorkspaceError::Database(format!(
                "sync key store: macOS Keychain delete failed (OSStatus {}): {err}",
                err.code()
            ))),
        }
    }
}

#[cfg(target_os = "windows")]
mod os_store {
    use std::ffi::c_void;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::ptr;

    use zeroize::Zeroizing;

    use crate::domain::errors::WorkspaceError;

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    #[repr(C)]
    struct DataBlob {
        cb_data: u32,
        pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        fn CryptProtectData(
            p_data_in: *const DataBlob,
            sz_data_descr: *const u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;

        fn CryptUnprotectData(
            p_data_in: *const DataBlob,
            ppsz_data_descr: *mut *mut u16,
            p_optional_entropy: *const DataBlob,
            pv_reserved: *mut c_void,
            p_prompt_struct: *const c_void,
            dw_flags: u32,
            p_data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    }

    fn key_file_path(data_dir: &Path, device_id: &str) -> PathBuf {
        data_dir.join(format!("sync-tls-key-{device_id}.dpapi"))
    }

    fn dpapi_protect(plaintext: &[u8], entropy: &[u8]) -> Result<Vec<u8>, WorkspaceError> {
        let in_blob = DataBlob {
            cb_data: u32::try_from(plaintext.len())
                .map_err(|_| WorkspaceError::Database("sync key store: key too large".into()))?,
            pb_data: plaintext.as_ptr() as *mut u8,
        };
        let entropy_blob = DataBlob {
            cb_data: u32::try_from(entropy.len()).map_err(|_| {
                WorkspaceError::Database("sync key store: entropy too large".into())
            })?,
            pb_data: entropy.as_ptr() as *mut u8,
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptProtectData(
                &in_blob,
                ptr::null(),
                &entropy_blob,
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(WorkspaceError::Database(format!(
                "sync key store: Windows DPAPI encrypt failed: {err}"
            )));
        }
        let bytes = unsafe {
            let slice = std::slice::from_raw_parts(out_blob.pb_data, out_blob.cb_data as usize);
            let vec = slice.to_vec();
            LocalFree(out_blob.pb_data as *mut c_void);
            vec
        };
        Ok(bytes)
    }

    fn dpapi_unprotect(
        ciphertext: &[u8],
        entropy: &[u8],
    ) -> Result<Zeroizing<Vec<u8>>, WorkspaceError> {
        let in_blob = DataBlob {
            cb_data: u32::try_from(ciphertext.len())
                .map_err(|_| WorkspaceError::Database("sync key store: blob too large".into()))?,
            pb_data: ciphertext.as_ptr() as *mut u8,
        };
        let entropy_blob = DataBlob {
            cb_data: u32::try_from(entropy.len()).map_err(|_| {
                WorkspaceError::Database("sync key store: entropy too large".into())
            })?,
            pb_data: entropy.as_ptr() as *mut u8,
        };
        let mut out_blob = DataBlob {
            cb_data: 0,
            pb_data: ptr::null_mut(),
        };
        let ok = unsafe {
            CryptUnprotectData(
                &in_blob,
                ptr::null_mut(),
                &entropy_blob,
                ptr::null_mut(),
                ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out_blob,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(WorkspaceError::Database(format!(
                "sync key store: Windows DPAPI decrypt failed: {err}"
            )));
        }
        let plain = unsafe {
            let len = out_blob.cb_data as usize;
            let slice = std::slice::from_raw_parts(out_blob.pb_data, len);
            let vec = Zeroizing::new(slice.to_vec());
            ptr::write_bytes(out_blob.pb_data, 0, len);
            LocalFree(out_blob.pb_data as *mut c_void);
            vec
        };
        Ok(plain)
    }

    pub fn load_key(
        data_dir: &Path,
        device_id: &str,
    ) -> Result<Option<Zeroizing<String>>, WorkspaceError> {
        let path = key_file_path(data_dir, device_id);
        let ciphertext = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => {
                return Err(WorkspaceError::Database(format!(
                    "sync key store: cannot read DPAPI key file: {err}"
                )))
            }
        };
        let plain = dpapi_unprotect(&ciphertext, device_id.as_bytes())?;
        let pem = std::str::from_utf8(&plain).map_err(|e| {
            WorkspaceError::Database(format!(
                "sync key store: decrypted DPAPI key is not valid UTF-8: {e}"
            ))
        })?;
        Ok(Some(Zeroizing::new(pem.to_string())))
    }

    pub fn store_key(
        data_dir: &Path,
        device_id: &str,
        key_pem: &str,
    ) -> Result<(), WorkspaceError> {
        fs::create_dir_all(data_dir).map_err(|e| {
            WorkspaceError::Database(format!("sync key store: cannot create data dir: {e}"))
        })?;
        let ciphertext = dpapi_protect(key_pem.as_bytes(), device_id.as_bytes())?;
        let dest = key_file_path(data_dir, device_id);
        let tmp = data_dir.join(format!(
            ".sync-tls-key-{device_id}-{}.dpapi.tmp",
            uuid::Uuid::now_v7()
        ));
        fs::write(&tmp, &ciphertext).map_err(|e| {
            WorkspaceError::Database(format!("sync key store: cannot write DPAPI key file: {e}"))
        })?;
        if let Err(err) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            return Err(WorkspaceError::Database(format!(
                "sync key store: cannot commit DPAPI key file: {err}"
            )));
        }
        Ok(())
    }

    pub fn delete_key(data_dir: &Path, device_id: &str) -> Result<(), WorkspaceError> {
        match fs::remove_file(key_file_path(data_dir, device_id)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(WorkspaceError::Database(format!(
                "sync key store: cannot delete DPAPI key file: {err}"
            ))),
        }
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
mod os_store {
    use std::fs;
    use std::io::Write;
    use std::path::{Path, PathBuf};

    use zeroize::Zeroizing;

    use crate::domain::errors::WorkspaceError;

    fn key_file_path(data_dir: &Path, device_id: &str) -> PathBuf {
        data_dir.join(format!("sync-tls-key-{device_id}.key"))
    }

    pub fn load_key(
        data_dir: &Path,
        device_id: &str,
    ) -> Result<Option<Zeroizing<String>>, WorkspaceError> {
        let path = key_file_path(data_dir, device_id);
        match fs::read_to_string(&path) {
            Ok(pem) => Ok(Some(Zeroizing::new(pem))),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(WorkspaceError::Database(format!(
                "sync key store: cannot read key file: {err}"
            ))),
        }
    }

    pub fn store_key(
        data_dir: &Path,
        device_id: &str,
        key_pem: &str,
    ) -> Result<(), WorkspaceError> {
        fs::create_dir_all(data_dir).map_err(|e| {
            WorkspaceError::Database(format!("sync key store: cannot create data dir: {e}"))
        })?;
        let dest = key_file_path(data_dir, device_id);
        let tmp = data_dir.join(format!(
            ".sync-tls-key-{device_id}-{}.key.tmp",
            uuid::Uuid::now_v7()
        ));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp).map_err(|e| {
            WorkspaceError::Database(format!("sync key store: cannot create key file: {e}"))
        })?;
        if let Err(err) = file.write_all(key_pem.as_bytes()) {
            drop(file);
            let _ = fs::remove_file(&tmp);
            return Err(WorkspaceError::Database(format!(
                "sync key store: cannot write key file: {err}"
            )));
        }
        drop(file);
        if let Err(err) = fs::rename(&tmp, &dest) {
            let _ = fs::remove_file(&tmp);
            return Err(WorkspaceError::Database(format!(
                "sync key store: cannot commit key file: {err}"
            )));
        }
        Ok(())
    }

    pub fn delete_key(data_dir: &Path, device_id: &str) -> Result<(), WorkspaceError> {
        match fs::remove_file(key_file_path(data_dir, device_id)) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(WorkspaceError::Database(format!(
                "sync key store: cannot delete key file: {err}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_key_store_isolates_by_data_dir_and_device_id() {
        let store = MemoryKeyStore::new();
        let dir_a = Path::new("/tmp/ws-a");
        let dir_b = Path::new("/tmp/ws-b");

        assert!(store.load_key(dir_a, "dev-1").unwrap().is_none());
        store.store_key(dir_a, "dev-1", "KEY-A1").unwrap();
        store.store_key(dir_b, "dev-1", "KEY-B1").unwrap();
        store.store_key(dir_a, "dev-2", "KEY-A2").unwrap();

        assert_eq!(
            store.load_key(dir_a, "dev-1").unwrap().unwrap().as_str(),
            "KEY-A1"
        );
        assert_eq!(
            store.load_key(dir_b, "dev-1").unwrap().unwrap().as_str(),
            "KEY-B1"
        );
        assert_eq!(
            store.load_key(dir_a, "dev-2").unwrap().unwrap().as_str(),
            "KEY-A2"
        );

        store.remove(dir_a, "dev-1");
        assert!(store.load_key(dir_a, "dev-1").unwrap().is_none());
    }

    #[test]
    fn rejects_unsafe_device_tokens() {
        let store = MemoryKeyStore::new();
        let dir = Path::new("/tmp/ws");
        for bad in ["", "../escape", "a/b", "a\\b", "space here", "null\0byte"] {
            assert!(
                store.store_key(dir, bad, "PEM").is_err(),
                "accepted {bad:?}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "touches the live macOS Login Keychain; run manually on a logged-in Mac"]
    fn macos_keychain_round_trips_and_cleans_up() {
        let store = SystemKeyStore;
        let dir = Path::new("/tmp/myspace-keychain-manual");
        let device_id = format!("test-{}", uuid::Uuid::now_v7());
        assert!(store.load_key(dir, &device_id).unwrap().is_none());
        store
            .store_key(
                dir,
                &device_id,
                "-----BEGIN PRIVATE KEY-----\ntest\n-----END PRIVATE KEY-----\n",
            )
            .unwrap();
        let loaded = store.load_key(dir, &device_id).unwrap().unwrap();
        assert!(loaded.contains("BEGIN PRIVATE KEY"));
        os_store::delete_key(dir, &device_id).unwrap();
        assert!(store.load_key(dir, &device_id).unwrap().is_none());
    }
}
