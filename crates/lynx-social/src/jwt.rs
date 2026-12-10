//! Reading an `id_token` and checking its signature against a provider's
//! published keys. Only what a sign-in needs: RS256, RS384, RS512, ES256 and ES384.
//! `none` and the HMAC algorithms are refused, since a key anybody can read
//! would let anybody sign. ES512 is refused too: the crypto library has no P-521.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::signature::{
    ECDSA_P256_SHA256_FIXED, ECDSA_P384_SHA384_FIXED, RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_2048_8192_SHA384,
    RSA_PKCS1_2048_8192_SHA512, UnparsedPublicKey, VerificationAlgorithm,
};
use serde_json::{Map, Value};

/// Why a token was refused.
#[derive(Debug, PartialEq)]
pub(crate) enum Refused {
    /// Signed with a key the provider does not publish, maybe not yet.
    UnknownKey(String),
    Invalid(String),
}

fn invalid(why: impl Into<String>) -> Refused {
    Refused::Invalid(why.into())
}

pub(crate) fn encode(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn decode_part(part: &str) -> Result<Vec<u8>, Refused> {
    URL_SAFE_NO_PAD
        .decode(part)
        .map_err(|_| invalid("a part is not base64url."))
}

fn object(bytes: &[u8]) -> Result<Map<String, Value>, Refused> {
    match serde_json::from_slice(bytes) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(invalid("its header or claims are not JSON objects.")),
    }
}

/// The claims, if the signature is one of these keys'.
pub(crate) fn verify(jwt: &str, keys: &[Value]) -> Result<Map<String, Value>, Refused> {
    let parts: Vec<&str> = jwt.split('.').collect();
    let [header, payload, signature] = parts[..] else {
        return Err(invalid("it is not three dot-separated parts."));
    };
    let header = object(&decode_part(header)?)?;
    let signature = decode_part(signature)?;
    let alg = header.get("alg").and_then(Value::as_str).unwrap_or("");
    let (kind, curve): (&str, Option<&str>) = match alg {
        "RS256" | "RS384" | "RS512" => ("RSA", None),
        "ES256" => ("EC", Some("P-256")),
        "ES384" => ("EC", Some("P-384")),
        other => return Err(invalid(format!("the algorithm \"{other}\" is not accepted."))),
    };
    let kid = header.get("kid").and_then(Value::as_str);
    let signed = &jwt[..jwt.len() - parts[2].len() - 1];

    let candidates = keys.iter().filter(|key| {
        key.get("kty").and_then(Value::as_str) == Some(kind)
            && key.get("use").and_then(Value::as_str).is_none_or(|u| u == "sig")
            && key.get("alg").and_then(Value::as_str).is_none_or(|a| a == alg)
            && curve.is_none_or(|c| key.get("crv").and_then(Value::as_str) == Some(c))
            && kid.is_none_or(|kid| key.get("kid").and_then(Value::as_str) == Some(kid))
    });
    let mut tried = false;
    for key in candidates {
        tried = true;
        if let Some(public) = public_key(key, alg)
            && public.verify(signed.as_bytes(), &signature)
        {
            return object(&decode_part(payload)?);
        }
    }
    match (tried, kid) {
        (false, Some(kid)) => Err(Refused::UnknownKey(kid.to_owned())),
        (false, None) => Err(Refused::UnknownKey(String::new())),
        (true, _) => Err(invalid("the signature does not verify.")),
    }
}

struct Public {
    algorithm: &'static dyn VerificationAlgorithm,
    key: Vec<u8>,
}

impl Public {
    fn verify(&self, message: &[u8], signature: &[u8]) -> bool {
        UnparsedPublicKey::new(self.algorithm, &self.key)
            .verify(message, signature)
            .is_ok()
    }
}

fn number(jwk: &Value, name: &str) -> Option<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(jwk.get(name)?.as_str()?).ok()
}

fn public_key(jwk: &Value, alg: &str) -> Option<Public> {
    if let Some(algorithm) = match alg {
        "RS256" => Some(&RSA_PKCS1_2048_8192_SHA256 as &dyn VerificationAlgorithm),
        "RS384" => Some(&RSA_PKCS1_2048_8192_SHA384 as &dyn VerificationAlgorithm),
        "RS512" => Some(&RSA_PKCS1_2048_8192_SHA512 as &dyn VerificationAlgorithm),
        _ => None,
    } {
        let (n, e) = (number(jwk, "n")?, number(jwk, "e")?);
        let key = der(0x30, &[integer(&n), integer(&e)].concat());
        return Some(Public { algorithm, key });
    }
    let (algorithm, size): (&'static dyn VerificationAlgorithm, usize) = match alg {
        "ES256" => (&ECDSA_P256_SHA256_FIXED, 32),
        "ES384" => (&ECDSA_P384_SHA384_FIXED, 48),
        _ => return None,
    };
    let (x, y) = (number(jwk, "x")?, number(jwk, "y")?);
    if x.len() > size || y.len() > size {
        return None;
    }
    // An uncompressed point: 0x04, then x and y, each as long as the curve.
    let mut key = vec![0x04];
    for coordinate in [x, y] {
        key.extend(std::iter::repeat_n(0, size - coordinate.len()));
        key.extend(coordinate);
    }
    Some(Public { algorithm, key })
}

fn der(tag: u8, contents: &[u8]) -> Vec<u8> {
    let mut out = vec![tag];
    match contents.len() {
        n if n < 0x80 => out.push(n as u8),
        n => {
            let bytes: Vec<u8> = n.to_be_bytes().into_iter().skip_while(|b| *b == 0).collect();
            out.push(0x80 | bytes.len() as u8);
            out.extend(bytes);
        }
    }
    out.extend(contents);
    out
}

// An unsigned number as a DER INTEGER: no leading zeros, and one to keep it positive.
fn integer(bytes: &[u8]) -> Vec<u8> {
    let start = bytes
        .iter()
        .position(|b| *b != 0)
        .unwrap_or(bytes.len().saturating_sub(1));
    let trimmed = &bytes[start..];
    let mut contents = Vec::with_capacity(trimmed.len() + 1);
    if trimmed.first().is_none_or(|b| b & 0x80 != 0) {
        contents.push(0);
    }
    contents.extend(trimmed);
    der(0x02, &contents)
}

#[cfg(test)]
pub(crate) mod tests {
    use ring::rand::SystemRandom;
    use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
    use serde_json::json;

    use super::*;

    /// A signing key for tests, with the JWK that publishes it.
    pub(crate) struct Signer {
        pair: EcdsaKeyPair,
        pub(crate) jwk: Value,
    }

    impl Signer {
        pub(crate) fn new(kid: &str) -> Self {
            let rng = SystemRandom::new();
            let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
            let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
            let point = pair.public_key().as_ref().to_vec();
            let jwk = json!({
                "kty": "EC", "crv": "P-256", "kid": kid, "use": "sig", "alg": "ES256",
                "x": encode(&point[1..33]), "y": encode(&point[33..65]),
            });
            Self { pair, jwk }
        }

        pub(crate) fn sign(&self, claims: &Value, header: Value) -> String {
            let signed = format!(
                "{}.{}",
                encode(header.to_string().as_bytes()),
                encode(claims.to_string().as_bytes())
            );
            let signature = self.pair.sign(&SystemRandom::new(), signed.as_bytes()).unwrap();
            format!("{signed}.{}", encode(signature.as_ref()))
        }

        pub(crate) fn token(&self, claims: &Value) -> String {
            let kid = self.jwk["kid"].clone();
            self.sign(claims, json!({ "alg": "ES256", "kid": kid }))
        }
    }

    #[test]
    fn a_token_signed_by_a_published_key_gives_its_claims() {
        let signer = Signer::new("k1");
        let token = signer.token(&json!({ "sub": "7", "n": 1 }));
        let claims = verify(&token, std::slice::from_ref(&signer.jwk)).unwrap();
        assert_eq!(claims["sub"], "7");
    }

    #[test]
    fn a_token_from_another_key_or_changed_is_refused() {
        let (mine, other) = (Signer::new("k1"), Signer::new("k1"));
        let token = other.token(&json!({ "sub": "7" }));
        assert_eq!(
            verify(&token, std::slice::from_ref(&mine.jwk)),
            Err(invalid("the signature does not verify."))
        );

        // Claims swapped after signing.
        let good = mine.token(&json!({ "sub": "7" }));
        let parts: Vec<&str> = good.split('.').collect();
        let forged = format!("{}.{}.{}", parts[0], encode(br#"{"sub":"1"}"#), parts[2]);
        assert!(verify(&forged, std::slice::from_ref(&mine.jwk)).is_err());
    }

    #[test]
    fn a_key_that_is_not_published_is_told_apart_from_a_bad_signature() {
        let (mine, stranger) = (Signer::new("k1"), Signer::new("k2"));
        let token = stranger.token(&json!({}));
        assert_eq!(
            verify(&token, std::slice::from_ref(&mine.jwk)),
            Err(Refused::UnknownKey("k2".to_owned()))
        );
    }

    #[test]
    fn none_and_hmac_are_refused() {
        let signer = Signer::new("k1");
        for alg in ["none", "HS256", "ES512", ""] {
            let token = signer.sign(&json!({}), json!({ "alg": alg, "kid": "k1" }));
            assert!(
                matches!(verify(&token, std::slice::from_ref(&signer.jwk)), Err(Refused::Invalid(m)) if m.contains("not accepted")),
                "{alg}"
            );
        }
        // A key that says it is for another algorithm is not used.
        let mut other = signer.jwk.clone();
        other["alg"] = json!("ES384");
        assert!(verify(&signer.token(&json!({})), &[other]).is_err());
        assert!(verify("a.b", &[]).is_err());
        assert!(verify("a.b.c", &[]).is_err());
    }

    #[test]
    fn integers_are_der_encoded_as_positive_numbers() {
        assert_eq!(integer(&[0, 0, 1]), [0x02, 1, 1]);
        assert_eq!(integer(&[0x80]), [0x02, 2, 0, 0x80]);
        assert_eq!(integer(&[]), [0x02, 1, 0]);
        assert_eq!(der(0x30, &[0; 200])[..3], [0x30, 0x81, 200]);
    }
}
