//! API tokens: `Authorization: Bearer <token>`, as in LPHP.
//!
//! A browser does not send a token by itself, so another site cannot make a
//! request that carries one. That is why a route for programs may be declared
//! `without_csrf`.

use lynx_core::{BoxFuture, Error, Result};
use sha2::{Digest, Sha256};

use crate::Account;

// Lets a scanner for leaked secrets recognise one.
const PREFIX: &str = "lynx_";

/// Where the application keeps its API tokens. A module implements this on one
/// of its services and names it with `ModuleContext::token_provider`.
pub trait TokenProvider: Send + Sync + 'static {
    /// The account this token stands for, unless it has expired or was revoked.
    ///
    /// Store and look up `token_fingerprint`, never the token, and keep the
    /// token out of logs and errors.
    fn by_token<'a>(&'a self, token: &'a str) -> BoxFuture<'a, Result<Option<Account>>>;
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A new token: 256 random bits. Show it to whoever asked, once.
pub fn generate_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(Error::internal)?;
    Ok(format!("{PREFIX}{}", hex(&bytes)))
}

/// What to store in place of a token, so that who reads the table cannot use
/// what is in it. A fast hash is enough: there is nothing to guess.
pub fn token_fingerprint(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_differ_and_are_stored_as_sha256() {
        let (one, other) = (generate_token().unwrap(), generate_token().unwrap());
        assert_ne!(one, other);
        assert!(one.starts_with("lynx_") && one.len() == 69, "{}", one.len());
        assert_eq!(
            token_fingerprint("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
