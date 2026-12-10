//! What every OAuth 2 authorization-code provider shares: the authorization URL
//! with PKCE, the exchange of the code, and calls to the provider's API.

use lynx_client::Client;
use lynx_core::{Error, Result};
use serde_json::Value;

/// A provider's settings and the client that talks to it. No `Debug`: it holds
/// the client secret.
pub(crate) struct OAuth {
    pub(crate) client: Client,
    pub(crate) name: String,
    pub(crate) client_id: String,
    secret: String,
    pub(crate) scopes: Vec<String>,
    /// Added to the authorization URL, such as `prompt=select_account`.
    extra: Vec<(String, String)>,
}

pub(crate) fn failed(name: &str, step: &str, status: u16, detail: &str) -> Error {
    let detail = match detail.is_empty() {
        true => ".".to_owned(),
        false => format!(" ({detail})."),
    };
    Error::internal(format!("The \"{name}\" sign-in failed {step}: HTTP {status}{detail}"))
}

pub(crate) fn misconfigured(name: &str, what: &str) -> Error {
    Error::boot(format!("The \"{name}\" sign-in is misconfigured: {what}"))
}

/// A string, or a number as one: providers send ids both ways.
pub(crate) fn text(data: &Value, key: &str) -> Option<String> {
    match data.get(key)? {
        Value::String(s) if !s.is_empty() => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

impl OAuth {
    pub(crate) fn new(
        client: &Client,
        name: &str,
        client_id: &str,
        secret: &str,
        scopes: Vec<String>,
        extra: Vec<(String, String)>,
    ) -> Result<Self> {
        if client_id.is_empty() {
            return Err(misconfigured(name, "client_id is empty."));
        }
        Ok(Self {
            // The provider's pages are never a reason to follow a redirect, and
            // an address that a discovery document names must not be inside.
            client: client.no_redirects().public_only(),
            name: name.to_owned(),
            client_id: client_id.to_owned(),
            secret: secret.to_owned(),
            scopes,
            extra,
        })
    }

    pub(crate) fn authorization_url(
        &self,
        endpoint: &str,
        redirect_uri: &str,
        state: &str,
        challenge: &str,
        nonce: Option<&str>,
    ) -> String {
        let mut query = form_urlencoded::Serializer::new(String::new());
        query
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("scope", &self.scopes.join(" "))
            .append_pair("state", state)
            .append_pair("code_challenge", challenge)
            .append_pair("code_challenge_method", "S256");
        if let Some(nonce) = nonce {
            query.append_pair("nonce", nonce);
        }
        for (key, value) in &self.extra {
            query.append_pair(key, value);
        }
        let joiner = if endpoint.contains('?') { '&' } else { '?' };
        format!("{endpoint}{joiner}{}", query.finish())
    }

    /// The token endpoint's answer to the code. `secret` is the client's, or
    /// what stands in for it.
    pub(crate) async fn exchange(
        &self,
        endpoint: &str,
        secret: Option<&str>,
        code: &str,
        redirect_uri: &str,
        verifier: &str,
    ) -> Result<Value> {
        let step = "exchanging the code";
        let form = [
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", redirect_uri),
            ("client_id", self.client_id.as_str()),
            ("client_secret", secret.unwrap_or(&self.secret)),
            ("code_verifier", verifier),
        ];
        let sent = self
            .client
            .post(endpoint)
            .header("accept", "application/json")
            .form(&form)
            .send()
            .await
            .map_err(|e| failed(&self.name, step, 0, &e.to_string()))?;
        let status = sent.status().as_u16();
        let token: Value = sent.json().map_err(|_| failed(&self.name, step, status, "not JSON"))?;
        // An error is named by the provider, never its description: that can hold
        // more than a log should.
        if let Some(error) = token.get("error") {
            return Err(failed(&self.name, step, status, error.as_str().unwrap_or("error")));
        }
        if !(200..300).contains(&status) {
            return Err(failed(&self.name, step, status, ""));
        }
        Ok(token)
    }

    /// A JSON document from an address, with no credentials.
    pub(crate) async fn fetch(&self, url: &str, step: &str) -> Result<Value> {
        self.read(self.client.get(url).header("accept", "application/json"), step)
            .await
    }

    /// A JSON document from the provider's API, with the access token.
    pub(crate) async fn api(
        &self,
        url: &str,
        access_token: &str,
        step: &str,
        headers: &[(&str, &str)],
    ) -> Result<Value> {
        let mut request = self
            .client
            .bearer(access_token)?
            .get(url)
            .header("accept", "application/json");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        self.read(request, step).await
    }

    async fn read(&self, request: lynx_client::Pending, step: &str) -> Result<Value> {
        let response = request
            .send()
            .await
            .map_err(|e| failed(&self.name, step, 0, &e.to_string()))?;
        let status = response.status().as_u16();
        let data: Value = response
            .json()
            .map_err(|_| failed(&self.name, step, status, "not JSON"))?;
        match response.successful() {
            true => Ok(data),
            false => Err(failed(
                &self.name,
                step,
                status,
                data.get("error").and_then(Value::as_str).unwrap_or(""),
            )),
        }
    }
}
