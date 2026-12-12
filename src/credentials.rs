use std::sync::atomic::{compiler_fence, Ordering};

const VAULT_TARGET_PREFIX: &str = "RustRDP/vault/";
const PROFILE_TARGET_PREFIX: &str = "RustRDP/pc/";
const MAX_CREDENTIAL_BLOB_BYTES: usize = 512;

/// Overwrites every byte in `buf` with zeroes using volatile writes to prevent dead-store elimination.
pub fn zeroize_bytes(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid aligned mutable reference to a single `u8` inside `buf`.
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    compiler_fence(Ordering::SeqCst);
}

/// Securely overwrites the UTF-8 buffer backing `s` with zeroes before clearing its length.
pub fn zeroize_string(s: &mut String) {
    if !s.is_empty() {
        // SAFETY: Zeroing every byte preserves valid empty UTF-8 once `s.clear()` sets len to 0.
        let bytes = unsafe { s.as_bytes_mut() };
        zeroize_bytes(bytes);
    }
    s.clear();
}

fn validate_id(id: &str) -> Result<(), String> {
    if id.is_empty() || id.len() > 64 {
        return Err("Credential identifier must be between 1 and 64 characters.".to_owned());
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(
            "Credential identifier may only contain ASCII letters, digits, '-' and '_'."
                .to_owned(),
        );
    }
    Ok(())
}

/// Builds a validated target key for a reusable Password Store entry (`RustRDP/vault/<cred_id>`).
pub fn vault_target_name(cred_id: &str) -> Result<String, String> {
    validate_id(cred_id)?;
    Ok(format!("{VAULT_TARGET_PREFIX}{cred_id}"))
}

/// Builds a validated target key for a per-PC saved credential (`RustRDP/pc/<profile_id>`).
pub fn profile_target_name(profile_id: &str) -> Result<String, String> {
    validate_id(profile_id)?;
    Ok(format!("{PROFILE_TARGET_PREFIX}{profile_id}"))
}

/// Abstraction over OS-protected credential storage (DIP/SRP).
pub trait CredentialStore: Send + Sync {
    fn save_secret(&self, target: &str, username: &str, secret: &str) -> Result<(), String>;
    fn load_secret(&self, target: &str) -> Result<Option<String>, String>;
    fn delete_secret(&self, target: &str) -> Result<(), String>;

    fn has_secret(&self, target: &str) -> bool {
        match self.load_secret(target) {
            Ok(Some(mut s)) => {
                zeroize_string(&mut s);
                true
            }
            _ => false,
        }
    }
}

#[cfg(windows)]
mod win_cred {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND};
    use windows_sys::Win32::Security::Credentials::{
        CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_PERSIST_LOCAL_MACHINE,
        CRED_TYPE_GENERIC,
    };

    use super::*;

    const MAX_READ_BLOB_BYTES: usize = 4096;

    fn to_wide_nul(s: &str) -> Vec<u16> {
        let mut wide: Vec<u16> = s.encode_utf16().collect();
        wide.push(0);
        wide
    }

    struct CredGuard(*mut CREDENTIALW);

    impl Drop for CredGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `CredReadW` and must be freed with `CredFree`.
                unsafe {
                    CredFree(self.0.cast());
                }
            }
        }
    }

    /// Windows Credential Manager backend encrypted per-user by the OS via DPAPI.
    pub struct Win32CredentialStore;

    impl CredentialStore for Win32CredentialStore {
        fn save_secret(&self, target: &str, username: &str, secret: &str) -> Result<(), String> {
            let secret_bytes = secret.as_bytes();
            if secret_bytes.len() > MAX_CREDENTIAL_BLOB_BYTES {
                return Err(format!(
                    "Password exceeds Windows Credential Manager limit ({MAX_CREDENTIAL_BLOB_BYTES} bytes)."
                ));
            }

            let mut target_w = to_wide_nul(target);
            let mut user_w = to_wide_nul(username);
            let mut blob = secret_bytes.to_vec();

            let cred = CREDENTIALW {
                Flags: 0,
                Type: CRED_TYPE_GENERIC,
                TargetName: target_w.as_mut_ptr(),
                Comment: std::ptr::null_mut(),
                LastWritten: unsafe { std::mem::zeroed() },
                CredentialBlobSize: blob.len() as u32,
                CredentialBlob: if blob.is_empty() {
                    std::ptr::null_mut()
                } else {
                    blob.as_mut_ptr()
                },
                Persist: CRED_PERSIST_LOCAL_MACHINE,
                AttributeCount: 0,
                Attributes: std::ptr::null_mut(),
                TargetAlias: std::ptr::null_mut(),
                UserName: user_w.as_mut_ptr(),
            };

            // SAFETY: Pointers inside `cred` remain valid for the synchronous duration of `CredWriteW`.
            let ok = unsafe { CredWriteW(&cred, 0) != 0 };
            let err_code = if ok { 0 } else { unsafe { GetLastError() } };
            zeroize_bytes(&mut blob);

            if ok {
                Ok(())
            } else {
                Err(format!(
                    "Windows Credential Manager write failed (error {err_code})."
                ))
            }
        }

        fn load_secret(&self, target: &str) -> Result<Option<String>, String> {
            let target_w = to_wide_nul(target);
            let mut cred_ptr: *mut CREDENTIALW = std::ptr::null_mut();
            // SAFETY: `target_w` is NUL-terminated UTF-16 and `cred_ptr` receives an OS-owned credential buffer.
            let ok = unsafe { CredReadW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred_ptr) };
            if ok == 0 {
                // SAFETY: Immediately read Win32 thread error code from the failed `CredReadW` call.
                let err = unsafe { GetLastError() };
                if err == ERROR_NOT_FOUND {
                    return Ok(None);
                }
                return Err(format!(
                    "Windows Credential Manager read failed (error {err})."
                ));
            }

            let _guard = CredGuard(cred_ptr);
            if cred_ptr.is_null() {
                return Ok(None);
            }

            // SAFETY: `CredReadW` returned non-zero and populated a valid `CREDENTIALW` struct.
            let cred = unsafe { &*cred_ptr };
            let len = cred.CredentialBlobSize as usize;
            if len == 0 {
                return Ok(Some(String::new()));
            }
            if cred.CredentialBlob.is_null() {
                return Err("Windows Credential Manager returned an empty blob pointer.".to_owned());
            }
            if len > MAX_READ_BLOB_BYTES {
                return Err("Stored credential exceeds maximum supported size.".to_owned());
            }

            // SAFETY: `CredentialBlob` is non-null and valid for `len` bytes until `_guard` drops.
            let raw = unsafe { std::slice::from_raw_parts(cred.CredentialBlob, len) };
            let mut decoded = raw.to_vec();
            let result = match std::str::from_utf8(&decoded) {
                Ok(s) => Ok(Some(s.to_owned())),
                Err(_) if decoded.len() % 2 == 0 => {
                    // Fallback for credentials manually edited via Windows Control Panel (UTF-16LE).
                    let units: Vec<u16> = decoded
                        .chunks_exact(2)
                        .map(|c| u16::from_le_bytes([c[0], c[1]]))
                        .collect();
                    String::from_utf16(&units)
                        .map(Some)
                        .map_err(|_| "Stored credential could not be decoded as UTF-8 or UTF-16.".to_owned())
                }
                Err(_) => Err("Stored credential is not valid UTF-8.".to_owned()),
            };
            zeroize_bytes(&mut decoded);
            result
        }

        fn delete_secret(&self, target: &str) -> Result<(), String> {
            let target_w = to_wide_nul(target);
            // SAFETY: `target_w` is NUL-terminated UTF-16.
            let ok = unsafe { CredDeleteW(target_w.as_ptr(), CRED_TYPE_GENERIC, 0) };
            if ok != 0 {
                return Ok(());
            }
            // SAFETY: Immediately inspect Win32 error code on failure.
            let err = unsafe { GetLastError() };
            if err == ERROR_NOT_FOUND {
                Ok(())
            } else {
                Err(format!(
                    "Windows Credential Manager delete failed (error {err})."
                ))
            }
        }
    }
}

#[cfg(not(windows))]
mod unsupported_cred {
    use super::*;

    /// Fail-closed placeholder on non-Windows targets (never writes plaintext secrets to disk).
    pub struct UnsupportedCredentialStore;

    impl CredentialStore for UnsupportedCredentialStore {
        fn save_secret(&self, _target: &str, _username: &str, _secret: &str) -> Result<(), String> {
            Err("Secure password storage requires Windows Credential Manager.".to_owned())
        }

        fn load_secret(&self, _target: &str) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn delete_secret(&self, _target: &str) -> Result<(), String> {
            Ok(())
        }
    }
}

fn default_store() -> &'static dyn CredentialStore {
    #[cfg(windows)]
    {
        &win_cred::Win32CredentialStore
    }
    #[cfg(not(windows))]
    {
        &unsupported_cred::UnsupportedCredentialStore
    }
}

/// Returns `true` when OS-backed encrypted credential storage is available.
pub fn is_supported() -> bool {
    cfg!(windows)
}

pub fn save_vault_secret(cred_id: &str, username: &str, secret: &str) -> Result<(), String> {
    let target = vault_target_name(cred_id)?;
    default_store().save_secret(&target, username, secret)
}

pub fn load_vault_secret(cred_id: &str) -> Result<Option<String>, String> {
    let target = vault_target_name(cred_id)?;
    default_store().load_secret(&target)
}

pub fn delete_vault_secret(cred_id: &str) -> Result<(), String> {
    let target = vault_target_name(cred_id)?;
    default_store().delete_secret(&target)
}

pub fn has_vault_secret(cred_id: &str) -> bool {
    vault_target_name(cred_id).is_ok_and(|target| default_store().has_secret(&target))
}

pub fn save_profile_secret(profile_id: &str, username: &str, secret: &str) -> Result<(), String> {
    let target = profile_target_name(profile_id)?;
    default_store().save_secret(&target, username, secret)
}

pub fn load_profile_secret(profile_id: &str) -> Result<Option<String>, String> {
    let target = profile_target_name(profile_id)?;
    default_store().load_secret(&target)
}

pub fn delete_profile_secret(profile_id: &str) -> Result<(), String> {
    let target = profile_target_name(profile_id)?;
    default_store().delete_secret(&target)
}

pub fn has_profile_secret(profile_id: &str) -> bool {
    profile_target_name(profile_id).is_ok_and(|target| default_store().has_secret(&target))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct InMemoryCredentialStore {
        entries: Mutex<HashMap<String, (String, String)>>,
    }

    impl CredentialStore for InMemoryCredentialStore {
        fn save_secret(&self, target: &str, username: &str, secret: &str) -> Result<(), String> {
            let mut g = self.entries.lock().expect("lock");
            g.insert(target.to_owned(), (username.to_owned(), secret.to_owned()));
            Ok(())
        }

        fn load_secret(&self, target: &str) -> Result<Option<String>, String> {
            let g = self.entries.lock().expect("lock");
            Ok(g.get(target).map(|(_, s)| s.clone()))
        }

        fn delete_secret(&self, target: &str) -> Result<(), String> {
            let mut g = self.entries.lock().expect("lock");
            g.remove(target);
            Ok(())
        }
    }

    #[test]
    fn validates_target_identifiers_strictly() {
        assert!(vault_target_name("cred-1796600_abc").is_ok());
        assert!(profile_target_name("pc-42").is_ok());
        for bad in [
            "",
            "../other",
            "a/b",
            "a\\b",
            "cred*",
            "has space",
            &"a".repeat(65),
        ] {
            assert!(vault_target_name(bad).is_err(), "expected err for {bad:?}");
            assert!(profile_target_name(bad).is_err(), "expected err for {bad:?}");
        }
    }

    #[test]
    fn zeroizes_secret_strings_and_buffers() {
        let mut secret = String::from("SuperSecretPassword123!");
        let cap = secret.capacity();
        assert!(cap >= secret.len());
        zeroize_string(&mut secret);
        assert!(secret.is_empty());

        let mut buf = b"SensitiveBlob".to_vec();
        zeroize_bytes(&mut buf);
        assert!(buf.iter().all(|&b| b == 0));
    }

    #[test]
    fn credential_store_trait_round_trips_and_deletes() {
        let store = InMemoryCredentialStore::default();
        let target = vault_target_name("cred-1").expect("target");
        store
            .save_secret(&target, "alice", "P@ssw0rd!")
            .expect("save");
        assert!(store.has_secret(&target));
        assert_eq!(store.load_secret(&target).expect("load").as_deref(), Some("P@ssw0rd!"));

        store.save_secret(&target, "alice", "Updated#2").expect("overwrite");
        assert_eq!(store.load_secret(&target).expect("load2").as_deref(), Some("Updated#2"));

        store.delete_secret(&target).expect("delete");
        assert!(!store.has_secret(&target));
        assert_eq!(store.load_secret(&target).expect("load3"), None);
    }

    #[cfg(windows)]
    #[test]
    fn windows_credential_manager_round_trips_and_cleans_up() {
        let test_id = format!("unit-test-{}", std::process::id());
        struct Cleanup<'a>(&'a str);
        impl Drop for Cleanup<'_> {
            fn drop(&mut self) {
                let _ = delete_profile_secret(self.0);
            }
        }
        let _cleanup = Cleanup(&test_id);

        save_profile_secret(&test_id, "rustrdp_test", "S3cur3#Vault!2026")
            .expect("write to Windows Credential Manager");
        assert!(has_profile_secret(&test_id));
        let loaded = load_profile_secret(&test_id).expect("read back");
        assert_eq!(loaded.as_deref(), Some("S3cur3#Vault!2026"));

        delete_profile_secret(&test_id).expect("delete credential");
        assert!(!has_profile_secret(&test_id));
        assert_eq!(load_profile_secret(&test_id).expect("missing"), None);
    }
}
