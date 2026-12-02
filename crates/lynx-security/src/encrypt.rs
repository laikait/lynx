//! Encryption for what must be stored or sent but not read, as in LPHP:
//! XChaCha20-Poly1305 with a fresh random nonce each time.
//!
//! The key is derived from `security.key` with HKDF, so encrypting and signing
//! never share one. `security.previous_keys` only ever decrypt, so that a key
//! can be replaced without losing what the old one wrote.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as TOKEN;
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{KeyInit, XChaCha20Poly1305, XNonce};
use hkdf::Hkdf;
use lynx_core::{Cipher, Config, Error, Result};
use sha2::Sha256;

use crate::key::{random, read_key};

const PREFIX: &str = "v1.";
const INFO: &[u8] = b"lynx/encrypt/v1";
const NONCE_BYTES: usize = 24;

/// The encryption service. Settings are `security.key` and
/// `security.previous_keys`.
#[derive(Default)]
pub struct Encrypter {
    // The current key first.
    keys: Vec<XChaCha20Poly1305>,
}

impl Encrypter {
    pub fn from_config(config: &Config) -> Result<Self> {
        let previous = match config.get("security.previous_keys") {
            None => Vec::new(),
            Some(value) => value
                .as_array()
                .and_then(|keys| keys.iter().map(|k| k.as_str()).collect())
                .ok_or_else(|| Error::boot("security.previous_keys must be a list of keys"))?,
        };
        let Some(key) = config.str("security.key").filter(|k| !k.is_empty()) else {
            if previous.is_empty() {
                return Ok(Self::default());
            }
            return Err(Error::boot("security.previous_keys needs security.key"));
        };
        let mut keys = vec![derive("security.key", key)?];
        for key in previous {
            keys.push(derive("a key in security.previous_keys", key)?);
        }
        Ok(Self { keys })
    }

    /// False without `security.key`: nothing can then be encrypted.
    pub fn is_configured(&self) -> bool {
        !self.keys.is_empty()
    }

    /// A `v1.` token only this application can read. Fails without a key:
    /// storing the value as it is would be worse.
    pub fn encrypt(&self, value: &str, purpose: &str) -> Result<String> {
        let key = self
            .keys
            .first()
            .ok_or_else(|| Error::internal("nothing can be encrypted without security.key (APP_KEY)"))?;
        let nonce = random::<NONCE_BYTES>()?;
        let sealed = key
            .encrypt(
                &XNonce::from(nonce),
                Payload {
                    msg: value.as_bytes(),
                    aad: &bound(purpose),
                },
            )
            .map_err(|_| Error::internal("the value could not be encrypted"))?;
        let mut bytes = nonce.to_vec();
        bytes.extend(sealed);
        Ok(format!("{PREFIX}{}", TOKEN.encode(bytes)))
    }

    /// The value, or `None` if the token was changed, is for another purpose,
    /// was made with an unknown key or is not a token at all.
    pub fn decrypt(&self, token: &str, purpose: &str) -> Option<String> {
        let bytes = TOKEN.decode(token.strip_prefix(PREFIX)?).ok()?;
        let (nonce, sealed) = bytes.split_at_checked(NONCE_BYTES)?;
        let nonce = XNonce::try_from(nonce).ok()?;
        let aad = bound(purpose);
        let value = self
            .keys
            .iter()
            .find_map(|key| key.decrypt(&nonce, Payload { msg: sealed, aad: &aad }).ok())?;
        String::from_utf8(value).ok()
    }
}

impl Cipher for Encrypter {
    fn seal(&self, value: &str, purpose: &str) -> Result<String> {
        self.encrypt(value, purpose)
    }

    fn open(&self, token: &str, purpose: &str) -> Option<String> {
        self.decrypt(token, purpose)
    }
}

fn derive(setting: &str, text: &str) -> Result<XChaCha20Poly1305> {
    let mut key = [0; 32];
    Hkdf::<Sha256>::new(None, &read_key(setting, text)?)
        .expand(INFO, &mut key)
        .map_err(|_| Error::boot(format!("{setting} cannot be used")))?;
    XChaCha20Poly1305::new_from_slice(&key).map_err(|_| Error::boot(format!("{setting} cannot be used")))
}

// What a token is authenticated against, besides itself.
fn bound(purpose: &str) -> Vec<u8> {
    [b"v1\0", purpose.as_bytes()].concat()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generate_key;

    fn encrypter(key: &str, previous: &[&str]) -> Encrypter {
        let mut config = Config::default();
        config.set("security.key", key);
        config.set("security.previous_keys", previous.to_vec());
        Encrypter::from_config(&config).unwrap()
    }

    #[test]
    fn a_token_opens_only_unchanged_and_for_its_purpose() {
        let one = encrypter(&generate_key().unwrap(), &[]);
        let token = one.encrypt("héllo", "a.b").unwrap();

        assert!(token.starts_with("v1.") && !token.contains("llo"));
        assert_ne!(token, one.encrypt("héllo", "a.b").unwrap());
        assert_eq!(one.decrypt(&token, "a.b").as_deref(), Some("héllo"));
        assert_eq!(
            one.decrypt(&one.encrypt("", "a.b").unwrap(), "a.b").as_deref(),
            Some("")
        );
        assert_eq!(one.decrypt(&token, "a.c"), None);

        let mut changed = token.clone().into_bytes();
        let middle = changed.len() / 2;
        changed[middle] = if changed[middle] == b'A' { b'B' } else { b'A' };
        let changed = String::from_utf8(changed).unwrap();
        for bad in [
            changed.as_str(),
            &token[..token.len() - 1],
            &token[3..],
            "v1.",
            "v1.AAAA",
            "héllo",
        ] {
            assert_eq!(one.decrypt(bad, "a.b"), None, "{bad}");
        }
    }

    #[test]
    fn a_previous_key_decrypts_and_never_encrypts() {
        let (old, new) = (generate_key().unwrap(), generate_key().unwrap());
        let token = encrypter(&old, &[]).encrypt("kept", "p").unwrap();
        let rotated = encrypter(&new, &[&old]);

        assert_eq!(encrypter(&new, &[]).decrypt(&token, "p"), None);
        assert_eq!(rotated.decrypt(&token, "p").as_deref(), Some("kept"));
        let fresh = rotated.encrypt("kept", "p").unwrap();
        assert_eq!(encrypter(&old, &[]).decrypt(&fresh, "p"), None);
    }

    #[test]
    fn no_key_encrypts_nothing_and_a_bad_one_is_not_repeated() {
        let none = Encrypter::from_config(&Config::default()).unwrap();
        assert!(!none.is_configured() && none.encrypt("x", "p").is_err());
        assert_eq!(none.decrypt("v1.AAAA", "p"), None);

        let good = generate_key().unwrap();
        for (key, previous) in [
            ("c2hvcnQ=", serde_like(&[])),
            ("", serde_like(&[&good])),
            (good.as_str(), serde_like(&["c2hvcnQ="])),
        ] {
            let mut config = Config::default();
            config.set("security.key", key);
            config.set("security.previous_keys", previous);
            let error = Encrypter::from_config(&config).err().unwrap().to_string();
            assert!(!error.contains("c2hvcnQ") && !error.contains(&good), "{error}");
        }
        let mut config = Config::default();
        config.set("security.previous_keys", "not a list");
        assert!(Encrypter::from_config(&config).is_err());
    }

    fn serde_like(keys: &[&str]) -> Vec<String> {
        keys.iter().map(|k| (*k).to_owned()).collect()
    }
}
