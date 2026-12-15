//! Secrets at rest: the Claude API key, sealed with Windows DPAPI.
//!
//! `CryptProtectData` encrypts with a key derived from the signed-in Windows
//! user's credentials, so the sealed text in the database is useless to anyone
//! who copies the file to another account or machine. It is no defence against
//! code running as that same user — nothing short of asking for a password
//! is — but it takes the key out of a plain file that backups, sync tools and
//! other users can read.
//!
//! Sealed values are stored as `dpapi:` and the blob in hex. Anything else is
//! a value from before sealing, read as it is and sealed again by the caller.
//! On other platforms there is no DPAPI, and values stay as they were.

/// What marks a sealed value.
pub(crate) const PREFIX: &str = "dpapi:";

/// Whether a stored value is sealed.
pub(crate) fn is_sealed(stored: &str) -> bool {
    stored.starts_with(PREFIX)
}

/// Seal `secret` for storage.
#[cfg(windows)]
pub(crate) fn seal(secret: &str) -> anyhow::Result<String> {
    let blob = dpapi::protect(secret.as_bytes())?;
    Ok(format!("{PREFIX}{}", hex(&blob)))
}

#[cfg(not(windows))]
pub(crate) fn seal(secret: &str) -> anyhow::Result<String> {
    Ok(secret.to_string())
}

/// Read a stored value back, sealed or not.
pub(crate) fn open(stored: &str) -> anyhow::Result<String> {
    let Some(sealed) = stored.strip_prefix(PREFIX) else {
        return Ok(stored.to_string());
    };
    let blob = unhex(sealed).ok_or_else(|| anyhow::anyhow!("the stored API key is damaged"))?;
    #[cfg(windows)]
    {
        let plain = dpapi::unprotect(&blob).map_err(|e| {
            anyhow::anyhow!(
                "the stored API key cannot be unlocked by this Windows user \
                 (it was saved by another user or on another computer); enter it again: {e}"
            )
        })?;
        Ok(String::from_utf8(plain)?)
    }
    #[cfg(not(windows))]
    {
        let _ = blob;
        anyhow::bail!("the stored API key was sealed with Windows DPAPI; enter it again")
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(windows)]
mod dpapi {
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    /// Mixed into the encryption, so a blob sealed by another program for
    /// the same user does not open here, nor ours there.
    const ENTROPY: &[u8] = b"ferrox profile secret";

    fn blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
        CRYPT_INTEGER_BLOB {
            cbData: bytes.len() as u32,
            pbData: bytes.as_ptr() as *mut u8,
        }
    }

    /// Copy out what DPAPI returned, and free it.
    ///
    /// SAFETY: `out` must be a blob DPAPI filled in, allocated with
    /// `LocalAlloc`, and not used again.
    unsafe fn take(out: CRYPT_INTEGER_BLOB) -> Vec<u8> {
        let bytes = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(HLOCAL(out.pbData as _));
        bytes
    }

    pub(super) fn protect(plain: &[u8]) -> windows::core::Result<Vec<u8>> {
        let input = blob(plain);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: the input blobs point at live slices for the whole call, and
        // `out` is DPAPI's to fill in; it is freed by `take`.
        unsafe {
            CryptProtectData(
                &input,
                windows::core::w!("ferrox API key"),
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )?;
            Ok(take(out))
        }
    }

    pub(super) fn unprotect(sealed: &[u8]) -> windows::core::Result<Vec<u8>> {
        let input = blob(sealed);
        let entropy = blob(ENTROPY);
        let mut out = CRYPT_INTEGER_BLOB::default();
        // SAFETY: as in `protect`.
        unsafe {
            CryptUnprotectData(
                &input,
                None,
                Some(&entropy),
                None,
                None,
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )?;
            Ok(take(out))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsealed_value_reads_as_it_is() {
        assert!(!is_sealed("sk-ant-plain"));
        assert_eq!(open("sk-ant-plain").unwrap(), "sk-ant-plain");
    }

    #[test]
    fn hex_round_trips_and_rejects_damage() {
        assert_eq!(
            unhex(&hex(&[0, 1, 0xab, 0xff])),
            Some(vec![0, 1, 0xab, 0xff])
        );
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
        assert!(open("dpapi:zz").is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_sealed_value_hides_the_secret_and_opens_again() {
        let sealed = seal("sk-ant-test-123").unwrap();
        assert!(is_sealed(&sealed));
        assert!(!sealed.contains("sk-ant"));
        assert_eq!(open(&sealed).unwrap(), "sk-ant-test-123");
    }

    #[cfg(windows)]
    #[test]
    fn a_tampered_seal_does_not_open() {
        let mut sealed = seal("sk-ant-test-123").unwrap();
        let last = sealed.pop().unwrap();
        sealed.push(if last == '0' { '1' } else { '0' });
        assert!(open(&sealed).is_err());
    }
}
