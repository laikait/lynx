//! Sign in with Apple. Apple is an OpenID Connect issuer (`https://appleid.apple.com`),
//! so the flow and the checks on the `id_token` are [`crate::Oidc`]'s. Two things
//! differ:
//!
//! - There is no fixed client secret. Each exchange of a code sends a short-lived
//!   token signed with the team's private key (the `.p8` file from Apple's developer
//!   site): ES256, issued by the team, for the Services ID.
//! - Asked for a name or an address, Apple sends the visitor back with a `POST`
//!   from its own site (`response_mode=form_post`), which brings no `Lax` cookie.
//!   [`crate::Social::bounce`] answers it by sending the browser on to the same
//!   address with a `GET`, which brings them. The name comes in that `POST`, once,
//!   the first time somebody signs in, and never in the `id_token`.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use lynx_core::{Error, Result};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair};
use serde_json::json;

use crate::jwt;
use crate::oauth::misconfigured;

pub(crate) const ISSUER: &str = "https://appleid.apple.com";
/// How long a client secret lasts, in seconds: one exchange.
const SECRET_SECONDS: u64 = 300;

/// What Sign in with Apple needs.
pub struct AppleSettings {
    pub name: String,
    /// The Services ID, such as `com.example.web`.
    pub client_id: String,
    /// The team's ten-character id.
    pub team_id: String,
    /// The id of the key, as the developer site shows it.
    pub key_id: String,
    /// The contents of the `.p8` file: a PEM `PRIVATE KEY`.
    pub private_key: String,
    /// `name email` when none.
    pub scopes: Option<Vec<String>>,
    pub parameters: Vec<(String, String)>,
}

/// The key that signs client secrets. No `Debug`: it is a private key.
pub(crate) struct AppleKey {
    team_id: String,
    key_id: String,
    client_id: String,
    pair: EcdsaKeyPair,
}

fn plain(value: &str) -> bool {
    !value.is_empty() && value.len() <= 100 && value.bytes().all(|b| b.is_ascii_graphic())
}

impl AppleKey {
    pub(crate) fn new(settings: &AppleSettings) -> Result<Self> {
        let name = &settings.name;
        if !plain(&settings.team_id) || !plain(&settings.key_id) {
            return Err(misconfigured(name, "team_id and key_id are both needed."));
        }
        let body: String = settings
            .private_key
            .lines()
            .map(str::trim)
            .filter(|line| !line.starts_with("-----"))
            .collect();
        let der = STANDARD
            .decode(body)
            .map_err(|_| misconfigured(name, "private_key is not a PEM key."))?;
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &der, &SystemRandom::new())
            .map_err(|_| misconfigured(name, "private_key is not the P-256 key in a .p8 file from Apple."))?;
        Ok(Self {
            team_id: settings.team_id.clone(),
            key_id: settings.key_id.clone(),
            client_id: settings.client_id.clone(),
            pair,
        })
    }

    /// A client secret for one exchange, made at `now` (seconds since 1970).
    pub(crate) fn secret(&self, now: u64) -> Result<String> {
        let header = json!({ "alg": "ES256", "kid": self.key_id });
        let claims = json!({
            "iss": self.team_id,
            "iat": now,
            "exp": now + SECRET_SECONDS,
            "aud": ISSUER,
            "sub": self.client_id,
        });
        let signed = format!(
            "{}.{}",
            jwt::encode(header.to_string().as_bytes()),
            jwt::encode(claims.to_string().as_bytes())
        );
        let signature = self
            .pair
            .sign(&SystemRandom::new(), signed.as_bytes())
            .map_err(|_| Error::internal("The Apple client secret could not be signed."))?;
        Ok(format!("{signed}.{}", jwt::encode(signature.as_ref())))
    }
}

#[cfg(test)]
mod tests {
    use ring::signature::KeyPair;

    use super::*;

    fn pem() -> (String, serde_json::Value) {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
        let point = pair.public_key().as_ref().to_vec();
        let jwk = json!({
            "kty": "EC", "crv": "P-256", "kid": "KEY123", "x": jwt::encode(&point[1..33]), "y": jwt::encode(&point[33..65]),
        });
        let encoded = STANDARD.encode(pkcs8.as_ref());
        let lines: Vec<&str> = encoded
            .as_bytes()
            .chunks(64)
            .map(|c| std::str::from_utf8(c).unwrap())
            .collect();
        (
            format!(
                "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
                lines.join("\n")
            ),
            jwk,
        )
    }

    fn settings(private_key: &str) -> AppleSettings {
        AppleSettings {
            name: "apple".to_owned(),
            client_id: "com.example.web".to_owned(),
            team_id: "TEAM123456".to_owned(),
            key_id: "KEY123".to_owned(),
            private_key: private_key.to_owned(),
            scopes: None,
            parameters: Vec::new(),
        }
    }

    #[test]
    fn a_client_secret_is_signed_by_the_team_for_the_service() {
        let (pem, jwk) = pem();
        let secret = AppleKey::new(&settings(&pem)).unwrap().secret(1_000).unwrap();
        let claims = jwt::verify(&secret, &[jwk]).unwrap();
        assert_eq!(claims["iss"], "TEAM123456");
        assert_eq!(claims["sub"], "com.example.web");
        assert_eq!(claims["aud"], ISSUER);
        assert_eq!(
            (claims["iat"].as_u64(), claims["exp"].as_u64()),
            (Some(1_000), Some(1_300))
        );
    }

    #[test]
    fn a_key_that_is_not_one_stops_the_boot() {
        for (key, said) in [
            ("", "not the P-256"),
            ("not base64!", "not a PEM"),
            ("AAAA", "not the P-256"),
        ] {
            let Err(error) = AppleKey::new(&settings(key)) else {
                panic!("{key} was taken");
            };
            assert!(error.to_string().contains(said), "{error}");
        }
        let (pem, _) = pem();
        let mut no_team = settings(&pem);
        no_team.team_id.clear();
        assert!(AppleKey::new(&no_team).is_err());
    }
}
