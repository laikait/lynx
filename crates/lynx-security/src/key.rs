//! The application key, as written in `security.key`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hmac::{Hmac, Mac};
use lynx_core::{Error, Result};
use sha2::Sha256;

const KEY_PREFIX: &str = "base64:";
pub(crate) const KEY_BYTES: usize = 32;

/// A new application key, in the form `security.key` expects.
pub fn generate_key() -> Result<String> {
    Ok(format!("{KEY_PREFIX}{}", BASE64.encode(random::<KEY_BYTES>()?)))
}

pub(crate) fn random<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(bytes)
}

// The key never appears in a message: only what is wrong with it.
pub(crate) fn read_key(setting: &str, text: &str) -> Result<Vec<u8>> {
    let encoded = text.strip_prefix(KEY_PREFIX).unwrap_or(text);
    let bytes = BASE64
        .decode(encoded)
        .map_err(|_| Error::boot(format!("{setting} is not base64; make one with security:key")))?;
    if bytes.len() < KEY_BYTES {
        return Err(Error::boot(format!(
            "{setting} is shorter than {KEY_BYTES} bytes; make one with security:key"
        )));
    }
    Ok(bytes)
}

/// For signing with `security.key`. Each use signs its own purpose first.
pub(crate) fn mac(key: &str) -> Result<Hmac<Sha256>> {
    let bytes = read_key("security.key", key)?;
    Hmac::new_from_slice(&bytes).map_err(|_| Error::boot("security.key cannot be used"))
}
