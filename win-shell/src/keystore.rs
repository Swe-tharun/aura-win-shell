/// Windows Credential Manager wrapper for Freefall API keys.
///
/// Keys are stored under the target `"Freefall/<name>"` with type
/// `CRED_TYPE_GENERIC`.  The blob is the secret encoded as UTF-16 LE
/// (matching the Credential Manager UI's "Generic Credential" format).
///
/// # Security invariants
/// - Secret values are NEVER logged, printed, or stored in memory longer than needed.
/// - `get()` returns `Option<String>`; callers must not log the returned value.
/// - Callers should zero out the returned string after use if the language allows it
///   (Rust's `String` does not zero on drop, which is acceptable for a desktop app).
///
/// # Usage
/// ```rust
/// keystore::set("openai_api_key", "<redacted>")?;
/// let key = keystore::get("openai_api_key")?;
/// keystore::delete("openai_api_key")?;
/// ```
use anyhow::{bail, Context, Result};
use tracing::{info, warn};
use windows::Win32::Foundation::FILETIME;
use windows::core::PWSTR;
use windows::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_FLAGS,
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
};

const APP_PREFIX: &str = "Freefall/";

/// Store `secret` in the Credential Manager under the key `name`.
///
/// If a credential already exists for `name` it is overwritten.
/// `name` must not be empty and must not start with `"Freefall/"` (the prefix is added
/// automatically).
///
/// # Security
/// The secret is never logged.  Only the target name is logged.
pub fn set(name: &str, secret: &str) -> Result<()> {
    let target = target_name(name);
    let mut target_wide: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();

    // Store secret as UTF-16 LE bytes (Credential Manager native format)
    let mut blob: Vec<u8> = secret
        .encode_utf16()
        .flat_map(|c| c.to_le_bytes())
        .collect();

    let cred = CREDENTIALW {
        Flags: CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target_wide.as_mut_ptr()),
        Comment: PWSTR(std::ptr::null_mut()),
        LastWritten: FILETIME {
            dwLowDateTime: 0,
            dwHighDateTime: 0,
        },
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: std::ptr::null_mut(),
        TargetAlias: PWSTR(std::ptr::null_mut()),
        UserName: PWSTR(std::ptr::null_mut()),
    };

    unsafe {
        CredWriteW(std::ptr::addr_of!(cred), 0)
            .with_context(|| format!("CredWriteW({target})"))?;
    }

    // Explicit zero before drop to minimize time secret lives in memory
    blob.iter_mut().for_each(|b| *b = 0);

    info!(target = %target, "credential written");
    Ok(())
}

/// Retrieve the secret for `name` from the Credential Manager.
///
/// Returns `Ok(None)` if no credential exists for `name`.
///
/// # Security
/// Do NOT log the returned value.
pub fn get(name: &str) -> Result<Option<String>> {
    let target = target_name(name);
    let target_wide: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();

    let mut pcred: *mut CREDENTIALW = std::ptr::null_mut();

    let result = unsafe {
        CredReadW(
            windows::core::PCWSTR(target_wide.as_ptr()),
            CRED_TYPE_GENERIC,
            Some(0),
            &mut pcred,
        )
    };

    match result {
        Err(e) if e.code() == windows::Win32::Foundation::ERROR_NOT_FOUND.to_hresult() => {
            return Ok(None);
        }
        Err(e) => {
            bail!("CredReadW({target}): {e}");
        }
        Ok(()) => {}
    }

    if pcred.is_null() {
        return Ok(None);
    }

    let value = unsafe {
        let cred = &*pcred;
        let byte_len = cred.CredentialBlobSize as usize;
        if byte_len == 0 || cred.CredentialBlob.is_null() {
            String::new()
        } else {
            // Blob is UTF-16 LE bytes
            let u16_len = byte_len / 2;
            let u16_slice =
                std::slice::from_raw_parts(cred.CredentialBlob as *const u16, u16_len);
            String::from_utf16_lossy(u16_slice).to_owned()
        }
    };

    unsafe { CredFree(pcred as *const core::ffi::c_void) };

    Ok(Some(value))
}

/// Delete the credential for `name`.  Returns `Ok(())` if it did not exist.
pub fn delete(name: &str) -> Result<()> {
    let target = target_name(name);
    let target_wide: Vec<u16> = target.encode_utf16().chain(Some(0)).collect();

    let result = unsafe {
        CredDeleteW(
            windows::core::PCWSTR(target_wide.as_ptr()),
            CRED_TYPE_GENERIC,
            Some(0),
        )
    };

    match result {
        Err(e) if e.code() == windows::Win32::Foundation::ERROR_NOT_FOUND.to_hresult() => {
            warn!(target = %target, "credential not found (delete no-op)");
            Ok(())
        }
        Err(e) => bail!("CredDeleteW({target}): {e}"),
        Ok(()) => {
            info!(target = %target, "credential deleted");
            Ok(())
        }
    }
}

fn target_name(name: &str) -> String {
    format!("{APP_PREFIX}{name}")
}
