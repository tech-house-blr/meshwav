//! Wraps small secrets (identity keys) so a copied key file is useless on another account or machine.
//!
//! On Windows the secret is encrypted with DPAPI for the current user (`CryptProtectData`); the file then holds
//! `dpapi1:<hex>`. On other platforms nothing is wrapped (those use file permissions instead) and a wrapped value
//! is rejected with a clear error.

use std::io::{Error, ErrorKind, Result};

const PREFIX: &str = "dpapi1:";

/// True when `text` is a wrapped value written by [`wrap`].
pub fn is_wrapped(text: &str) -> bool {
    text.trim_start().starts_with(PREFIX)
}

/// Whether this platform wraps new secrets.
pub const fn supported() -> bool {
    cfg!(windows)
}

/// Wrap `secret` for storage. Off Windows this returns `secret` unchanged.
pub fn wrap(secret: &str) -> Result<String> {
    #[cfg(windows)]
    {
        let blob = imp::protect(secret.as_bytes())?;
        Ok(format!("{PREFIX}{}", to_hex(&blob)))
    }
    #[cfg(not(windows))]
    {
        Ok(secret.to_string())
    }
}

/// Undo [`wrap`]. A plain (unwrapped) value is returned as is, so older files keep loading.
pub fn unwrap(text: &str) -> Result<String> {
    let t = text.trim();
    let Some(hex) = t.strip_prefix(PREFIX) else {
        return Ok(t.to_string());
    };
    let blob = from_hex(hex).ok_or_else(|| Error::new(ErrorKind::InvalidData, "wrapped key is not valid hex"))?;
    #[cfg(windows)]
    {
        let plain = imp::unprotect(&blob)?;
        String::from_utf8(plain).map_err(|_| Error::new(ErrorKind::InvalidData, "unwrapped key is not text"))
    }
    #[cfg(not(windows))]
    {
        let _ = blob;
        Err(Error::new(ErrorKind::Unsupported, "this key file is wrapped with Windows DPAPI and can only be read on the Windows account that wrote it"))
    }
}

#[cfg(windows)]
fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 || !s.is_ascii() {
        return None;
    }
    (0..s.len() / 2).map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()).collect()
}

#[cfg(windows)]
mod imp {
    use std::io::{Error, ErrorKind, Result};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Cryptography::{CryptProtectData, CryptUnprotectData, CRYPT_INTEGER_BLOB};

    fn run(input: &[u8], f: impl FnOnce(&CRYPT_INTEGER_BLOB, &mut CRYPT_INTEGER_BLOB) -> windows::core::Result<()>) -> Result<Vec<u8>> {
        let inb = CRYPT_INTEGER_BLOB { cbData: input.len() as u32, pbData: input.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        f(&inb, &mut out).map_err(|e| Error::new(ErrorKind::PermissionDenied, format!("DPAPI: {e}")))?;
        // SAFETY: on success DPAPI returns a LocalAlloc'd buffer of cbData bytes; we copy it and free it once.
        unsafe {
            let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
            let _ = LocalFree(HLOCAL(out.pbData as *mut _));
            Ok(v)
        }
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        // SAFETY: the blobs outlive the call; no optional parameters are used.
        run(data, |i, o| unsafe { CryptProtectData(i, None, None, None, None, 0, o) })
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        // SAFETY: as above.
        run(data, |i, o| unsafe { CryptUnprotectData(i, None, None, None, None, 0, o) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_values_pass_through() {
        assert_eq!(unwrap("abcd\n").unwrap(), "abcd");
        assert!(!is_wrapped("abcd"));
    }

    #[test]
    fn bad_hex_is_an_error() {
        assert!(unwrap("dpapi1:zz").is_err());
        assert!(unwrap("dpapi1:abc").is_err());
    }

    #[cfg(not(windows))]
    #[test]
    fn wrapped_value_is_refused_off_windows() {
        assert!(unwrap("dpapi1:00ff").is_err());
        assert_eq!(wrap("k").unwrap(), "k");
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_round_trip() {
        let secret = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let w = wrap(secret).unwrap();
        assert!(is_wrapped(&w));
        assert!(!w.contains(secret));
        assert_eq!(unwrap(&w).unwrap(), secret);
        // a flipped byte must not decrypt
        let mut bad = w.clone();
        let last = bad.pop().unwrap();
        bad.push(if last == '0' { '1' } else { '0' });
        assert!(unwrap(&bad).is_err());
    }
}
