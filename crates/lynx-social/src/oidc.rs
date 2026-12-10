//! Any OpenID Connect issuer: Google, Microsoft, Okta, Auth0, Keycloak, your own.
//! Endpoints and keys come from the issuer's discovery document. The `id_token`
//! is verified, not trusted: its signature against the issuer's keys, then the
//! issuer, the audience, the expiry and the nonce.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use lynx_cache::Cache;
use lynx_client::Client;
use lynx_core::{BoxFuture, Error, Result};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::apple::{self, AppleKey, AppleSettings};
use crate::jwt::{self, Refused};
use crate::oauth::{OAuth, failed, misconfigured, text};
use crate::{Provider, SocialUser};

const DISCOVERY_SECONDS: u64 = 86_400;
const KEYS_SECONDS: u64 = 3_600;
/// How far a clock may be out, in seconds.
const LEEWAY: i64 = 60;

pub struct Oidc {
    oauth: OAuth,
    issuer: String,
    cache: Option<Arc<Cache>>,
    // Apple's: a client secret made for each exchange.
    apple: Option<AppleKey>,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn claim(claim: &str, why: &str) -> Error {
    Error::internal(format!("The id_token was refused: its \"{claim}\" {why}"))
}

fn hash(url: &str) -> String {
    Sha256::digest(url.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// What an issuer needs to be used.
pub struct OidcSettings {
    pub name: String,
    pub issuer: String,
    pub client_id: String,
    pub client_secret: String,
    /// `openid email profile` when none.
    pub scopes: Option<Vec<String>>,
    /// Added to the authorization URL, such as `prompt=select_account`.
    pub parameters: Vec<(String, String)>,
}

impl OidcSettings {
    pub fn new(name: &str, issuer: &str, client_id: &str, client_secret: &str) -> Self {
        Self {
            name: name.to_owned(),
            issuer: issuer.to_owned(),
            client_id: client_id.to_owned(),
            client_secret: client_secret.to_owned(),
            scopes: None,
            parameters: Vec::new(),
        }
    }
}

impl Oidc {
    pub fn new(client: &Client, cache: Option<Arc<Cache>>, settings: OidcSettings) -> Result<Self> {
        let OidcSettings {
            name,
            issuer,
            client_id,
            client_secret,
            scopes,
            parameters,
        } = settings;
        if !(issuer.starts_with("https://") || issuer.starts_with("http://")) {
            return Err(misconfigured(&name, "issuer must be an http(s) URL."));
        }
        let scopes = scopes.unwrap_or_else(|| ["openid", "email", "profile"].map(str::to_owned).to_vec());
        Ok(Self {
            oauth: OAuth::new(client, &name, &client_id, &client_secret, scopes, parameters)?,
            issuer,
            cache,
            apple: None,
        })
    }

    /// Sign in with Apple: see [`AppleSettings`]. A key that cannot be read
    /// stops the boot.
    pub fn apple(client: &Client, cache: Option<Arc<Cache>>, settings: AppleSettings) -> Result<Self> {
        let key = AppleKey::new(&settings)?;
        let mut parameters = settings.parameters;
        // Asked for a name or an address, Apple will only post its answer.
        if !parameters.iter().any(|(k, _)| k == "response_mode") {
            parameters.push(("response_mode".to_owned(), "form_post".to_owned()));
        }
        let mut oidc = Self::new(
            client,
            cache,
            OidcSettings {
                name: settings.name,
                issuer: apple::ISSUER.to_owned(),
                client_id: settings.client_id,
                client_secret: String::new(),
                scopes: Some(
                    settings
                        .scopes
                        .unwrap_or_else(|| ["name", "email"].map(str::to_owned).to_vec()),
                ),
                parameters,
            },
        )?;
        oidc.apple = Some(key);
        Ok(oidc)
    }

    pub fn google(client: &Client, id: &str, secret: &str, cache: Option<Arc<Cache>>) -> Result<Self> {
        Self::new(
            client,
            cache,
            OidcSettings::new("google", "https://accounts.google.com", id, secret),
        )
    }

    pub fn microsoft(client: &Client, id: &str, secret: &str, tenant: &str, cache: Option<Arc<Cache>>) -> Result<Self> {
        let issuer = format!("https://login.microsoftonline.com/{}/v2.0", tenant.replace('/', ""));
        Self::new(client, cache, OidcSettings::new("microsoft", &issuer, id, secret))
    }

    async fn discovery(&self) -> Result<Value> {
        let url = format!("{}/.well-known/openid-configuration", self.issuer.trim_end_matches('/'));
        let fetch = || self.oauth.fetch(&url, "fetching its discovery document");
        match &self.cache {
            Some(cache) => {
                let key = format!("social.discovery.{}", hash(&url));
                cache.remember_for(&key, DISCOVERY_SECONDS, fetch).await
            }
            None => fetch().await,
        }
    }

    async fn endpoint(&self, name: &str) -> Result<String> {
        match text(&self.discovery().await?, name) {
            Some(url) => Ok(url),
            None => Err(Error::internal(format!(
                "The \"{}\" sign-in is misconfigured: the discovery document has no {name}.",
                self.oauth.name
            ))),
        }
    }

    async fn keys(&self, fresh: bool) -> Result<Vec<Value>> {
        let url = self.endpoint("jwks_uri").await?;
        let fetch = || async {
            let set = self.oauth.fetch(&url, "fetching its signing keys").await?;
            Ok(set.get("keys").and_then(Value::as_array).cloned().unwrap_or_default())
        };
        let Some(cache) = &self.cache else {
            return fetch().await;
        };
        let key = format!("social.jwks.{}", hash(&url));
        if fresh {
            let keys: Vec<Value> = fetch().await?;
            cache.set_for(&key, &keys, KEYS_SECONDS).await?;
            return Ok(keys);
        }
        cache.remember_for(&key, KEYS_SECONDS, fetch).await
    }

    /// The claims of an `id_token`, if it is signed by the issuer and meant for
    /// this application and this sign-in.
    pub(crate) async fn claims(&self, id_token: &str, nonce: &str) -> Result<serde_json::Map<String, Value>> {
        let signed = |keys: Vec<Value>| jwt::verify(id_token, &keys);
        let refused = |why: Refused| match why {
            Refused::UnknownKey(kid) if kid.is_empty() => {
                Error::internal("The id_token was signed with a key the provider does not publish.")
            }
            Refused::UnknownKey(kid) => Error::internal(format!(
                "The id_token was signed with a key the provider does not publish (\"{kid}\")."
            )),
            Refused::Invalid(why) => Error::internal(format!("The id_token was refused: {why}")),
        };
        let claims = match signed(self.keys(false).await?) {
            Ok(claims) => claims,
            // A key that is not published may have just been rotated in.
            Err(Refused::UnknownKey(_)) => signed(self.keys(true).await?).map_err(refused)?,
            Err(other) => return Err(refused(other)),
        };
        let claims = Value::Object(claims);
        let at = now();
        let mut issuer = text(&self.discovery().await?, "issuer").unwrap_or_else(|| self.issuer.clone());
        // Microsoft's multi-tenant endpoints publish "{tenantid}" in place of the
        // tenant, which each token names in its tid claim.
        if issuer.contains("{tenantid}")
            && let Some(tenant) = claims.get("tid").and_then(Value::as_str)
        {
            issuer = issuer.replace("{tenantid}", tenant);
        }
        if claims.get("iss").and_then(Value::as_str) != Some(issuer.as_str()) {
            return Err(claim("iss", "is not this provider."));
        }
        let audiences: Vec<&str> = match claims.get("aud") {
            Some(Value::String(one)) => vec![one],
            Some(Value::Array(many)) => many.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !audiences.contains(&self.oauth.client_id.as_str()) {
            return Err(claim("aud", "is not this application."));
        }
        if audiences.len() > 1 && claims.get("azp").and_then(Value::as_str) != Some(self.oauth.client_id.as_str()) {
            return Err(claim("azp", "is not this application."));
        }
        match claims.get("exp").and_then(Value::as_i64) {
            Some(exp) if exp + LEEWAY >= at => {}
            _ => return Err(claim("exp", "has passed.")),
        }
        if claims
            .get("iat")
            .and_then(Value::as_i64)
            .is_some_and(|iat| iat - LEEWAY > at)
        {
            return Err(claim("iat", "is in the future."));
        }
        let same = claims
            .get("nonce")
            .and_then(Value::as_str)
            .is_some_and(|sent| bool::from(sent.as_bytes().ct_eq(nonce.as_bytes())));
        if !same {
            return Err(claim("nonce", "does not belong to this sign-in."));
        }
        if text(&claims, "sub").is_none() {
            return Err(claim("sub", "is missing."));
        }
        match claims {
            Value::Object(map) => Ok(map),
            _ => unreachable!("verified claims are an object"),
        }
    }
}

impl Provider for Oidc {
    fn name(&self) -> &str {
        &self.oauth.name
    }

    fn authorization_url<'a>(
        &'a self,
        redirect_uri: &'a str,
        state: &'a str,
        challenge: &'a str,
        nonce: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let endpoint = self.endpoint("authorization_endpoint").await?;
            Ok(self
                .oauth
                .authorization_url(&endpoint, redirect_uri, state, challenge, Some(nonce)))
        })
    }

    fn user<'a>(
        &'a self,
        code: &'a str,
        redirect_uri: &'a str,
        verifier: &'a str,
        nonce: &'a str,
    ) -> BoxFuture<'a, Result<SocialUser>> {
        Box::pin(async move {
            let endpoint = self.endpoint("token_endpoint").await?;
            let secret = match &self.apple {
                Some(key) => Some(key.secret(u64::try_from(now()).unwrap_or(0))?),
                None => None,
            };
            let token = self
                .oauth
                .exchange(&endpoint, secret.as_deref(), code, redirect_uri, verifier)
                .await?;
            let Some(id_token) = text(&token, "id_token") else {
                return Err(Error::internal(
                    "The id_token was refused: the provider returned none; is \"openid\" among the scopes?",
                ));
            };
            let claims = Value::Object(self.claims(&id_token, nonce).await?);
            let email = text(&claims, "email").map(|e| e.to_lowercase());
            let verified = matches!(claims.get("email_verified"), Some(Value::Bool(true)))
                || claims.get("email_verified").and_then(Value::as_str) == Some("true");
            let name = text(&claims, "name").unwrap_or_else(|| {
                let parts = [text(&claims, "given_name"), text(&claims, "family_name")];
                parts.into_iter().flatten().collect::<Vec<_>>().join(" ")
            });
            let Some(id) = text(&claims, "sub") else {
                return Err(failed(&self.oauth.name, "reading the id_token", 200, "no sub"));
            };
            Ok(SocialUser {
                provider: self.oauth.name.clone(),
                id,
                verified_email: email.is_some() && verified,
                email,
                name,
                avatar: text(&claims, "picture"),
            })
        })
    }
}
